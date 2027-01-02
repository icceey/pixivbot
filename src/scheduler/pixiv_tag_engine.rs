use crate::bot::notifier::Notifier;
use crate::config::{ImageSize, MultiDelivery, PixivConfig, SingleDelivery};
use crate::db::entities::{chats, subscriptions, tasks};
use crate::db::repo::pixiv_tag::{TagDelivery, TagScan};
use crate::db::repo::Repo;
use crate::db::types::{PixivTagFilter, TaskType};
use crate::pixiv::client::{PixivClient, SEARCH_TIMEZONE};
use crate::scheduler::helpers::{
    apply_subscription_tag_filter, get_chat_if_should_notify, process_illust_push,
    wait_for_shutdown, PixivDeliveryContext, PushResult, INTER_SUBSCRIPTION_DELAY_MS,
};
use anyhow::{Context, Result};
use chrono::{DateTime, Days, Local, NaiveDate, TimeZone, Utc};
use media_publish::{IpfS3PreviewRewriteConfig, TelegraphPublisher};
use pixiv_client::Illust;
use std::sync::Arc;
use tokio::sync::watch;
use tokio::time::{sleep, Duration};
use tracing::{error, warn};

#[cfg(test)]
mod tests;

pub struct PixivTagEngine {
    repo: Arc<Repo>,
    pixiv: PixivClient,
    notifier: Notifier,
    tick_interval_sec: u64,
    max_retry_count: i32,
    window_days: u16,
    window_hours: i64,
    scan_target_hours: u16,
    scan_pages: u32,
    min_interval_sec: i64,
    max_interval_sec: i64,
    image_size: ImageSize,
    default_single: Vec<SingleDelivery>,
    default_multi: Vec<MultiDelivery>,
    telegraph: Option<TelegraphPublisher>,
    rewrite_config: Option<IpfS3PreviewRewriteConfig>,
}

