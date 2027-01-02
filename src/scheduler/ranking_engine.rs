use crate::bot::notifier::{BatchSendResult, DownloadButtonConfig, Notifier};
use crate::config::delivery::dedup_preserving_order;
use crate::config::{ImageSize, MultiDelivery, SingleDelivery};
use crate::db::repo::Repo;
use crate::db::types::{SubscriptionState, TaskType};
use crate::pixiv::client::PixivClient;
use crate::scheduler::helpers::{
    apply_subscription_tag_filter, deliver_pixiv_multi_static_images, deliver_single_static_image,
    get_chat_if_should_notify, pixiv_filename_base, ranking_subscription_state,
    save_first_message_record, sleep_or_shutdown, MultiImageDelivery, RankingContext,
    INTER_SUBSCRIPTION_DELAY_MS,
};
use crate::utils::caption::{build_ranking_caption, build_ranking_title};
use anyhow::{Context, Result};
use chrono::{Local, NaiveTime, TimeZone};
use media_publish::{IpfS3PreviewRewriteConfig, TelegraphPublisher};
use pixiv_client::Illust;
use std::sync::Arc;
use teloxide::prelude::*;
use tokio::time::{sleep, Duration};
use tracing::{debug, error, info};

pub struct RankingEngineConfig {
    pub repo: Arc<Repo>,
    pub pixiv_client: PixivClient,
    pub notifier: Notifier,
    pub execution_time: String,
    pub image_size: ImageSize,
    pub default_single: Vec<SingleDelivery>,
    pub default_multi: Vec<MultiDelivery>,
    pub telegraph: Option<TelegraphPublisher>,
    pub rewrite_config: Option<IpfS3PreviewRewriteConfig>,
}

pub struct RankingEngine {
    repo: Arc<Repo>,
    pixiv_client: PixivClient,
    notifier: Notifier,
    execution_time: String,
    image_size: ImageSize,
    default_single: Vec<SingleDelivery>,
    default_multi: Vec<MultiDelivery>,
    telegraph: Option<TelegraphPublisher>,
    rewrite_config: Option<IpfS3PreviewRewriteConfig>,
}

impl RankingEngine {
    pub fn new(config: RankingEngineConfig) -> Self {
        Self {
            repo: config.repo,
            pixiv_client: config.pixiv_client,
            notifier: config.notifier,
            execution_time: config.execution_time,
            image_size: config.image_size,
            default_single: config.default_single,
            default_multi: config.default_multi,
            telegraph: config.telegraph,
            rewrite_config: config.rewrite_config,
        }
    }

    /// Main scheduler loop - runs daily at `execution_time` until `shutdown` becomes `true`.
    pub async fn run(&self, mut shutdown: tokio::sync::watch::Receiver<bool>) {
        info!(
            "🚀 Ranking engine started (execution time: {})",
            self.execution_time
        );

        loop {
            if *shutdown.borrow() {
                break;
            }
            // Calculate next execution time
            let next_execution = match self.calculate_next_execution_time() {
                Ok(time) => time,
                Err(e) => {
                    error!("Failed to calculate next execution time: {:#}", e);
                    // Wait for an hour and try again
                    if sleep_or_shutdown(Duration::from_secs(3600), &mut shutdown).await {
                        break;
                    }
                    continue;
                }
            };
            let now = Local::now();
            let duration_until_execution = (next_execution - now).to_std().unwrap_or_default();

            info!(
                "⏰ Next ranking execution at: {} (in {} seconds)",
                next_execution.format("%Y-%m-%d %H:%M:%S"),
                duration_until_execution.as_secs()
            );

            // Wait until execution time
            if sleep_or_shutdown(duration_until_execution, &mut shutdown).await {
                break;
            }

            // Execute all ranking tasks
            if let Err(e) = self.execute_all_ranking_tasks().await {
                error!("Ranking engine execution error: {:#}", e);
            }

            // Sleep a bit to avoid executing twice in the same minute
            if sleep_or_shutdown(Duration::from_secs(60), &mut shutdown).await {
                break;
            }
        }
    }

    /// Calculate next execution time based on current time
    fn calculate_next_execution_time(&self) -> Result<chrono::DateTime<Local>> {
        let target_time = NaiveTime::parse_from_str(&self.execution_time, "%H:%M")
            .with_context(|| format!("Invalid execution_time format '{}'", self.execution_time))?;

        let now = Local::now();
        let target_date = if now.time() < target_time {
            now.date_naive()
        } else {
            now.date_naive() + chrono::Duration::days(1)
        };

        let target_naive = target_date.and_time(target_time);
        Local::from_local_datetime(&Local, &target_naive)
            .single()
            .context("Ambiguous or invalid local time (e.g. skipped by DST)")
    }

