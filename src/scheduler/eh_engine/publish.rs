use super::upload::is_uploadable_zip_entry;
use crate::bot::notifier::Notifier;
use crate::config::delivery::dedup_preserving_order;
use crate::config::{EhentaiConfig, MultiDelivery, SingleDelivery};
use crate::db::repo::eh_download_queue::{EhDeliveryClaim, EH_CHAT_LOCKS, STATUS_PUBLISHING};
use crate::db::repo::eh_gallery_jobs::{
    EhMissingZipResetOutcome, JOB_STATUS_DOWNLOADED, TELEGRAPH_STATUS_READY,
};
use crate::db::types::EhDeliveryModes;
use crate::db::{
    entities::{eh_download_queue, eh_gallery_jobs},
    repo::Repo,
};
use crate::scheduler::helpers::{get_chat_if_should_notify, sleep_or_shutdown};
use anyhow::{Context, Result};
use eh_client::EhClient;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{collections::HashMap, sync::Arc};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{Duration, MissedTickBehavior};
use tracing::{error, info, warn};

fn extract_uploadable_zip_images(
    zip_path: &Path,
) -> Result<(tempfile::TempDir, Vec<(PathBuf, String)>)> {
    let zip_file = std::fs::File::open(zip_path).context("Failed to open EH ZIP")?;
    let mut archive = zip::ZipArchive::new(zip_file).context("Failed to read EH ZIP archive")?;
    let temp_dir =
        tempfile::tempdir().context("Failed to create temp directory for EH media extraction")?;
    let mut extracted = Vec::new();

    for idx in 0..archive.len() {
        let mut entry = archive
            .by_index(idx)
            .context("Failed to read EH ZIP entry")?;
        let entry_name = entry
            .name()
            .context("Failed to read EH ZIP entry name")?
            .to_string();
        if !is_uploadable_zip_entry(&entry_name) {
            continue;
        }
        let raw_basename = entry_name.rsplit('/').next().unwrap_or(&entry_name);
        let sanitized = crate::bot::sanitize_filename(raw_basename);
        let display_name = if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
            format!("page_{:04}.jpg", extracted.len() + 1)
        } else {
            sanitized
        };
        let ext = Path::new(&display_name)
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| {
                !e.is_empty() && e.len() <= 10 && e.chars().all(|c| c.is_ascii_alphanumeric())
            })
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_else(|| "jpg".to_string());
        let disk_path = temp_dir
            .path()
            .join(format!("{:04}.{ext}", extracted.len()));
        let mut out = std::fs::File::create(&disk_path)
            .with_context(|| format!("Failed to create extracted image {}", disk_path.display()))?;
        std::io::copy(&mut entry, &mut out)
            .with_context(|| format!("Failed to extract EH image '{}'", entry_name))?;
        extracted.push((disk_path, display_name));
    }

    Ok((temp_dir, extracted))
}

pub struct EhPublishWorker {
    repo: Arc<Repo>,
    notifier: Notifier,
    client: Arc<EhClient>,
    rewrite_delay_sec: Option<u64>,
    config: Arc<EhentaiConfig>,
}

impl EhPublishWorker {
    pub fn new(
        repo: Arc<Repo>,
        notifier: Notifier,
        client: Arc<EhClient>,
        rewrite_delay_sec: Option<u64>,
        config: Arc<EhentaiConfig>,
    ) -> Self {
        Self {
            repo,
            notifier,
            client,
            rewrite_delay_sec,
            config,
        }
    }

    pub async fn run(self, mut shutdown: watch::Receiver<bool>) {
        let idle_wait =
            tokio::time::Duration::from_secs(self.config.download_poll_interval_sec.max(10));
        loop {
            if *shutdown.borrow() {
                break;
            }
            if let Err(error) = self.tick(Some(&shutdown)).await {
                error!("EhPublishWorker tick error: {:#}", error);
            }
            if sleep_or_shutdown(idle_wait, &mut shutdown).await {
                break;
            }
        }
    }

