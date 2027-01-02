use super::caption::CaptionStrategy;
use super::{
    BatchSendResult, ContinuationNumbering, DownloadButtonConfig, Notifier, MAX_PER_GROUP,
};
use std::path::PathBuf;
use teloxide::prelude::*;
use teloxide::types::ChatAction;
use tracing::{error, info, warn};

impl Notifier {
    /// 核心逻辑：下载 -> 分批 -> 发送
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn process_batch_send(
        &self,
        chat_id: ChatId,
        image_urls: &[String],
        caption_strategy: CaptionStrategy<'_>,
        has_spoiler: bool,
        download_config: &DownloadButtonConfig,
        continuation_numbering: Option<ContinuationNumbering>,
        silent_first_batch: bool,
    ) -> BatchSendResult {
        let total = image_urls.len();
        if total == 0 {
            return BatchSendResult::all_failed(0);
        }

        info!("Sending {} image(s) for chat {}", total, chat_id);

        if let Err(e) = self
            .bot
            .send_chat_action(chat_id, ChatAction::UploadPhoto)
            .await
        {
            warn!("Failed to set chat action for chat {}: {:#}", chat_id, e);
        }

        let local_paths = match self.downloader.download_all(image_urls).await {
            Ok(paths) => paths,
            Err(e) => {
                error!("Image download failed for chat {}: {:#}", chat_id, e);
                return BatchSendResult::all_failed(total);
            }
        };

        self.send_local_media_batches(
            chat_id,
            &local_paths,
            caption_strategy,
            has_spoiler,
            download_config,
            continuation_numbering,
            silent_first_batch,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn send_local_media_batches(
        &self,
        chat_id: ChatId,
        local_paths: &[PathBuf],
        caption_strategy: CaptionStrategy<'_>,
        has_spoiler: bool,
        download_config: &DownloadButtonConfig,
        continuation_numbering: Option<ContinuationNumbering>,
        silent_first_batch: bool,
    ) -> BatchSendResult {
        let total = local_paths.len();
        if total == 0 {
            return BatchSendResult::all_failed(0);
        }

        let continuation_numbering =
            continuation_numbering.unwrap_or_else(|| ContinuationNumbering::for_item_count(total));
        let total_batches = continuation_numbering.total_batches;
        let mut single_photo_keyboard = (total == 1)
            .then(|| download_config.build_keyboard())
            .flatten();

        let mut succeeded = Vec::new();
        let mut failed = Vec::new();
        let mut current_idx = 0;
        let mut first_message_id: Option<i32> = None;

        for (batch_idx, path_chunk) in local_paths.chunks(MAX_PER_GROUP).enumerate() {
            let batch_size = path_chunk.len();
            let batch_end_idx = current_idx + batch_size;

            let batch_caption_strategy = match &caption_strategy {
                CaptionStrategy::Individual(all_captions) => {
                    CaptionStrategy::Individual(&all_captions[current_idx..batch_end_idx])
                }
                CaptionStrategy::Shared(caption) => CaptionStrategy::Shared(*caption),
            };

            let silent =
                silent_first_batch || continuation_numbering.display_batch_number(batch_idx) > 1;

            match self
                .send_media_batch(
                    chat_id,
                    path_chunk,
                    &batch_caption_strategy,
                    has_spoiler,
                    single_photo_keyboard.take(),
                    batch_idx,
                    continuation_numbering,
                    silent,
                )
                .await
            {
                Ok(msg_id) => {
                    succeeded.extend(current_idx..batch_end_idx);
                    if first_message_id.is_none() {
                        first_message_id = msg_id;
                    }
                }
                Err(e) => {
                    warn!(
                        "Batch {}/{} failed for chat {}: {:#}",
                        continuation_numbering.display_batch_number(batch_idx),
                        total_batches,
                        chat_id,
                        e
                    );
                    failed.extend(current_idx..batch_end_idx);
                }
            }

            current_idx += batch_size;
        }

        if !failed.is_empty() {
            error!(
                "❌ Sent {}/{} images to chat {}",
                succeeded.len(),
                total,
                chat_id
            );
        } else {
            info!("✅ All {} images sent to chat {}", total, chat_id);
        }

        BatchSendResult {
            succeeded_indices: succeeded,
            failed_indices: failed,
            first_message_id,
        }
    }
}
