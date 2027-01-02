use super::caption::{individual_batch_caption, shared_batch_caption, CaptionStrategy};
use super::{ContinuationNumbering, Notifier};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use teloxide::prelude::*;
use teloxide::types::{InlineKeyboardMarkup, InputFile, InputMedia, InputMediaPhoto, ParseMode};

fn item_caption(
    strategy: &CaptionStrategy<'_>,
    item_idx: usize,
    batch_idx: usize,
    continuation_numbering: ContinuationNumbering,
) -> Option<String> {
    match strategy {
        CaptionStrategy::Shared(base_cap) => {
            shared_batch_caption(*base_cap, item_idx, batch_idx, continuation_numbering)
        }
        CaptionStrategy::Individual(captions) => individual_batch_caption(
            &captions[item_idx],
            item_idx,
            batch_idx,
            continuation_numbering,
        ),
    }
}

impl Notifier {
    /// 底层发送：单图走 sendPhoto，多图走 sendMediaGroup，返回第一条消息的ID
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn send_media_batch(
        &self,
        chat_id: ChatId,
        paths: &[PathBuf],
        strategy: &CaptionStrategy<'_>,
        has_spoiler: bool,
        keyboard: Option<InlineKeyboardMarkup>,
        batch_idx: usize,
        continuation_numbering: ContinuationNumbering,
        silent: bool,
    ) -> Result<Option<i32>> {
        if let [path] = paths {
            let caption_text = item_caption(strategy, 0, batch_idx, continuation_numbering);
            let msg_id = self
                .send_photo_file_with_id(
                    chat_id,
                    path,
                    caption_text.as_deref(),
                    has_spoiler,
                    keyboard,
                    silent,
                )
                .await?;
            return Ok(Some(msg_id));
        }

        let media_group: Vec<InputMedia> = paths
            .iter()
            .enumerate()
            .map(|(i, path)| {
                let mut photo = InputMediaPhoto::new(InputFile::file(path));

                if let Some(c) = item_caption(strategy, i, batch_idx, continuation_numbering) {
                    photo = photo.caption(c).parse_mode(ParseMode::MarkdownV2);
                }
                if has_spoiler {
                    photo = photo.spoiler();
                }
                InputMedia::Photo(photo)
            })
            .collect();

        let mut req = self.bot.send_media_group(chat_id, media_group);
        if silent {
            req = req.disable_notification(true);
        }
        let messages = req.await.context("Send media group failed")?;
        Ok(messages.first().map(|m| m.id.0))
    }

    pub(super) async fn send_photo_file_with_id(
        &self,
        chat_id: ChatId,
        path: &Path,
        caption: Option<&str>,
        has_spoiler: bool,
        keyboard: Option<InlineKeyboardMarkup>,
        silent: bool,
    ) -> Result<i32> {
        let mut req = self.bot.send_photo(chat_id, InputFile::file(path));
        if silent {
            req = req.disable_notification(true);
        }
        if let Some(c) = caption {
            req = req.caption(c).parse_mode(ParseMode::MarkdownV2);
        }
        if has_spoiler {
            req = req.has_spoiler(true);
        }
        if let Some(kb) = keyboard {
            req = req.reply_markup(kb);
        }
        let message = req.await.context("Send photo failed")?;
        Ok(message.id.0)
    }

    /// 发送动画 (MP4/GIF) 文件并返回消息ID
    #[cfg(feature = "ffmpeg-codec")]
    pub(super) async fn send_animation_file(
        &self,
        chat_id: ChatId,
        path: &Path,
        caption: Option<&str>,
        has_spoiler: bool,
        keyboard: Option<InlineKeyboardMarkup>,
    ) -> Result<i32> {
        let mut req = self.bot.send_animation(chat_id, InputFile::file(path));
        if let Some(c) = caption {
            req = req.caption(c).parse_mode(ParseMode::MarkdownV2);
        }
        if has_spoiler {
            req = req.has_spoiler(true);
        }
        if let Some(kb) = keyboard {
            req = req.reply_markup(kb);
        }
        let message = req.await.context("Send animation failed")?;
        Ok(message.id.0)
    }

    /// 发送文档 (ZIP/文件) 并返回消息ID
    ///
    /// 用于 e-hentai 归档下载发送。caption 使用 MarkdownV2 格式。
    pub async fn send_document(
        &self,
        chat_id: ChatId,
        path: &Path,
        filename: &str,
        caption: &str,
    ) -> Result<i32> {
        let mut req = self.bot.send_document(
            chat_id,
            InputFile::file(path).file_name(filename.to_string()),
        );
        req = req.caption(caption).parse_mode(ParseMode::MarkdownV2);
        let message = req.await.context("Send document failed")?;
        Ok(message.id.0)
    }

    /// 下载单个原图并作为未压缩文件发送（`sendDocument`，Telegram 协议不支持文档 spoiler），返回消息 ID
    pub async fn notify_with_document_url(
        &self,
        chat_id: ChatId,
        image_url: &str,
        filename: &str,
        caption: Option<&str>,
        silent: bool,
    ) -> Result<i32> {
        if let Err(e) = self
            .bot
            .send_chat_action(chat_id, teloxide::types::ChatAction::UploadDocument)
            .await
        {
            tracing::warn!("Failed to set chat action for chat {}: {:#}", chat_id, e);
        }
        let local_path = self
            .downloader
            .download(image_url)
            .await
            .context("Document image download failed")?;
        let mut req = self.bot.send_document(
            chat_id,
            InputFile::file(&local_path).file_name(filename.to_string()),
        );
        if silent {
            req = req.disable_notification(true);
        }
        if let Some(c) = caption {
            req = req.caption(c).parse_mode(ParseMode::MarkdownV2);
        }
        let message = req.await.context("Send document failed")?;
        Ok(message.id.0)
    }

    /// 发送纯文本消息并返回消息ID
    ///
    /// 用于发送 Telegraph 链接等。text 使用 MarkdownV2 格式。
    pub async fn send_text(&self, chat_id: ChatId, text: &str, silent: bool) -> Result<i32> {
        let mut req = self
            .bot
            .send_message(chat_id, text)
            .parse_mode(ParseMode::MarkdownV2);
        if silent {
            req = req.disable_notification(true);
        }
        let message = req.await.context("Send text failed")?;
        Ok(message.id.0)
    }
}
