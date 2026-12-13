mod delivery;
mod ranking;
mod tag;

use crate::booru::{BooruSite, BooruSiteRegistry};
use crate::bot::notifier::{DownloadButtonConfig, Notifier};
use crate::config::{BooruConfig, BooruSiteConfig};
use crate::db::repo::Repo;
use crate::db::types::{
    BooruFilter, BooruRankingMode, BooruRankingState, BooruTagState, BooruTaskKey, HotPost,
    OrderbyKind, PopularScale, QueuedBooruPost, SubscriptionState, TaskType,
};
use crate::scheduler::helpers::{
    booru_ranking_subscription_state, booru_tag_subscription_state, get_chat_if_should_notify,
    save_first_message_record, wait_for_shutdown, INTER_SUBSCRIPTION_DELAY_MS,
};
use crate::utils::{caption, duration::parse_duration_key, sensitive};
use anyhow::{Context, Result};
use chrono::{Local, Utc};
use rand::RngExt;
use std::collections::HashSet;
use std::sync::Arc;
use teloxide::prelude::*;
use tokio::time::{sleep, Duration};
use tracing::{debug, error, info, warn};

const DRAIN_POLL_INTERVAL_SEC: u64 = 10;

const MAX_FETCH_PAGES: u32 = 5;

const MAX_GRACE_SEND_ATTEMPTS: u8 = 3;

const MAX_RANKING_SEND_ATTEMPTS: u8 = 3;

// Bound each subscription's send time; remaining candidates stay queued.
const MAX_GRACE_PUSH_PER_TICK: usize = 5;

// Remaining ranking posts are reconsidered on the next tick.
const MAX_RANKING_PUSH_PER_TICK: usize = 5;

// Telegram Bot API `sendPhoto` hard limits.
const TELEGRAM_PHOTO_MAX_BYTES: u64 = 10 * 1024 * 1024;
const TELEGRAM_PHOTO_MAX_DIMENSION_SUM: u64 = 10_000;
const TELEGRAM_PHOTO_MAX_ASPECT_RATIO: u64 = 20;

fn dedupe_urls<'a>(candidates: impl IntoIterator<Item = Option<&'a str>>) -> Vec<&'a str> {
    let mut urls = Vec::new();
    for url in candidates.into_iter().flatten() {
        if !urls.contains(&url) {
            urls.push(url);
        }
    }
    urls
}

fn exceeds_telegram_photo_dimensions(width: u32, height: u32) -> bool {
    if width == 0 || height == 0 {
        return false;
    }
    let w = u64::from(width);
    let h = u64::from(height);
    let (short, long) = if w <= h { (w, h) } else { (h, w) };
    w + h > TELEGRAM_PHOTO_MAX_DIMENSION_SUM || long > short * TELEGRAM_PHOTO_MAX_ASPECT_RATIO
}

fn booru_post_image_urls(post: &booru_client::BooruPost) -> Vec<&str> {
    let file_url = post.file_url.as_deref();
    let jpeg_url = post.jpeg_url.as_deref();
    let sample_url = post.sample_url.as_deref();

    // Full-res file_url and jpeg_url share the original dimensions; if those
    // exceed Telegram photo limits, go straight to the downscaled sample when available.
    if exceeds_telegram_photo_dimensions(post.width, post.height) {
        if let Some(sample) = sample_url {
            return vec![sample];
        }
    }

    // Skip an original that already exceeds Telegram's 10 MiB photo cap (and any
    // identical jpeg_url alias) whenever a distinct smaller fallback exists.
    if post
        .file_size
        .is_some_and(|size| size > TELEGRAM_PHOTO_MAX_BYTES)
    {
        let fallbacks = dedupe_urls([
            jpeg_url.filter(|url| Some(*url) != file_url),
            sample_url.filter(|url| Some(*url) != file_url),
        ]);
        if !fallbacks.is_empty() {
            return fallbacks;
        }
    }

    // Prefer original -> full-res JPEG -> downscaled sample (messages include
    // a download-original button when enabled). preview_url is only a thumbnail.
    dedupe_urls([file_url, jpeg_url, sample_url])
}

fn queued_booru_post_image_urls(post: &QueuedBooruPost) -> Vec<&str> {
    // Pending-queue retries keep sample_url (most reliable downscaled sample)
    // and fall back through jpeg_url to file_url. preview_url is only a
    // thumbnail and excluded as a final fallback.
    dedupe_urls([
        post.sample_url.as_deref(),
        post.jpeg_url.as_deref(),
        post.file_url.as_deref(),
    ])
}

fn booru_post_has_image_url(post: &booru_client::BooruPost) -> bool {
    post.sample_url.is_some() || post.jpeg_url.is_some() || post.file_url.is_some()
}

fn dedupe_booru_posts_by_id(posts: &[booru_client::BooruPost]) -> Vec<&booru_client::BooruPost> {
    let mut seen = HashSet::new();
    posts.iter().filter(|post| seen.insert(post.id)).collect()
}

