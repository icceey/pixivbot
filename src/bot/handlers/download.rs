//! Download handler - downloads and sends Pixiv artwork as files
//!
//! Supports:
//! - /download <url|id>
//! - /download (as reply to bot message)

use crate::bot::link_handler::{
    parse_booru_post_links, parse_pixiv_links, BooruPostRef, PixivLink,
};
use crate::bot::notifier::ThrottledBot;
use crate::bot::BotHandler;
use crate::db::repo::eh_gallery_jobs::EhGalleryVariant;
use anyhow::{Context, Result};
use chrono::Local;
use regex::Regex;
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use teloxide::prelude::*;
use teloxide::types::{ChatAction, InputFile, MessageEntityKind, ParseMode};
use teloxide::utils::markdown;
use tokio::time::{sleep, Duration};
use tracing::{error, info, warn};

/// Page number prefix for multi-page artworks in filenames
const PAGE_PREFIX: &str = "p";

static EH_GALLERY_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"https?://(?:e-|ex)hentai\.org/g/(\d+)/([A-Za-z0-9_-]+)/?")
        .expect("valid EH gallery regex")
});

/// Extracted text/caption and entity URLs from a replied-to Telegram message.
pub(in crate::bot::handlers) struct ReplyContent {
    /// Visible message text or caption with resolved `TextLink` and `Url` spans replaced by spaces.
    pub text_without_links: String,
    /// Parsed URLs from `TextLink` and `Url` entities in appearance order.
    pub entity_urls: Vec<url::Url>,
}

impl ReplyContent {
    pub(in crate::bot::handlers) fn from_reply(msg: &Message) -> Option<Self> {
        let reply = msg.reply_to_message()?;
        let (raw_text, entities) = if let Some(text) = reply.text() {
            (text, reply.parse_entities())
        } else if let Some(caption) = reply.caption() {
            (caption, reply.parse_caption_entities())
        } else {
            return None;
        };

        let mut text_without_links = raw_text.to_owned();
        let mut entity_urls = Vec::new();
        for entity in entities.into_iter().flatten() {
            let url = match entity.kind() {
                MessageEntityKind::TextLink { url } => Some(url.clone()),
                MessageEntityKind::Url => {
                    let visible = entity.text();
                    url::Url::parse(visible)
                        .or_else(|_| url::Url::parse(&format!("https://{visible}")))
                        .ok()
                }
                _ => None,
            };
            if let Some(url) = url {
                entity_urls.push(url);
                let range = entity.range();
                // A link label is not another URL or bare ID. Keep byte offsets for later entities.
                if text_without_links.get(range.clone()).is_some() {
                    text_without_links.replace_range(range.clone(), &" ".repeat(range.len()));
                }
            }
        }

        Some(Self {
            text_without_links,
            entity_urls,
        })
    }

    pub(in crate::bot::handlers) fn texts(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.text_without_links.as_str())
            .chain(self.entity_urls.iter().map(url::Url::as_str))
    }
}

pub(in crate::bot::handlers) fn extract_eh_galleries_from_reply(
    msg: &Message,
) -> Vec<(u64, String)> {
    let Some(reply) = ReplyContent::from_reply(msg) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut galleries = Vec::new();
    for text in reply.texts() {
        for gallery in extract_eh_galleries_from_text(text) {
            if seen.insert(gallery.clone()) {
                galleries.push(gallery);
            }
        }
    }
    galleries
}

