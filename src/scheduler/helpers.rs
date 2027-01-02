use crate::bot::notifier::{
    BatchSendResult, ContinuationNumbering, DownloadButtonConfig, Notifier,
};
use crate::config::delivery::dedup_preserving_order;
use crate::config::{ImageSize, MultiDelivery, SingleDelivery};
use crate::db::entities::{chats, subscriptions};
use crate::db::repo::Repo;
use crate::db::types::{
    AuthorState, BooruRankingState, BooruTagState, EhTagState, RankingState, SubscriptionState,
    TagFilter,
};
use crate::pixiv::client::PixivClient;
use crate::scheduler::telegraph_publish::{enqueue_rewrite_if_needed, publish_images_to_telegraph};
use crate::utils::{caption, sensitive};
use anyhow::{Context, Result};
use media_publish::{IpfS3PreviewRewriteConfig, TelegraphPublisher};
use pixiv_client::Illust;
use std::io;
use std::path::PathBuf;
use teloxide::prelude::*;
use tempfile::NamedTempFile;
use tracing::{info, warn};

pub const INTER_SUBSCRIPTION_DELAY_MS: u64 = 2000;

/// Wait until the shutdown signal becomes `true` (or its sender is dropped).
pub(crate) async fn wait_for_shutdown(shutdown: &mut tokio::sync::watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    while shutdown.changed().await.is_ok() {
        if *shutdown.borrow() {
            return;
        }
    }
}

/// Sleep for `duration`, returning `true` if shutdown was signaled before the timer elapsed.
pub(crate) async fn sleep_or_shutdown(
    duration: std::time::Duration,
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    if *shutdown.borrow() {
        return true;
    }
    tokio::select! {
        biased;
        _ = wait_for_shutdown(shutdown) => true,
        _ = tokio::time::sleep(duration) => false,
    }
}

/// Result of processing a single illust push
#[derive(Debug)]
pub enum PushResult {
    /// All pages sent successfully
    Success { illust_id: u64 },
    /// Some pages failed, need to retry
    Partial {
        illust_id: u64,
        sent_pages: Vec<usize>,
        total_pages: usize,
    },
    /// Complete failure, retry later
    Failure { illust_id: u64 },
}

/// Context for processing a single author subscription
pub struct AuthorContext<'a> {
    pub subscription: &'a crate::db::entities::subscriptions::Model,
    pub chat: crate::db::entities::chats::Model,
    pub subscription_state: Option<crate::db::types::AuthorState>,
}

/// Context for processing a single ranking subscription
pub struct RankingContext<'a> {
    pub subscription: &'a crate::db::entities::subscriptions::Model,
    pub chat: crate::db::entities::chats::Model,
    pub subscription_state: Option<RankingState>,
}

pub fn author_subscription_state(subscription: &subscriptions::Model) -> Option<AuthorState> {
    match &subscription.latest_data {
        Some(SubscriptionState::Author(state)) => Some(state.clone()),
        _ => None,
    }
}

pub fn ranking_subscription_state(subscription: &subscriptions::Model) -> Option<RankingState> {
    match &subscription.latest_data {
        Some(SubscriptionState::Ranking(state)) => Some(state.clone()),
        _ => None,
    }
}

pub fn booru_tag_subscription_state(subscription: &subscriptions::Model) -> Option<BooruTagState> {
    match &subscription.latest_data {
        Some(SubscriptionState::BooruTag(state)) => Some(state.clone()),
        _ => None,
    }
}

pub fn booru_ranking_subscription_state(
    subscription: &subscriptions::Model,
) -> Option<BooruRankingState> {
    match &subscription.latest_data {
        Some(SubscriptionState::BooruRanking(state)) => Some(state.clone()),
        _ => None,
    }
}

pub fn eh_tag_subscription_state(subscription: &subscriptions::Model) -> Option<EhTagState> {
    match &subscription.latest_data {
        Some(SubscriptionState::EhTag(state)) => Some(state.clone()),
        _ => None,
    }
}

