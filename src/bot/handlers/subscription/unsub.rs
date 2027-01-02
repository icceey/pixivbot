//! Unified `/unsub` command: `#<id>` cross-channel batch delete + reply-message unsubscribe.

use super::helpers::html_error_with_example;
use super::list::format_task_target;
use super::params::extract_channel;
use super::BatchResult;
use crate::bot::notifier::ThrottledBot;
use crate::bot::BotHandler;
use teloxide::prelude::*;
use teloxide::types::{ChatId, ParseMode, UserId};
use teloxide::utils::html;
use tracing::{error, warn};

const UNSUB_EXAMPLE: &str = "/unsub #12 #15";

impl BotHandler {
    /// 统一退订：
    /// - `/unsub [ch=...] <#id> [#<id2> ...]`（支持空格/逗号分隔跨渠道批量退订）
    /// - `/unsub`（不带参数直接回复机器人发出的订阅推送消息）
    pub async fn handle_unsub(
        &self,
        bot: ThrottledBot,
        msg: Message,
        chat_id: ChatId,
        user_id: Option<UserId>,
        args_str: String,
    ) -> ResponseResult<()> {
        let (channel, tokens) = match extract_channel(&args_str) {
            Ok(parsed) => parsed,
            Err(err) => {
                bot.send_message(chat_id, html_error_with_example(&err, UNSUB_EXAMPLE))
                    .parse_mode(ParseMode::Html)
                    .await?;
                return Ok(());
            }
        };

        if tokens.is_empty() {
            if channel.is_none() && msg.reply_to_message().is_some() {
                return self.handle_unsub_reply(bot, msg, chat_id).await;
            }
            let example = match channel {
                Some(ch) => format!("/unsub ch={ch} #12"),
                None => UNSUB_EXAMPLE.to_string(),
            };
            bot.send_message(
                chat_id,
                html_error_with_example(
                    "请指定要退订的 #<id>（来自 /list），或不带参数回复订阅推送消息",
                    &example,
                ),
            )
            .parse_mode(ParseMode::Html)
            .await?;
            return Ok(());
        }

        let raw_items: Vec<&str> = tokens
            .iter()
            .flat_map(|token| token.split(','))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();

        if raw_items.is_empty() {
            bot.send_message(
                chat_id,
                html_error_with_example("请提供至少一个订阅编号 #<id>", UNSUB_EXAMPLE),
            )
            .parse_mode(ParseMode::Html)
            .await?;
            return Ok(());
        }

        let mut sub_ids = Vec::with_capacity(raw_items.len());
        for item in raw_items {
            if let Some(raw_id) = item.strip_prefix('#') {
                let Some(id) = raw_id.parse::<i32>().ok().filter(|id| *id > 0) else {
                    bot.send_message(
                        chat_id,
                        html_error_with_example(
                            &format!("无效的订阅编号 {item}，请使用 /list 中的 #<id>"),
                            UNSUB_EXAMPLE,
                        ),
                    )
                    .parse_mode(ParseMode::Html)
                    .await?;
                    return Ok(());
                };
                if !sub_ids.contains(&id) {
                    sub_ids.push(id);
                }
            } else if item.bytes().all(|b| b.is_ascii_digit()) {
                bot.send_message(
                    chat_id,
                    html_error_with_example(
                        "退订编号须带 # 前缀，请使用 /list 中的 #<id>（避免与画师 ID 混淆）",
                        &format!("/unsub #{item}"),
                    ),
                )
                .parse_mode(ParseMode::Html)
                .await?;
                return Ok(());
            } else {
                bot.send_message(
                    chat_id,
                    html_error_with_example(
                        &format!("不支持的参数 {item}，退订请统一使用 /list 中的 #<id>"),
                        UNSUB_EXAMPLE,
                    ),
                )
                .parse_mode(ParseMode::Html)
                .await?;
                return Ok(());
            }
        }

        let (target_chat_id, is_channel) = match self
            .resolve_subscription_target(&bot, chat_id, user_id, channel)
            .await
        {
            Ok(result) => result,
            Err(e) => {
                error!(
                    "Failed to resolve subscription target in chat {}: {:#}",
                    chat_id, e
                );
                bot.send_message(chat_id, format!("❌ {}", html::escape(&e)))
                    .parse_mode(ParseMode::Html)
                    .await?;
                return Ok(());
            }
        };

        let mut result = BatchResult::new();
        for sub_id in sub_ids {
            match self
                .delete_subscription_by_id(target_chat_id.0, sub_id)
                .await
            {
                Ok(Some((sub, task))) => {
                    result.add_success(format!(
                        "<code>#{}</code> {}",
                        sub.id,
                        format_task_target(&task)
                    ));
                }
                Ok(None) => {
                    result.add_failure(format!("<code>#{sub_id}</code>（未找到订阅）"));
                }
                Err(e) => {
                    error!(
                        "Failed to unsubscribe #{} in chat {}: {:#}",
                        sub_id, target_chat_id.0, e
                    );
                    result.add_failure(format!("<code>#{sub_id}</code>（退订失败）"));
                }
            }
        }

        let channel_suffix = (is_channel && result.has_success())
            .then(|| format!("📢 频道：<code>{}</code>\n", target_chat_id.0));
        let response = result.build_response(
            "✅ <b>已退订</b>",
            "❌ <b>退订失败</b>",
            channel_suffix.as_deref(),
        );
        bot.send_message(chat_id, response)
            .parse_mode(ParseMode::Html)
            .await?;

        Ok(())
    }

