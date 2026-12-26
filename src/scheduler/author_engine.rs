use crate::bot::notifier::Notifier;
use crate::db::repo::Repo;
use crate::db::types::{AuthorState, PendingIllust, SubscriptionState, TaskType};
use crate::pixiv::client::PixivClient;
use crate::scheduler::helpers::{
    apply_subscription_tag_filter, author_subscription_state, get_chat_if_should_notify,
    process_illust_push, wait_for_shutdown, AuthorContext, PushResult, INTER_SUBSCRIPTION_DELAY_MS,
};
use anyhow::{Context, Result};
use chrono::Local;
use pixiv_client::Illust;
use rand::RngExt;
use std::sync::Arc;
use teloxide::prelude::*;
use tokio::sync::watch;
use tokio::time::{sleep, Duration};
use tracing::{debug, error, info, warn};

pub struct AuthorEngineConfig {
    pub repo: Arc<Repo>,
    pub pixiv_client: PixivClient,
    pub notifier: Notifier,
    pub tick_interval_sec: u64,
    pub min_task_interval_sec: u64,
    pub max_task_interval_sec: u64,
    pub max_retry_count: i32,
    pub image_size: pixiv_client::ImageSize,
}

pub struct AuthorEngine {
    repo: Arc<Repo>,
    pixiv_client: PixivClient,
    notifier: Notifier,
    tick_interval_sec: u64,
    min_task_interval_sec: u64,
    max_task_interval_sec: u64,
    max_retry_count: i32,
    image_size: pixiv_client::ImageSize,
}

impl AuthorEngine {
    pub fn new(config: AuthorEngineConfig) -> Self {
        Self {
            repo: config.repo,
            pixiv_client: config.pixiv_client,
            notifier: config.notifier,
            tick_interval_sec: config.tick_interval_sec,
            min_task_interval_sec: config.min_task_interval_sec,
            max_task_interval_sec: config.max_task_interval_sec,
            // Clamp to u8 range since PendingIllust::retry_count is u8.
            max_retry_count: config.max_retry_count.min(i32::from(u8::MAX)),
            image_size: config.image_size,
        }
    }

