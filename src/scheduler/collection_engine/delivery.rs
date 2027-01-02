use super::CollectionEngine;
use crate::bot::sanitize_filename;
use crate::config::MultiDelivery;
use crate::db::repo::collection_jobs::{CollectionRetryStage, Model};
use crate::scheduler::{
    enqueue_rewrite_if_needed, publish_images_to_telegraph, TelegraphPublishStage,
};
use crate::utils::caption::MAX_PER_GROUP;
use anyhow::{Context, Result};
use std::io;
use std::path::PathBuf;
use teloxide::prelude::*;
use teloxide::types::{InlineKeyboardMarkup, InputFile, InputMedia, InputMediaPhoto};
use tempfile::NamedTempFile;
use tracing::warn;

impl CollectionEngine {
    pub(super) async fn deliver_collection_files(
        &self,
        job: &Model,
        outputs: &[MultiDelivery],
        title: &str,
        files: &[(PathBuf, String)],
        keyboard: Option<InlineKeyboardMarkup>,
    ) -> Result<()> {
        let chat_id = ChatId(job.chat_id);
        let telegraph_publisher = if outputs.contains(&MultiDelivery::Telegraph) {
            Some(
                self.telegraph
                    .as_ref()
                    .context("Telegraph is not configured")?,
            )
        } else {
            None
        };

        let archive = if outputs.contains(&MultiDelivery::Zip) {
            Some(
                create_collection_zip(files)
                    .await
                    .context(CollectionRetryStage::Preparing)?,
            )
        } else {
            None
        };

        let delivery_result = async {
            self.begin_collection_delivery(job).await?;

            // Upload and create Telegraph page before sending any Telegram messages so a
            // retryable image-upload error never duplicates already-delivered surfaces.
            let mut telegraph_page = if let Some(publisher) = telegraph_publisher {
                let page = publish_images_to_telegraph(
                    publisher,
                    self.rewrite_config.as_ref(),
                    title,
                    files,
                )
                .await
                .map_err(|err| {
                    if err.downcast_ref::<TelegraphPublishStage>().is_some() {
                        err.context(CollectionRetryStage::UploadReturned)
                    } else {
                        err
                    }
                })?;
                // The chat may have been disabled during upload.
                anyhow::ensure!(
                    crate::scheduler::get_chat_if_should_notify(&self.repo, chat_id.0)
                        .await?
                        .is_some(),
                    "Collection chat was disabled during upload"
                );
                Some(page)
            } else {
                None
            };

            let mut keyboard = keyboard;
            for (idx, &surface) in outputs.iter().enumerate() {
                let surface_keyboard = if idx + 1 == outputs.len() {
                    keyboard.take()
                } else {
                    None
                };
                match surface {
                    MultiDelivery::Zip => {
                        let archive = archive
                            .as_ref()
                            .expect("ZIP archive prepared for Zip surface");
                        let archive_name = format!("{}.zip", sanitize_filename(title));
                        let mut request = self
                            .bot
                            .send_document(
                                chat_id,
                                InputFile::file(archive.path()).file_name(archive_name),
                            )
                            .caption(format!("📦 {title}"));
                        if let Some(markup) = surface_keyboard {
                            request = request.reply_markup(markup);
                        }
                        request.await.context("Failed to send collection ZIP")?;
                    }
                    MultiDelivery::Telegraph => {
                        let page = telegraph_page
                            .take()
                            .expect("Telegraph page prepared for Telegraph surface");
                        let mut request = self
                            .bot
                            .send_message(chat_id, format!("📖 {title}\n{}", page.first_page_url));
                        if let Some(markup) = surface_keyboard {
                            request = request.reply_markup(markup);
                        }
                        request
                            .await
                            .context("Failed to send Telegraph collection link")?;
                        enqueue_rewrite_if_needed(
                            &self.repo,
                            page.rewrite_data,
                            self.rewrite_config.as_ref(),
                        )
                        .await;
                    }
                    MultiDelivery::File => {
                        self.deliver_collection_as_files(chat_id, title, files, surface_keyboard)
                            .await?;
                    }
                    MultiDelivery::Album => {
                        self.deliver_collection_as_album(chat_id, title, files, surface_keyboard)
                            .await?;
                    }
                }
            }
            Ok(())
        }
        .await;

        if let Some(archive) = archive {
            if let Err(error) = archive.close() {
                warn!("Failed to remove collection ZIP temporary file: {error:#}");
            }
        }
        delivery_result
    }

