use super::*;

impl BooruEngine {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn push_single_post(
        &self,
        chat_id: ChatId,
        subscription_id: i32,
        post: &booru_client::BooruPost,
        chat: &crate::db::entities::chats::Model,
        site_name: &str,
        base_url: &str,
        engine_type: booru_client::BooruEngineType,
    ) -> bool {
        let image_urls = booru_post_image_urls(post);

        if image_urls.is_empty() {
            warn!("No image URL for booru post {}", post.id);
            return false;
        }

        let caption_text = caption::build_booru_caption(post, site_name, base_url, engine_type);
        let has_spoiler = sensitive::should_blur_booru(chat, &post.tags, post.rating);

        let mut successful_send = None;
        for url in image_urls {
            let image_url = url.into_owned();
            let send_result = self
                .notifier
                .notify_with_images(
                    chat_id,
                    &[image_url],
                    Some(&caption_text),
                    has_spoiler,
                    &DownloadButtonConfig::for_booru_chat(site_name, post.id, chat),
                    None,
                )
                .await;
            if send_result.is_complete_success() {
                successful_send = Some(send_result);
                break;
            }
        }

        if let Some(send_result) = successful_send {
            save_first_message_record(
                &self.repo,
                chat_id,
                subscription_id,
                send_result.first_message_id,
                None,
            )
            .await;
            info!("✅ Sent booru post {} to chat {}", post.id, chat_id);
            true
        } else {
            error!(
                "❌ Failed to send booru post {} to chat {}",
                post.id, chat_id
            );
            false
        }
    }
}