    /// Execute all pending ranking tasks
    async fn execute_all_ranking_tasks(&self) -> Result<()> {
        debug!("⚙️  Executing all ranking tasks");

        // Get all ranking tasks (not just pending ones, execute all at the scheduled time)
        let tasks = self.repo.get_all_tasks_by_type(TaskType::Ranking).await?;

        if tasks.is_empty() {
            info!("No ranking tasks found");
            return Ok(());
        }

        info!("Found {} ranking tasks to execute", tasks.len());

        for task in tasks {
            debug!(
                "⚙️  Executing ranking task [{}] {} {}",
                task.id, task.r#type, task.value
            );

            if let Err(e) = self.execute_ranking_task(&task).await {
                error!("Failed to execute ranking task [{}]: {:#}", task.id, e);
            }

            // Small delay between tasks
            sleep(Duration::from_secs(2)).await;
        }

        Ok(())
    }

    /// Execute ranking subscription task (Orchestrator)
    async fn execute_ranking_task(&self, task: &crate::db::entities::tasks::Model) -> Result<()> {
        let mode = &task.value;

        // Get ranking illusts from Pixiv API
        let illusts = self.pixiv_client.get_ranking(mode, None, 10).await?;

        if illusts.is_empty() {
            info!("No ranking illusts found for mode {}", mode);
            self.schedule_ranking_next_poll(task.id).await?;
            return Ok(());
        }

        info!("Found {} ranking illusts for mode {}", illusts.len(), mode);

        // Get all subscriptions for this task
        let subscriptions = self.repo.list_subscriptions_by_task(task.id).await?;

        if subscriptions.is_empty() {
            info!("No subscriptions for ranking task {}", task.id);
            self.schedule_ranking_next_poll(task.id).await?;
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

            let subscription_state = ranking_subscription_state(&subscription);

            let ctx = RankingContext {
                subscription: &subscription,
                chat,
                subscription_state,
            };

            // Delegate to dispatcher
            if let Err(e) = self
                .process_single_ranking_sub(&ctx, &illusts, mode)
                .await
                .context(format!(
                    "Failed to process subscription {}",
                    subscription.id
                ))
            {
                error!("{:#}", e);
            }

            // Small delay between subscriptions
            sleep(Duration::from_millis(INTER_SUBSCRIPTION_DELAY_MS)).await;
        }

        // Schedule next poll (next day at execution time)
        self.schedule_ranking_next_poll(task.id).await?;

        Ok(())
    }

    /// Schedule next poll for ranking task (next execution time)
    async fn schedule_ranking_next_poll(&self, task_id: i32) -> Result<()> {
        let next_poll = self.calculate_next_execution_time()?;
        self.repo.update_task_after_poll(task_id, next_poll).await?;
        Ok(())
    }

    // ==================== Ranking-Specific Methods ====================

    /// Dispatcher: Process single ranking subscription
    async fn process_single_ranking_sub(
        &self,
        ctx: &RankingContext<'_>,
        illusts: &[Illust],
        mode: &str,
    ) -> Result<()> {
        let chat_id = ChatId(ctx.subscription.chat_id);

        // Get previously pushed IDs
        let pushed_ids = ctx
            .subscription_state
            .as_ref()
            .map(|s| s.pushed_ids.clone())
            .unwrap_or_default();

        // Find new illusts (not already pushed)
        let new_illusts: Vec<_> = illusts
            .iter()
            .filter(|i| !pushed_ids.contains(&i.id))
            .collect();

        if new_illusts.is_empty() {
            return Ok(());
        }

        info!(
            "Found {} new ranking illusts for subscription {} (chat {}): {:?}",
            new_illusts.len(),
            ctx.subscription.id,
            chat_id,
            new_illusts.iter().map(|i| i.id).collect::<Vec<_>>()
        );

        // Apply tag filters
        let filtered_illusts =
            apply_subscription_tag_filter(ctx.subscription, &ctx.chat, new_illusts.iter().copied());

        // Collect all new IDs for tracking
        let all_new_ids: Vec<u64> = new_illusts.iter().map(|i| i.id).collect();

        // If all filtered out, mark as processed and return
        if filtered_illusts.is_empty() {
            info!("No illusts to send to chat {} after filtering", chat_id);
            self.mark_ranking_illusts_as_pushed(ctx.subscription.id, pushed_ids, all_new_ids)
                .await?;
            return Ok(());
        }

        info!(
            "Sending {} ranking illusts to chat {}",
            filtered_illusts.len(),
            chat_id
        );

        let mut illust_ids = Vec::new();
        for illust in &filtered_illusts {
            illust_ids.push(illust.id);
        }

        let send_result = self
            .send_ranking_illusts(
                chat_id,
                mode,
                &ctx.chat,
                ctx.subscription,
                &filtered_illusts,
            )
            .await?;

        // Collect successfully sent illust IDs
        let successfully_sent_ids: Vec<u64> = send_result
            .succeeded_indices
            .iter()
            .filter_map(|&idx| illust_ids.get(idx).copied())
            .collect();

        if send_result.is_complete_failure() {
            error!(
                "❌ Failed to send ranking to chat {}, will retry next poll",
                chat_id
            );
            // Don't update pushed_ids, retry next tick
            return Ok(());
        }

        // Save message record for reply-based unsubscribe (use first illust_id)
        save_first_message_record(
            &self.repo,
            chat_id,
            ctx.subscription.id,
            send_result.first_message_id,
            illust_ids.first().map(|&id| id as i64),
        )
        .await;

        // Update pushed_ids with successfully sent illusts
        let mut new_pushed_ids = pushed_ids.clone();
        new_pushed_ids.extend(successfully_sent_ids);
        self.trim_and_update_pushed_ids(ctx.subscription.id, new_pushed_ids)
            .await?;

        if send_result.is_complete_success() {
            info!(
                "✅ Successfully sent {} ranking illusts to chat {}",
                filtered_illusts.len(),
                chat_id
            );
        } else {
            info!(
                "⚠️  Partially sent ranking to chat {} ({}/{} illusts)",
                chat_id,
                send_result.succeeded_indices.len(),
                filtered_illusts.len()
            );
        }

        Ok(())
    }