    async fn handle_unsub_reply(
        &self,
        bot: ThrottledBot,
        msg: Message,
        chat_id: ChatId,
    ) -> ResponseResult<()> {
        let Some(reply_to) = msg.reply_to_message() else {
            return Ok(());
        };
        let reply_message_id = reply_to.id.0;

        let (_msg_record, subscription, task) = match self
            .repo
            .get_message_with_subscription(chat_id.0, reply_message_id)
            .await
        {
            Ok(Some((msg_record, Some((sub, task))))) => (msg_record, sub, task),
            Ok(Some((_, None))) => {
                warn!(
                    "Subscription not found for message {} in chat {}",
                    reply_message_id, chat_id
                );
                bot.send_message(chat_id, "❌ 该消息对应的订阅已不存在")
                    .parse_mode(ParseMode::Html)
                    .await?;
                return Ok(());
            }
            Ok(None) => {
                warn!(
                    "No message record found for message {} in chat {}",
                    reply_message_id, chat_id
                );
                bot.send_message(
                    chat_id,
                    html_error_with_example(
                        "未找到该消息对应的订阅记录（请回复订阅推送消息，或按编号退订）",
                        "/unsub #12",
                    ),
                )
                .parse_mode(ParseMode::Html)
                .await?;
                return Ok(());
            }
            Err(e) => {
                error!("Failed to get message: {:#}", e);
                bot.send_message(chat_id, "❌ 查询订阅记录失败，请稍后重试")
                    .parse_mode(ParseMode::Html)
                    .await?;
                return Ok(());
            }
        };

        if task.is_none() {
            warn!(
                "Task not found for subscription {} in chat {}",
                subscription.id, chat_id
            );
            bot.send_message(chat_id, "❌ 该订阅的任务已不存在")
                .parse_mode(ParseMode::Html)
                .await?;
            return Ok(());
        }

        let deleted_task = match self
            .delete_subscription_by_id(chat_id.0, subscription.id)
            .await
        {
            Ok(Some((_, deleted_task))) => deleted_task,
            Ok(None) => {
                bot.send_message(chat_id, "❌ 该订阅已不存在")
                    .parse_mode(ParseMode::Html)
                    .await?;
                return Ok(());
            }
            Err(e) => {
                error!(
                    "Failed to delete subscription {} in chat {}: {:#}",
                    subscription.id, chat_id, e
                );
                bot.send_message(chat_id, "❌ 退订失败，请稍后重试")
                    .parse_mode(ParseMode::Html)
                    .await?;
                return Ok(());
            }
        };

        bot.send_message(
            chat_id,
            format!(
                "✅ 已退订 <code>#{}</code> {}",
                subscription.id,
                format_task_target(&deleted_task)
            ),
        )
        .parse_mode(ParseMode::Html)
        .await?;

        Ok(())
    }
}
