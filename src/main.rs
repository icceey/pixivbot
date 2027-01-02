mod booru;
mod bot;
mod cache;
mod config;
mod db;
mod pixiv;
mod scheduler;
mod utils;

use crate::booru::BooruSiteRegistry;
use crate::bot::notifier::{Notifier, ThrottledBot};
use crate::config::{Config, MultiDelivery};
use crate::db::repo::Repo;
use crate::pixiv::client::PixivClient;
use anyhow::Result;
use futures_util::future::join_all;
use media_publish::{
    ImageUploadProvider, ImageUploader, IpfS3PreviewRewriteConfig, TelegraphClient,
    TelegraphPublisher,
};
use sea_orm_migration::MigratorTrait;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use teloxide::requests::RequesterExt;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::fmt::time::ChronoLocal;
use tracing_subscriber::{prelude::*, EnvFilter};

/// Bounded drain window for cooperative shutdown (fits inside Docker's default 10s grace period).
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(8);

type ManagedTask = (&'static str, JoinHandle<()>);

struct TelegraphRuntime {
    client: Option<Arc<TelegraphClient>>,
    eh_image_uploader: Option<Arc<dyn ImageUploader>>,
    eh_startup_abort_uploader: Option<Arc<dyn ImageUploader>>,
    rewrite_config: Option<IpfS3PreviewRewriteConfig>,
    publisher: Option<TelegraphPublisher>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if args.get(1).is_some_and(|arg| arg == "migrate-config") {
        return config::migrate_cli::run(&args[2..]);
    }

    let (config, config_warnings) = Config::load()?;
    let _log_guard = init_logging(&config)?;

    info!("Starting PixivBot...");
    info!("Logs are written to: {}", config.logging.dir);
    for warning in &config_warnings {
        warn!("{warning}");
    }

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    spawn_shutdown_signal_listener(shutdown_tx);

    let db = db::establish_connection(&config.database.url).await?;
    info!("Database connection established");
    if let Some(backup_path) =
        db::backup::backup_sqlite_before_v1_migration(&config.database.url, &db).await?
    {
        info!("✅ Pre-v1 SQLite backup saved to {}", backup_path.display());
    }
    migration::Migrator::up(&db, None).await?;
    info!("✅ Database migrations completed");

    let repo = Arc::new(Repo::new(db));
    repo.ping().await?;
    info!("✅ Database ping successful");

    let pixiv_client = if config.pixiv.is_enabled() {
        let token = config
            .pixiv
            .refresh_token
            .as_deref()
            .map(str::trim)
            .expect("PixivConfig::is_enabled ensures non-empty refresh_token")
            .to_string();
        let mut client = PixivClient::new(token)?;
        client.login().await?;
        info!("✅ Pixiv client initialized");
        Some(client)
    } else {
        info!("Pixiv channel disabled, skipping Pixiv login and engines");
        None
    };

    let cache_manager = cache::FileCacheManager::new(
        &config.scheduler.cache_dir,
        config.scheduler.cache_retention_days,
    );
    info!(
        "✅ Cache manager initialized (retention: {} days)",
        config.scheduler.cache_retention_days
    );

    let http_client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/138.0.0.0 Safari/537.36")
        .build()?;
    let downloader = Arc::new(pixiv::downloader::Downloader::new(
        http_client,
        cache_manager,
    ));
    info!("✅ Downloader initialized");
    info!("PixivBot initialization complete");

    if *shutdown_rx.borrow() {
        info!("Shutdown requested during startup, exiting...");
        return Ok(());
    }

    let bot = build_telegram_bot(&config)?;
    let notifier = Notifier::new(bot.clone(), downloader.clone());
    let booru_registry = BooruSiteRegistry::from_configs(&config.booru.sites);
    let eh_client = init_eh_client(&config);
    let telegraph = init_telegraph_and_uploader(&config, eh_client.is_some()).await?;

    if eh_client.is_some() {
        recover_eh_startup_state(&config, &repo, &telegraph).await;
    }

    if *shutdown_rx.borrow() {
        info!("Shutdown requested during startup, exiting...");
        return Ok(());
    }

    let collection_wakeup = Arc::new(tokio::sync::Notify::new());
    let collection_engine = scheduler::CollectionEngine::new(scheduler::CollectionEngineConfig {
        repo: Arc::clone(&repo),
        bot: bot.clone(),
        pixiv_client: pixiv_client.clone(),
        downloader,
        booru_registry: Arc::clone(&booru_registry),
        telegraph: telegraph.publisher.clone(),
        rewrite_config: telegraph.rewrite_config.clone(),
        max_retry_count: config.scheduler.export_max_retry_count,
        wakeup: Arc::clone(&collection_wakeup),
    });
    collection_engine.recover().await?;

    let mut tasks = Vec::new();
    if !*shutdown_rx.borrow() {
        tasks.extend(spawn_pixiv_and_booru_engines(
            &config,
            &repo,
            pixiv_client.as_ref(),
            &notifier,
            &booru_registry,
            &telegraph,
            &shutdown_rx,
        ));
        if let Some(ref client) = eh_client {
            spawn_eh_workers(
                &config,
                &repo,
                &notifier,
                client,
                &telegraph,
                &shutdown_rx,
                &mut tasks,
            );
        }

        let collection_shutdown = shutdown_rx.clone();
        tasks.push((
            "collection_engine",
            tokio::spawn(async move {
                collection_engine.run(collection_shutdown).await;
            }),
        ));
        info!("✅ Collection export engine initialized");

        if let (Some(tc), Some(_)) = (telegraph.client.as_ref(), telegraph.rewrite_config.as_ref())
        {
            let worker = scheduler::TelegraphRewriteWorker::new(
                Arc::clone(&repo),
                Arc::clone(tc),
                config.scheduler.tick_interval_sec,
                config.scheduler.export_max_retry_count,
            );
            let rx = shutdown_rx.clone();
            tasks.push((
                "telegraph_rewrite_worker",
                tokio::spawn(async move { worker.run(rx).await }),
            ));
            info!("✅ Telegraph rewrite worker initialized");
        } else {
            info!("Telegraph rewrite worker disabled (no preview gateway rewrite config)");
        }

        info!("🤖 Starting Telegram Bot...");
        let bot_handler = bot::BotHandler::new(bot::BotHandlerConfig {
            repo: Arc::clone(&repo),
            pixiv_client,
            notifier,
            default_sensitive_tags: config.content.sensitive_tags.clone(),
            owner_id: config.telegram.owner_id,
            is_public_mode: config.telegram.bot_mode.is_public(),
            image_size: config.pixiv.image_size.to_pixiv_image_size(),
            require_mention_in_group: config.telegram.require_mention_in_group,
            cache_dir: config.scheduler.cache_dir.clone(),
            log_dir: config.logging.dir.clone(),
            booru_registry,
            eh_client,
            eh_config: Arc::new(config.ehentai.clone()),
            telegraph: telegraph.publisher,
            rewrite_config: telegraph.rewrite_config,
            collection_wakeup,
        });
        let bot_shutdown = shutdown_rx.clone();
        tasks.push((
            "telegram_bot",
            tokio::spawn(async move {
                if let Err(e) = bot::run(bot, bot_handler, bot_shutdown).await {
                    error!("Bot error: {:#}", e);
                }
            }),
        ));
    }

    scheduler::wait_for_shutdown(&mut shutdown_rx).await;
    info!("Shutting down gracefully...");
    shutdown_tasks(tasks).await;
    info!("✅ Shutdown complete");
    Ok(())
}

fn init_logging(config: &Config) -> Result<WorkerGuard> {
    let log_dir = &config.logging.dir;
    std::fs::create_dir_all(log_dir)?;

    let file_appender = tracing_appender::rolling::never(log_dir, "pixivbot.log");
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
    let local_timer = ChronoLocal::rfc_3339();

    let stdout_layer = tracing_subscriber::fmt::layer()
        .with_line_number(true)
        .with_file(true)
        .with_target(false)
        .with_timer(local_timer.clone());
    let file_layer = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_timer(local_timer)
        .with_writer(non_blocking);
    let filter_layer = EnvFilter::from_default_env()
        .add_directive(config.log_level().into())
        .add_directive("sqlx=warn".parse().expect("valid directive"))
        .add_directive("sea_orm=warn".parse().expect("valid directive"))
        .add_directive("hyper_util=warn".parse().expect("valid directive"));

    tracing_subscriber::registry()
        .with(filter_layer)
        .with(stdout_layer)
        .with(file_layer)
        .init();

    Ok(guard)
}

fn spawn_shutdown_signal_listener(shutdown_tx: watch::Sender<bool>) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            match signal(SignalKind::terminate()) {
                Ok(mut sigterm) => {
                    tokio::select! {
                        res = tokio::signal::ctrl_c() => {
                            if let Err(e) = res {
                                error!(
                                    "Failed to listen for Ctrl+C, waiting for SIGTERM only: {:#}",
                                    e
                                );
                                if sigterm.recv().await.is_none() {
                                    error!("SIGTERM stream ended unexpectedly");
                                    std::future::pending::<()>().await;
                                }
                                info!("Received SIGTERM, shutting down...");
                            } else {
                                info!("Received SIGINT (Ctrl+C), shutting down...");
                            }
                        }
                        res = sigterm.recv() => {
                            if res.is_none() {
                                error!("SIGTERM stream ended unexpectedly, waiting for Ctrl+C");
                                if let Err(e) = tokio::signal::ctrl_c().await {
                                    error!("Failed to listen for Ctrl+C: {:#}", e);
                                    std::future::pending::<()>().await;
                                }
                                info!("Received SIGINT (Ctrl+C), shutting down...");
                            } else {
                                info!("Received SIGTERM, shutting down...");
                            }
                        }
                    }
                }
                Err(e) => {
                    warn!(
                        "Failed to install SIGTERM handler, falling back to Ctrl+C only: {:#}",
                        e
                    );
                    if let Err(e) = tokio::signal::ctrl_c().await {
                        error!("Failed to listen for Ctrl+C: {:#}", e);
                        std::future::pending::<()>().await;
                    }
                    info!("Received SIGINT (Ctrl+C), shutting down...");
                }
            }
        }
        #[cfg(not(unix))]
        {
            if let Err(e) = tokio::signal::ctrl_c().await {
                error!("Failed to listen for Ctrl+C: {:#}", e);
                std::future::pending::<()>().await;
            }
            info!("Received Ctrl+C, shutting down...");
        }
        let _ = shutdown_tx.send(true);
    });
}