impl BotHandler {
    /// Handle /download command
    ///
    /// Priority: Command arguments > Reply message
    /// - Parse arguments for URLs/IDs
    /// - If reply, parse message entities (TextLink and Url) for hidden links
    /// - Deduplicate IDs
    /// - Download images and send as files (single or ZIP)
    pub async fn handle_download(
        &self,
        bot: ThrottledBot,
        msg: Message,
        chat_id: ChatId,
        args: String,
    ) -> ResponseResult<()> {
        if self
            .try_collection_export(&bot, &msg, chat_id, &args, false)
            .await?
        {
            return Ok(());
        }

        info!("Processing /download command from chat {}", chat_id);

        let (illust_ids, booru_refs) = self.extract_targets(&msg, &args);

        // Check for e-hentai/exhentai gallery links
        let eh_galleries = self.extract_eh_galleries(&msg, &args);

        let has_other_download_targets = !illust_ids.is_empty()
            || !booru_refs.is_empty()
            || args_have_bare_pixiv_ids_outside_eh_urls(&args);
        let eh_decision = classify_eh_download_input(&eh_galleries, has_other_download_targets);
        match &eh_decision {
            EhDownloadInput::Multiple => {
                bot.send_message(
                    chat_id,
                    "❌ 一次只能处理一个 E-Hentai 链接，请使用 /edl <url>。",
                )
                .await?;
                return Ok(());
            }
            EhDownloadInput::Mixed => {
                bot.send_message(
                    chat_id,
                    "❌ 请不要把 E-Hentai 链接和 Pixiv/Booru 链接混在同一次 /download 中；E-Hentai 请使用 /edl <url>。",
                )
                .await?;
                return Ok(());
            }
            EhDownloadInput::None | EhDownloadInput::Single(_, _) => {}
        }

        if illust_ids.is_empty() && booru_refs.is_empty() && eh_galleries.is_empty() {
            bot.send_message(
                chat_id,
                "❌ 请提供作品 ID、作品链接或一个集合链接，或回复包含链接的消息\n\n例如：\n\
                 • `/download 123456789`\n\
                 • `/download https://www.pixiv.net/artworks/123456789`\n\
                 • `/download https://e-hentai.org/g/12345/token/`\n\
                 • `/download https://yande.re/post/show/123456`（需先在配置中启用）\n\
                 • 下载集合 ZIP 时，每次只发一个链接。例如，下载作者作品：`/download https://www.pixiv.net/users/123456`\n\
                 • 每个 ZIP 最多包含 50 张静态图片。要继续下载，由发起人在原聊天点击「下载下一组」。\n\
                 • 仅 Pixiv 日期榜可限制总张数（1 到 100，默认 100）。例如，最多下载 80 张：`/download https://www.pixiv.net/ranking.php?mode=daily&date=20260101 limit=80`\n\
                 • 回复包含链接的消息并使用 `/download`",
            )
            .parse_mode(ParseMode::MarkdownV2)
            .await?;
            return Ok(());
        }

        // Handle eh gallery download via the download queue
        if let EhDownloadInput::Single(gid, token) = eh_decision {
            if let Some(eh_client) = &self.eh_client {
                if !self.eh_config.send_archive {
                    let hint = if self.has_telegraph {
                        "❌ 当前未启用 E-Hentai ZIP 投递，请使用 /telegraph 或 /edl <url> telegraph=on。"
                    } else {
                        "❌ 当前未启用 E-Hentai ZIP 投递，且未配置 Telegraph；配置 Telegraph 后可使用 /telegraph 或 /edl <url> telegraph=on。"
                    };
                    bot.send_message(chat_id, hint).await?;
                    return Ok(());
                }
                let metadata = eh_client.get_metadata(&[(gid, &token)]).await;
                let title = match &metadata {
                    Ok(m) if !m.is_empty() => m[0].title.clone(),
                    _ => format!("gallery_{}", gid),
                };
                let fingerprint = metadata
                    .as_ref()
                    .ok()
                    .and_then(|galleries| galleries.first())
                    .map(|gallery| gallery.source_fingerprint());
                let variant = EhGalleryVariant::for_request(
                    eh_client.is_logged_in(),
                    crate::db::repo::eh_download_queue::SOURCE_DIRECT,
                    self.eh_config.as_ref(),
                );
                match self
                    .repo
                    .enqueue_eh_download(
                        chat_id.0,
                        gid as i64,
                        &token,
                        &title,
                        false,
                        crate::db::repo::eh_download_queue::SOURCE_DIRECT,
                        &variant,
                        fingerprint.as_deref(),
                        self.eh_config.send_archive,
                    )
                    .await
                {
                    Ok(Some(_)) => {
                        bot.send_message(chat_id, "⏳ 已加入 E-Hentai 下载队列")
                            .await?;
                    }
                    Ok(None) => {
                        error!("Direct EH enqueue from /download returned no delivery");
                        bot.send_message(chat_id, "❌ 加入 E-Hentai 下载队列失败")
                            .await?;
                    }
                    Err(e) => {
                        error!("Failed to enqueue eh download from /download: {:#}", e);
                        bot.send_message(chat_id, "❌ 加入 E-Hentai 下载队列失败")
                            .await?;
                    }
                }
                return Ok(());
            }
        }

        info!(
            "Found {} pixiv ids and {} booru refs to download",
            illust_ids.len(),
            booru_refs.len()
        );

        let bot_clone = bot.clone();
        let action_task = tokio::spawn(async move {
            loop {
                if bot_clone
                    .send_chat_action(chat_id, ChatAction::UploadDocument)
                    .await
                    .is_err()
                {
                    break;
                }
                sleep(Duration::from_secs(4)).await;
            }
        });

        let mut result: ResponseResult<()> = Ok(());
        if !illust_ids.is_empty() {
            result = self
                .process_downloads(bot.clone(), chat_id, illust_ids)
                .await;
        }
        if result.is_ok() && !booru_refs.is_empty() {
            result = self
                .process_booru_downloads(bot.clone(), chat_id, booru_refs)
                .await;
        }

        action_task.abort();

        result
    }