    pub(super) async fn tick(&self, shutdown: Option<&watch::Receiver<bool>>) -> Result<()> {
        let concurrency = self.config.publish_concurrency_clamped();
        let mut tasks = JoinSet::new();
        let mut claims = HashMap::new();
        let timeout = Duration::from_secs(self.config.publish_timeout_sec.clamp(1, 86_400));
        let mut maintenance = tokio::time::interval(timeout.min(Duration::from_secs(60)));
        maintenance.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // The first sweep runs before claiming, even when there are no tasks.
        maintenance.tick().await;
        let recovered = self
            .repo
            .reset_stale_eh_publish_deliveries(
                chrono::Local::now().naive_local()
                    - chrono::Duration::seconds(timeout.as_secs() as i64),
                &[],
            )
            .await?;
        if recovered > 0 {
            warn!(count = recovered, "Recovered abandoned EH publish claims");
        }
        let mut no_more_claims = false;
        let mut first_error = None;

        loop {
            if shutdown.is_some_and(|rx| *rx.borrow()) {
                no_more_claims = true;
            }
            while tasks.len() < concurrency && !no_more_claims {
                match self
                    .repo
                    .get_next_eh_delivery_for_publish(self.config.default_sends_archive())
                    .await
                {
                    Ok(Some(claim)) => {
                        let worker = Self {
                            repo: Arc::clone(&self.repo),
                            notifier: self.notifier.clone(),
                            client: Arc::clone(&self.client),
                            rewrite_delay_sec: self.rewrite_delay_sec,
                            config: Arc::clone(&self.config),
                        };
                        let delivery = claim.delivery.clone();
                        let media_sent_any = Arc::new(AtomicBool::new(false));
                        let task_media_sent_any = Arc::clone(&media_sent_any);
                        let task = tasks.spawn(async move {
                            // Dropping the timed-out future releases its chat lock before
                            // the supervisor can retry it. Do not detach the send task.
                            tokio::time::timeout(
                                timeout,
                                worker.process_claimed(claim, task_media_sent_any),
                            )
                            .await
                            .context(
                                "EH publish delivery timed out; Telegram acceptance may be unknown",
                            )?
                        });
                        claims.insert(task.id(), (delivery, media_sent_any));
                    }
                    Ok(None) => break,
                    Err(error) => {
                        error!("Failed to claim shared EH publish delivery: {:#}", error);
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                        no_more_claims = true;
                        break;
                    }
                };
            }

            if tasks.is_empty() {
                break;
            }
            let result = tokio::select! {
                result = tasks.join_next_with_id() => result.expect("publish tasks are nonempty"),
                _ = maintenance.tick() => {
                    let active_ids: Vec<_> = claims.values().map(|(delivery, _)| delivery.id).collect();
                    match self.repo.reset_stale_eh_publish_deliveries(
                        chrono::Local::now().naive_local()
                            - chrono::Duration::seconds(timeout.as_secs() as i64),
                        &active_ids,
                    ).await {
                        Ok(count) if count > 0 => warn!(count, "Recovered abandoned EH publish claims"),
                        Ok(_) => {},
                        Err(error) => error!("EH publish claim recovery failed: {:#}", error),
                    }
                    continue;
                }
            };
            let (id, result) = match result {
                Ok((id, result)) => (id, result),
                Err(error) => (
                    error.id(),
                    Err(anyhow::Error::new(error).context("shared EH publish task join failed")),
                ),
            };
            let (delivery, media_sent_any) =
                claims.remove(&id).expect("every publish task has a claim");
            if let Err(error) = result {
                error!(
                    "Shared EH publish delivery {} failed: {:#}",
                    delivery.id, error
                );
                // The task has stopped, so recovery cannot race its send or
                // marker writes. Re-read with its original generation: a late
                // failure must never reset a newer claim or a completed wave.
                let _chat_guard = EH_CHAT_LOCKS.lock_chat(delivery.chat_id).await;
                match self
                    .repo
                    .get_eh_delivery_publish_claim(&delivery, self.config.default_sends_archive())
                    .await
                {
                    Ok(Some(mut claim)) => {
                        if media_sent_any.load(Ordering::Acquire)
                            && claim.delivery.needs_pending_media()
                        {
                            warn!(
                                "EH publish delivery {} (chat {}) failed/timed out after Telegram accepted direct media; marking media sent to avoid replaying from page 1",
                                claim.delivery.id, claim.delivery.chat_id
                            );
                            match self.repo.mark_eh_media_delivery_sent(&claim.delivery).await {
                                Ok(()) => {
                                    claim.delivery.media_sent_at =
                                        Some(chrono::Local::now().naive_local());
                                }
                                Err(mark_error) => {
                                    error!(
                                        "Failed to mark partial EH media delivery {} sent during recovery: {:#}",
                                        delivery.id, mark_error
                                    );
                                }
                            }
                        }
                        let delivered = claim
                            .delivery
                            .all_required_surfaces_sent(self.config.default_sends_archive());
                        let recovery = if delivered {
                            self.repo
                                .mark_eh_delivery_done(
                                    &claim.delivery,
                                    self.config.default_sends_archive(),
                                )
                                .await
                                .map(|_| ())
                        } else {
                            self.retry_delivery_after_send_failure(&claim.delivery, &error)
                                .await
                        };
                        if let Err(recovery_error) = recovery {
                            error!(
                                "Failed to release EH publish claim {}: {:#}",
                                delivery.id, recovery_error
                            );
                        }
                    }
                    Ok(None) => {}
                    Err(recovery_error) => error!(
                        "Failed to reread failed EH publish claim {}: {:#}",
                        delivery.id, recovery_error
                    ),
                }
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }

        if let Some(error) = first_error {
            Err(error.context("one or more shared EH publish deliveries failed"))
        } else {
            Ok(())
        }
    }

    pub(super) async fn process_claimed(
        &self,
        claim: EhDeliveryClaim,
        media_sent_any: Arc<AtomicBool>,
    ) -> Result<()> {
        let _chat_guard = EH_CHAT_LOCKS.lock_chat(claim.delivery.chat_id).await;
        let Some(EhDeliveryClaim { delivery, job }) = self
            .repo
            .get_eh_delivery_publish_claim(&claim.delivery, self.config.default_sends_archive())
            .await?
        else {
            return Ok(());
        };
        if !self
            .repo
            .eh_download_is_active(
                delivery.id,
                STATUS_PUBLISHING,
                self.config.default_sends_archive(),
            )
            .await?
        {
            info!(
                "Skipping inactive shared EH publish delivery {} for chat {}",
                delivery.id, delivery.chat_id
            );
            return Ok(());
        }
        if !delivery.has_any_configured_surface(self.config.default_sends_archive())
            && delivery.archive_sent_at.is_none()
            && delivery.media_sent_at.is_none()
            && delivery.telegraph_sent_at.is_none()
        {
            self.repo
                .schedule_eh_delivery_retry(
                    &delivery,
                    "No configured EH delivery publish surface",
                    0,
                    self.config.default_sends_archive(),
                )
                .await?;
            return Ok(());
        }
        let Some(chat) = get_chat_if_should_notify(&self.repo, delivery.chat_id).await? else {
            self.repo
                .defer_eh_delivery_publish(
                    &delivery,
                    self.config.download_poll_interval_sec.max(10) as i64,
                )
                .await?;
            info!(
                "Deferred shared EH publish delivery {} because chat {} is not notifiable",
                delivery.id, delivery.chat_id
            );
            return Ok(());
        };

        let archive_required = delivery.needs_pending_archive(self.config.default_sends_archive());
        let media_required = delivery.needs_pending_media();
        let local_artifact_required = archive_required || media_required;
        let telegraph_required = delivery.needs_pending_telegraph();
        if telegraph_required
            && (job.telegraph_status != TELEGRAPH_STATUS_READY || job.telegraph_url.is_none())
        {
            self.repo
                .defer_eh_delivery_publish(
                    &delivery,
                    self.config.download_poll_interval_sec.max(10) as i64,
                )
                .await?;
            return Ok(());
        }
        if local_artifact_required
            && (job.status != JOB_STATUS_DOWNLOADED || job.zip_path.is_none())
        {
            self.repo
                .defer_eh_delivery_publish(
                    &delivery,
                    self.config.download_poll_interval_sec.max(10) as i64,
                )
                .await?;
            return Ok(());
        }

        if local_artifact_required {
            let zip_path = job
                .zip_path
                .as_deref()
                .expect("local artifact path checked above");
            if !Path::new(zip_path).exists() {
                self.handle_missing_zip(&delivery, &job).await?;
                return Ok(());
            }
        }

        let chat_id = teloxide::types::ChatId(delivery.chat_id);
        if media_required {
            let zip_path = Path::new(
                job.zip_path
                    .as_deref()
                    .expect("local artifact path checked before media delivery"),
            );
            if let Err(error) = self
                .deliver_direct_media(
                    chat_id,
                    &delivery,
                    zip_path,
                    chat.blur_sensitive_tags,
                    &media_sent_any,
                )
                .await
                .context("Failed to send EH direct media")
            {
                if media_sent_any.load(Ordering::Acquire) {
                    warn!(
                        "EH direct media for delivery {} (chat {}) partially failed after Telegram accepted earlier items; marking media sent to avoid replaying from page 1: {:#}",
                        delivery.id, delivery.chat_id, error
                    );
                } else {
                    self.retry_delivery_after_send_failure(&delivery, &error)
                        .await?;
                    return Ok(());
                }
            }
            self.repo.mark_eh_media_delivery_sent(&delivery).await?;
        }

        if archive_required {
            let zip_path = Path::new(
                job.zip_path
                    .as_deref()
                    .expect("archive path checked before send"),
            );
            let caption = self.build_caption(&delivery);
            let filename = format!(
                "{}.zip",
                delivery
                    .title
                    .replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "_")
            );
            if let Err(error) = self
                .notifier
                .send_document(chat_id, zip_path, &filename, Some(&caption), false)
                .await
                .context("Failed to send archive document")
            {
                self.retry_delivery_after_send_failure(&delivery, &error)
                    .await?;
                return Ok(());
            }
            self.repo.mark_eh_archive_delivery_sent(&delivery).await?;
        }

        if telegraph_required {
            let telegraph_url = job
                .telegraph_url
                .as_deref()
                .expect("Telegraph readiness checked before send");
            let link_text = format!(
                "🖼️ [{}]({})",
                teloxide::utils::markdown::escape(&delivery.title),
                teloxide::utils::markdown::escape_link_url(telegraph_url)
            );
            if let Err(error) = self
                .notifier
                .send_text(chat_id, &link_text, false)
                .await
                .context("Failed to send Telegraph link")
            {
                self.retry_delivery_after_send_failure(&delivery, &error)
                    .await?;
                return Ok(());
            }
            self.repo
                .mark_eh_telegraph_delivery_sent(
                    &delivery,
                    self.rewrite_delay_sec.map(|delay| delay as i64),
                )
                .await?;
        }

        self.repo
            .mark_eh_delivery_done(&delivery, self.config.default_sends_archive())
            .await?;
        info!(
            "Published shared EH gallery gid={} job={} to chat {}",
            job.gid, job.id, delivery.chat_id
        );
        Ok(())
    }