fn build_telegram_bot(config: &Config) -> Result<ThrottledBot> {
    let mut bot = teloxide::Bot::new(config.telegram.bot_token.clone());
    if let Some(api_url) = &config.telegram.api_url {
        match url::Url::parse(api_url) {
            Ok(parsed_url) => {
                info!("Using custom Telegram API URL: {}", api_url);
                bot = bot.set_api_url(parsed_url);
            }
            Err(e) => {
                error!("Failed to parse custom API URL '{}': {:#}", api_url, e);
                return Err(anyhow::anyhow!("Invalid Telegram API URL in configuration"));
            }
        }
    }
    let bot = bot.throttle(teloxide::adaptors::throttle::Limits::default());
    info!("✅ Telegram bot initialized with automatic rate limiting");
    Ok(bot)
}

fn init_eh_client(config: &Config) -> Option<Arc<eh_client::EhClient>> {
    if !config.ehentai.is_enabled() {
        info!("E-Hentai not configured, skipping EH engines");
        return None;
    }
    if config.ehentai.site == "exhentai" && !config.ehentai.is_exhentai_ready() {
        warn!(
            "ExHentai enabled but missing required cookies (ipb_member_id, ipb_pass_hash, \
             igneous). EH feature disabled."
        );
        return None;
    }

    let base_url = if config.ehentai.site == "exhentai" {
        "https://exhentai.org"
    } else {
        "https://e-hentai.org"
    };
    let api_url = "https://api.e-hentai.org/api.php";
    let cookies = config.ehentai.to_cookies();

    match eh_client::EhClient::new(base_url, api_url, cookies) {
        Ok(client) => {
            info!(
                "✅ E-Hentai client initialized (site: {})",
                config.ehentai.site
            );
            Some(Arc::new(client))
        }
        Err(e) => {
            error!("Failed to initialize EH client: {:#}", e);
            None
        }
    }
}

