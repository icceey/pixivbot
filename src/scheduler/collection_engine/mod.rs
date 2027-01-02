mod delivery;

use crate::booru::{pool_image_batch, BooruSiteRegistry};
use crate::bot::{notifier::ThrottledBot, COLLECTION_MORE_PREFIX};
use crate::config::MultiDelivery;
use crate::db::repo::{
    collection_jobs::{CollectionRetryStage, Model},
    Repo,
};
use crate::pixiv::{client::PixivClient, downloader::Downloader, PixivGallery};
use crate::scheduler::helpers::{get_chat_if_should_notify, sleep_or_shutdown, wait_for_shutdown};
use anyhow::{ensure, Context, Result};
use futures_util::{stream, StreamExt, TryStreamExt};
use media_publish::{IpfS3PreviewRewriteConfig, TelegraphPublisher};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use teloxide::{
    prelude::*,
    types::{InlineKeyboardButton, InlineKeyboardMarkup},
};
use tokio::sync::watch;
use tracing::{error, warn};

impl std::fmt::Display for CollectionRetryStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Preparing => "Collection preparation failed",
            Self::UploadReturned => "Image upload failed before Telegraph page creation",
        })
    }
}

const BATCH_SIZE: usize = 50;
const IMAGE_DOWNLOAD_CONCURRENCY: usize = 4;

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum CollectionSource {
    Pixiv(PixivGallery),
    Pool { site: String, id: u64 },
}

pub struct CollectionEngineConfig {
    pub repo: Arc<Repo>,
    pub bot: ThrottledBot,
    pub pixiv_client: Option<PixivClient>,
    pub downloader: Arc<Downloader>,
    pub booru_registry: Arc<BooruSiteRegistry>,
    pub telegraph: Option<TelegraphPublisher>,
    pub rewrite_config: Option<IpfS3PreviewRewriteConfig>,
    pub max_retry_count: u8,
    pub wakeup: Arc<tokio::sync::Notify>,
}

pub struct CollectionEngine {
    repo: Arc<Repo>,
    bot: ThrottledBot,
    pixiv_client: Option<PixivClient>,
    downloader: Arc<Downloader>,
    booru_registry: Arc<BooruSiteRegistry>,
    telegraph: Option<TelegraphPublisher>,
    rewrite_config: Option<IpfS3PreviewRewriteConfig>,
    max_retry_count: u8,
    wakeup: Arc<tokio::sync::Notify>,
}

impl CollectionEngine {
    pub fn new(config: CollectionEngineConfig) -> Self {
        Self {
            repo: config.repo,
            bot: config.bot,
            pixiv_client: config.pixiv_client,
            downloader: config.downloader,
            booru_registry: config.booru_registry,
            telegraph: config.telegraph,
            rewrite_config: config.rewrite_config,
            max_retry_count: config.max_retry_count,
            wakeup: config.wakeup,
        }
    }

    pub async fn recover(&self) -> Result<()> {
        for job in self.repo.recover_collection_jobs().await? {
            self.notify_collection_problem(
                &job,
                "无法确认这一组是否已经发出，不会自动重发。请先查看聊天记录；如需从头获取，请重新发送命令。",
            )
            .await;
        }
        Ok(())
    }

    async fn notify_collection_problem(&self, job: &Model, text: &str) {
        let result: Result<()> = async {
            if get_chat_if_should_notify(&self.repo, job.chat_id)
                .await?
                .is_some()
            {
                let output = collection_output_label(&job.effective_outputs());
                self.bot
                    .send_message(ChatId(job.chat_id), format!("❌ {output}：{text}"))
                    .await?;
            }
            Ok(())
        }
        .await;
        if let Err(e) = result {
            error!("Could not notify chat about collection {}: {e:#}", job.id);
        }
    }