    pub(super) async fn handle_missing_zip(
        &self,
        delivery: &eh_download_queue::Model,
        job: &eh_gallery_jobs::Model,
    ) -> Result<()> {
        self.repo
            .defer_eh_delivery_publish(
                delivery,
                self.config.download_poll_interval_sec.max(10) as i64,
            )
            .await?;
        let expected_zip_path = job
            .zip_path
            .as_deref()
            .context("Missing shared EH ZIP reset requires a persisted path")?;
        let expected_started_at = job
            .started_at
            .context("Missing shared EH ZIP reset requires a persisted generation")?;
        let outcome = self
            .repo
            .reset_eh_job_for_missing_zip(
                job.id,
                expected_started_at,
                expected_zip_path,
                self.config.max_retry_count,
            )
            .await?;
        match outcome {
            EhMissingZipResetOutcome::Reset => {
                warn!(
                    "Reset shared EH job {} after its cached ZIP disappeared during delivery {}",
                    job.id, delivery.id
                );
            }
            EhMissingZipResetOutcome::Exhausted => {
                // Terminal download failures stay log + /estatus: no user
                // notification is sent here.
                error!(
                    "Shared EH job {} for gid {} exhausted missing-ZIP retries; failing it and its active deliveries",
                    job.id, job.gid
                );
            }
            EhMissingZipResetOutcome::Stale => {}
        }
        Ok(())
    }

