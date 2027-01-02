use crate::bot::notifier::Notifier;
use crate::config::{ImageSize, MultiDelivery, SingleDelivery};
use crate::db::repo::Repo;
use crate::db::types::{AuthorState, PendingIllust, SubscriptionState, TaskType};
use crate::pixiv::client::PixivClient;
use crate::scheduler::helpers::{
    apply_subscription_tag_filter, author_subscription_state, get_chat_if_should_notify,
    process_illust_push, wait_for_shutdown, AuthorContext, PixivDeliveryContext, PushResult,
    INTER_SUBSCRIPTION_DELAY_MS,
};
use anyhow::{Context, Result};
use chrono::Local;
use media_publish::{IpfS3PreviewRewriteConfig, TelegraphPublisher};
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
    pub image_size: ImageSize,
    pub default_single: Vec<SingleDelivery>,
    pub default_multi: Vec<MultiDelivery>,
    pub telegraph: Option<TelegraphPublisher>,
    pub rewrite_config: Option<IpfS3PreviewRewriteConfig>,
}

pub struct AuthorEngine {
    repo: Arc<Repo>,
    pixiv_client: PixivClient,
    notifier: Notifier,
    tick_interval_sec: u64,
    min_task_interval_sec: u64,
    max_task_interval_sec: u64,
    max_retry_count: i32,
    image_size: ImageSize,
    default_single: Vec<SingleDelivery>,
    default_multi: Vec<MultiDelivery>,
    telegraph: Option<TelegraphPublisher>,
    rewrite_config: Option<IpfS3PreviewRewriteConfig>,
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
            default_single: config.default_single,
            default_multi: config.default_multi,
            telegraph: config.telegraph,
            rewrite_config: config.rewrite_config,
        }
    }

    fn delivery_context(&self) -> PixivDeliveryContext<'_> {
        PixivDeliveryContext {
            default_image_size: self.image_size,
            default_single: &self.default_single,
            default_multi: &self.default_multi,
            telegraph: self.telegraph.as_ref(),
            rewrite_config: self.rewrite_config.as_ref(),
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

        let delivery = self.delivery_context();
        let push_result = process_illust_push(
            &self.repo,
            &self.notifier,
            &self.pixiv_client,
            &ctx.chat,
            illust,
            ctx.subscription,
            &delivery,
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
        let delivery = self.delivery_context();
        let push_result = process_illust_push(
            &self.repo,
            &self.notifier,
            &self.pixiv_client,
            &ctx.chat,
            illust,
            ctx.subscription,
            &delivery,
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