pub struct BooruEngine {
    repo: Arc<Repo>,
    notifier: Notifier,
    tick_interval_sec: u64,
    max_retry_count: i32,
    registry: Arc<BooruSiteRegistry>,
    booru_config: Arc<BooruConfig>,
}

impl BooruEngine {
    pub fn new(
        repo: Arc<Repo>,
        notifier: Notifier,
        tick_interval_sec: u64,
        max_retry_count: i32,
        registry: Arc<BooruSiteRegistry>,
        booru_config: Arc<BooruConfig>,
    ) -> Self {
        Self {
            repo,
            notifier,
            tick_interval_sec,
            // Clamp to u8 range since retry_count in BooruTagState is u8.
            // Values > 255 would cause the counter to saturate and retry forever.
            max_retry_count: max_retry_count.min(255),
            registry,
            booru_config,
        }
    }

    pub async fn run(&self, mut shutdown: tokio::sync::watch::Receiver<bool>) {
        if self.registry.is_empty() {
            info!("No booru sites configured, booru engine disabled");
            return;
        }
        info!(
            "🚀 Booru engine started with {} site(s)",
            self.registry.len()
        );

        let mut interval = tokio::time::interval(Duration::from_secs(self.tick_interval_sec));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut shutdown) => break,
                _ = interval.tick() => {}
            }
            if let Err(e) = self.tick().await {
                error!("Booru engine tick error: {:#}", e);
            }
        }
    }

    async fn tick(&self) -> Result<()> {
        let tag_task = self
            .repo
            .get_pending_tasks_by_type(TaskType::BooruTag, Some(1))
            .await?
            .into_iter()
            .next();
        let ranking_task = self
            .repo
            .get_pending_tasks_by_type(TaskType::BooruRanking, Some(1))
            .await?
            .into_iter()
            .next();

        if let Some(task) = tag_task {
            debug!("⚙️  Executing booru tag task [{}] {}", task.id, task.value);
            if let Err(e) = self.execute_booru_tag_task(&task).await {
                error!("Booru tag task execution failed: {:#}", e);
                self.handle_tag_task_error(&task).await?;
            }
        }

        if let Some(task) = ranking_task {
            debug!(
                "⚙️  Executing booru ranking task [{}] {}",
                task.id, task.value
            );
            if let Err(e) = self.execute_booru_ranking_task(&task).await {
                error!("Booru ranking task execution failed: {:#}", e);
                let backoff = Local::now() + chrono::Duration::hours(1);
                self.repo.update_task_after_poll(task.id, backoff).await?;
            }
        }

        Ok(())
    }

    fn site_for_task_value(&self, task_value: &str) -> Option<&Arc<BooruSite>> {
        let core = task_value.split('|').next().unwrap_or(task_value);
        let site_name = core.split(':').next()?;
        self.registry.get(site_name)
    }

    fn parse_task_value(task_value: &str) -> (&str, &str) {
        let core = task_value.split('|').next().unwrap_or(task_value);
        match core.split_once(':') {
            Some((site, tags)) => (site, tags),
            None => (core, ""),
        }
    }

    async fn handle_tag_task_error(&self, task: &crate::db::entities::tasks::Model) -> Result<()> {
        if let Some(site) = self.site_for_task_value(&task.value) {
            self.schedule_next_poll(task.id, &site.config).await?;
        } else {
            warn!(
                "Task [{}] refers to unknown site '{}', scheduling backoff",
                task.id, task.value
            );
            let backoff = Local::now() + chrono::Duration::hours(1);
            self.repo.update_task_after_poll(task.id, backoff).await?;
        }
        Ok(())
    }

    /// Permanent (non-ripening) filter check used by the score/fav grace
    /// window. Returns true iff the post passes excluded-tag and
    /// allowed-rating constraints — i.e. the conditions a post can never
    /// satisfy later by gaining score/favs.
    fn passes_permanent_filters(
        &self,
        subscription: &crate::db::entities::subscriptions::Model,
        chat: &crate::db::entities::chats::Model,
        post: &booru_client::BooruPost,
    ) -> bool {
        let chat_filter = crate::db::types::TagFilter::from_excluded_tags(&chat.excluded_tags);
        let combined_tag_filter = subscription.filter_tags.merged(&chat_filter);
        let tag_refs: Vec<&str> = post.tags.split_whitespace().collect();
        if !combined_tag_filter.is_empty() && !combined_tag_filter.matches_tag_strings(&tag_refs) {
            return false;
        }
        if let Some(ref bf) = subscription.booru_filter {
            if !bf.allowed_ratings.is_empty() && !bf.allowed_ratings.contains(&post.rating) {
                return false;
            }
        }
        true
    }

    fn apply_booru_filters<'a>(
        &self,
        subscription: &crate::db::entities::subscriptions::Model,
        chat: &crate::db::entities::chats::Model,
        posts: &[&'a booru_client::BooruPost],
        engine_type: booru_client::BooruEngineType,
    ) -> Vec<&'a booru_client::BooruPost> {
        let chat_filter = crate::db::types::TagFilter::from_excluded_tags(&chat.excluded_tags);
        let combined_tag_filter = subscription.filter_tags.merged(&chat_filter);

        posts
            .iter()
            .filter(|post| {
                let tag_refs: Vec<&str> = post.tags.split_whitespace().collect();
                if !combined_tag_filter.is_empty()
                    && !combined_tag_filter.matches_tag_strings(&tag_refs)
                {
                    return false;
                }

                if let Some(ref bf) = subscription.booru_filter {
                    if !bf.matches_for_engine(post.score, post.fav_count, &post.rating, engine_type)
                    {
                        return false;
                    }
                }

                true
            })
            .copied()
            .collect()
    }

    fn post_to_queued(post: &booru_client::BooruPost) -> QueuedBooruPost {
        QueuedBooruPost {
            id: post.id,
            tags: post.tags.clone(),
            score: post.score,
            fav_count: post.fav_count,
            file_url: post.file_url.clone(),
            sample_url: post.sample_url.clone(),
            jpeg_url: post.jpeg_url.clone(),
            preview_url: post.preview_url.clone(),
            rating: post.rating.as_short_str().to_string(),
            width: post.width,
            height: post.height,
            source: post.source.clone(),
        }
    }

    fn queued_to_booru_post(queued: &QueuedBooruPost) -> booru_client::BooruPost {
        booru_client::BooruPost {
            id: queued.id,
            tags: queued.tags.clone(),
            score: queued.score,
            fav_count: queued.fav_count,
            file_url: queued.file_url.clone(),
            sample_url: queued.sample_url.clone(),
            jpeg_url: queued.jpeg_url.clone(),
            preview_url: queued.preview_url.clone(),
            rating: booru_client::BooruRating::from_short_str(&queued.rating),
            width: queued.width,
            height: queued.height,
            md5: None,
            source: queued.source.clone(),
            created_at: None,
            file_size: None,
            file_ext: None,
            status: None,
        }
    }

    async fn schedule_next_poll(&self, task_id: i32, site_config: &BooruSiteConfig) -> Result<()> {
        let min = site_config.min_interval_sec;
        let max = site_config.max_interval_sec.max(min);
        let random_interval_sec = rand::rng().random_range(min..=max);
        let next_poll = Local::now() + chrono::Duration::seconds(random_interval_sec as i64);
        self.repo.update_task_after_poll(task_id, next_poll).await?;
        Ok(())
    }

    async fn schedule_drain_poll(&self, task_id: i32) -> Result<()> {
        let next_poll = Local::now() + chrono::Duration::seconds(DRAIN_POLL_INTERVAL_SEC as i64);
        self.repo.update_task_after_poll(task_id, next_poll).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_post() -> booru_client::BooruPost {
        booru_client::BooruPost {
            id: 1,
            tags: String::new(),
            score: 0,
            fav_count: 0,
            file_url: Some("https://img.test/orig.jpg".into()),
            sample_url: Some("https://img.test/sample.jpg".into()),
            jpeg_url: Some("https://img.test/orig.jpg".into()),
            preview_url: Some("https://img.test/preview.jpg".into()),
            rating: booru_client::BooruRating::Safe,
            width: 2000,
            height: 3000,
            md5: None,
            source: None,
            created_at: None,
            file_size: Some(2 * 1024 * 1024),
            file_ext: Some("jpg".into()),
            status: None,
        }
    }

    #[test]
    fn booru_post_image_urls_skips_oversized_originals_and_identical_jpeg_aliases() {
        // Oversized JPG whose jpeg_url aliases file_url must skip straight to sample_url.
        let mut oversized_jpg = sample_post();
        oversized_jpg.file_size = Some(TELEGRAM_PHOTO_MAX_BYTES + 1);
        assert_eq!(
            booru_post_image_urls(&oversized_jpg),
            vec!["https://img.test/sample.jpg"]
        );

        // Oversized PNG with a distinct jpeg_url keeps jpeg_url before sample_url.
        let mut oversized_png = sample_post();
        oversized_png.file_url = Some("https://img.test/orig.png".into());
        oversized_png.jpeg_url = Some("https://img.test/orig.jpg".into());
        oversized_png.file_size = Some(TELEGRAM_PHOTO_MAX_BYTES + 1);
        assert_eq!(
            booru_post_image_urls(&oversized_png),
            vec!["https://img.test/orig.jpg", "https://img.test/sample.jpg"]
        );

        // Dimensions exceeding Telegram photo limits skip both full-res URLs when sample exists.
        let mut huge_dims = oversized_png.clone();
        huge_dims.file_size = Some(2 * 1024 * 1024);
        huge_dims.width = 6000;
        huge_dims.height = 5000;
        assert_eq!(
            booru_post_image_urls(&huge_dims),
            vec!["https://img.test/sample.jpg"]
        );

        // Without any smaller fallback, keep the original rather than returning empty.
        let mut only_original = oversized_jpg;
        only_original.sample_url = None;
        assert_eq!(
            booru_post_image_urls(&only_original),
            vec!["https://img.test/orig.jpg"]
        );
    }
}
