use crate::bot::notifier::ThrottledBot;
use crate::bot::BotHandler;
use crate::utils::channel::{self, BotChannelExt};
use teloxide::prelude::Requester;
use teloxide::types::{ChatId, UserId};
use tracing::{error, warn};

impl BotHandler {
    /// Resolve the target chat ID for a subscription operation.
    pub(super) async fn resolve_subscription_target(
        &self,
        bot: &ThrottledBot,
        current_chat_id: ChatId,
        user_id: Option<UserId>,
        channel_param: Option<&str>,
    ) -> Result<(ChatId, bool), String> {
        let Some(channel_str) = channel_param.filter(|s| !s.is_empty()) else {
            return Ok((current_chat_id, false));
        };

        let channel_identifier: channel::ChannelIdentifier = channel_str.parse().map_err(|e| {
            warn!(
                "Failed to parse channel identifier '{}': {}",
                channel_str, e
            );
            e
        })?;

        let user_id = user_id.ok_or_else(|| {
            warn!("User ID not available for channel subscription");
            "无法获取用户信息".to_string()
        })?;

        let channel_id = bot
            .validate_channel_permissions(&channel_identifier, user_id)
            .await?;

        let existing_chat = self.repo.get_chat(channel_id.0).await.map_err(|e| {
            error!(
                "Failed to query chat record for channel {}: {:#}",
                channel_id, e
            );
            "查询频道记录失败".to_string()
        })?;

        let is_global_admin = match self.repo.get_user(user_id.0 as i64).await {
            Ok(Some(user)) => user.role.is_admin(),
            Ok(None) => false,
            Err(e) => {
                error!(
                    "Failed to check global role for user {} during channel operation: {:#}",
                    user_id, e
                );
                return Err("验证用户权限失败".to_string());
            }
        };

        let effective_enabled = existing_chat
            .as_ref()
            .map_or(self.is_public_mode, |chat| chat.enabled);
        if !effective_enabled && !is_global_admin {
            warn!(
                "User {} attempted channel operation on disabled channel {}",
                user_id, channel_id
            );
            return Err("该频道未启用，请先由管理员使用 /enablechat 启用".to_string());
        }

        let needs_upsert = match &existing_chat {
            Some(chat) => chat.r#type != "channel" || chat.title.is_none(),
            None => true,
        };

        if needs_upsert {
            let existing_title = existing_chat.and_then(|chat| chat.title);
            let channel_title = if existing_title.is_some() {
                existing_title
            } else {
                match bot.get_chat(channel_id).await {
                    Ok(chat) => chat.title().map(str::to_owned),
                    Err(e) => {
                        warn!("Failed to fetch title for channel {}: {:#}", channel_id, e);
                        None
                    }
                }
            };

            let channel_chat = self
                .repo
                .upsert_chat(
                    channel_id.0,
                    "channel".to_string(),
                    channel_title,
                    self.is_public_mode || is_global_admin,
                    crate::db::types::Tags::from(self.default_sensitive_tags.clone()),
                )
                .await
                .map_err(|e| {
                    error!(
                        "Failed to create chat record for channel {} during subscription: {:#}",
                        channel_id, e
                    );
                    format!(
                        "创建频道记录失败 (Failed to create chat record for channel {})",
                        channel_id
                    )
                })?;

            if !channel_chat.enabled && !is_global_admin {
                warn!(
                    "User {} attempted channel operation on disabled channel {}",
                    user_id, channel_id
                );
                return Err("该频道未启用，请先由管理员使用 /enablechat 启用".to_string());
            }
        }

        Ok((channel_id, true))
    }
}