    async fn retry_delivery_after_send_failure(
        &self,
        delivery: &eh_download_queue::Model,
        error: &anyhow::Error,
    ) -> Result<()> {
        let (_updated, terminal) = self
            .repo
            .schedule_eh_delivery_retry(
                delivery,
                &format!("{:#}", error),
                self.config.max_retry_count,
                self.config.default_sends_archive(),
            )
            .await?;
        if terminal {
            warn!(
                "Shared EH publish delivery {} for chat {} exhausted retries: {:#}",
                delivery.id, delivery.chat_id, error
            );
        } else {
            warn!(
                "Shared EH publish delivery {} for chat {} will retry: {:#}",
                delivery.id, delivery.chat_id, error
            );
        }
        Ok(())
    }

    async fn deliver_direct_media(
        &self,
        chat_id: teloxide::types::ChatId,
        delivery: &eh_download_queue::Model,
        zip_path: &Path,
        has_spoiler: bool,
        media_sent_any: &AtomicBool,
    ) -> Result<()> {
        let modes = delivery
            .parsed_delivery_modes()
            .context("Direct EH media delivery requires delivery_modes")?;
        let zip_path_owned = zip_path.to_path_buf();
        let (_temp_dir, images) =
            tokio::task::spawn_blocking(move || extract_uploadable_zip_images(&zip_path_owned))
                .await
                .context("EH ZIP image extraction task failed")??;
        anyhow::ensure!(
            !images.is_empty(),
            "No uploadable images found in downloaded EH ZIP"
        );

        let caption = self.build_caption(delivery);
        self.send_extracted_images(
            chat_id,
            &modes,
            &images,
            &caption,
            has_spoiler,
            media_sent_any,
        )
        .await
    }