    fn extract_targets(&self, msg: &Message, args: &str) -> (Vec<u64>, Vec<BooruPostRef>) {
        let mut ids = HashSet::new();
        let mut booru_seen: HashSet<(String, u64)> = HashSet::new();
        let mut booru_refs: Vec<BooruPostRef> = Vec::new();

        let absorb = |text: &str,
                      ids: &mut HashSet<u64>,
                      booru_seen: &mut HashSet<(String, u64)>,
                      booru_refs: &mut Vec<BooruPostRef>| {
            for link in parse_pixiv_links(text) {
                if let PixivLink::Illust(id) = link {
                    ids.insert(id);
                }
            }
            for r in parse_booru_post_links(text, &self.booru_registry) {
                if booru_seen.insert((r.site_name.clone(), r.post_id)) {
                    booru_refs.push(r);
                }
            }
        };

        let trimmed = args.trim();
        if !trimmed.is_empty() {
            if let Ok(id) = trimmed.parse::<u64>() {
                ids.insert(id);
            } else {
                absorb(trimmed, &mut ids, &mut booru_seen, &mut booru_refs);
            }
        } else if let Some(reply) = ReplyContent::from_reply(msg) {
            for text in reply.texts() {
                absorb(text, &mut ids, &mut booru_seen, &mut booru_refs);
            }
        }

        (ids.into_iter().collect(), booru_refs)
    }

    /// Extract all e-hentai/exhentai gallery URLs from args or replied message.
    /// Priority: command args > reply message (same precedence as extract_targets).
    fn extract_eh_galleries(&self, msg: &Message, args: &str) -> Vec<(u64, String)> {
        if self.eh_client.is_none() {
            return Vec::new();
        }

        if !args.trim().is_empty() {
            extract_eh_galleries_from_text(args)
        } else {
            extract_eh_galleries_from_reply(msg)
        }
    }

    /// Process downloads for multiple illusts
    async fn process_downloads(
        &self,
        bot: ThrottledBot,
        chat_id: ChatId,
        illust_ids: Vec<u64>,
    ) -> ResponseResult<()> {
        let mut failed_ids = Vec::new();
        let mut all_files: Vec<(PathBuf, String)> = Vec::new(); // (path, sanitized_filename)
        let mut work_info: Vec<(String, String)> = Vec::new(); // (title, artist)

        // Download all illusts
        for illust_id in &illust_ids {
            match self.download_illust(*illust_id).await {
                Ok((files, title, artist)) => {
                    all_files.extend(files);
                    work_info.push((title, artist));
                }
                Err(e) => {
                    error!("Failed to download illust {}: {:#}", illust_id, e);
                    failed_ids.push(*illust_id);
                }
            }
        }

        if all_files.is_empty() {
            bot.send_message(chat_id, "❌ 所有作品下载失败").await?;
            return Ok(());
        }

        // Build caption with work info and errors
        let caption = self.build_download_caption(&work_info, &failed_ids);

        // Send files based on threshold
        let threshold = self.download_original_threshold as usize;
        if all_files.len() <= threshold {
            // Within threshold - send each file separately
            for (idx, (path, filename)) in all_files.iter().enumerate() {
                // Only show caption on first file
                let cap = if idx == 0 { caption.as_str() } else { "" };
                if let Err(e) = self.send_document(&bot, chat_id, path, filename, cap).await {
                    error!("Failed to send document {}: {:#}", filename, e);
                    let _ = bot.send_message(chat_id, "❌ 发送文件失败").await;
                    break;
                }
                // Rate limiting is now handled by the Throttle adaptor
            }
        } else {
            // Exceeds threshold - create ZIP and send
            match self.create_zip_file(&all_files).await {
                Ok(zip_path) => {
                    let zip_filename =
                        format!("pixiv_{}_works.zip", Local::now().format("%Y%m%d_%H%M%S"));
                    if let Err(e) = self
                        .send_document(&bot, chat_id, &zip_path, &zip_filename, &caption)
                        .await
                    {
                        error!("Failed to send document: {:#}", e);
                        bot.send_message(chat_id, "❌ 发送文件失败").await?;
                    }

                    // Clean up temp ZIP file
                    if let Err(e) = tokio::fs::remove_file(&zip_path).await {
                        warn!("Failed to remove temp ZIP file: {:#}", e);
                    }
                }
                Err(e) => {
                    error!("Failed to create ZIP file: {:#}", e);
                    bot.send_message(chat_id, "❌ 创建压缩文件失败").await?;
                }
            }
        }

        Ok(())
    }