impl PixivTagEngine {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        repo: Arc<Repo>,
        pixiv: PixivClient,
        notifier: Notifier,
        tick_interval_sec: u64,
        max_retry_count: i32,
        config: &PixivConfig,
        telegraph: Option<TelegraphPublisher>,
        rewrite_config: Option<IpfS3PreviewRewriteConfig>,
    ) -> Self {
        Self {
            repo,
            pixiv,
            notifier,
            tick_interval_sec,
            max_retry_count,
            window_days: config.tag_window_days,
            window_hours: i64::from(config.tag_window_days) * 24,
            scan_target_hours: config.tag_scan_target_hours,
            scan_pages: config.tag_scan_pages,
            min_interval_sec: i64::from(config.tag_scan_min_interval_minutes) * 60,
            max_interval_sec: i64::from(config.tag_scan_max_interval_minutes) * 60,
            image_size: config.image_size,
            default_single: config.default_single.clone(),
            default_multi: config.default_multi.clone(),
            telegraph,
            rewrite_config,
        }
    }

    pub async fn run(&self, mut shutdown: watch::Receiver<bool>) {
        let mut interval =
            tokio::time::interval(Duration::from_secs(self.tick_interval_sec.max(1)));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut shutdown) => break,
                _ = interval.tick() => {}
            }
            if let Err(e) = self.tick(Some(&shutdown)).await {
                error!("Pixiv tag scheduler failed: {:#}", e);
            }
        }
    }

    async fn tick(&self, shutdown: Option<&watch::Receiver<bool>>) -> Result<()> {
        for task in self
            .repo
            .get_pending_tasks_by_type(TaskType::PixivTag, None)
            .await?
        {
            if shutdown.is_some_and(|rx| *rx.borrow()) {
                break;
            }
            let result: Result<()> = async {
                // Reserve a retry delay before network work, including on restart.
                self.repo
                    .update_task_after_poll(
                        task.id,
                        Local::now() + chrono::Duration::seconds(self.min_interval_sec),
                    )
                    .await?;
                let now = Utc::now();
                let oldest = now.with_timezone(&SEARCH_TIMEZONE).date_naive()
                    - Days::new(u64::from(self.window_days));
                let mut scan = self
                    .repo
                    .pixiv_tag_scan(task.id, oldest, self.window_days)
                    .await?;
                let previous = scan.clone();
                let result = self.execute_task(&task, &mut scan, now).await;
                let interval = if result.is_err() {
                    chrono::Duration::seconds(self.min_interval_sec)
                } else {
                    self.scan_interval(&previous, &scan, now)
                };
                self.repo
                    .update_task_after_poll(task.id, Local::now() + interval)
                    .await?;
                result
            }
            .await;
            if let Err(e) = result {
                error!("Pixiv tag task {} failed: {:#}", task.id, e);
            }
        }
        self.send_due().await?;
        self.repo
            .prune_pixiv_push_history(Utc::now().timestamp() - self.window_hours * 3600)
            .await
    }

    fn scan_interval(
        &self,
        previous: &TagScan,
        scan: &TagScan,
        now: DateTime<Utc>,
    ) -> chrono::Duration {
        let window_seconds = self.window_hours * 3600;
        let window_start = now.timestamp() - window_seconds;
        let end = if scan.complete {
            now.timestamp()
        } else {
            scan.cursor_time
                .unwrap_or(window_start)
                .min(now.timestamp())
        };
        let start = previous.cursor_time.unwrap_or_else(|| {
            if previous.cursor_offset == 0 {
                jst_day_start_timestamp(previous.cursor_date).unwrap_or(window_start)
            } else {
                // An existing cursor without a timestamp needs one page checkpoint.
                end
            }
        });
        let covered_seconds = (end - start.max(window_start)).clamp(0, window_seconds);
        let target_seconds = i64::from(self.scan_target_hours) * 3600;
        // Account for works published while the scan is in progress.
        let seconds = (covered_seconds as f64 * target_seconds as f64
            / (window_seconds + target_seconds) as f64)
            .clamp(self.min_interval_sec as f64, self.max_interval_sec as f64);
        chrono::Duration::seconds(seconds.ceil() as i64)
    }

    async fn execute_task(
        &self,
        task: &tasks::Model,
        scan: &mut TagScan,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let mut subscriptions = Vec::new();
        for sub in self.repo.list_subscriptions_by_task(task.id).await? {
            let Some(filter) = sub.pixiv_tag_filter().cloned() else {
                continue;
            };
            let Some(chat) = get_chat_if_should_notify(&self.repo, sub.chat_id).await? else {
                continue;
            };
            subscriptions.push((sub, filter, chat));
        }
        if subscriptions.is_empty() {
            return Ok(());
        }

        // New subscriptions and lower thresholds can qualify cached works.
        for candidate in self.repo.pixiv_tag_candidates(task.id).await? {
            let illust = serde_json::from_str(&candidate.illust)?;
            self.enqueue_eligible(
                &subscriptions,
                &illust,
                candidate.created_at,
                now.timestamp(),
            )
            .await?;
        }

        let scan_result = self.scan(task, &subscriptions, scan, now).await;
        self.repo
            .prune_pixiv_tag_candidates(task.id, Utc::now().timestamp() - self.window_hours * 3600)
            .await?;

        scan_result
    }

    async fn send_due(&self) -> Result<()> {
        for sub in self
            .repo
            .pixiv_tag_subscriptions_due(Utc::now().timestamp())
            .await?
        {
            let result: Result<()> = async {
                let Some(chat) = get_chat_if_should_notify(&self.repo, sub.chat_id).await? else {
                    return Ok(());
                };
                for delivery in self
                    .repo
                    .pixiv_tag_deliveries_due(sub.id, Utc::now().timestamp())
                    .await?
                {
                    let Some(current_sub) = self.repo.get_subscription_by_id(sub.id).await? else {
                        break;
                    };
                    self.send_delivery(&current_sub, &chat, delivery).await?;
                }
                sleep(Duration::from_millis(INTER_SUBSCRIPTION_DELAY_MS)).await;
                Ok(())
            }
            .await;
            if let Err(e) = result {
                error!(
                    "Pixiv tag delivery for subscription {} failed: {:#}",
                    sub.id, e
                );
            }
        }
        Ok(())
    }

    async fn enqueue_eligible(
        &self,
        subscriptions: &[(subscriptions::Model, PixivTagFilter, chats::Model)],
        illust: &Illust,
        created_at: i64,
        now: i64,
    ) -> Result<()> {
        if !illust.visible || created_at > now || now - created_at > self.window_hours * 3600 {
            return Ok(());
        }
        for (sub, filter, chat) in subscriptions {
            if !filter.matches(illust) {
                continue;
            }
            if !apply_subscription_tag_filter(sub, chat, [illust]).is_empty() {
                self.repo
                    .enqueue_pixiv_tag_delivery(sub.id, illust, now)
                    .await?;
            }
        }
        Ok(())
    }

    async fn scan(
        &self,
        task: &tasks::Model,
        subscriptions: &[(subscriptions::Model, PixivTagFilter, chats::Model)],
        scan: &mut TagScan,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let end_date = now.with_timezone(&SEARCH_TIMEZONE).date_naive();
        for _ in 0..self.scan_pages {
            if scan.complete {
                break;
            }
            let (illusts, next) = self
                .pixiv
                .search_illusts(
                    &task.value,
                    scan.cursor_date,
                    scan.cursor_date,
                    u32::try_from(scan.cursor_offset)?,
                )
                .await?;
            let checked_at = Utc::now().timestamp();
            let mut observations = Vec::new();
            for illust in illusts {
                let created_at = DateTime::parse_from_rfc3339(&illust.create_date)?.timestamp();
                observations.push((illust, created_at));
            }
            let checkpoint = advance_scan(scan, &observations, next, end_date)?;
            for (illust, created_at) in &observations {
                self.enqueue_eligible(subscriptions, illust, *created_at, checked_at)
                    .await?;
            }
            self.repo
                .save_pixiv_tag_page(task.id, &observations, &checkpoint)
                .await?;
            *scan = checkpoint;
        }
        Ok(())
    }

    async fn send_delivery(
        &self,
        sub: &subscriptions::Model,
        chat: &chats::Model,
        mut delivery: TagDelivery,
    ) -> Result<()> {
        let illust: Illust = serde_json::from_str(&delivery.illust)?;
        let Some(filter) = sub.pixiv_tag_filter() else {
            return Ok(());
        };
        if !filter.matches(&illust)
            || apply_subscription_tag_filter(sub, chat, [&illust]).is_empty()
        {
            self.repo.delete_pixiv_tag_delivery(&delivery).await?;
            return Ok(());
        }
        if delivery.attempts > 0
            && (self.max_retry_count <= 0 || delivery.attempts > i64::from(self.max_retry_count))
        {
            warn!(
                "Abandoning Pixiv tag delivery for illust {} (sub {}, chat {}): attempts {} exceeded max_retry_count {}",
                illust.id, sub.id, chat.id, delivery.attempts, self.max_retry_count
            );
            return self.repo.save_pixiv_tag_delivery(&delivery, true, 0).await;
        }
        let delivery_ctx = PixivDeliveryContext {
            default_image_size: self.image_size,
            default_single: &self.default_single,
            default_multi: &self.default_multi,
            telegraph: self.telegraph.as_ref(),
            rewrite_config: self.rewrite_config.as_ref(),
        };
        let result = process_illust_push(
            &self.repo,
            &self.notifier,
            &self.pixiv,
            chat,
            &illust,
            sub,
            &delivery_ctx,
        )
        .await;
        let succeeded = match result {
            Ok(PushResult::Success { .. }) => true,
            Ok(PushResult::Partial { .. } | PushResult::Failure { .. }) => false,
            Err(e) => {
                warn!("Tag push failed for {}: {:#}", illust.id, e);
                false
            }
        };
        let (done, delay) = if succeeded {
            delivery.attempts = 0;
            (true, 0)
        } else {
            delivery.attempts = delivery.attempts.saturating_add(1);
            if self.max_retry_count <= 0 || delivery.attempts > i64::from(self.max_retry_count) {
                warn!(
                    "Abandoning Pixiv tag delivery for illust {} (sub {}, chat {}) after {} failed attempt(s) (max_retry_count={})",
                    illust.id, sub.id, chat.id, delivery.attempts, self.max_retry_count
                );
                (true, 0)
            } else {
                let delay =
                    (300_i64 * (1_i64 << delivery.attempts.saturating_sub(1).min(7))).min(21600);
                (false, delay)
            }
        };
        self.repo
            .save_pixiv_tag_delivery(&delivery, done, Utc::now().timestamp() + delay)
            .await
    }
}