    pub async fn run(self, mut shutdown: watch::Receiver<bool>) {
        loop {
            if *shutdown.borrow() {
                break;
            }
            match self.repo.claim_collection_job().await {
                Ok(Some(job)) => {
                    if let Err(e) = self.process_collection_batch(&job).await {
                        self.handle_collection_failure(&job, e).await;
                    }
                }
                Ok(None) => match self.repo.next_collection_retry_at().await {
                    Ok(Some(deadline)) => {
                        let delay = (deadline - chrono::Utc::now().timestamp()).max(0) as u64;
                        tokio::select! {
                            biased;
                            _ = wait_for_shutdown(&mut shutdown) => break,
                            _ = tokio::time::sleep(Duration::from_secs(delay)) => (),
                            _ = self.wakeup.notified() => (),
                        }
                    }
                    Ok(None) => {
                        tokio::select! {
                            biased;
                            _ = wait_for_shutdown(&mut shutdown) => break,
                            _ = self.wakeup.notified() => (),
                        }
                    }
                    Err(e) => {
                        error!("Failed to read next collection retry deadline: {e:#}");
                        if sleep_or_shutdown(Duration::from_secs(5), &mut shutdown).await {
                            break;
                        }
                    }
                },
                Err(e) => {
                    error!("Failed to claim a collection batch: {e:#}");
                    if sleep_or_shutdown(Duration::from_secs(5), &mut shutdown).await {
                        break;
                    }
                }
            }
        }
    }

    async fn handle_collection_failure(&self, job: &Model, failure: anyhow::Error) {
        let notice = if let Some(&stage) = failure.downcast_ref::<CollectionRetryStage>() {
            match self
                .repo
                .schedule_collection_retry(job, stage, self.max_retry_count)
                .await
            {
                Ok(true) => {
                    warn!(
                        "Collection job {} batch {} scheduled retry {}: {failure:#}",
                        job.id,
                        job.generation,
                        job.retry_count + 1
                    );
                    return;
                }
                Ok(false) => "这一组图片未能准备好。请稍后重新发送命令。",
                Err(e) => {
                    error!(
                        "Could not schedule retry for collection {}: {e:#}; batch error: {failure:#}",
                        job.id
                    );
                    self.notify_collection_problem(
                        job,
                        "暂时无法确认这一组是否已发送，请先查看聊天记录。",
                    )
                    .await;
                    return;
                }
            }
        } else {
            if let Err(e) = self.repo.fail_collection_job(job.id).await {
                error!("Could not close failed collection {}: {e:#}", job.id);
            }
            "这一组未能完成。请先查看聊天记录，如果没有收到，请重新发送命令。"
        };
        error!(
            "Collection job {} batch {} stopped: {failure:#}",
            job.id, job.generation
        );
        self.notify_collection_problem(job, notice).await;
    }