async fn init_telegraph_and_uploader(
    config: &Config,
    eh_enabled: bool,
) -> Result<TelegraphRuntime> {
    let client = if let Some(token) = config.telegraph.access_token() {
        Some(Arc::new(TelegraphClient::new(token.to_string())))
    } else if config.telegraph.auto_create_account {
        match TelegraphClient::create_account("PixivBot", Some("PixivBot"), None).await {
            Ok(client) => {
                info!("✅ Telegraph account auto-created for this process");
                Some(Arc::new(client))
            }
            Err(e) => {
                warn!(
                    "Telegraph account auto-creation failed; Telegraph publishing is disabled: {:#}",
                    e
                );
                None
            }
        }
    } else {
        None
    };

    if client.is_none()
        && ((eh_enabled && config.ehentai.default_uploads_telegraph())
            || (config.pixiv.is_enabled()
                && config
                    .pixiv
                    .default_multi
                    .contains(&MultiDelivery::Telegraph)))
    {
        warn!(
            "A configured channel includes \"telegraph\" in default_multi, but Telegraph is disabled; configure [telegraph].access_token or [telegraph].auto_create_account = true"
        );
    }

    let rewrite_config = config.image_upload.ipfs3_preview_rewrite_config();
    let is_multipart_provider = matches!(
        config.image_upload.provider,
        ImageUploadProvider::S3 | ImageUploadProvider::IpfS3
    );

    // The provider Abort capability must exist before startup takes ownership
    // of orphaned or durable cleanup generations.
    let needs_eh_image_uploader = eh_enabled && (client.is_some() || is_multipart_provider);
    let image_uploader = if client.is_some() || needs_eh_image_uploader {
        Some(config.image_upload.build_uploader().await?)
    } else {
        None
    };
    let eh_image_uploader = if needs_eh_image_uploader {
        image_uploader.clone()
    } else {
        None
    };
    let publisher = client
        .as_ref()
        .zip(image_uploader.as_ref())
        .map(|(c, u)| TelegraphPublisher::new(Arc::clone(c), Arc::clone(u)));
    let eh_startup_abort_uploader = if is_multipart_provider {
        eh_image_uploader.clone()
    } else {
        None
    };

    Ok(TelegraphRuntime {
        client,
        eh_image_uploader,
        eh_startup_abort_uploader,
        rewrite_config,
        publisher,
    })
}