    async fn deliver_collection_as_files(
        &self,
        chat_id: ChatId,
        title: &str,
        files: &[(PathBuf, String)],
        mut keyboard: Option<InlineKeyboardMarkup>,
    ) -> Result<()> {
        for (idx, (path, filename)) in files.iter().enumerate() {
            let mut request = self.bot.send_document(
                chat_id,
                InputFile::file(path).file_name(sanitize_filename(filename)),
            );
            if idx == 0 {
                request = request.caption(format!("📎 {title}"));
            }
            if idx + 1 == files.len() {
                if let Some(markup) = keyboard.take() {
                    request = request.reply_markup(markup);
                }
            }
            request
                .await
                .with_context(|| format!("Failed to send collection file {filename}"))?;
        }
        Ok(())
    }

    async fn deliver_collection_as_album(
        &self,
        chat_id: ChatId,
        title: &str,
        files: &[(PathBuf, String)],
        mut keyboard: Option<InlineKeyboardMarkup>,
    ) -> Result<()> {
        let total_chunks = files.len().div_ceil(MAX_PER_GROUP);
        for (chunk_idx, chunk) in files.chunks(MAX_PER_GROUP).enumerate() {
            let is_last_chunk = chunk_idx + 1 == total_chunks;
            if let [(path, _)] = chunk {
                let mut request = self.bot.send_photo(chat_id, InputFile::file(path));
                if chunk_idx == 0 {
                    request = request.caption(format!("🖼️ {title}"));
                }
                if is_last_chunk {
                    if let Some(markup) = keyboard.take() {
                        request = request.reply_markup(markup);
                    }
                }
                request.await.context("Failed to send collection photo")?;
            } else {
                let media_group: Vec<InputMedia> = chunk
                    .iter()
                    .enumerate()
                    .map(|(i, (path, _))| {
                        let mut photo = InputMediaPhoto::new(InputFile::file(path));
                        if chunk_idx == 0 && i == 0 {
                            photo = photo.caption(format!("🖼️ {title}"));
                        }
                        InputMedia::Photo(photo)
                    })
                    .collect();
                self.bot
                    .send_media_group(chat_id, media_group)
                    .await
                    .context("Failed to send collection album")?;
                if is_last_chunk {
                    if let Some(markup) = keyboard.take() {
                        self.bot
                            .send_message(chat_id, format!("🖼️ {title}"))
                            .reply_markup(markup)
                            .await
                            .context("Failed to send collection album navigation")?;
                    }
                }
            }
        }
        Ok(())
    }
}

async fn create_collection_zip(files: &[(PathBuf, String)]) -> Result<NamedTempFile> {
    let files = files.to_vec();
    tokio::task::spawn_blocking(move || {
        let mut archive = tempfile::Builder::new()
            .prefix("pixivbot_collection_")
            .suffix(".zip")
            .tempfile()
            .context("Failed to create collection ZIP temporary file")?;
        {
            let mut zip = zip::ZipWriter::new(archive.as_file_mut());
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (path, filename) in files {
                zip.start_file(&filename, options)
                    .with_context(|| format!("Failed to add {filename} to collection ZIP"))?;
                let mut source = std::fs::File::open(&path)
                    .with_context(|| format!("Failed to open collection image {filename}"))?;
                io::copy(&mut source, &mut zip)
                    .with_context(|| format!("Failed to write {filename} to collection ZIP"))?;
            }
            zip.finish().context("Failed to finalize collection ZIP")?;
        }
        Ok::<_, anyhow::Error>(archive)
    })
    .await
    .context("Collection ZIP task panicked")?
}