    /// Download a single illust and return file paths with metadata
    async fn download_illust(
        &self,
        illust_id: u64,
    ) -> Result<(Vec<(PathBuf, String)>, String, String)> {
        info!("Downloading illust {}", illust_id);

        // Get illust details
        let illust = self
            .pixiv_client
            .get_illust_detail(illust_id)
            .await
            .context("Failed to fetch illust details")?;

        // For ugoira works, download as MP4 instead of static images
        if illust.is_ugoira() {
            #[cfg(feature = "ffmpeg-codec")]
            {
                let metadata = self
                    .pixiv_client
                    .get_ugoira_metadata(illust_id)
                    .await
                    .context("Failed to fetch ugoira metadata")?;

                let title = illust.title.clone();
                let artist = illust.user.name.clone();
                let downloader = self.notifier.get_downloader();

                let mp4_path = downloader
                    .download_ugoira_mp4(&metadata.zip_urls.medium, metadata.frames)
                    .await
                    .context("Failed to download ugoira MP4")?;

                let sanitized_title = sanitize_filename(&title);
                let filename = format!("{}_{}.mp4", sanitized_title, illust_id);

                return Ok((vec![(mp4_path, filename)], title, artist));
            }

            #[cfg(not(feature = "ffmpeg-codec"))]
            {
                anyhow::bail!(
                    "Ugoira MP4 download requires the ffmpeg-codec feature, \
                     which is not enabled in this build"
                );
            }
        }

        let title = illust.title.clone();
        let artist = illust.user.name.clone();
        let urls = illust.get_all_image_urls();

        // Download all pages
        let downloader = &self.notifier.get_downloader();
        let mut files = Vec::new();

        for (page_idx, url) in urls.iter().enumerate() {
            match downloader.download(url).await {
                Ok(local_path) => {
                    // Extract extension from URL
                    let ext = url
                        .rsplit('.')
                        .next()
                        .and_then(|s| s.split('?').next())
                        .unwrap_or("jpg");

                    // Create sanitized filename
                    let sanitized_title = sanitize_filename(&title);
                    let filename = if urls.len() > 1 {
                        format!(
                            "{}_{}_{}{}.{}",
                            sanitized_title, illust_id, PAGE_PREFIX, page_idx, ext
                        )
                    } else {
                        format!("{}_{}.{}", sanitized_title, illust_id, ext)
                    };

                    files.push((local_path, filename));
                }
                Err(e) => {
                    warn!(
                        "Failed to download page {} of illust {}: {:#}",
                        page_idx, illust_id, e
                    );
                }
            }
        }

        if files.is_empty() {
            anyhow::bail!("All pages failed to download");
        }

        Ok((files, title, artist))
    }