/// Startup ownership order is strict: recover durable claims, preserve every
/// persisted job family during orphan cleanup, drain due cleanup, then make
/// configuration-specific state changes before spawning workers.
async fn recover_eh_startup_state(config: &Config, repo: &Repo, telegraph: &TelegraphRuntime) {
    let eh_cache_dir = Path::new(&config.scheduler.cache_dir).join("eh_cache");
    let abort_uploader = telegraph.eh_startup_abort_uploader.as_deref();
    let sends_archive = config.ehentai.default_sends_archive();
    if let Err(e) = repo.reset_stale_eh_shared_work().await {
        warn!("Failed to reset stale shared EH work: {:#}", e);
    }
    if let Err(e) = repo.reconcile_eh_shared_job_liveness(sends_archive).await {
        warn!("Failed to reconcile shared EH job liveness: {:#}", e);
    }
    if let Err(e) = repo
        .handoff_legacy_eh_archive_artifacts(&eh_cache_dir)
        .await
    {
        warn!("Failed to hand off legacy EH archive families: {:#}", e);
    }
    if let Err(e) = repo
        .cleanup_eh_cache_orphans(&eh_cache_dir, abort_uploader, sends_archive)
        .await
    {
        warn!(
            "Failed to cleanup orphaned shared EH cache families: {:#}",
            e
        );
    }
    if let Err(e) = scheduler::drain_eh_job_cleanup_maintenance(
        repo,
        abort_uploader,
        config.ehentai.download_poll_interval_sec.max(10) as i64,
        sends_archive,
    )
    .await
    {
        warn!("Failed to drain shared EH artifact cleanup: {:#}", e);
    }
    if !config.ehentai.background_download_enabled {
        if let Err(e) = repo
            .release_eh_job_background_downloads_to_main_queue()
            .await
        {
            warn!(
                "Failed to release shared EH background downloads to main queue: {:#}",
                e
            );
        }
    }
    if telegraph.client.is_none() {
        match repo.disable_eh_telegraph_for_unuploaded_jobs().await {
            Ok(count) if count > 0 => warn!(
                "Disabled Telegraph upload requirement for {} shared EH jobs because no telegraph token is configured",
                count
            ),
            Ok(_) => {}
            Err(e) => warn!(
                "Failed to disable unclaimed shared EH Telegraph jobs without token: {:#}",
                e
            ),
        }
    }
}

