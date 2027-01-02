//! Unified on-demand export helpers (`/telegraph`, `/download out=...`, direct EH & media delivery).

use super::download::{
    args_have_bare_pixiv_ids_outside_eh_urls, classify_eh_download_input,
    extract_eh_galleries_from_input, EhDownloadInput,
};
use super::subscription::looks_like_option_token;
use crate::bot::notifier::ThrottledBot;
use crate::bot::BotHandler;
use crate::config::delivery::dedup_preserving_order;
use crate::config::{MultiDelivery, SingleDelivery};
use crate::db::repo::eh_download_queue::SOURCE_DIRECT;
use crate::db::repo::eh_gallery_jobs::EhGalleryVariant;
use crate::db::types::EhDeliveryModes;
use crate::scheduler::{enqueue_rewrite_if_needed, publish_images_to_telegraph};
use std::path::PathBuf;
use teloxide::prelude::*;
use teloxide::types::{ChatAction, ParseMode};
use teloxide::utils::html;
use tokio::time::{sleep, Duration};
use tracing::{error, info, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum DownloadOutput {
    Photo,
    File,
    Album,
    Zip,
    Telegraph,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DownloadOutputs(Vec<DownloadOutput>);

impl DownloadOutputs {
    pub(super) fn telegraph_only() -> Self {
        Self(vec![DownloadOutput::Telegraph])
    }

    pub(super) fn parse_value(raw: &str) -> Result<Self, String> {
        if raw.is_empty() {
            return Err("out= 不能为空（可选：photo、file、album、zip、tg）".to_string());
        }

        let mut parsed = Vec::new();
        for item in raw.split(',') {
            if item.is_empty() {
                return Err(
                    "out= 包含空项，请使用逗号分隔有效值（可选：photo、file、album、zip、tg）"
                        .to_string(),
                );
            }
            let output = match item.to_ascii_lowercase().as_str() {
                "photo" => DownloadOutput::Photo,
                "file" => DownloadOutput::File,
                "album" => DownloadOutput::Album,
                "zip" => DownloadOutput::Zip,
                "tg" | "telegraph" => DownloadOutput::Telegraph,
                _ => {
                    return Err(format!(
                        "不支持的 out 参数值：{item}（可选：photo、file、album、zip、tg）"
                    ));
                }
            };
            parsed.push(output);
        }

        Ok(Self(dedup_preserving_order(parsed)))
    }

    pub(super) fn as_slice(&self) -> &[DownloadOutput] {
        &self.0
    }

    pub(super) fn contains_telegraph(&self) -> bool {
        self.0.contains(&DownloadOutput::Telegraph)
    }

    pub(super) fn is_telegraph_only(&self) -> bool {
        self.0.as_slice() == [DownloadOutput::Telegraph]
    }

    pub(super) fn to_collection_outputs(&self) -> Result<Vec<MultiDelivery>, &'static str> {
        let mut out = Vec::with_capacity(self.0.len());
        for &mode in &self.0 {
            match mode {
                DownloadOutput::Photo => {
                    return Err(
                        "集合链接不支持 out=photo，请改用 out=album（可选：zip、file、album、tg）",
                    );
                }
                DownloadOutput::Album => out.push(MultiDelivery::Album),
                DownloadOutput::File => out.push(MultiDelivery::File),
                DownloadOutput::Zip => out.push(MultiDelivery::Zip),
                DownloadOutput::Telegraph => out.push(MultiDelivery::Telegraph),
            }
        }
        Ok(dedup_preserving_order(out))
    }

    pub(super) fn validate_for_static_count(
        &self,
        static_count: usize,
    ) -> Result<&[DownloadOutput], &'static str> {
        if static_count == 1 {
            if self.0.contains(&DownloadOutput::Album) {
                return Err("单张图片不支持 out=album（单图可选：file、photo、zip、tg）");
            }
        } else if static_count >= 2 && self.0.contains(&DownloadOutput::Photo) {
            return Err(
                "多张图片不支持 out=photo，请改用 out=album（多图可选：zip、file、album、tg）",
            );
        }

        Ok(&self.0)
    }

    pub(super) fn resolve_for_eh_gallery(
        requested: Option<&Self>,
        filecount: u32,
    ) -> Result<EhDeliveryModes, &'static str> {
        let Some(requested) = requested else {
            return Ok(EhDeliveryModes::resolve_for_gallery(
                &[SingleDelivery::File],
                &[MultiDelivery::Zip],
                Some(filecount),
                false,
            ));
        };

        if filecount == 1 {
            if requested.0.contains(&DownloadOutput::Album) {
                return Err("单图画廊不支持 out=album（单图可选：file、photo、zip、tg）");
            }
            let mut single = Vec::new();
            let mut multi = Vec::new();
            for &mode in &requested.0 {
                match mode {
                    DownloadOutput::Photo => single.push(SingleDelivery::Photo),
                    DownloadOutput::File => single.push(SingleDelivery::File),
                    DownloadOutput::Zip => multi.push(MultiDelivery::Zip),
                    DownloadOutput::Telegraph => multi.push(MultiDelivery::Telegraph),
                    DownloadOutput::Album => unreachable!("validated above"),
                }
            }
            Ok(EhDeliveryModes { single, multi }.normalize())
        } else {
            if requested.0.contains(&DownloadOutput::Photo) {
                return Err(
                    "多图画廊不支持 out=photo，请改用 out=album（多图可选：zip、file、album、tg）",
                );
            }
            let multi = requested
                .0
                .iter()
                .map(|&mode| match mode {
                    DownloadOutput::Album => MultiDelivery::Album,
                    DownloadOutput::File => MultiDelivery::File,
                    DownloadOutput::Zip => MultiDelivery::Zip,
                    DownloadOutput::Telegraph => MultiDelivery::Telegraph,
                    DownloadOutput::Photo => unreachable!("validated above"),
                })
                .collect();
            Ok(EhDeliveryModes {
                single: Vec::new(),
                multi,
            }
            .normalize())
        }
    }
}

