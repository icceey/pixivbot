use super::download::sanitize_filename;
use super::export::{DirectDeliveryRequest, DownloadOutputs};
use crate::bot::link_handler::BooruPostRef;
use crate::bot::notifier::ThrottledBot;
use crate::bot::BotHandler;
use anyhow::{Context, Result};
use std::path::PathBuf;
use teloxide::prelude::*;
use teloxide::types::ChatAction;
use teloxide::utils::markdown;
use tokio::time::{sleep, Duration};
use tracing::{error, info, warn};

impl BotHandler {
    pub async fn handle_booru_download_callback(
        &self,
        bot: ThrottledBot,
        chat_id: ChatId,
        site_name: String,
        post_id: u64,
    ) -> ResponseResult<()> {
        info!(
            "Processing booru download callback {}#{} in chat {}",
            site_name, post_id, chat_id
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
            .process_booru_downloads(
                bot.clone(),
                chat_id,
                vec![BooruPostRef { site_name, post_id }],
                None,
            )
            .await;

        action_task.abort();
        result
    }

    pub(super) async fn process_booru_downloads(
        &self,
        bot: ThrottledBot,
        chat_id: ChatId,
        refs: Vec<BooruPostRef>,
        requested_outputs: Option<&DownloadOutputs>,
    ) -> ResponseResult<()> {
        if let Some(requested) = requested_outputs {
            if let Err(err) = requested.validate_for_static_count(refs.len()) {
                bot.send_message(chat_id, format!("❌ {err}")).await?;
                return Ok(());
            }
        }

        let mut static_files: Vec<(PathBuf, String)> = Vec::new();
        let mut non_static_files: Vec<(PathBuf, String)> = Vec::new();
        let mut titles: Vec<String> = Vec::new();
        let mut failed: Vec<String> = Vec::new();

        for r in &refs {
            match self.download_booru_post(&r.site_name, r.post_id).await {
                Ok((path, name, title)) => {
                    if is_static_image_filename(&name) {
                        static_files.push((path, name));
                    } else {
                        non_static_files.push((path, name));
                    }
                    titles.push(title);
                }
                Err(e) => {
                    error!(
                        "Failed to download booru post {}#{}: {:#}",
                        r.site_name, r.post_id, e
                    );
                    failed.push(format!("{}#{}", r.site_name, r.post_id));
                }
            }
        }

        if static_files.is_empty() && non_static_files.is_empty() {
            bot.send_message(chat_id, "❌ 下载失败").await?;
            return Ok(());
        }

        let caption_md = build_booru_caption(&titles, &failed);
        let total_files = static_files.len() + non_static_files.len();
        let zip_filename = format!(
            "booru_{}_files_{}.zip",
            total_files,
            chrono::Local::now().format("%Y%m%d_%H%M%S")
        );
        let telegraph_title = match titles.as_slice() {
            [single] => single.clone(),
            many => format!("Booru {} 个作品", many.len()),
        };
        let failed_plain =
            (!failed.is_empty()).then(|| format!("⚠️ 部分文件下载失败：{}", failed.join(", ")));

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

    async fn download_booru_post(
        &self,
        site_name: &str,
        post_id: u64,
    ) -> Result<(PathBuf, String, String)> {
        let site = self
            .booru_registry
            .get(site_name)
            .with_context(|| format!("booru site '{}' is not configured", site_name))?;

        let posts = site
            .client
            .get_posts(&format!("id:{}", post_id), 1, 1)
            .await
            .with_context(|| format!("fetch booru post {}#{}", site_name, post_id))?;

        let post = posts
            .into_iter()
            .next()
            .with_context(|| format!("post {}#{} not found", site_name, post_id))?;

        let urls = booru_post_image_urls(&post);
        if urls.is_empty() {
            anyhow::bail!("post {}#{} has no downloadable url", site_name, post_id);
        }

        let downloader = self.notifier.get_downloader();
        let mut downloaded = None;
        let mut last_error = None;
        for url in urls {
            match downloader.download(url).await {
                Ok(path) => {
                    downloaded = Some((path, url.to_string()));
                    break;
                }
                Err(e) => {
                    warn!("Failed to download booru image {}: {:#}", url, e);
                    last_error = Some(e);
                }
            }
        }

        let (path, url) = downloaded
            .ok_or_else(|| last_error.unwrap_or_else(|| anyhow::anyhow!("no downloadable url")))?;

        let ext = url
            .rsplit('/')
            .next()
            .and_then(|seg| seg.split('?').next())
            .and_then(|seg| seg.rsplit_once('.').map(|(_, e)| e))
            .filter(|e| !e.is_empty() && e.len() <= 5)
            .unwrap_or("bin")
            .to_string();

        let safe_site = sanitize_filename(site_name);
        let filename = format!("{}_{}.{}", safe_site, post_id, ext);
        let title = format!("{} #{}", site_name, post_id);
        Ok((path, filename, title))
    }
}

fn is_static_image_filename(filename: &str) -> bool {
    let lower = filename.to_ascii_lowercase();
    lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".png")
        || lower.ends_with(".gif")
        || lower.ends_with(".webp")
}

fn booru_post_image_urls(post: &booru_client::BooruPost) -> Vec<&str> {
    // Downloads prefer the original file; jpeg_url is the only fallback.
    // sample_url is a downscaled variant and preview_url is only a thumbnail.
    let mut urls = Vec::new();
    for url in [post.file_url.as_deref(), post.jpeg_url.as_deref()]
        .into_iter()
        .flatten()
    {
        if !urls.contains(&url) {
            urls.push(url);
        }
    }
    urls
}

fn build_booru_caption(titles: &[String], failed: &[String]) -> String {
    let mut s = String::from("📥 *下载完成*\n\n");
    if titles.len() == 1 {
        s.push_str(&format!("🖼 {}\n", markdown::escape(&titles[0])));
    } else if !titles.is_empty() {
        s.push_str(&format!("📦 包含 {} 个文件\n", titles.len()));
    }
    if !failed.is_empty() {
        s.push_str("\n⚠️ *部分文件下载失败*\n");
        for f in failed {
            s.push_str(&format!("• {}\n", markdown::code_inline(f)));
        }
    }
    s
}