pub fn apply_subscription_tag_filter<'a>(
    subscription: &subscriptions::Model,
    chat: &chats::Model,
    illusts: impl IntoIterator<Item = &'a Illust>,
) -> Vec<&'a Illust> {
    let chat_filter = TagFilter::from_excluded_tags(&chat.excluded_tags);
    let combined_filter = subscription.filter_tags.merged(&chat_filter);
    combined_filter.filter(illusts)
}

pub async fn save_first_message_record(
    repo: &Repo,
    chat_id: ChatId,
    subscription_id: i32,
    first_message_id: Option<i32>,
    illust_id: Option<i64>,
) {
    let Some(msg_id) = first_message_id else {
        return;
    };

    if let Err(e) = repo
        .save_message(chat_id.0, msg_id, subscription_id, illust_id)
        .await
    {
        tracing::warn!("Failed to save message record: {:#}", e);
    }
}

/// Get chat and check if should notify (enabled or admin)
pub async fn get_chat_if_should_notify(
    repo: &Repo,
    chat_id: i64,
) -> Result<Option<crate::db::entities::chats::Model>> {
    let chat = repo.get_chat(chat_id).await.context("Failed to get chat")?;

    let Some(chat) = chat else {
        info!("Chat {} not found, skipping", chat_id);
        return Ok(None);
    };

    if chat.enabled {
        return Ok(Some(chat));
    }

    // Check if admin/owner
    match repo.get_user(chat_id).await {
        Ok(Some(user)) if user.role.is_admin() => Ok(Some(chat)),
        _ => {
            info!("Skipping notification to disabled chat {}", chat_id);
            Ok(None)
        }
    }
}

pub struct PixivDeliveryContext<'a> {
    pub default_image_size: ImageSize,
    pub default_single: &'a [SingleDelivery],
    pub default_multi: &'a [MultiDelivery],
    pub telegraph: Option<&'a TelegraphPublisher>,
    pub rewrite_config: Option<&'a IpfS3PreviewRewriteConfig>,
}

pub(crate) struct MultiImageDelivery<'a> {
    pub chat_id: ChatId,
    pub illust: &'a Illust,
    pub caption: &'a str,
    pub has_spoiler: bool,
    pub download_config: &'a DownloadButtonConfig,
    pub preview_size: pixiv_client::ImageSize,
    pub modes: &'a [MultiDelivery],
    pub telegraph: Option<&'a TelegraphPublisher>,
    pub rewrite_config: Option<&'a IpfS3PreviewRewriteConfig>,
}

pub(crate) struct MultiDeliveryOutcome {
    pub complete: bool,
    pub first_message_id: Option<i32>,
}

pub(crate) fn pixiv_filename_base(illust: &Illust) -> String {
    let sanitized = crate::bot::sanitize_filename(&illust.title);
    let trimmed: String = sanitized.trim().chars().take(60).collect();
    if trimmed.is_empty() {
        format!("pixiv_{}", illust.id)
    } else {
        format!("{trimmed}_{}", illust.id)
    }
}

fn pixiv_telegraph_title(illust: &Illust) -> String {
    let trimmed = illust.title.trim();
    let raw = if trimmed.is_empty() {
        format!("Pixiv {} by {}", illust.id, illust.user.name)
    } else {
        format!("{trimmed} - {} ({})", illust.user.name, illust.id)
    };
    raw.chars().take(200).collect()
}