fn spawn_pixiv_and_booru_engines(
    config: &Config,
    repo: &Arc<Repo>,
    pixiv_client: Option<&PixivClient>,
    notifier: &Notifier,
    booru_registry: &Arc<BooruSiteRegistry>,
    telegraph: &TelegraphRuntime,
    shutdown_rx: &watch::Receiver<bool>,
) -> Vec<ManagedTask> {
    let mut tasks = Vec::new();
    let scheduler_config = &config.scheduler;

    if let Some(pixiv_client) = pixiv_client {
        let pixiv_config = &config.pixiv;

        let author_engine = scheduler::AuthorEngine::new(scheduler::AuthorEngineConfig {
            repo: Arc::clone(repo),
            pixiv_client: pixiv_client.clone(),
            notifier: notifier.clone(),
            tick_interval_sec: scheduler_config.tick_interval_sec,
            min_task_interval_sec: pixiv_config.min_interval_sec,
            max_task_interval_sec: pixiv_config.max_interval_sec,
            max_retry_count: scheduler_config.max_retry_count,
            image_size: pixiv_config.image_size,
            default_single: pixiv_config.default_single.clone(),
            default_multi: pixiv_config.default_multi.clone(),
            telegraph: telegraph.publisher.clone(),
            rewrite_config: telegraph.rewrite_config.clone(),
        });
        let ranking_engine = scheduler::RankingEngine::new(scheduler::RankingEngineConfig {
            repo: Arc::clone(repo),
            pixiv_client: pixiv_client.clone(),
            notifier: notifier.clone(),
            execution_time: pixiv_config.ranking_execution_time.clone(),
            image_size: pixiv_config.image_size,
            default_single: pixiv_config.default_single.clone(),
            default_multi: pixiv_config.default_multi.clone(),
            telegraph: telegraph.publisher.clone(),
            rewrite_config: telegraph.rewrite_config.clone(),
        });
        let pixiv_tag_engine = scheduler::PixivTagEngine::new(
            Arc::clone(repo),
            pixiv_client.clone(),
            notifier.clone(),
            scheduler_config.tick_interval_sec,
            scheduler_config.max_retry_count,
            pixiv_config,
            telegraph.publisher.clone(),
            telegraph.rewrite_config.clone(),
        );
        let name_update_engine = scheduler::NameUpdateEngine::new(
            Arc::clone(repo),
            pixiv_client.clone(),
            pixiv_config.author_name_update_time.clone(),
        );
        info!("✅ Author, Ranking, Pixiv Tag, and Name Update engines initialized");

        let author_shutdown = shutdown_rx.clone();
        tasks.push((
            "author_engine",
            tokio::spawn(async move { author_engine.run(author_shutdown).await }),
        ));
        let ranking_shutdown = shutdown_rx.clone();
        tasks.push((
            "ranking_engine",
            tokio::spawn(async move { ranking_engine.run(ranking_shutdown).await }),
        ));
        let name_shutdown = shutdown_rx.clone();
        tasks.push((
            "name_update_engine",
            tokio::spawn(async move { name_update_engine.run(name_shutdown).await }),
        ));
        let tag_shutdown = shutdown_rx.clone();
        tasks.push((
            "pixiv_tag_engine",
            tokio::spawn(async move { pixiv_tag_engine.run(tag_shutdown).await }),
        ));
    }

    if !booru_registry.is_empty() {
        let booru_engine = scheduler::BooruEngine::new(
            Arc::clone(repo),
            notifier.clone(),
            scheduler_config.tick_interval_sec,
            scheduler_config.max_retry_count,
            Arc::clone(booru_registry),
            Arc::new(config.booru.clone()),
        );
        info!(
            "✅ Booru engine initialized with {} site(s)",
            booru_registry.len()
        );
        let booru_shutdown = shutdown_rx.clone();
        tasks.push((
            "booru_engine",
            tokio::spawn(async move { booru_engine.run(booru_shutdown).await }),
        ));
    } else {
        info!("No booru sites configured, skipping booru engine");
    }

    tasks
}