    async fn send_ranking_illusts(
        &self,
        chat_id: ChatId,
        mode: &str,
        chat: &crate::db::entities::chats::Model,
        subscription: &crate::db::entities::subscriptions::Model,
        illusts: &[&Illust],
    ) -> Result<BatchSendResult> {
        let effective_size = subscription
            .delivery
            .effective_image_size(self.image_size)
            .to_pixiv_image_size();
        let single_modes = subscription.delivery.effective_single(&self.default_single);
        let multi_modes =
            dedup_preserving_order(subscription.delivery.effective_multi(&self.default_multi));
        let has_multi_page = illusts.iter().any(|illust| {
            !illust.is_ugoira() && illust.is_multi_page() && illust.meta_pages.len() >= 2
        });

        if illusts.iter().any(|illust| illust.is_ugoira())
            || single_modes != [SingleDelivery::Photo]
            || (has_multi_page && multi_modes != [MultiDelivery::Album])
        {
            info!(
                "Ranking push for chat {} requires per-item delivery, sending items individually",
                chat_id
            );
            return self
                .send_ranking_illusts_individually(chat_id, mode, chat, subscription, illusts)
                .await;
        }

        Ok(self
            .send_ranking_illusts_as_batch(chat_id, mode, chat, illusts, effective_size)
            .await)
    }

    async fn send_ranking_illusts_as_batch(
        &self,
        chat_id: ChatId,
        mode: &str,
        chat: &crate::db::entities::chats::Model,
        illusts: &[&Illust],
        image_size: pixiv_client::ImageSize,
    ) -> BatchSendResult {
        let title = build_ranking_title(mode, illusts.len());

        let mut image_urls = Vec::new();
        let mut captions = Vec::new();

        for (index, illust) in illusts.iter().enumerate() {
            let image_url = illust
                .get_all_image_urls_with_size(image_size)
                .first()
                .cloned()
                .unwrap_or_else(|| illust.image_urls.large.clone());
            image_urls.push(image_url);
            captions.push(build_ranking_caption(&title, index, illust));
        }

        let sensitive_tags = &chat.sensitive_tags;
        let has_spoiler = chat.blur_sensitive_tags
            && illusts.iter().any(|illust| {
                crate::utils::sensitive::contains_sensitive_tags(illust, sensitive_tags)
            });

        self.notifier
            .notify_with_individual_captions(chat_id, &image_urls, &captions, has_spoiler)
            .await
    }