pub(crate) async fn create_temp_zip(
    prefix: &'static str,
    files: &[(PathBuf, String)],
) -> Result<NamedTempFile> {
    let files = files.to_vec();
    tokio::task::spawn_blocking(move || {
        let mut archive = tempfile::Builder::new()
            .prefix(prefix)
            .suffix(".zip")
            .tempfile()
            .context("Failed to create ZIP temporary file")?;
        {
            let mut zip = zip::ZipWriter::new(archive.as_file_mut());
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (path, filename) in files {
                zip.start_file(&filename, options)
                    .with_context(|| format!("Failed to add {filename} to ZIP"))?;
                let mut source = std::fs::File::open(&path)
                    .with_context(|| format!("Failed to open image {filename}"))?;
                io::copy(&mut source, &mut zip)
                    .with_context(|| format!("Failed to write {filename} to ZIP"))?;
            }
            zip.finish().context("Failed to finalize ZIP")?;
        }
        Ok::<_, anyhow::Error>(archive)
    })
    .await
    .context("ZIP task panicked")?
}

/// Deliver a multi-page static Pixiv illustration across any non-empty combination
/// of `album`, `file`, `zip`, and `telegraph` in the requested order.
pub(crate) async fn deliver_pixiv_multi_static_images(
    repo: &Repo,
    notifier: &Notifier,
    req: &MultiImageDelivery<'_>,
) -> MultiDeliveryOutcome {
    let has_telegraph_request = req.modes.contains(&MultiDelivery::Telegraph);
    let telegraph_publisher = if has_telegraph_request {
        match req.telegraph {
            Some(publisher) => Some(publisher),
            None => {
                warn!(
                    "Skipping Telegraph delivery for Pixiv illust {} in chat {}: Telegraph is not configured",
                    req.illust.id, req.chat_id
                );
                None
            }
        }
    } else {
        None
    };

    let has_active_surface = req
        .modes
        .iter()
        .any(|&mode| mode != MultiDelivery::Telegraph || telegraph_publisher.is_some());
    if !has_active_surface {
        return MultiDeliveryOutcome {
            complete: false,
            first_message_id: None,
        };
    }

    let needs_originals = req.modes.iter().any(|&mode| {
        matches!(mode, MultiDelivery::File | MultiDelivery::Zip)
            || (mode == MultiDelivery::Telegraph && telegraph_publisher.is_some())
    });

    let filename_base = pixiv_filename_base(req.illust);
    let downloaded_files: Vec<(PathBuf, String)> = if needs_originals {
        let original_urls = req.illust.get_all_image_urls();
        if original_urls.is_empty() {
            warn!(
                "Pixiv illust {} has no original image URLs for multi-image delivery",
                req.illust.id
            );
            return MultiDeliveryOutcome {
                complete: false,
                first_message_id: None,
            };
        }
        let paths = match notifier.get_downloader().download_all(&original_urls).await {
            Ok(paths) => paths,
            Err(e) => {
                warn!(
                    "Failed to download original images for Pixiv illust {} in chat {}: {:#}",
                    req.illust.id, req.chat_id, e
                );
                return MultiDeliveryOutcome {
                    complete: false,
                    first_message_id: None,
                };
            }
        };
        paths
            .into_iter()
            .zip(original_urls.iter())
            .enumerate()
            .map(|(idx, (path, url))| {
                let ext = image_ext_from_url(url, "jpg");
                let filename = format!("{filename_base}_p{idx}.{ext}");
                (path, filename)
            })
            .collect()
    } else {
        Vec::new()
    };

    // Prepare local ZIP before Telegraph upload so a local ZIP error never leaks
    // an external Telegraph page, and prepare both before sending any Telegram
    // messages so retryable prep errors do not duplicate earlier surfaces.
    let archive = if req.modes.contains(&MultiDelivery::Zip) {
        match create_temp_zip("pixivbot_pixiv_", &downloaded_files).await {
            Ok(archive) => Some(archive),
            Err(e) => {
                warn!(
                    "Failed to create ZIP for Pixiv illust {} in chat {}: {:#}",
                    req.illust.id, req.chat_id, e
                );
                return MultiDeliveryOutcome {
                    complete: false,
                    first_message_id: None,
                };
            }
        }
    } else {
        None
    };

    let mut telegraph_page = if let Some(publisher) = telegraph_publisher {
        let title = pixiv_telegraph_title(req.illust);
        match publish_images_to_telegraph(publisher, req.rewrite_config, &title, &downloaded_files)
            .await
        {
            Ok(page) => Some(page),
            Err(e) => {
                warn!(
                    "Failed to publish Pixiv illust {} to Telegraph for chat {}: {:#}",
                    req.illust.id, req.chat_id, e
                );
                if let Some(archive) = archive {
                    if let Err(close_err) = archive.close() {
                        warn!(
                            "Failed to remove temporary ZIP for Pixiv illust {}: {:#}",
                            req.illust.id, close_err
                        );
                    }
                }
                return MultiDeliveryOutcome {
                    complete: false,
                    first_message_id: None,
                };
            }
        }
    } else {
        None
    };

    let mut first_message_id: Option<i32> = None;
    let mut sent_any = false;
    let mut all_succeeded = true;

    for &surface in req.modes {
        match surface {
            MultiDelivery::Album => {
                let preview_urls = req.illust.get_all_image_urls_with_size(req.preview_size);
                let silent = first_message_id.is_some();
                let result = notifier
                    .notify_with_images(
                        req.chat_id,
                        &preview_urls,
                        Some(req.caption),
                        req.has_spoiler,
                        req.download_config,
                        None,
                        silent,
                    )
                    .await;
                if first_message_id.is_none() {
                    first_message_id = result.first_message_id;
                }
                if !result.succeeded_indices.is_empty() {
                    sent_any = true;
                }
                if !result.is_complete_success() {
                    warn!(
                        "Album delivery failed for Pixiv illust {} in chat {} ({}/{} failed)",
                        req.illust.id,
                        req.chat_id,
                        result.failed_indices.len(),
                        preview_urls.len()
                    );
                    all_succeeded = false;
                    continue;
                }
            }
            MultiDelivery::File => {
                let mut file_failed = false;
                for (idx, (path, filename)) in downloaded_files.iter().enumerate() {
                    let doc_caption = (idx == 0).then_some(req.caption);
                    let silent = first_message_id.is_some() || idx > 0;
                    match notifier
                        .send_document(req.chat_id, path, filename, doc_caption, silent)
                        .await
                    {
                        Ok(msg_id) => {
                            if first_message_id.is_none() {
                                first_message_id = Some(msg_id);
                            }
                            sent_any = true;
                        }
                        Err(e) => {
                            warn!(
                                "File delivery failed on page {}/{} ('{}') for Pixiv illust {} in chat {}: {:#}",
                                idx + 1,
                                downloaded_files.len(),
                                filename,
                                req.illust.id,
                                req.chat_id,
                                e
                            );
                            file_failed = true;
                            break;
                        }
                    }
                }
                if file_failed {
                    all_succeeded = false;
                    continue;
                }
            }
            MultiDelivery::Zip => {
                let archive = archive
                    .as_ref()
                    .expect("ZIP archive prepared for Zip surface");
                let zip_filename = format!("{filename_base}.zip");
                let silent = first_message_id.is_some();
                match notifier
                    .send_document(
                        req.chat_id,
                        archive.path(),
                        &zip_filename,
                        Some(req.caption),
                        silent,
                    )
                    .await
                {
                    Ok(msg_id) => {
                        if first_message_id.is_none() {
                            first_message_id = Some(msg_id);
                        }
                        sent_any = true;
                    }
                    Err(e) => {
                        warn!(
                            "ZIP delivery failed for Pixiv illust {} in chat {}: {:#}",
                            req.illust.id, req.chat_id, e
                        );
                        all_succeeded = false;
                        continue;
                    }
                }
            }
            MultiDelivery::Telegraph => {
                let Some(page) = telegraph_page.take() else {
                    continue;
                };
                let link_text = format!(
                    "{}\n\n📖 [Telegraph 在线阅读]({})",
                    req.caption,
                    teloxide::utils::markdown::escape_link_url(&page.first_page_url),
                );
                let silent = first_message_id.is_some();
                match notifier.send_text(req.chat_id, &link_text, silent).await {
                    Ok(msg_id) => {
                        if first_message_id.is_none() {
                            first_message_id = Some(msg_id);
                        }
                        sent_any = true;
                        enqueue_rewrite_if_needed(repo, page.rewrite_data, req.rewrite_config)
                            .await;
                    }
                    Err(e) => {
                        warn!(
                            "Telegraph link delivery failed for Pixiv illust {} in chat {}: {:#}",
                            req.illust.id, req.chat_id, e
                        );
                        all_succeeded = false;
                        continue;
                    }
                }
            }
        }
    }

    if let Some(archive) = archive {
        if let Err(e) = archive.close() {
            warn!(
                "Failed to remove temporary ZIP for Pixiv illust {}: {:#}",
                req.illust.id, e
            );
        }
    }

    if sent_any && !all_succeeded {
        warn!(
            "Pixiv illust {} for chat {} had partial surface failures after sending at least one surface; marking done to avoid duplicating sent surfaces",
            req.illust.id, req.chat_id
        );
    }

    MultiDeliveryOutcome {
        complete: sent_any,
        first_message_id,
    }
}

