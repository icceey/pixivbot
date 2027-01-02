//! Download handler - downloads and delivers Pixiv artworks on demand
//!
//! Supports:
//! - /download <url|id> [out=...] [limit=N]
//! - /download [out=...] (as reply to a message containing links)

use super::export::{extract_download_outputs, DirectDeliveryRequest, DownloadOutputs};
use crate::bot::link_handler::{
    parse_booru_post_links, parse_pixiv_links, BooruPostRef, PixivLink,
};
use crate::bot::notifier::ThrottledBot;
use crate::bot::BotHandler;
use crate::pixiv::client::PixivClient;
use anyhow::{Context, Result};
use chrono::Local;
use pixiv_client::Illust;
use regex::Regex;
use std::collections::HashSet;
use std::io;
use std::path::PathBuf;
use std::sync::LazyLock;
use teloxide::prelude::*;
use teloxide::types::{ChatAction, MessageEntityKind, ParseMode};
use teloxide::utils::{html, markdown};
use tempfile::NamedTempFile;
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

fn extract_eh_galleries_from_reply(msg: &Message) -> Vec<(u64, String)> {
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

/// Extract all E-Hentai/ExHentai gallery URLs from args or replied message.
/// Priority: command args > reply message (same precedence as `extract_targets`).
pub(super) fn extract_eh_galleries_from_input(msg: &Message, args: &str) -> Vec<(u64, String)> {
    if !args.trim().is_empty() {
        extract_eh_galleries_from_text(args)
    } else {
        extract_eh_galleries_from_reply(msg)
    }
}

impl BotHandler {
    /// Handle `/download <link|ID> [out=...] [limit=N]` (and reply).
    pub async fn handle_download(
        &self,
        bot: ThrottledBot,
        msg: Message,
        chat_id: ChatId,
        args: String,
    ) -> ResponseResult<()> {
        let (remaining_args, outputs) = match extract_download_outputs(&args) {
            Ok(parsed) => parsed,
            Err(err) => {
                bot.send_message(
                    chat_id,
                    format!(
                        "❌ {}\n示例：<code>/download 123456789 out=file</code>",
                        html::escape(&err)
                    ),
                )
                .parse_mode(ParseMode::Html)
                .await?;
                return Ok(());
            }
        };

        if outputs
            .as_ref()
            .is_some_and(DownloadOutputs::contains_telegraph)
            && !self.has_telegraph()
        {
            bot.send_message(
                chat_id,
                "❌ Telegraph 未配置，无法使用 <code>out=tg</code>（请先配置 <code>[telegraph]</code>）",
            )
            .parse_mode(ParseMode::Html)
            .await?;
            return Ok(());
        }

        self.handle_export_request(bot, msg, chat_id, remaining_args, outputs.as_ref(), false)
            .await
    }

    pub(super) fn extract_targets(
        &self,
        msg: &Message,
        args: &str,
    ) -> (Vec<u64>, Vec<BooruPostRef>) {
        let mut id_seen = HashSet::new();
        let mut ids = Vec::new();
        let mut booru_seen: HashSet<(String, u64)> = HashSet::new();
        let mut booru_refs: Vec<BooruPostRef> = Vec::new();

        let absorb = |text: &str,
                      id_seen: &mut HashSet<u64>,
                      ids: &mut Vec<u64>,
                      booru_seen: &mut HashSet<(String, u64)>,
                      booru_refs: &mut Vec<BooruPostRef>| {
            for link in parse_pixiv_links(text) {
                if let PixivLink::Illust(id) = link {
                    if id_seen.insert(id) {
                        ids.push(id);
                    }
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
            for token in trimmed.split_whitespace() {
                if token.bytes().all(|b| b.is_ascii_digit()) {
                    if let Ok(id) = token.parse::<u64>() {
                        if id > 0 && id_seen.insert(id) {
                            ids.push(id);
                        }
                    }
                } else {
                    absorb(
                        token,
                        &mut id_seen,
                        &mut ids,
                        &mut booru_seen,
                        &mut booru_refs,
                    );
                }
            }
        } else if let Some(reply) = ReplyContent::from_reply(msg) {
            for text in reply.texts() {
                absorb(
                    text,
                    &mut id_seen,
                    &mut ids,
                    &mut booru_seen,
                    &mut booru_refs,
                );
            }
        }

        (ids, booru_refs)
    }

    /// Fetch details and deliver one or more Pixiv illusts.
    pub(super) async fn process_downloads(
        &self,
        bot: ThrottledBot,
        chat_id: ChatId,
        illust_ids: Vec<u64>,
        requested_outputs: Option<&DownloadOutputs>,
    ) -> ResponseResult<()> {
        let Some(pixiv_client) = &self.pixiv_client else {
            bot.send_message(chat_id, "Pixiv 功能未启用").await?;
            return Ok(());
        };

        let mut illusts = Vec::with_capacity(illust_ids.len());
        let mut failed_ids = Vec::new();
        for illust_id in illust_ids {
            info!("Fetching illust details {}", illust_id);
            match pixiv_client.get_illust_detail(illust_id).await {
                Ok(illust) => illusts.push(illust),
                Err(e) => {
                    error!("Failed to fetch illust {} details: {:#}", illust_id, e);
                    failed_ids.push(illust_id);
                }
            }
        }

        self.process_illust_downloads(
            bot,
            chat_id,
            pixiv_client,
            illusts,
            failed_ids,
            requested_outputs,
        )
        .await
    }

    /// Download and deliver already-fetched Pixiv `Illust` objects.
    pub(super) async fn process_illust_downloads(
        &self,
        bot: ThrottledBot,
        chat_id: ChatId,
        pixiv_client: &PixivClient,
        illusts: Vec<Illust>,
        mut failed_ids: Vec<u64>,
        requested_outputs: Option<&DownloadOutputs>,
    ) -> ResponseResult<()> {
        if illusts.is_empty() {
            bot.send_message(chat_id, "❌ 所有作品下载失败").await?;
            return Ok(());
        }

        let telegraph_only = requested_outputs.is_some_and(DownloadOutputs::is_telegraph_only);
        let expected_static_pages: usize = illusts
            .iter()
            .filter(|illust| !illust.is_ugoira())
            .map(|illust| illust.get_all_image_urls().len())
            .sum();
        let ugoira_count = illusts.iter().filter(|illust| illust.is_ugoira()).count();

        if telegraph_only && expected_static_pages == 0 && ugoira_count > 0 {
            let msg = if failed_ids.is_empty() {
                "❌ Telegraph 仅支持静态图片，不支持动图（Ugoira）。"
            } else {
                "❌ Telegraph 仅支持静态图片，不支持动图（Ugoira），且其他作品获取失败。"
            };
            bot.send_message(chat_id, msg).await?;
            return Ok(());
        }

        if expected_static_pages > 0 {
            if let Some(requested) = requested_outputs {
                if let Err(err) = requested.validate_for_static_count(expected_static_pages) {
                    bot.send_message(chat_id, format!("❌ {err}")).await?;
                    return Ok(());
                }
            }
        }

        let mut static_files: Vec<(PathBuf, String)> = Vec::new();
        let mut non_static_files: Vec<(PathBuf, String)> = Vec::new();
        let mut work_info: Vec<(String, String)> = Vec::new();

        for illust in illusts {
            let illust_id = illust.id;
            if illust.is_ugoira() {
                if telegraph_only {
                    continue;
                }
                match self.download_ugoira_illust(pixiv_client, &illust).await {
                    Ok((path, filename)) => {
                        non_static_files.push((path, filename));
                        work_info.push((illust.title, illust.user.name));
                    }
                    Err(e) => {
                        error!("Failed to download ugoira illust {}: {:#}", illust_id, e);
                        failed_ids.push(illust_id);
                    }
                }
            } else {
                match self.download_static_illust_pages(&illust).await {
                    Ok(files) => {
                        static_files.extend(files);
                        work_info.push((illust.title, illust.user.name));
                    }
                    Err(e) => {
                        error!("Failed to download illust {}: {:#}", illust_id, e);
                        failed_ids.push(illust_id);
                    }
                }
            }
        }

        if static_files.is_empty() && non_static_files.is_empty() {
            bot.send_message(chat_id, "❌ 所有作品下载失败").await?;
            return Ok(());
        }

        let caption_md = self.build_download_caption(&work_info, &failed_ids);
        let zip_filename = format!("pixiv_{}_works.zip", Local::now().format("%Y%m%d_%H%M%S"));
        let telegraph_title = build_pixiv_telegraph_title(&work_info);
        let failed_plain = (!failed_ids.is_empty()).then(|| {
            format!(
                "⚠️ 部分作品下载失败：{}",
                failed_ids
                    .iter()
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        });

        self.deliver_direct_downloads(
            &bot,
            chat_id,
            DirectDeliveryRequest {
                static_files: &static_files,
                non_static_files: &non_static_files,
                requested_outputs,
                caption_md: &caption_md,
                zip_filename: &zip_filename,
                telegraph_title: &telegraph_title,
                failed_plain: failed_plain.as_deref(),
            },
        )
        .await
    }

    async fn download_ugoira_illust(
        &self,
        pixiv_client: &PixivClient,
        illust: &Illust,
    ) -> Result<(PathBuf, String)> {
        #[cfg(feature = "ffmpeg-codec")]
        {
            let metadata = pixiv_client
                .get_ugoira_metadata(illust.id)
                .await
                .context("Failed to fetch ugoira metadata")?;

            let downloader = self.notifier.get_downloader();
            let mp4_path = downloader
                .download_ugoira_mp4(&metadata.zip_urls.medium, metadata.frames)
                .await
                .context("Failed to download ugoira MP4")?;

            let sanitized_title = sanitize_filename(&illust.title);
            let filename = format!("{}_{}.mp4", sanitized_title, illust.id);
            Ok((mp4_path, filename))
        }

        #[cfg(not(feature = "ffmpeg-codec"))]
        {
            let _ = (pixiv_client, illust);
            anyhow::bail!(
                "Ugoira MP4 download requires the ffmpeg-codec feature, \
                 which is not enabled in this build"
            );
        }
    }

    async fn download_static_illust_pages(
        &self,
        illust: &Illust,
    ) -> Result<Vec<(PathBuf, String)>> {
        let urls = illust.get_all_image_urls();
        let downloader = self.notifier.get_downloader();
        let sanitized_title = sanitize_filename(&illust.title);
        let mut files = Vec::new();

        for (page_idx, url) in urls.iter().enumerate() {
            match downloader.download(url).await {
                Ok(local_path) => {
                    let ext = url
                        .rsplit('.')
                        .next()
                        .and_then(|s| s.split('?').next())
                        .unwrap_or("jpg");

                    let filename = if urls.len() > 1 {
                        format!(
                            "{}_{}_{}{}.{}",
                            sanitized_title, illust.id, PAGE_PREFIX, page_idx, ext
                        )
                    } else {
                        format!("{}_{}.{}", sanitized_title, illust.id, ext)
                    };

                    files.push((local_path, filename));
                }
                Err(e) => {
                    warn!(
                        "Failed to download page {} of illust {}: {:#}",
                        page_idx, illust.id, e
                    );
                }
            }
        }

        if files.is_empty() {
            anyhow::bail!("All pages failed to download");
        }

        Ok(files)
    }

    /// Create a temporary ZIP archive from local files.
    pub(super) async fn create_zip_file(
        &self,
        files: &[(PathBuf, String)],
    ) -> Result<NamedTempFile> {
        let files_clone: Vec<(PathBuf, String)> = files.to_vec();

        tokio::task::spawn_blocking(move || {
            let mut archive = tempfile::Builder::new()
                .prefix("pixivbot_download_")
                .suffix(".zip")
                .tempfile()
                .context("Failed to create ZIP temporary file")?;
            {
                let mut zip = zip::ZipWriter::new(archive.as_file_mut());
                let options = zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated);

                for (local_path, filename) in files_clone {
                    zip.start_file(&filename, options)
                        .context("Failed to start ZIP file entry")?;
                    let mut source = std::fs::File::open(&local_path)
                        .with_context(|| format!("Failed to open file {:?}", local_path))?;
                    io::copy(&mut source, &mut zip).context("Failed to write to ZIP")?;
                }

                zip.finish().context("Failed to finalize ZIP")?;
            }
            Ok::<NamedTempFile, anyhow::Error>(archive)
        })
        .await
        .context("ZIP creation task panicked")?
    }

    /// Build caption with work info and error report
    fn build_download_caption(&self, work_info: &[(String, String)], failed_ids: &[u64]) -> String {
        let mut caption = String::from("📥 *下载完成*\n\n");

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

        if !failed_ids.is_empty() {
            caption.push_str("\n⚠️ *部分作品下载失败*\n");
            for id in failed_ids {
                caption.push_str(&format!("• ID: `{}`\n", id));
            }
        }

        caption
    }

    /// Handle download callback from inline button.
    pub async fn handle_download_callback(
        &self,
        bot: ThrottledBot,
        chat_id: ChatId,
        illust_id: u64,
    ) -> ResponseResult<()> {
        if self.pixiv_client.is_none() {
            bot.send_message(chat_id, "Pixiv 功能未启用").await?;
            return Ok(());
        }

        info!(
            "Processing download callback for illust {} in chat {}",
            illust_id, chat_id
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

        let result = self
            .process_downloads(bot.clone(), chat_id, vec![illust_id], None)
            .await;

        action_task.abort();

        result
    }
}

fn build_pixiv_telegraph_title(work_info: &[(String, String)]) -> String {
    match work_info {
        [(title, artist)] if artist.trim().is_empty() => title.clone(),
        [(title, artist)] => format!("{title} - {artist}"),
        many if !many.is_empty() => format!("Pixiv {} 个作品", many.len()),
        _ => "Pixiv 作品".to_string(),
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
/// Only accepts tokens with length >= 8.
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
pub(super) enum EhDownloadInput {
    None,
    Single(u64, String),
    Multiple,
    Mixed,
}

pub(super) fn classify_eh_download_input(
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

pub(super) fn args_have_bare_pixiv_ids_outside_eh_urls(args: &str) -> bool {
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
}