/// Extract an optional `out=<v1,v2,...>` token anywhere in command arguments,
/// returning `(remaining_args, parsed_outputs)`.
pub(super) fn extract_download_outputs(
    args: &str,
) -> Result<(String, Option<DownloadOutputs>), String> {
    let mut remaining = Vec::new();
    let mut parsed: Option<DownloadOutputs> = None;

    for token in args.split_whitespace() {
        if let Some((key, value)) = token.split_once('=') {
            if key.eq_ignore_ascii_case("out") {
                if parsed.is_some() {
                    return Err("out= 参数不能重复指定".to_string());
                }
                parsed = Some(DownloadOutputs::parse_value(value)?);
                continue;
            }
        }
        remaining.push(token);
    }

    Ok((remaining.join(" "), parsed))
}

pub(super) struct DirectDeliveryRequest<'a> {
    pub static_files: &'a [(PathBuf, String)],
    pub non_static_files: &'a [(PathBuf, String)],
    pub requested_outputs: Option<&'a DownloadOutputs>,
    pub caption_md: &'a str,
    pub zip_filename: &'a str,
    pub telegraph_title: &'a str,
    pub failed_plain: Option<&'a str>,
}

impl BotHandler {
    /// Handle `/telegraph <link|ID> [limit=N]` (and reply) as shorthand for `/download ... out=tg`.
    pub async fn handle_telegraph(
        &self,
        bot: ThrottledBot,
        msg: Message,
        chat_id: ChatId,
        args: String,
    ) -> ResponseResult<()> {
        if !self.has_telegraph() {
            bot.send_message(
                chat_id,
                "❌ Telegraph 未配置，请先配置 <code>[telegraph]</code> 后重试",
            )
            .parse_mode(ParseMode::Html)
            .await?;
            return Ok(());
        }

        if args.split_whitespace().any(|token| {
            token
                .split_once('=')
                .is_some_and(|(key, _)| key.eq_ignore_ascii_case("out"))
        }) {
            bot.send_message(
                chat_id,
                "❌ <code>/telegraph</code> 固定输出 Telegraph 阅读页，自定义组合请改用 <code>/download</code>\n示例：<code>/download 123456789 out=zip,tg</code>",
            )
            .parse_mode(ParseMode::Html)
            .await?;
            return Ok(());
        }

        let outputs = DownloadOutputs::telegraph_only();
        self.handle_export_request(bot, msg, chat_id, args, Some(&outputs), true)
            .await
    }