fn jst_day_start_timestamp(date: NaiveDate) -> Result<i64> {
    let midnight = date.and_hms_opt(0, 0, 0).context("Invalid midnight time")?;
    SEARCH_TIMEZONE
        .from_local_datetime(&midnight)
        .single()
        .context("Invalid JST midnight timestamp")
        .map(|dt| dt.timestamp())
}

/// Advance a single-day scan cursor (`start_date == end_date == scan.cursor_date`).
///
/// Pixiv's `sort=date_asc` search is not strictly monotonic in `create_date` and
/// can surface works slightly outside the requested date. Scanning one JST day at
/// a time avoids cross-day offset rebasing while guaranteeing monotonic progress.
fn advance_scan(
    scan: &TagScan,
    observations: &[(Illust, i64)],
    next: Option<u32>,
    end_date: NaiveDate,
) -> Result<TagScan> {
    anyhow::ensure!(
        !observations.is_empty() || next.is_none(),
        "Empty search page with continuation"
    );
    let day_start = jst_day_start_timestamp(scan.cursor_date)?;
    let next_day = scan
        .cursor_date
        .checked_add_days(Days::new(1))
        .context("Tag scan date overflow")?;
    let day_end = jst_day_start_timestamp(next_day)?;

    let mut checkpoint = scan.clone();
    if let Some(max_time) = observations
        .iter()
        .map(|(_, timestamp)| *timestamp)
        .filter(|timestamp| *timestamp >= day_start && *timestamp < day_end)
        .max()
    {
        checkpoint.cursor_time = Some(
            checkpoint
                .cursor_time
                .map_or(max_time, |prev| prev.max(max_time)),
        );
    }

    if let Some(next_offset) = next {
        checkpoint.cursor_offset = i64::from(next_offset);
        checkpoint.complete = false;
    } else if scan.cursor_date < end_date {
        checkpoint.cursor_date = next_day;
        checkpoint.cursor_offset = 0;
        checkpoint.cursor_time = Some(
            checkpoint
                .cursor_time
                .map_or(day_end, |prev| prev.max(day_end)),
        );
        checkpoint.complete = false;
    } else {
        checkpoint.complete = true;
    }

    Ok(checkpoint)
}