    async fn process_collection_batch(&self, job: &Model) -> Result<()> {
        if job.retry_count > 0 {
            ensure!(
                get_chat_if_should_notify(&self.repo, job.chat_id)
                    .await?
                    .is_some(),
                "Collection chat is no longer accessible"
            );
        }
        let source: CollectionSource = serde_json::from_str(&job.source)?;
        let ranking_remaining = match &source {
            CollectionSource::Pixiv(PixivGallery::Ranking { limit, .. }) => {
                Some(limit - job.delivered as usize)
            }
            _ => None,
        };
        let limit = ranking_remaining.unwrap_or(BATCH_SIZE).min(BATCH_SIZE);
        let raw_cursor = job.cursor.as_deref();
        let (images, mut next, title) = match &source {
            CollectionSource::Pixiv(gallery) => {
                let Some(pixiv_client) = &self.pixiv_client else {
                    self.repo.fail_collection_job(job.id).await?;
                    self.notify_collection_problem(job, "Pixiv 功能未启用")
                        .await;
                    return Ok(());
                };
                let cursor: Option<crate::pixiv::GalleryCursor> =
                    raw_cursor.map(serde_json::from_str).transpose()?;
                let (images, next, title) = pixiv_client
                    .gallery_image_batch(gallery, cursor, limit)
                    .await
                    .context(CollectionRetryStage::Preparing)?;
                (
                    images,
                    next.map(|c| serde_json::to_string(&c)).transpose()?,
                    title,
                )
            }
            CollectionSource::Pool { site, id } => {
                let cursor: Option<crate::booru::PoolCursor> =
                    raw_cursor.map(serde_json::from_str).transpose()?;
                let (images, next, title) =
                    pool_image_batch(&self.booru_registry, site, *id, cursor, limit)
                        .await
                        .map_err(|e| {
                            if e.is::<booru_client::Error>() {
                                e.context(CollectionRetryStage::Preparing)
                            } else {
                                e
                            }
                        })?;
                (
                    images,
                    next.map(|c| serde_json::to_string(&c)).transpose()?,
                    title,
                )
            }
        };
        if ranking_remaining == Some(images.len()) {
            next = None;
        }
        let outputs = job.effective_outputs();
        let keyboard = next.as_ref().map(|_| {
            InlineKeyboardMarkup::new([[InlineKeyboardButton::callback(
                if outputs == [MultiDelivery::Telegraph] {
                    "生成下一组阅读链接"
                } else {
                    "下载下一组"
                },
                format!("{COLLECTION_MORE_PREFIX}{}:{}", job.id, job.generation),
            )]])
        });
        let end = job.delivered + images.len() as i64;
        if images.is_empty() {
            self.begin_collection_delivery(job).await?;
            if let Some(markup) = keyboard {
                self.bot
                    .send_message(
                        ChatId(job.chat_id),
                        format!("「{title}」：这一组没有静态图片，可点击下方按钮继续查找。"),
                    )
                    .reply_markup(markup)
                    .await?;
            } else {
                self.bot
                    .send_message(
                        ChatId(job.chat_id),
                        format!("「{title}」：没有更多静态图片了。"),
                    )
                    .await?;
            }
        } else {
            let width = end.to_string().len();
            let first = job.delivered + 1;
            let downloader = &self.downloader;
            let files: Vec<_> = stream::iter(images.into_iter().enumerate())
                .map(|(i, (name, url))| async move {
                    let n = first + i as i64;
                    let path = downloader
                        .download(&url)
                        .await
                        .with_context(|| format!("Download collection image {n}"))?;
                    Ok::<_, anyhow::Error>((path, format!("{n:0width$}_{name}")))
                })
                .buffered(IMAGE_DOWNLOAD_CONCURRENCY)
                .try_collect()
                .await
                .context(CollectionRetryStage::Preparing)?;
            let range = if first == end {
                format!("（第 {first} 张）")
            } else {
                format!("（第 {first}–{end} 张）")
            };
            // Leave room for the range in Telegraph's 256-character title or a 255-byte ZIP filename.
            let title_end = if outputs.contains(&MultiDelivery::Zip) {
                title.floor_char_boundary(255 - range.len() - ".zip".len())
            } else {
                title
                    .char_indices()
                    .nth(256 - range.chars().count())
                    .map_or(title.len(), |(i, _)| i)
            };
            let batch_title = format!("{}{range}", &title[..title_end]);
            self.deliver_collection_files(job, &outputs, &batch_title, &files, keyboard)
                .await?;
        }
        self.repo.finish_collection_batch(job.id, end, next).await
    }

    async fn begin_collection_delivery(&self, job: &Model) -> Result<()> {
        ensure!(
            get_chat_if_should_notify(&self.repo, job.chat_id)
                .await?
                .is_some(),
            "Collection chat is no longer accessible"
        );
        self.repo.mark_collection_publishing(job.id).await
    }
}

fn collection_output_label(outputs: &[MultiDelivery]) -> &'static str {
    match outputs {
        [MultiDelivery::Telegraph] => "阅读链接",
        [MultiDelivery::Zip] => "ZIP 文件",
        [MultiDelivery::File] => "原图文件",
        [MultiDelivery::Album] => "相册",
        _ => "合集导出",
    }
}