fn spawn_eh_workers(
    config: &Config,
    repo: &Arc<Repo>,
    notifier: &Notifier,
    eh_client: &Arc<eh_client::EhClient>,
    telegraph: &TelegraphRuntime,
    shutdown_rx: &watch::Receiver<bool>,
    tasks: &mut Vec<ManagedTask>,
) {
    let eh_cache_dir = PathBuf::from(&config.scheduler.cache_dir);
    let eh_config = Arc::new(config.ehentai.clone());
    let rewrite_enabled = telegraph.client.is_some() && telegraph.rewrite_config.is_some();

    let eh_engine = scheduler::EhEngine::new(
        Arc::clone(repo),
        Arc::clone(eh_client),
        Arc::clone(&eh_config),
        telegraph.client.is_some(),
        config.scheduler.tick_interval_sec,
    );
    info!("✅ E-Hentai engine initialized");
    let rx = shutdown_rx.clone();
    tasks.push((
        "eh_engine",
        tokio::spawn(async move { eh_engine.run(rx).await }),
    ));

    let download_worker = scheduler::EhDownloadWorker::new(
        Arc::clone(repo),
        Arc::clone(eh_client),
        Arc::clone(&eh_config),
        eh_cache_dir.clone(),
        scheduler::EhDownloadQueue::Main,
        telegraph.eh_startup_abort_uploader.clone(),
    );
    info!("✅ E-Hentai download worker initialized");
    let rx = shutdown_rx.clone();
    tasks.push((
        "eh_download_worker",
        tokio::spawn(async move { download_worker.run(rx).await }),
    ));

    if config.ehentai.background_download_enabled {
        let worker = scheduler::EhDownloadWorker::new(
            Arc::clone(repo),
            Arc::clone(eh_client),
            Arc::clone(&eh_config),
            eh_cache_dir,
            scheduler::EhDownloadQueue::Background,
            None,
        );
        info!("✅ E-Hentai background download worker initialized");
        let rx = shutdown_rx.clone();
        tasks.push((
            "eh_background_download_worker",
            tokio::spawn(async move { worker.run(rx).await }),
        ));
    } else {
        info!("E-Hentai background download worker disabled");
    }

    if let (Some(tc), Some(uploader)) = (
        telegraph.client.as_ref(),
        telegraph.eh_image_uploader.as_ref(),
    ) {
        let worker = scheduler::EhUploadWorker::new(
            Arc::clone(repo),
            notifier.clone(),
            Arc::clone(tc),
            Arc::clone(uploader),
            telegraph.eh_startup_abort_uploader.clone(),
            telegraph.rewrite_config.clone(),
            Arc::clone(&eh_config),
        );
        info!("✅ E-Hentai upload worker initialized");
        let rx = shutdown_rx.clone();
        tasks.push((
            "eh_upload_worker",
            tokio::spawn(async move { worker.run(rx).await }),
        ));
    } else {
        info!("E-Hentai upload worker disabled (no telegraph token)");
    }

    let publish_worker = scheduler::EhPublishWorker::new(
        Arc::clone(repo),
        notifier.clone(),
        Arc::clone(eh_client),
        if rewrite_enabled {
            telegraph.rewrite_config.as_ref().map(|r| r.delay_sec)
        } else {
            None
        },
        Arc::clone(&eh_config),
    );
    info!("✅ E-Hentai publish worker initialized");
    let rx = shutdown_rx.clone();
    tasks.push((
        "eh_publish_worker",
        tokio::spawn(async move { publish_worker.run(rx).await }),
    ));

    if rewrite_enabled {
        if let Some(ref tc) = telegraph.client {
            let worker = scheduler::EhTelegraphRewriteWorker::new(
                Arc::clone(repo),
                Arc::clone(tc),
                config.ehentai.default_sends_archive(),
                eh_config,
            );
            info!("✅ E-Hentai Telegraph rewrite worker initialized");
            let rx = shutdown_rx.clone();
            tasks.push((
                "eh_telegraph_rewrite_worker",
                tokio::spawn(async move { worker.run(rx).await }),
            ));
        }
    } else {
        info!("E-Hentai Telegraph rewrite worker disabled (no preview gateway rewrite config)");
    }
}

async fn shutdown_tasks(mut tasks: Vec<ManagedTask>) {
    if tasks.is_empty() {
        return;
    }

    let wait_all = async {
        let results = join_all(tasks.iter_mut().map(|(_, handle)| handle)).await;
        for ((name, _), result) in tasks.iter().zip(results) {
            if let Err(err) = result {
                if !err.is_cancelled() {
                    error!("Task '{}' exited with error: {:#}", name, err);
                }
            }
        }
    };

    if tokio::time::timeout(SHUTDOWN_TIMEOUT, wait_all)
        .await
        .is_err()
    {
        for (name, handle) in &tasks {
            if !handle.is_finished() {
                warn!(
                    "Task '{}' timed out during graceful shutdown, aborting",
                    name
                );
                handle.abort();
            }
        }
    }
}