    /// Create a ZIP file from multiple files
    pub(super) async fn create_zip_file(&self, files: &[(PathBuf, String)]) -> Result<PathBuf> {
        let temp_dir = std::env::temp_dir();
        let zip_filename = format!(
            "pixivbot_download_{}.zip",
            Local::now().format("%Y%m%d_%H%M%S%3f")
        );
        let zip_path = temp_dir.join(zip_filename);

        // Clone data needed for the blocking task
        let files_clone: Vec<(PathBuf, String)> = files.to_vec();
        let zip_path_clone = zip_path.clone();

        // Run synchronous ZIP operations in a blocking task
        tokio::task::spawn_blocking(move || {
            let zip_file =
                std::fs::File::create(&zip_path_clone).context("Failed to create ZIP file")?;
            let mut zip = zip::ZipWriter::new(zip_file);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);

            for (local_path, filename) in files_clone {
                zip.start_file(&filename, options)
                    .context("Failed to start ZIP file entry")?;
                let file_data = std::fs::read(&local_path)
                    .context(format!("Failed to read file {:?}", local_path))?;
                zip.write_all(&file_data)
                    .context("Failed to write to ZIP")?;
            }

            zip.finish().context("Failed to finalize ZIP")?;
            Ok::<PathBuf, anyhow::Error>(zip_path_clone)
        })
        .await
        .context("ZIP creation task panicked")?
    }

    /// Send a document file
    pub(super) async fn send_document(
        &self,
        bot: &ThrottledBot,
        chat_id: ChatId,
        path: &Path,
        filename: &str,
        caption: &str,
    ) -> Result<()> {
        let input_file = InputFile::file(path).file_name(filename.to_string());

        bot.send_document(chat_id, input_file)
            .caption(caption)
            .parse_mode(ParseMode::MarkdownV2)
            .await
            .context("Failed to send document")?;

        Ok(())
    }

    /// Build caption with work info and error report
    fn build_download_caption(&self, work_info: &[(String, String)], failed_ids: &[u64]) -> String {
        let mut caption = String::from("📥 *下载完成*\n\n");

        // Add work info
        if work_info.len() == 1 {
            let (title, artist) = &work_info[0];
            caption.push_str(&format!(
                "🎨 {}\nby *{}*\n",
                markdown::escape(title),
                markdown::escape(artist)
            ));
        } else if !work_info.is_empty() {
            caption.push_str(&format!("📦 包含 {} 个作品\n", work_info.len()));
        }

        // Add error report
        if !failed_ids.is_empty() {
            caption.push_str("\n⚠️ *部分作品下载失败*\n");
            for id in failed_ids {
                caption.push_str(&format!("• ID: `{}`\n", id));
            }
        }

        caption
    }

    /// Handle download callback from inline button
    ///
    /// Called when user clicks the "📥 下载" button on a pushed image.
    /// This method processes the download for a single illust ID.
    pub async fn handle_download_callback(
        &self,
        bot: ThrottledBot,
        chat_id: ChatId,
        illust_id: u64,
    ) -> ResponseResult<()> {
        info!(
            "Processing download callback for illust {} in chat {}",
            illust_id, chat_id
        );

        // Spawn background task to keep chat action alive
        let bot_clone = bot.clone();
        let action_task = tokio::spawn(async move {
            loop {
                if bot_clone
                    .send_chat_action(chat_id, ChatAction::UploadDocument)
                    .await
                    .is_err()
                {
                    break;
                }
                sleep(Duration::from_secs(4)).await;
            }
        });

        // Process download for single illust
        let result = self
            .process_downloads(bot.clone(), chat_id, vec![illust_id])
            .await;

        // Stop the chat action task
        action_task.abort();

        result
    }
}

/// Sanitize filename by replacing illegal filesystem characters with underscore
pub(crate) fn sanitize_filename(name: &str) -> String {
    name.replace(
        |c: char| {
            c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        },
        "_",
    )
}

/// Extract all E-Hentai/ExHentai gallery URLs from text, returning (gid, token) pairs.
/// Only accepts tokens with length >= 8, matching the validation in `parse_gallery_ref`.
fn extract_eh_galleries_from_text(text: &str) -> Vec<(u64, String)> {
    let mut seen = HashSet::new();
    EH_GALLERY_REGEX
        .captures_iter(text)
        .filter_map(|cap| {
            let gid = cap.get(1)?.as_str().parse::<u64>().ok()?;
            let token = cap.get(2)?.as_str().to_string();
            if token.len() < 8 {
                return None;
            }
            if !seen.insert((gid, token.clone())) {
                return None;
            }
            Some((gid, token))
        })
        .collect()
}

#[derive(Debug)]
enum EhDownloadInput {
    None,
    Single(u64, String),
    Multiple,
    Mixed,
}

fn classify_eh_download_input(
    eh_galleries: &[(u64, String)],
    has_pixiv_or_booru_targets: bool,
) -> EhDownloadInput {
    match (eh_galleries, has_pixiv_or_booru_targets) {
        ([], _) => EhDownloadInput::None,
        ([_], true) => EhDownloadInput::Mixed,
        ([(gid, token)], false) => EhDownloadInput::Single(*gid, token.clone()),
        (_, _) => EhDownloadInput::Multiple,
    }
}

