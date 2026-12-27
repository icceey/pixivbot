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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::repo::tests_helpers::setup_test_db;
    use crate::db::types::UserRole;
    use serde_json::json;
    use std::sync::Arc;
    use teloxide::adaptors::throttle::Limits;
    use teloxide::prelude::*;
    use wiremock::matchers::{body_partial_json, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn private_mode_blocks_channel_self_enable_and_preserves_existing_title() {
        let server = MockServer::start().await;
        let channel_id = -1001234567890_i64;
        Mock::given(path("/botfake_token/GetMe"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": {
                    "id": 99,
                    "is_bot": true,
                    "first_name": "Bot",
                    "username": "testbot",
                    "can_join_groups": true,
                    "can_read_all_group_messages": true,
                    "supports_inline_queries": false,
                    "has_main_web_app": false
                }
            })))
            .expect(3)
            .mount(&server)
            .await;
        Mock::given(path("/botfake_token/GetChatMember"))
            .and(body_partial_json(
                json!({"chat_id": channel_id, "user_id": 99}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": {
                    "status": "administrator",
                    "user": {"id": 99, "is_bot": true, "first_name": "Bot"},
                    "can_be_edited": false,
                    "is_anonymous": false,
                    "can_manage_chat": true,
                    "can_delete_messages": false,
                    "can_manage_video_chats": false,
                    "can_restrict_members": false,
                    "can_promote_members": false,
                    "can_change_info": false,
                    "can_invite_users": false,
                    "can_post_messages": true
                }
            })))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(path("/botfake_token/GetChatMember"))
            .and(body_partial_json(
                json!({"chat_id": channel_id, "user_id": 2}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": {
                    "status": "administrator",
                    "user": {"id": 2, "is_bot": false, "first_name": "Alice"},
                    "can_be_edited": false,
                    "is_anonymous": false,
                    "can_manage_chat": true,
                    "can_delete_messages": true,
                    "can_manage_video_chats": false,
                    "can_restrict_members": false,
                    "can_promote_members": false,
                    "can_change_info": false,
                    "can_invite_users": false
                }
            })))
            .expect(2)
            .mount(&server)
            .await;
        let owner_channel_id = -1001234567891_i64;
        Mock::given(path("/botfake_token/GetChatMember"))
            .and(body_partial_json(
                json!({"chat_id": owner_channel_id, "user_id": 99}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": {
                    "status": "administrator",
                    "user": {"id": 99, "is_bot": true, "first_name": "Bot"},
                    "can_be_edited": false,
                    "is_anonymous": false,
                    "can_manage_chat": true,
                    "can_delete_messages": false,
                    "can_manage_video_chats": false,
                    "can_restrict_members": false,
                    "can_promote_members": false,
                    "can_change_info": false,
                    "can_invite_users": false,
                    "can_post_messages": true
                }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/botfake_token/GetChatMember"))
            .and(body_partial_json(
                json!({"chat_id": owner_channel_id, "user_id": 1}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": {
                    "status": "administrator",
                    "user": {"id": 1, "is_bot": false, "first_name": "Owner"},
                    "can_be_edited": false,
                    "is_anonymous": false,
                    "can_manage_chat": true,
                    "can_delete_messages": true,
                    "can_manage_video_chats": false,
                    "can_restrict_members": false,
                    "can_promote_members": false,
                    "can_change_info": false,
                    "can_invite_users": false
                }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/botfake_token/GetChat"))
            .and(body_partial_json(json!({"chat_id": owner_channel_id})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": {
                    "id": owner_channel_id,
                    "type": "channel",
                    "title": "Owner Channel",
                    "accent_color_id": 0,
                    "max_reaction_count": 11,
                    "accepted_gift_types": {
                        "unlimited_gifts": false,
                        "limited_gifts": false,
                        "unique_gifts": false,
                        "premium_subscription": false
                    }
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let bot = Bot::new("fake_token")
            .set_api_url(url::Url::parse(&server.uri()).unwrap())
            .throttle(Limits::default());
        let repo = Arc::new(setup_test_db().await.unwrap());
        repo.upsert_user(1, Some("owner".into()), UserRole::Owner)
            .await
            .unwrap();
        repo.upsert_user(2, Some("alice".into()), UserRole::User)
            .await
            .unwrap();
        let handler = crate::bot::tests::test_handler(&bot, repo.clone(), Some(1));

        let err = handler
            .resolve_subscription_target(
                &bot,
                ChatId(2),
                Some(UserId(2)),
                Some(&channel_id.to_string()),
            )
            .await
            .unwrap_err();
        assert!(err.contains("未启用"), "{err}");
        assert!(repo.get_chat(channel_id).await.unwrap().is_none());

        let (resolved, is_channel) = handler
            .resolve_subscription_target(
                &bot,
                ChatId(1),
                Some(UserId(1)),
                Some(&owner_channel_id.to_string()),
            )
            .await
            .unwrap();
        assert_eq!(resolved, ChatId(owner_channel_id));
        assert!(is_channel);
        let owner_saved = repo.get_chat(owner_channel_id).await.unwrap().unwrap();
        assert!(owner_saved.enabled);
        assert_eq!(owner_saved.title.as_deref(), Some("Owner Channel"));

        repo.upsert_chat(
            channel_id,
            "unknown".into(),
            Some("Saved Channel Title".into()),
            true,
            Default::default(),
        )
        .await
        .unwrap();

        let (resolved, is_channel) = handler
            .resolve_subscription_target(
                &bot,
                ChatId(2),
                Some(UserId(2)),
                Some(&channel_id.to_string()),
            )
            .await
            .unwrap();
        assert_eq!(resolved, ChatId(channel_id));
        assert!(is_channel);

        let saved = repo.get_chat(channel_id).await.unwrap().unwrap();
        assert!(saved.enabled);
        assert_eq!(saved.r#type, "channel");
        assert_eq!(saved.title.as_deref(), Some("Saved Channel Title"));
    }
}