    pub(super) async fn handle_export_request(
        &self,
        bot: ThrottledBot,
        msg: Message,
        chat_id: ChatId,
        remaining_args: String,
        requested_outputs: Option<&DownloadOutputs>,
        is_telegraph_cmd: bool,
    ) -> ResponseResult<()> {
        let default_collection_outputs: &[MultiDelivery] = if is_telegraph_cmd {
            &[MultiDelivery::Telegraph]
        } else {
            &[MultiDelivery::Zip]
        };

        if self
            .try_collection_export(
                &bot,
                &msg,
                chat_id,
                &remaining_args,
                requested_outputs,
                default_collection_outputs,
            )
            .await?
        {
            return Ok(());
        }

        if let Some(bad_opt) = remaining_args
            .split_whitespace()
            .find(|token| looks_like_option_token(token))
        {
            let key = bad_opt.split(['=', '>', '<']).next().unwrap_or(bad_opt);
            let message = if key.eq_ignore_ascii_case("telegraph") {
                "❌ <code>telegraph=</code> 已在 v1.0 移除，请改用 <code>out=tg</code> / <code>out=zip,tg</code> 或直接使用 <code>/telegraph</code>\n示例：<code>/download &lt;链接&gt; out=zip,tg</code>".to_string()
            } else if key.eq_ignore_ascii_case("limit") {
                let cmd = if is_telegraph_cmd {
                    "/telegraph"
                } else {
                    "/download"
                };
                format!(
                    "❌ <code>limit=N</code> 只适用于 Pixiv 日期榜单集合链接\n示例：<code>{cmd} https://www.pixiv.net/ranking.php?mode=daily&amp;date=20260101 limit=50</code>"
                )
            } else if is_telegraph_cmd {
                format!(
                    "❌ 无法识别的参数 <code>{}</code>（<code>/telegraph</code> 仅支持链接/ID，日期榜可额外指定 <code>limit=N</code>）",
                    html::escape(bad_opt)
                )
            } else {
                format!(
                    "❌ 无法识别的参数 <code>{}</code>（<code>/download</code> 仅支持 <code>out=photo,file,album,zip,tg</code>，日期榜可额外指定 <code>limit=N</code>）",
                    html::escape(bad_opt)
                )
            };
            bot.send_message(chat_id, message)
                .parse_mode(ParseMode::Html)
                .await?;
            return Ok(());
        }

        info!(
            "Processing {} command from chat {}",
            if is_telegraph_cmd {
                "/telegraph"
            } else {
                "/download"
            },
            chat_id
        );

        let (illust_ids, booru_refs) = self.extract_targets(&msg, &remaining_args);
        let eh_galleries = extract_eh_galleries_from_input(&msg, &remaining_args);

        let has_other_download_targets = !illust_ids.is_empty()
            || !booru_refs.is_empty()
            || args_have_bare_pixiv_ids_outside_eh_urls(&remaining_args);
        let eh_decision = classify_eh_download_input(&eh_galleries, has_other_download_targets);
        match &eh_decision {
            EhDownloadInput::Multiple => {
                bot.send_message(chat_id, "❌ 一次只能处理一个 E-Hentai 链接。")
                    .await?;
                return Ok(());
            }
            EhDownloadInput::Mixed => {
                bot.send_message(
                    chat_id,
                    "❌ 请不要把 E-Hentai 链接和 Pixiv/Booru 链接混在同一次命令中，请分开发送。",
                )
                .await?;
                return Ok(());
            }
            EhDownloadInput::None | EhDownloadInput::Single(_, _) => {}
        }

        if let EhDownloadInput::Single(gid, token) = eh_decision {
            return self
                .enqueue_direct_eh_gallery(&bot, chat_id, gid, &token, requested_outputs)
                .await;
        }

        if illust_ids.is_empty() && booru_refs.is_empty() {
            if is_telegraph_cmd {
                let mut usage = String::from(
                    "❌ 请提供链接或作品 ID，或回复包含链接的消息\n\
                     示例：<code>/telegraph 123456789</code>\n\n\
                     <blockquote>支持：Pixiv 作品/集合、Booru 图池（每组 50 张，日期榜支持 <code>limit=1..=100</code>）",
                );
                if self.eh_client.is_some() {
                    usage.push_str("、E-Hentai / ExHentai 画廊");
                }
                usage.push_str("</blockquote>");
                bot.send_message(chat_id, usage)
                    .parse_mode(ParseMode::Html)
                    .await?;
            } else {
                bot.send_message(
                    chat_id,
                    "❌ 请提供作品 ID、作品链接、画廊链接或集合链接，或回复含链接消息\n\
                     示例：<code>/download 123456789 out=file</code>\n\n\
                     <blockquote>用法：<code>/download &lt;链接|作品ID&gt; [out=...] [limit=N]</code>\n\
                     • 单图默认 <code>out=file</code>，多图/集合/画廊默认 <code>out=zip</code>\n\
                     • 可选组合：单图 <code>file,photo,zip,tg</code>；多图 <code>zip,file,album,tg</code>\n\
                     • 集合每组最多 50 张静态图，Pixiv 日期榜支持 <code>limit=1..=100</code></blockquote>",
                )
                .parse_mode(ParseMode::Html)
                .await?;
            }
            return Ok(());
        }

        info!(
            "Found {} pixiv ids and {} booru refs to export",
            illust_ids.len(),
            booru_refs.len()
        );

        if !illust_ids.is_empty() && booru_refs.is_empty() && self.pixiv_client.is_none() {
            bot.send_message(chat_id, "Pixiv 功能未启用").await?;
            return Ok(());
        }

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
                .process_downloads(bot.clone(), chat_id, illust_ids, requested_outputs)
                .await;
        }
        if result.is_ok() && !booru_refs.is_empty() {
            result = self
                .process_booru_downloads(bot.clone(), chat_id, booru_refs, requested_outputs)
                .await;
        }