fn args_have_bare_pixiv_ids_outside_eh_urls(args: &str) -> bool {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return false;
    }

    let without_eh = EH_GALLERY_REGEX.replace_all(trimmed, " ");
    without_eh
        .split_whitespace()
        .any(|token| token.chars().all(|c| c.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::EhentaiConfig;
    use crate::db::repo::tests_helpers::setup_test_db;
    use serde_json::{json, Value};
    use std::sync::Arc;
    use teloxide::adaptors::throttle::Limits;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn gallery_extraction_validates_tokens_and_deduplicates_complete_references() {
        for (input, expected) in [
            (
                "https://e-hentai.org/g/1/aaaaaaaaaa/ https://e-hentai.org/g/2/bbbbbbbbbb/",
                vec![(1, "aaaaaaaaaa"), (2, "bbbbbbbbbb")],
            ),
            ("https://e-hentai.org/g/1/abc/", vec![]),
            ("https://e-hentai.org/g/1/abcdefgh/", vec![(1, "abcdefgh")]),
            (
                "https://e-hentai.org/g/1/aaaaaaaaaa/ and https://e-hentai.org/g/1/aaaaaaaaaa/",
                vec![(1, "aaaaaaaaaa")],
            ),
            (
                "https://e-hentai.org/g/1/aaaaaaaaaa/ and https://e-hentai.org/g/1/bbbbbbbbbb/",
                vec![(1, "aaaaaaaaaa"), (1, "bbbbbbbbbb")],
            ),
            (
                "https://exhentai.org/g/99999/deadbeef00/",
                vec![(99999, "deadbeef00")],
            ),
        ] {
            let expected: Vec<_> = expected
                .into_iter()
                .map(|(gid, token)| (gid, token.to_string()))
                .collect();
            assert_eq!(extract_eh_galleries_from_text(input), expected, "{input}");
        }
    }

    #[tokio::test]
    async fn eh_reply_caption_text_link_is_extracted_and_skips_metadata_when_archive_disabled() {
        let caption = "📦 Test Gallery\n\n🔗 来源";
        let link_utf16_offset = caption[..caption.find("来源").unwrap()]
            .encode_utf16()
            .count();
        let msg: Message = serde_json::from_value(json!({
            "message_id": 2,
            "date": 1700000000,
            "chat": {"id": 42, "type": "private", "first_name": "User"},
            "from": {"id": 42, "is_bot": false, "first_name": "User"},
            "text": "/download",
            "reply_to_message": {
                "message_id": 1,
                "date": 1700000000,
                "chat": {"id": 42, "type": "private", "first_name": "User"},
                "from": {"id": 99, "is_bot": true, "first_name": "Bot"},
                "document": {"file_id": "doc", "file_unique_id": "uniq"},
                "caption": caption,
                "caption_entities": [{
                    "offset": link_utf16_offset,
                    "length": "来源".encode_utf16().count(),
                    "type": "text_link",
                    "url": "https://e-hentai.org/g/12345/abcdef1234"
                }]
            }
        }))
        .unwrap();

        assert_eq!(
            extract_eh_galleries_from_reply(&msg),
            vec![(12345, "abcdef1234".to_string())]
        );

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/botfake_token/SendMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": {
                    "message_id": 3,
                    "date": 1700000000,
                    "chat": {"id": 42, "type": "private"}
                }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/api.php"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;

        let bot = Bot::new("fake_token")
            .set_api_url(url::Url::parse(&server.uri()).unwrap())
            .throttle(Limits::default());
        let repo = Arc::new(setup_test_db().await.unwrap());
        let eh_client = Arc::new(
            eh_client::EhClient::new(
                &server.uri(),
                &format!("{}/api.php", server.uri()),
                eh_client::EhCookies::default(),
            )
            .unwrap(),
        );
        let eh_config = EhentaiConfig {
            send_archive: false,
            ..Default::default()
        };
        let handler =
            crate::bot::tests::test_handler(&bot, repo, None, Some(eh_client), eh_config, true);

        handler
            .handle_download(bot, msg, ChatId(42), String::new())
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        let text = body["text"].as_str().unwrap();
        assert!(
            text.contains("/telegraph") && text.contains("/edl <url> telegraph=on"),
            "{text}"
        );
    }
}