fn image_ext_from_url<'a>(url: &'a str, fallback: &'a str) -> &'a str {
    url.rsplit('/')
        .next()
        .and_then(|seg| seg.split('?').next())
        .and_then(|seg| seg.rsplit_once('.').map(|(_, ext)| ext))
        .filter(|ext| {
            !ext.is_empty() && ext.len() <= 5 && ext.chars().all(|c| c.is_ascii_alphanumeric())
        })
        .unwrap_or(fallback)
}

/// Deliver a single static image according to `single_modes` (`photo`, `file`, or both in order).
///
/// Returns the Telegram message ID of the first mode that succeeded, or `None` if all failed.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn deliver_single_static_image(
    notifier: &Notifier,
    chat_id: ChatId,
    photo_urls: &[&str],
    file_urls: &[&str],
    filename_base: &str,
    caption: &str,
    has_spoiler: bool,
    download_config: &DownloadButtonConfig,
    single_modes: &[SingleDelivery],
) -> Option<i32> {
    let mut first_message_id: Option<i32> = None;

    for &mode in single_modes {
        let mode_caption = first_message_id.is_none().then_some(caption);
        let silent = first_message_id.is_some();

        match mode {
            SingleDelivery::Photo => {
                let mut sent_msg_id = None;
                for &url in photo_urls {
                    let result = notifier
                        .notify_with_images(
                            chat_id,
                            &[url.to_owned()],
                            mode_caption,
                            has_spoiler,
                            download_config,
                            None,
                            silent,
                        )
                        .await;
                    if result.is_complete_success() {
                        sent_msg_id = result.first_message_id;
                        break;
                    }
                }
                if let Some(msg_id) = sent_msg_id {
                    if first_message_id.is_none() {
                        first_message_id = Some(msg_id);
                    }
                } else {
                    warn!(
                        "Photo delivery failed for '{}' in chat {}",
                        filename_base, chat_id
                    );
                }
            }
            SingleDelivery::File => {
                let mut sent_msg_id = None;
                for &url in file_urls {
                    let ext = image_ext_from_url(url, "jpg");
                    let filename = format!("{filename_base}.{ext}");
                    match notifier
                        .notify_with_document_url(chat_id, url, &filename, mode_caption, silent)
                        .await
                    {
                        Ok(msg_id) => {
                            sent_msg_id = Some(msg_id);
                            break;
                        }
                        Err(e) => {
                            warn!(
                                "Document delivery failed for '{}' ({}) in chat {}: {:#}",
                                filename_base, url, chat_id, e
                            );
                        }
                    }
                }
                if let Some(msg_id) = sent_msg_id {
                    if first_message_id.is_none() {
                        first_message_id = Some(msg_id);
                    }
                }
            }
        }
    }

    first_message_id
}