    async fn send_ranking_illusts_individually(
        &self,
        chat_id: ChatId,
        mode: &str,
        chat: &crate::db::entities::chats::Model,
        subscription: &crate::db::entities::subscriptions::Model,
        illusts: &[&Illust],
    ) -> Result<BatchSendResult> {
        let image_size = subscription
            .delivery
            .effective_image_size(self.image_size)
            .to_pixiv_image_size();
        let single_modes = subscription.delivery.effective_single(&self.default_single);
        let multi_modes =
            dedup_preserving_order(subscription.delivery.effective_multi(&self.default_multi));
        let title = build_ranking_title(mode, illusts.len());
        let sensitive_tags = &chat.sensitive_tags;
        let mut succeeded_indices = Vec::new();
        let mut failed_indices = Vec::new();
        let mut first_message_id = None;

        for (index, illust) in illusts.iter().enumerate() {
            let caption = build_ranking_caption(&title, index, illust);
            let has_spoiler = chat.blur_sensitive_tags
                && crate::utils::sensitive::contains_sensitive_tags(illust, sensitive_tags);

            let msg_id = if illust.is_ugoira() {
                let metadata_result = self.pixiv_client.get_ugoira_metadata(illust.id).await;

                match metadata_result {
                    Ok(metadata) => {
                        let send_result = self
                            .notifier
                            .notify_ugoira(
                                chat_id,
                                &metadata.zip_urls.medium,
                                metadata.frames,
                                Some(&caption),
                                has_spoiler,
                                &DownloadButtonConfig::default(),
                            )
                            .await;
                        if send_result.is_complete_failure() {
                            None
                        } else {
                            send_result.first_message_id
                        }
                    }
                    Err(e) => {
                        error!(
                            "Failed to fetch ugoira metadata for ranking illust {}: {:#}",
                            illust.id, e
                        );
                        None
                    }
                }
            } else if illust.is_multi_page() && illust.meta_pages.len() >= 2 {
                let outcome = deliver_pixiv_multi_static_images(
                    &self.repo,
                    &self.notifier,
                    &MultiImageDelivery {
                        chat_id,
                        illust,
                        caption: &caption,
                        has_spoiler,
                        download_config: &DownloadButtonConfig::default(),
                        preview_size: image_size,
                        modes: &multi_modes,
                        telegraph: self.telegraph.as_ref(),
                        rewrite_config: self.rewrite_config.as_ref(),
                    },
                )
                .await;
                if outcome.complete {
                    outcome.first_message_id
                } else {
                    save_first_message_record(
                        &self.repo,
                        chat_id,
                        subscription.id,
                        outcome.first_message_id,
                        Some(illust.id as i64),
                    )
                    .await;
                    None
                }
            } else {
                let preview_url = illust
                    .get_all_image_urls_with_size(image_size)
                    .first()
                    .cloned()
                    .unwrap_or_else(|| illust.image_urls.large.clone());
                let original_url = illust
                    .get_all_image_urls()
                    .first()
                    .cloned()
                    .unwrap_or_else(|| preview_url.clone());
                let filename_base = pixiv_filename_base(illust);

                deliver_single_static_image(
                    &self.notifier,
                    chat_id,
                    &[preview_url.as_str()],
                    &[original_url.as_str()],
                    &filename_base,
                    &caption,
                    has_spoiler,
                    &DownloadButtonConfig::default(),
                    single_modes,
                )
                .await
            };

            let Some(sent_id) = msg_id else {
                failed_indices.push(index);
                continue;
            };

            succeeded_indices.push(index);
            if first_message_id.is_none() {
                first_message_id = Some(sent_id);
            }
        }

        Ok(BatchSendResult {
            succeeded_indices,
            failed_indices,
            first_message_id,
        })
    }

    /// Helper: Trim pushed_ids to last 200 and update state
    async fn trim_and_update_pushed_ids(
        &self,
        subscription_id: i32,
        mut pushed_ids: Vec<u64>,
    ) -> Result<()> {
        // Keep only the last 200 IDs to prevent unbounded growth
        if pushed_ids.len() > 200 {
            let skip_count = pushed_ids.len() - 200;
            pushed_ids = pushed_ids.into_iter().skip(skip_count).collect();
        }

        let new_state = crate::db::types::RankingState {
            pushed_ids,
            pending_illust: None,
        };

        self.update_ranking_state(subscription_id, new_state).await
    }

    /// Update ranking subscription state in database
    async fn update_ranking_state(
        &self,
        subscription_id: i32,
        state: crate::db::types::RankingState,
    ) -> Result<()> {
        self.repo
            .update_subscription_latest_data(
                subscription_id,
                Some(SubscriptionState::Ranking(state)),
            )
            .await?;
        Ok(())
    }

    /// Helper: Mark illusts as pushed (when filtered out but should be marked as processed)
    async fn mark_ranking_illusts_as_pushed(
        &self,
        subscription_id: i32,
        mut pushed_ids: Vec<u64>,
        new_ids: Vec<u64>,
    ) -> Result<()> {
        pushed_ids.extend(new_ids);
        self.trim_and_update_pushed_ids(subscription_id, pushed_ids)
            .await
    }
}