    /// Main scheduler loop - runs until `shutdown` becomes `true`.
    pub async fn run(&self, mut shutdown: watch::Receiver<bool>) {
        info!("🚀 Author engine started");

        let mut interval = tokio::time::interval(Duration::from_secs(self.tick_interval_sec));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut shutdown) => break,
                _ = interval.tick() => {}
            }

            if let Err(e) = self.tick().await {
                error!("Author engine tick error: {:#}", e);
            }
        }
    }

    /// Single tick - fetch and execute one pending author task
    async fn tick(&self) -> Result<()> {
        // Get one pending author task
        let tasks = self
            .repo
            .get_pending_tasks_by_type(TaskType::Author, Some(1))
            .await?;

        let task = match tasks.first() {
            Some(t) => t,
            None => return Ok(()),
        };

        debug!(
            "⚙️  Executing author task [{}] {} {}",
            task.id, task.r#type, task.value
        );

        // Execute task
        let result = self.execute_author_task(task).await;

        // Note: task's next_poll_at is updated inside execute_author_task
        // We only log errors here, no need to update task again
        if let Err(e) = result {
            error!("Author task execution failed: {:#}", e);

            // On error, still update the poll time to avoid immediate retry
            let random_interval_sec =
                rand::rng().random_range(self.min_task_interval_sec..=self.max_task_interval_sec);
            let next_poll = Local::now() + chrono::Duration::seconds(random_interval_sec as i64);

            self.repo.update_task_after_poll(task.id, next_poll).await?;
        }

        Ok(())
    }

    /// Execute author subscription task (Orchestrator)
    /// Fetches data once, iterates subscriptions, delegates to dispatcher
    async fn execute_author_task(&self, task: &crate::db::entities::tasks::Model) -> Result<()> {
        let author_id: u64 = task.value.parse()?;

        // Get latest illusts from Pixiv API
        let illusts = self.pixiv_client.get_user_illusts(author_id, 10).await?;

        if illusts.is_empty() {
            self.schedule_next_poll(task.id).await?;
            return Ok(());
        }

        // Get all subscriptions for this task
        let subscriptions = self.repo.list_subscriptions_by_task(task.id).await?;

        if subscriptions.is_empty() {
            info!("No subscriptions for author task {}", task.id);
            self.schedule_next_poll(task.id).await?;
            return Ok(());
        }

        // Process each subscription independently (one push per subscription per tick)
        for subscription in subscriptions {
            // Prepare context
            let chat = match get_chat_if_should_notify(&self.repo, subscription.chat_id).await {
                Ok(Some(chat)) => chat,
                Ok(None) => continue,
                Err(e) => {
                    error!("Failed to process chat {}: {:#}", subscription.chat_id, e);
                    continue;
                }
            };

            let subscription_state = author_subscription_state(&subscription);

            let ctx = AuthorContext {
                subscription: &subscription,
                chat,
                subscription_state,
            };

            // Delegate to dispatcher, get new state if any
            match self
                .process_single_author_sub(&ctx, &illusts)
                .await
                .context(format!(
                    "Failed to process subscription {}",
                    subscription.id
                )) {
                Ok(Some(new_state)) => {
                    // Worker returned new state, persist it
                    if let Err(e) = self
                        .repo
                        .update_subscription_latest_data(
                            subscription.id,
                            Some(SubscriptionState::Author(new_state)),
                        )
                        .await
                    {
                        error!(
                            "Failed to update subscription {} state: {:#}",
                            subscription.id, e
                        );
                    }
                }
                Ok(None) => {
                    // No state change
                }
                Err(e) => {
                    error!("{:#}", e);
                }
            }

            // Small delay between subscriptions
            sleep(Duration::from_millis(INTER_SUBSCRIPTION_DELAY_MS)).await;
        }

        // Schedule next poll
        self.schedule_next_poll(task.id).await?;

        Ok(())
    }

    // ==================== Helper Methods ====================

    /// Schedule next poll with randomized interval
    async fn schedule_next_poll(&self, task_id: i32) -> Result<()> {
        let random_interval_sec =
            rand::rng().random_range(self.min_task_interval_sec..=self.max_task_interval_sec);
        let next_poll = Local::now() + chrono::Duration::seconds(random_interval_sec as i64);
        self.repo.update_task_after_poll(task_id, next_poll).await?;
        Ok(())
    }

    fn clear_pending_state(latest_illust_id: u64) -> AuthorState {
        AuthorState {
            latest_illust_id,
            pending_illust: None,
        }
    }

    fn resolve_push_result(
        &self,
        chat_id: ChatId,
        base_latest_id: u64,
        prior_retry_count: Option<u8>,
        push_result: PushResult,
    ) -> AuthorState {
        match push_result {
            PushResult::Success { illust_id } => {
                if prior_retry_count.is_some() {
                    info!(
                        "✅ Completed pending illust {} for chat {}",
                        illust_id, chat_id
                    );
                } else {
                    info!(
                        "✅ Successfully sent illust {} to chat {}",
                        illust_id, chat_id
                    );
                }
                Self::clear_pending_state(base_latest_id.max(illust_id))
            }
            PushResult::Partial {
                illust_id,
                sent_pages,
                total_pages,
            } => {
                warn!(
                    "⚠️  Partially sent illust {} to chat {} ({}/{} pages)",
                    illust_id,
                    chat_id,
                    sent_pages.len(),
                    total_pages
                );
                self.retry_or_abandon(chat_id, base_latest_id, illust_id, prior_retry_count)
            }
            PushResult::Failure { illust_id } => {
                error!("❌ Failed to send illust {} to chat {}", illust_id, chat_id);
                self.retry_or_abandon(chat_id, base_latest_id, illust_id, prior_retry_count)
            }
        }
    }

    fn retry_or_abandon(
        &self,
        chat_id: ChatId,
        base_latest_id: u64,
        illust_id: u64,
        prior_retry_count: Option<u8>,
    ) -> AuthorState {
        let next_retry_count = prior_retry_count.map_or(0, |count| count.saturating_add(1));
        if self.max_retry_count <= 0 || i32::from(next_retry_count) >= self.max_retry_count {
            warn!(
                "Abandoning illust {} for chat {} (retries {}/{})",
                illust_id, chat_id, next_retry_count, self.max_retry_count
            );
            return Self::clear_pending_state(base_latest_id.max(illust_id));
        }

        info!(
            "Scheduling retry {}/{} for illust {} (chat {})",
            next_retry_count.saturating_add(1),
            self.max_retry_count,
            illust_id,
            chat_id
        );
        AuthorState {
            latest_illust_id: base_latest_id,
            pending_illust: Some(PendingIllust {
                illust_id,
                retry_count: next_retry_count,
            }),
        }
    }

    // ==================== Dispatcher ====================

    /// Dispatcher: Decide between pending retry or new illust processing
    /// Returns Some(new_state) if state changed, None if no change
    async fn process_single_author_sub(
        &self,
        ctx: &AuthorContext<'_>,
        illusts: &[Illust],
    ) -> Result<Option<AuthorState>> {
        // Check if there's a pending illust to resume
        if let Some(ref state) = ctx.subscription_state {
            if let Some(ref pending) = state.pending_illust {
                // Handle pending first (retry incomplete push)
                return self
                    .handle_existing_pending(ctx, illusts, state, pending)
                    .await;
            }
        }

        // No pending, process new illusts
        self.handle_new_illusts(ctx, illusts).await
    }

    // ==================== Workers ====================

    /// Worker: Handle retry of existing pending illust
    /// Returns Some(new_state) if state changed, None if no change
    async fn handle_existing_pending(
        &self,
        ctx: &AuthorContext<'_>,
        illusts: &[Illust],
        state: &AuthorState,
        pending: &PendingIllust,
    ) -> Result<Option<AuthorState>> {
        let chat_id = ChatId(ctx.subscription.chat_id);
        let abandoned_cursor = state.latest_illust_id.max(pending.illust_id);

        if self.max_retry_count <= 0 || i32::from(pending.retry_count) >= self.max_retry_count {
            warn!(
                "Abandoning pending illust {} for chat {} (retries {}/{})",
                pending.illust_id, chat_id, pending.retry_count, self.max_retry_count
            );
            return Ok(Some(Self::clear_pending_state(abandoned_cursor)));
        }

        // Find the illust in API response
        let Some(illust) = illusts.iter().find(|i| i.id == pending.illust_id) else {
            warn!(
                "Pending illust {} not found in API response, abandoning",
                pending.illust_id
            );
            return Ok(Some(Self::clear_pending_state(abandoned_cursor)));
        };

        info!(
            "Resuming pending illust {} for chat {} (retry {}/{})",
            pending.illust_id,
            chat_id,
            pending.retry_count.saturating_add(1),
            self.max_retry_count
        );

        let push_result = process_illust_push(
            &self.repo,
            &self.notifier,
            &self.pixiv_client,
            &ctx.chat,
            illust,
            ctx.subscription.id,
            self.image_size,
        )
        .await?;

        Ok(Some(self.resolve_push_result(
            chat_id,
            state.latest_illust_id,
            Some(pending.retry_count),
            push_result,
        )))
    }

    /// Worker: Select and push the oldest new illust
    /// Returns Some(new_state) if state changed, None if no change
    async fn handle_new_illusts(
        &self,
        ctx: &AuthorContext<'_>,
        illusts: &[Illust],
    ) -> Result<Option<AuthorState>> {
        let chat_id = ChatId(ctx.subscription.chat_id);
        let last_illust_id = ctx.subscription_state.as_ref().map(|s| s.latest_illust_id);

        // Find new illusts for this subscription
        let new_illusts: Vec<_> = if let Some(last_id) = last_illust_id {
            illusts.iter().take_while(|i| i.id > last_id).collect()
        } else {
            // First run: only send the latest one
            illusts.iter().take(1).collect()
        };

        if new_illusts.is_empty() {
            return Ok(None);
        }

        info!(
            "Found {} new illusts for subscription {} (chat {}): {:?}",
            new_illusts.len(),
            ctx.subscription.id,
            chat_id,
            new_illusts.iter().map(|i| i.id).collect::<Vec<_>>()
        );

        let newest_illust_id = new_illusts.first().map(|i| i.id);

        // Apply tag filters
        let filtered_illusts =
            apply_subscription_tag_filter(ctx.subscription, &ctx.chat, new_illusts.iter().copied());

        // If all filtered out, update cursor and return
        if filtered_illusts.is_empty() {
            return Ok(newest_illust_id.map(Self::clear_pending_state));
        }

        // Process the oldest matching work first so the cursor advances in order.
        let illust = filtered_illusts
            .last()
            .expect("filtered_illusts is not empty");

        // Push this single illust
        let push_result = process_illust_push(
            &self.repo,
            &self.notifier,
            &self.pixiv_client,
            &ctx.chat,
            illust,
            ctx.subscription.id,
            self.image_size,
        )
        .await?;

        Ok(Some(self.resolve_push_result(
            chat_id,
            last_illust_id.unwrap_or(0),
            None,
            push_result,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::FileCacheManager;
    use crate::config::PixivConfig;
    use crate::db::types::TagFilter;
    use crate::pixiv::downloader::Downloader;
    use chrono::Utc;
    use migration::MigratorTrait;
    use sea_orm::{ConnectionTrait, Database};
    use teloxide::adaptors::throttle::Limits;
    use teloxide::Bot;
    use wiremock::matchers::{method, path, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn fixture_illust(id: u64, host: &str, pages: usize) -> Illust {
        let image = |page| {
            serde_json::json!({
                "square_medium": format!("{host}/img/{id}_{page}.jpg"),
                "medium": format!("{host}/img/{id}_{page}.jpg"),
                "large": format!("{host}/img/{id}_{page}.jpg"),
            })
        };
        serde_json::from_value(serde_json::json!({
            "id": id,
            "title": format!("work-{id}"),
            "type": "illust",
            "image_urls": image(0),
            "caption": "",
            "restrict": 0,
            "user": {"id": 1, "name": "artist", "account": "artist"},
            "tags": [{"name": "test"}],
            "create_date": Utc::now().to_rfc3339(),
            "page_count": pages,
            "width": 100,
            "height": 100,
            "sanity_level": 2,
            "x_restrict": 0,
            "meta_single_page": {},
            "meta_pages": (0..pages)
                .map(|p| serde_json::json!({"image_urls": image(p)}))
                .collect::<Vec<_>>(),
            "total_view": 100,
            "total_bookmarks": 10,
            "is_bookmarked": false,
            "visible": true,
        }))
        .unwrap()
    }

    async fn make_engine(
        repo: Arc<Repo>,
        server_uri: &str,
        cache_dir: &std::path::Path,
        max_retry_count: i32,
    ) -> AuthorEngine {
        let notifier = Notifier::new(
            Bot::new("fake_token")
                .set_api_url(url::Url::parse(server_uri).unwrap())
                .throttle(Limits::default()),
            Arc::new(Downloader::new(
                reqwest::Client::new(),
                FileCacheManager::new(cache_dir, 7),
            )),
        );
        let pixiv_client = PixivClient::new(PixivConfig {
            refresh_token: "unused".to_string(),
        })
        .unwrap();
        AuthorEngine::new(AuthorEngineConfig {
            repo,
            pixiv_client,
            notifier,
            tick_interval_sec: 30,
            min_task_interval_sec: 60,
            max_task_interval_sec: 60,
            max_retry_count,
            image_size: pixiv_client::ImageSize::Large,
        })
    }

    #[tokio::test]
    async fn retry_exhaustion_and_first_run_abandon_advance_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute_unprepared("PRAGMA foreign_keys=ON")
            .await
            .unwrap();
        migration::Migrator::up(&db, None).await.unwrap();
        let repo = Arc::new(Repo::new(db));
        let chat = repo
            .upsert_chat(42, "private".to_string(), None, true, Default::default())
            .await
            .unwrap();
        let task = repo
            .get_or_create_task(TaskType::Author, "1".to_string(), None)
            .await
            .unwrap();
        let sub = repo
            .upsert_subscription(chat.id, task.id, TagFilter::default())
            .await
            .unwrap();

        let server = MockServer::start().await;
        Mock::given(path("/botfake_token/SendChatAction"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": true, "result": true})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex("/img/100_.*"))
            .respond_with(ResponseTemplate::new(500))
            .expect(3)
            .mount(&server)
            .await;

        let engine = make_engine(Arc::clone(&repo), &server.uri(), dir.path(), 2).await;
        let initial_illusts = vec![
            fixture_illust(100, &server.uri(), 1),
            fixture_illust(99, &server.uri(), 1),
            fixture_illust(98, &server.uri(), 1),
        ];

        // First-run failure persists pending retry state rather than bypassing max_retry_count.
        let s1 = engine
            .process_single_author_sub(
                &AuthorContext {
                    subscription: &sub,
                    chat: chat.clone(),
                    subscription_state: None,
                },
                &initial_illusts,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            s1,
            AuthorState {
                latest_illust_id: 0,
                pending_illust: Some(PendingIllust {
                    illust_id: 100,
                    retry_count: 0,
                }),
            }
        );

        // Retry 1 fails -> retry_count increments to 1.
        let s2 = engine
            .process_single_author_sub(
                &AuthorContext {
                    subscription: &sub,
                    chat: chat.clone(),
                    subscription_state: Some(s1),
                },
                &initial_illusts,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            s2.pending_illust,
            Some(PendingIllust {
                illust_id: 100,
                retry_count: 1,
            })
        );

        // Retry 2 exhausts max_retry_count=2 -> clears pending and advances latest_illust_id to 100
        // so next poll neither re-retries 100 nor replays historical works 99/98.
        let s3 = engine
            .process_single_author_sub(
                &AuthorContext {
                    subscription: &sub,
                    chat: chat.clone(),
                    subscription_state: Some(s2),
                },
                &initial_illusts,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            s3,
            AuthorState {
                latest_illust_id: 100,
                pending_illust: None,
            }
        );
        assert_eq!(
            engine
                .process_single_author_sub(
                    &AuthorContext {
                        subscription: &sub,
                        chat: chat.clone(),
                        subscription_state: Some(s3.clone()),
                    },
                    &initial_illusts,
                )
                .await
                .unwrap(),
            None
        );

        // Partial push exhaustion (12 pages: first 10-page batch succeeds, second 2-page batch fails)
        // must also enforce max_retry_count and advance past 101 to unblock 102.
        Mock::given(method("GET"))
            .and(path_regex("/img/101_.*"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"img".to_vec()))
            .expect(12)
            .mount(&server)
            .await;
        Mock::given(path("/botfake_token/SendMediaGroup"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "result": [{"message_id": 500, "date": 1700000000, "chat": {"id": 42, "type": "private"}}]
            })))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/botfake_token/SendMediaGroup"))
            .respond_with(ResponseTemplate::new(500))
            .expect(2)
            .mount(&server)
            .await;

        let engine_one_retry = make_engine(Arc::clone(&repo), &server.uri(), dir.path(), 1).await;
        let newer_illusts = vec![
            fixture_illust(102, &server.uri(), 1),
            fixture_illust(101, &server.uri(), 12),
            fixture_illust(100, &server.uri(), 1),
        ];

        let p1 = engine_one_retry
            .process_single_author_sub(
                &AuthorContext {
                    subscription: &sub,
                    chat: chat.clone(),
                    subscription_state: Some(s3),
                },
                &newer_illusts,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            p1,
            AuthorState {
                latest_illust_id: 100,
                pending_illust: Some(PendingIllust {
                    illust_id: 101,
                    retry_count: 0,
                }),
            }
        );
        assert_eq!(
            repo.pixiv_push_progress(chat.id, 101)
                .await
                .unwrap()
                .sent_pages,
            (0..10).collect::<Vec<_>>()
        );
        // Retry 1 resumes remaining 2 pages from pixiv_push_history, fails, exhausts max_retry_count=1,
        // and advances latest_illust_id to 101.
        let p2 = engine_one_retry
            .process_single_author_sub(
                &AuthorContext {
                    subscription: &sub,
                    chat: chat.clone(),
                    subscription_state: Some(p1),
                },
                &newer_illusts,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            p2,
            AuthorState {
                latest_illust_id: 101,
                pending_illust: None,
            }
        );

        // Missing pending illust (deleted on first run) must advance cursor past pending.illust_id
        // rather than leaving latest_illust_id at 0.
        let abandoned_missing = engine_one_retry
            .process_single_author_sub(
                &AuthorContext {
                    subscription: &sub,
                    chat: chat.clone(),
                    subscription_state: Some(AuthorState {
                        latest_illust_id: 0,
                        pending_illust: Some(PendingIllust {
                            illust_id: 105,
                            retry_count: 0,
                        }),
                    }),
                },
                &newer_illusts,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            abandoned_missing,
            AuthorState {
                latest_illust_id: 105,
                pending_illust: None,
            }
        );

        // Retry disabled (max_retry_count <= 0) abandons first-attempt failure immediately and advances cursor.
        let engine_no_retry = make_engine(Arc::clone(&repo), &server.uri(), dir.path(), 0).await;
        Mock::given(method("GET"))
            .and(path_regex("/img/102_.*"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&server)
            .await;
        let abandoned_immediate = engine_no_retry
            .process_single_author_sub(
                &AuthorContext {
                    subscription: &sub,
                    chat,
                    subscription_state: Some(p2),
                },
                &newer_illusts,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            abandoned_immediate,
            AuthorState {
                latest_illust_id: 102,
                pending_illust: None,
            }
        );
        server.verify().await;
    }
}
