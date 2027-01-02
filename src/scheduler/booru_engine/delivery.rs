use super::*;

impl BooruEngine {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn push_single_post(
        &self,
        chat_id: ChatId,
        subscription: &crate::db::entities::subscriptions::Model,
        post: &booru_client::BooruPost,
        chat: &crate::db::entities::chats::Model,
        site_name: &str,
        base_url: &str,
        engine_type: booru_client::BooruEngineType,
    ) -> bool {
        let photo_urls = booru_post_image_urls(post);
        let file_urls = booru_post_file_urls(post);

        if photo_urls.is_empty() && file_urls.is_empty() {
            warn!("No image URL for booru post {}", post.id);
            return false;
        }

        let caption_text = caption::build_booru_caption(post, site_name, base_url, engine_type);
        let has_spoiler = sensitive::should_blur_booru(chat, &post.tags, post.rating);
        self.deliver_booru_urls(
            chat_id,
            subscription,
            post.id,
            &photo_urls,
            &file_urls,
            &caption_text,
            has_spoiler,
            chat,
            site_name,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn push_queued_post(
        &self,
        chat_id: ChatId,
        subscription: &crate::db::entities::subscriptions::Model,
        queued: &QueuedBooruPost,
        chat: &crate::db::entities::chats::Model,
        site_name: &str,
        base_url: &str,
        engine_type: booru_client::BooruEngineType,
    ) -> bool {
        let photo_urls = queued_booru_post_image_urls(queued);
        let file_urls = queued_booru_post_file_urls(queued);

        if photo_urls.is_empty() && file_urls.is_empty() {
            return false;
        }

        let caption_text = caption::build_booru_caption(
            &Self::queued_to_booru_post(queued),
            site_name,
            base_url,
            engine_type,
        );
        let queued_rating = booru_client::BooruRating::from_short_str(&queued.rating);
        let has_spoiler = sensitive::should_blur_booru(chat, &queued.tags, queued_rating);

        self.deliver_booru_urls(
            chat_id,
            subscription,
            queued.id,
            &photo_urls,
            &file_urls,
            &caption_text,
            has_spoiler,
            chat,
            site_name,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn deliver_booru_urls(
        &self,
        chat_id: ChatId,
        subscription: &crate::db::entities::subscriptions::Model,
        post_id: u64,
        photo_urls: &[&str],
        file_urls: &[&str],
        caption_text: &str,
        has_spoiler: bool,
        chat: &crate::db::entities::chats::Model,
        site_name: &str,
    ) -> bool {
        let single_modes = subscription
            .delivery
            .effective_single(&self.booru_config.default_single);
        let filename_base = format!("{}_{}", crate::bot::sanitize_filename(site_name), post_id);
        let download_config = DownloadButtonConfig::for_booru_chat(site_name, post_id, chat);

        if let Some(first_message_id) = deliver_single_static_image(
            &self.notifier,
            chat_id,
            photo_urls,
            file_urls,
            &filename_base,
            caption_text,
            has_spoiler,
            &download_config,
            single_modes,
        )
        .await
        {
            save_first_message_record(
                &self.repo,
                chat_id,
                subscription.id,
                Some(first_message_id),
                None,
            )
            .await;
            info!("✅ Sent booru post {} to chat {}", post_id, chat_id);
            true
        } else {
            error!(
                "❌ Failed to send booru post {} to chat {}",
                post_id, chat_id
            );
            false
        }
    }
}