        action_task.abort();
        result
    }

    async fn enqueue_direct_eh_gallery(
        &self,
        bot: &ThrottledBot,
        chat_id: ChatId,
        gid: u64,
        token: &str,
        requested_outputs: Option<&DownloadOutputs>,
    ) -> ResponseResult<()> {
        let Some(eh_client) = &self.eh_client else {
            bot.send_message(chat_id, "E-Hentai 功能未启用").await?;
            return Ok(());
        };

        let metadata = match eh_client.get_metadata(&[(gid, token)]).await {
            Ok(m) if !m.is_empty() => m.into_iter().next().unwrap(),
            Ok(_) => {
                bot.send_message(chat_id, "❌ 未找到画廊").await?;
                return Ok(());
            }
            Err(e) => {
                warn!("Failed to fetch eh metadata for gid {}: {:#}", gid, e);
                bot.send_message(chat_id, "❌ 获取画廊信息失败").await?;
                return Ok(());
            }
        };

        let modes =
            match DownloadOutputs::resolve_for_eh_gallery(requested_outputs, metadata.filecount) {
                Ok(modes) => modes,
                Err(err) => {
                    bot.send_message(chat_id, format!("❌ {err}")).await?;
                    return Ok(());
                }
            };

        let variant = EhGalleryVariant::for_request(
            eh_client.is_logged_in(),
            SOURCE_DIRECT,
            self.eh_config.as_ref(),
        );
        let fingerprint = metadata.source_fingerprint();
        match self
            .repo
            .enqueue_eh_download(
                chat_id.0,
                gid as i64,
                token,
                &metadata.title,
                modes.needs_telegraph(),
                SOURCE_DIRECT,
                &variant,
                Some(&fingerprint),
                self.eh_config.default_sends_archive(),
                Some(&modes),
            )
            .await
        {
            Ok(Some(_)) => {
                let queue_label =
                    if requested_outputs.is_some_and(DownloadOutputs::is_telegraph_only) {
                        "Telegraph 下载队列"
                    } else {
                        "E-Hentai 下载队列"
                    };
                bot.send_message(
                    chat_id,
                    format!(
                        "✅ 已加入 <b>{queue_label}</b>：{}\n<code>GID {gid}</code> · 使用 <code>/queue</code> 查看进度",
                        html::escape(&metadata.title)
                    ),
                )
                .parse_mode(ParseMode::Html)
                .await?;
            }
            Ok(None) => {
                error!("Direct EH enqueue returned no delivery for gid {}", gid);
                bot.send_message(chat_id, "❌ 加入 E-Hentai 下载队列失败")
                    .await?;
            }
            Err(e) => {
                error!("Failed to enqueue direct EH download {}: {:#}", gid, e);
                bot.send_message(chat_id, "❌ 加入 E-Hentai 下载队列失败")
                    .await?;
            }
        }

        Ok(())
    }

    pub(super) async fn deliver_direct_downloads(
        &self,
        bot: &ThrottledBot,
        chat_id: ChatId,
        req: DirectDeliveryRequest<'_>,
    ) -> ResponseResult<()> {
        if req.static_files.is_empty() && req.non_static_files.is_empty() {
            return Ok(());
        }

        if req.static_files.is_empty() {
            if req
                .requested_outputs
                .is_some_and(DownloadOutputs::is_telegraph_only)
            {
                bot.send_message(chat_id, "❌ Telegraph 仅支持静态图片，不支持动图或视频。")
                    .await?;
                return Ok(());
            }
            self.deliver_non_static_files(
                bot,
                chat_id,
                req.non_static_files,
                req.requested_outputs,
                Some(req.caption_md),
                req.zip_filename,
                false,
            )
            .await?;
            if req
                .requested_outputs
                .is_some_and(DownloadOutputs::contains_telegraph)
            {
                bot.send_message(chat_id, "ℹ️ Telegraph 仅支持静态图片，已跳过非静态文件。")
                    .await?;
            }
            return Ok(());
        }

        let total_count = req.static_files.len() + req.non_static_files.len();
        let outputs: &[DownloadOutput] = match req.requested_outputs {
            Some(requested) => requested.as_slice(),
            None if total_count <= 1 => &[DownloadOutput::File],
            None => &[DownloadOutput::Zip],
        };

        let mut sent_any = false;
        let mut sent_md_caption = false;
        let mut non_static_delivered = false;

        for &surface in outputs {
            match surface {
                DownloadOutput::File => {
                    let all_files = req.static_files.iter().chain(req.non_static_files.iter());
                    for (idx, (path, filename)) in all_files.enumerate() {
                        let doc_caption = (!sent_md_caption).then_some(req.caption_md);
                        let silent = sent_any || idx > 0;
                        match self
                            .notifier
                            .send_document(chat_id, path, filename, doc_caption, silent)
                            .await
                        {
                            Ok(_) => {
                                sent_any = true;
                                if doc_caption.is_some() {
                                    sent_md_caption = true;
                                }
                            }
                            Err(e) => {
                                error!("Failed to send document {}: {:#}", filename, e);
                                let _ = bot.send_message(chat_id, "❌ 发送文件失败").await;
                            }
                        }
                    }
                    non_static_delivered = true;
                }
                DownloadOutput::Photo => {
                    if let [(path, _)] = req.static_files {
                        let photo_caption = (!sent_md_caption).then_some(req.caption_md);
                        let result = self
                            .notifier
                            .notify_with_local_images(
                                chat_id,
                                std::slice::from_ref(path),
                                photo_caption,
                                false,
                                sent_any,
                            )
                            .await;
                        if result.is_complete_success() {
                            sent_any = true;
                            if photo_caption.is_some() {
                                sent_md_caption = true;
                            }
                        } else {
                            error!("Failed to send photo for chat {}", chat_id);
                            let _ = bot.send_message(chat_id, "❌ 发送预览图失败").await;
                        }
                    }
                }
                DownloadOutput::Album => {
                    let paths: Vec<PathBuf> = req
                        .static_files
                        .iter()
                        .map(|(path, _)| path.clone())
                        .collect();
                    let album_caption = (!sent_md_caption).then_some(req.caption_md);
                    let result = self
                        .notifier
                        .notify_with_local_images(chat_id, &paths, album_caption, false, sent_any)
                        .await;
                    if !result.is_complete_failure() {
                        sent_any = true;
                        if album_caption.is_some() {
                            sent_md_caption = true;
                        }
                    }
                    if result.is_complete_failure() {
                        error!("Failed to send album for chat {}", chat_id);
                        let _ = bot.send_message(chat_id, "❌ 发送相册失败").await;
                    } else if !result.is_complete_success() {
                        let _ = bot
                            .send_message(
                                chat_id,
                                format!(
                                    "⚠️ 部分图片发送失败（已发送 {}/{}）",
                                    result.succeeded_indices.len(),
                                    paths.len()
                                ),
                            )
                            .await;
                    }
                }
                DownloadOutput::Zip => {
                    let zip_files: Vec<(PathBuf, String)> = req
                        .static_files
                        .iter()
                        .chain(req.non_static_files.iter())
                        .cloned()
                        .collect();
                    let zip_caption = (!sent_md_caption).then_some(req.caption_md);
                    if self
                        .send_files_as_zip(
                            bot,
                            chat_id,
                            &zip_files,
                            req.zip_filename,
                            zip_caption,
                            sent_any,
                        )
                        .await?
                    {
                        sent_any = true;
                        if zip_caption.is_some() {
                            sent_md_caption = true;
                        }
                    }
                    non_static_delivered = true;
                }
                DownloadOutput::Telegraph => {
                    let Some(publisher) = self.telegraph.as_ref() else {
                        bot.send_message(chat_id, "❌ Telegraph 未配置，无法生成阅读页")
                            .await?;
                        continue;
                    };
                    match publish_images_to_telegraph(
                        publisher,
                        self.rewrite_config.as_ref(),
                        req.telegraph_title,
                        req.static_files,
                    )
                    .await
                    {
                        Ok(page) => {
                            let mut text = format!(
                                "📖 <b>{}</b>\n{}",
                                html::escape(req.telegraph_title),
                                html::escape(&page.first_page_url)
                            );
                            if let Some(failed) = req.failed_plain {
                                text.push_str("\n\n");
                                text.push_str(&html::escape(failed));
                            }
                            let mut send_req =
                                bot.send_message(chat_id, text).parse_mode(ParseMode::Html);
                            if sent_any {
                                send_req = send_req.disable_notification(true);
                            }
                            match send_req.await {
                                Ok(_) => {
                                    sent_any = true;
                                    enqueue_rewrite_if_needed(
                                        &self.repo,
                                        page.rewrite_data,
                                        self.rewrite_config.as_ref(),
                                    )
                                    .await;
                                }
                                Err(e) => {
                                    error!(
                                        "Failed to send Telegraph link to chat {}: {:#}",
                                        chat_id, e
                                    );
                                    let _ = bot
                                        .send_message(chat_id, "❌ 发送 Telegraph 链接失败")
                                        .await;
                                }
                            }
                        }
                        Err(e) => {
                            error!(
                                "Failed to publish images to Telegraph for chat {}: {:#}",
                                chat_id, e
                            );
                            let _ = bot
                                .send_message(chat_id, "❌ 生成 Telegraph 阅读页失败，请稍后重试")
                                .await;
                        }
                    }
                }
            }
        }

        if !req.non_static_files.is_empty() && !non_static_delivered {
            self.deliver_non_static_files(
                bot,
                chat_id,
                req.non_static_files,
                None,
                (!sent_md_caption).then_some(req.caption_md),
                req.zip_filename,
                sent_any,
            )
            .await?;
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn deliver_non_static_files(
        &self,
        bot: &ThrottledBot,
        chat_id: ChatId,
        files: &[(PathBuf, String)],
        requested_outputs: Option<&DownloadOutputs>,
        caption: Option<&str>,
        zip_filename: &str,
        mut silent: bool,
    ) -> ResponseResult<()> {
        let requested_slice = requested_outputs.map(DownloadOutputs::as_slice);
        let wants_zip = requested_slice.is_some_and(|out| out.contains(&DownloadOutput::Zip));
        let wants_file = requested_slice.is_some_and(|out| out.contains(&DownloadOutput::File));

        let send_zip = wants_zip || (!wants_file && files.len() > 1);
        let send_files = wants_file || (!send_zip && !files.is_empty());
        let mut caption = caption;

        if send_files {
            for (idx, (path, filename)) in files.iter().enumerate() {
                let doc_caption = if idx == 0 { caption.take() } else { None };
                match self
                    .notifier
                    .send_document(chat_id, path, filename, doc_caption, silent || idx > 0)
                    .await
                {
                    Ok(_) => silent = true,
                    Err(e) => {
                        error!("Failed to send document {}: {:#}", filename, e);
                        let _ = bot.send_message(chat_id, "❌ 发送文件失败").await;
                    }
                }
            }
        }

        if send_zip {
            let _ = self
                .send_files_as_zip(bot, chat_id, files, zip_filename, caption.take(), silent)
                .await?;
        }

        Ok(())
    }

    async fn send_files_as_zip(
        &self,
        bot: &ThrottledBot,
        chat_id: ChatId,
        files: &[(PathBuf, String)],
        zip_filename: &str,
        caption: Option<&str>,
        silent: bool,
    ) -> ResponseResult<bool> {
        match self.create_zip_file(files).await {
            Ok(zip_file) => {
                let sent = match self
                    .notifier
                    .send_document(chat_id, zip_file.path(), zip_filename, caption, silent)
                    .await
                {
                    Ok(_) => true,
                    Err(e) => {
                        error!("Failed to send ZIP document: {:#}", e);
                        let _ = bot.send_message(chat_id, "❌ 发送文件失败").await;
                        false
                    }
                };
                if let Err(e) = zip_file.close() {
                    warn!("Failed to remove temp ZIP file: {:#}", e);
                }
                Ok(sent)
            }
            Err(e) => {
                error!("Failed to create ZIP file: {:#}", e);
                bot.send_message(chat_id, "❌ 创建压缩文件失败").await?;
                Ok(false)
            }
        }
    }
}