    async fn send_extracted_images(
        &self,
        chat_id: teloxide::types::ChatId,
        modes: &EhDeliveryModes,
        images: &[(PathBuf, String)],
        caption: &str,
        has_spoiler: bool,
        media_sent_any: &AtomicBool,
    ) -> Result<()> {
        let mut sent_any = false;
        if let [(path, filename)] = images {
            let single_modes = if !modes.single.is_empty() {
                modes.single.clone()
            } else {
                dedup_preserving_order(
                    modes
                        .multi
                        .iter()
                        .filter_map(|mode| match mode {
                            MultiDelivery::Album => Some(SingleDelivery::Photo),
                            MultiDelivery::File => Some(SingleDelivery::File),
                            MultiDelivery::Zip | MultiDelivery::Telegraph => None,
                        })
                        .collect(),
                )
            };
            for mode in single_modes {
                let mode_caption = (!sent_any).then_some(caption);
                let silent = sent_any;
                match mode {
                    SingleDelivery::Photo => {
                        let result = self
                            .notifier
                            .notify_with_local_images(
                                chat_id,
                                std::slice::from_ref(path),
                                mode_caption,
                                has_spoiler,
                                silent,
                            )
                            .await;
                        if !result.succeeded_indices.is_empty() {
                            media_sent_any.store(true, Ordering::Release);
                        }
                        anyhow::ensure!(
                            result.is_complete_success(),
                            "Failed to send EH single photo"
                        );
                    }
                    SingleDelivery::File => {
                        self.notifier
                            .send_document(chat_id, path, filename, mode_caption, silent)
                            .await
                            .context("Failed to send EH single image document")?;
                        media_sent_any.store(true, Ordering::Release);
                    }
                }
                sent_any = true;
            }
            return Ok(());
        }

        let multi_media_modes: Vec<MultiDelivery> = {
            let explicit: Vec<MultiDelivery> = modes
                .multi
                .iter()
                .copied()
                .filter(|mode| matches!(mode, MultiDelivery::Album | MultiDelivery::File))
                .collect();
            if !explicit.is_empty() {
                explicit
            } else {
                dedup_preserving_order(
                    modes
                        .single
                        .iter()
                        .map(|mode| match mode {
                            SingleDelivery::Photo => MultiDelivery::Album,
                            SingleDelivery::File => MultiDelivery::File,
                        })
                        .collect(),
                )
            }
        };

        for mode in multi_media_modes {
            match mode {
                MultiDelivery::Album => {
                    let paths: Vec<PathBuf> = images.iter().map(|(path, _)| path.clone()).collect();
                    let mode_caption = (!sent_any).then_some(caption);
                    let result = self
                        .notifier
                        .notify_with_local_images(
                            chat_id,
                            &paths,
                            mode_caption,
                            has_spoiler,
                            sent_any,
                        )
                        .await;
                    if !result.succeeded_indices.is_empty() {
                        media_sent_any.store(true, Ordering::Release);
                    }
                    anyhow::ensure!(
                        result.is_complete_success(),
                        "Failed to send EH album ({}/{} images failed)",
                        result.failed_indices.len(),
                        paths.len()
                    );
                }
                MultiDelivery::File => {
                    for (idx, (path, filename)) in images.iter().enumerate() {
                        let doc_caption = (!sent_any && idx == 0).then_some(caption);
                        let silent = sent_any || idx > 0;
                        self.notifier
                            .send_document(chat_id, path, filename, doc_caption, silent)
                            .await
                            .with_context(|| {
                                format!(
                                    "Failed to send EH image document {}/{}",
                                    idx + 1,
                                    images.len()
                                )
                            })?;
                        media_sent_any.store(true, Ordering::Release);
                    }
                }
                MultiDelivery::Zip | MultiDelivery::Telegraph => {}
            }
            sent_any = true;
        }
        Ok(())
    }

    fn build_caption(&self, entry: &eh_download_queue::Model) -> String {
        let title = teloxide::utils::markdown::escape(&entry.title);
        let base_url = self.client.base_url();
        let gallery_url = format!(
            "{}/g/{}/{}",
            base_url.trim_end_matches('/'),
            entry.gid,
            entry.token
        );
        let url_escaped = teloxide::utils::markdown::escape_link_url(&gallery_url);
        format!("📦 {}\n\n🔗 [来源]({})", title, url_escaped)
    }
}