/// Send a work with per-chat deduplication and batch checkpoints.
pub async fn process_illust_push(
    repo: &Repo,
    notifier: &Notifier,
    pixiv: &PixivClient,
    chat: &chats::Model,
    illust: &Illust,
    subscription: &subscriptions::Model,
    delivery: &PixivDeliveryContext<'_>,
) -> Result<PushResult> {
    let _guard = repo.lock_pixiv_push(chat.id).await;
    let progress = repo.begin_pixiv_push(chat.id, illust).await?;
    if progress.done {
        info!(
            "Skipping previously pushed illust {} for chat {}",
            illust.id, chat.id
        );
        return Ok(PushResult::Success {
            illust_id: illust.id,
        });
    }
    let published_at = chrono::DateTime::parse_from_rfc3339(&illust.create_date)?.timestamp();
    let mut sent_pages = progress.sent_pages;
    sent_pages.sort_unstable();
    sent_pages.dedup();

    // For ugoira works, delegate to the specialized handler
    if illust.is_ugoira() {
        let result = process_ugoira_push(notifier, pixiv, chat, illust).await?;
        if result.is_complete_failure() {
            return Ok(PushResult::Failure {
                illust_id: illust.id,
            });
        }
        let message_id = result
            .first_message_id
            .context("Missing acknowledged animation message ID")?;
        repo.save_pixiv_push_progress(
            chat.id,
            illust.id,
            published_at,
            &[],
            true,
            Some((subscription.id, message_id)),
        )
        .await?;
        return Ok(PushResult::Success {
            illust_id: illust.id,
        });
    }

    let chat_id = ChatId(chat.id);
    let effective_image_size = subscription
        .delivery
        .effective_image_size(delivery.default_image_size)
        .to_pixiv_image_size();
    let all_urls = illust.get_all_image_urls_with_size(effective_image_size);
    let total_pages = all_urls.len();
    anyhow::ensure!(total_pages > 0, "Illustration has no pages");

    let has_spoiler = sensitive::should_blur(chat, illust);
    let download_config = DownloadButtonConfig::for_pixiv_chat(illust.id, chat);

    if total_pages == 1 {
        if sent_pages.contains(&0) {
            repo.save_pixiv_push_progress(chat.id, illust.id, published_at, &[], true, None)
                .await?;
            return Ok(PushResult::Success {
                illust_id: illust.id,
            });
        }
        let original_url = illust
            .get_all_image_urls()
            .into_iter()
            .next()
            .unwrap_or_else(|| all_urls[0].clone());
        let caption_text = caption::build_illust_caption(illust);
        let filename_base = pixiv_filename_base(illust);
        let single_modes = subscription
            .delivery
            .effective_single(delivery.default_single);
        let Some(message_id) = deliver_single_static_image(
            notifier,
            chat_id,
            &[all_urls[0].as_str()],
            &[original_url.as_str()],
            &filename_base,
            &caption_text,
            has_spoiler,
            &download_config,
            single_modes,
        )
        .await
        else {
            return Ok(PushResult::Failure {
                illust_id: illust.id,
            });
        };
        repo.save_pixiv_push_progress(
            chat.id,
            illust.id,
            published_at,
            &[0],
            true,
            Some((subscription.id, message_id)),
        )
        .await?;
        return Ok(PushResult::Success {
            illust_id: illust.id,
        });
    }

    let effective_multi = dedup_preserving_order(
        subscription
            .delivery
            .effective_multi(delivery.default_multi),
    );
    if effective_multi != [MultiDelivery::Album] {
        let caption_text = caption::build_illust_caption(illust);
        let outcome = deliver_pixiv_multi_static_images(
            repo,
            notifier,
            &MultiImageDelivery {
                chat_id,
                illust,
                caption: &caption_text,
                has_spoiler,
                download_config: &download_config,
                preview_size: effective_image_size,
                modes: &effective_multi,
                telegraph: delivery.telegraph,
                rewrite_config: delivery.rewrite_config,
            },
        )
        .await;
        if !outcome.complete {
            return Ok(PushResult::Failure {
                illust_id: illust.id,
            });
        }
        repo.save_pixiv_push_progress(
            chat.id,
            illust.id,
            published_at,
            &[],
            true,
            outcome.first_message_id.map(|id| (subscription.id, id)),
        )
        .await?;
        return Ok(PushResult::Success {
            illust_id: illust.id,
        });
    }

    // Send one original page group at a time and commit its acknowledgement
    // before starting another. Keep the chat lock for the entire work.
    for batch_start in (0..total_pages).step_by(caption::MAX_PER_GROUP) {
        let batch_end = (batch_start + caption::MAX_PER_GROUP).min(total_pages);
        let attempted: Vec<_> = (batch_start..batch_end)
            .filter(|page| !sent_pages.contains(page))
            .collect();
        if attempted.is_empty() {
            continue;
        }
        let urls: Vec<_> = attempted
            .iter()
            .map(|&page| all_urls[page].clone())
            .collect();
        let caption = if sent_pages.is_empty() {
            caption::build_illust_caption(illust)
        } else {
            caption::build_continuation_caption(illust, sent_pages.len(), total_pages)
        };
        let result = notifier
            .notify_with_images(
                chat_id,
                &urls,
                Some(&caption),
                has_spoiler,
                &download_config,
                Some(ContinuationNumbering::new(
                    batch_start / caption::MAX_PER_GROUP + 1,
                    total_pages.div_ceil(caption::MAX_PER_GROUP),
                )),
                false,
            )
            .await;
        if !result.succeeded_indices.is_empty() {
            sent_pages.extend(
                result
                    .succeeded_indices
                    .iter()
                    .map(|&index| attempted[index]),
            );
            sent_pages.sort_unstable();
            let message_id = result
                .first_message_id
                .context("Missing acknowledged batch message ID")?;
            let done = (0..total_pages).all(|page| sent_pages.contains(&page));
            repo.save_pixiv_push_progress(
                chat.id,
                illust.id,
                published_at,
                &sent_pages,
                done,
                Some((subscription.id, message_id)),
            )
            .await?;
            if done {
                return Ok(PushResult::Success {
                    illust_id: illust.id,
                });
            }
        }
        if !result.is_complete_success() {
            return Ok(if sent_pages.is_empty() {
                PushResult::Failure {
                    illust_id: illust.id,
                }
            } else {
                PushResult::Partial {
                    illust_id: illust.id,
                    sent_pages,
                    total_pages,
                }
            });
        }
    }
    // Imported author state may already contain every page.
    repo.save_pixiv_push_progress(chat.id, illust.id, published_at, &[], true, None)
        .await?;
    Ok(PushResult::Success {
        illust_id: illust.id,
    })
}

/// Push a ugoira (animated) illust as an MP4 animation
async fn process_ugoira_push(
    notifier: &Notifier,
    pixiv: &PixivClient,
    chat: &chats::Model,
    illust: &Illust,
) -> Result<BatchSendResult> {
    let chat_id = ChatId(chat.id);

    // Fetch ugoira metadata (ZIP URL + frame delays)
    let metadata = pixiv
        .get_ugoira_metadata(illust.id)
        .await
        .context("Failed to fetch ugoira metadata")?;

    // Prepare caption (same format as regular illusts, with 🎞️ indicator)
    let caption = caption::build_ugoira_caption(illust);

    // Check spoiler setting
    let has_spoiler = sensitive::should_blur(chat, illust);

    // Build download button config
    let download_config = DownloadButtonConfig::for_pixiv_chat(illust.id, chat);

    // Send ugoira as MP4 animation
    Ok(notifier
        .notify_ugoira(
            chat_id,
            &metadata.zip_urls.medium,
            metadata.frames,
            Some(&caption),
            has_spoiler,
            &download_config,
        )
        .await)
}
