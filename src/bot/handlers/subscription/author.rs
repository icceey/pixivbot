use super::helpers::html_error_with_example;
use super::params::{
    extract_channel, looks_like_option_token, DeliveryParseOpts, DeliveryPatch, TagFilterPatch,
};
use super::BatchResult;
use crate::bot::notifier::ThrottledBot;
use crate::bot::BotHandler;
use crate::db::types::TaskType;
use teloxide::prelude::*;
use teloxide::types::{ChatAction, ChatId, ParseMode, UserId};
use teloxide::utils::html;
use tracing::{error, warn};

const SUB_EXAMPLE: &str = "/sub 123456,789012 +原神 -R-18";

impl BotHandler {
    /// 订阅 Pixiv 画师
    pub async fn handle_sub_author(
        &self,
        bot: ThrottledBot,
        chat_id: ChatId,
        user_id: Option<UserId>,
        args_str: String,
    ) -> ResponseResult<()> {
        let Some(pixiv_client) = &self.pixiv_client else {
            bot.send_message(chat_id, "Pixiv 功能未启用")
                .parse_mode(ParseMode::Html)
                .await?;
            return Ok(());
        };

        if let Err(e) = bot.send_chat_action(chat_id, ChatAction::Typing).await {
            warn!("Failed to set chat action for chat {}: {:#}", chat_id, e);
        }

        let (channel, tokens) = match extract_channel(&args_str) {
            Ok(parsed) => parsed,
            Err(err) => {
                bot.send_message(chat_id, html_error_with_example(&err, SUB_EXAMPLE))
                    .parse_mode(ParseMode::Html)
                    .await?;
                return Ok(());
            }
        };

        let opts = DeliveryParseOpts {
            allow_multi: true,
            allow_size: true,
            allow_clear: false,
            has_telegraph: self.has_telegraph(),
        };
        let mut del_patch = DeliveryPatch::default();
        let mut tag_patch = TagFilterPatch::default();
        let mut positionals = Vec::new();

        for &token in &tokens {
            match del_patch.try_parse_token(token, opts) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    bot.send_message(chat_id, html_error_with_example(&err, SUB_EXAMPLE))
                        .parse_mode(ParseMode::Html)
                        .await?;
                    return Ok(());
                }
            }
            match tag_patch.try_parse_token(token, false) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    bot.send_message(chat_id, html_error_with_example(&err, SUB_EXAMPLE))
                        .parse_mode(ParseMode::Html)
                        .await?;
                    return Ok(());
                }
            }
            if looks_like_option_token(token) {
                bot.send_message(
                    chat_id,
                    html_error_with_example(&format!("不支持的参数：{token}"), SUB_EXAMPLE),
                )
                .parse_mode(ParseMode::Html)
                .await?;
                return Ok(());
            }
            positionals.push(token);
        }

        let author_ids: Vec<&str> = positionals
            .into_iter()
            .flat_map(|token| token.split(','))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();

        if author_ids.is_empty() {
            bot.send_message(
                chat_id,
                html_error_with_example("请提供至少一个 Pixiv 画师 ID", SUB_EXAMPLE),
            )
            .parse_mode(ParseMode::Html)
            .await?;
            return Ok(());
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

        let filter_tags = tag_patch.into_filter();
        let delivery = del_patch.into_preference();

        let mut result = BatchResult::new();
        for author_id_str in author_ids {
            let author_id = match author_id_str.parse::<u64>() {
                Ok(id) => id,
                Err(_) => {
                    result.add_failure(format!(
                        "<code>{}</code>（无效 ID）",
                        html::escape(author_id_str)
                    ));
                    continue;
                }
            };

            let author_name = match pixiv_client.get_user_detail(author_id).await {
                Ok(user) => user.name,
                Err(e) => {
                    error!("Failed to get user detail for {}: {:#}", author_id, e);
                    result.add_failure(format!("<code>{author_id}</code>（未找到画师）"));
                    continue;
                }
            };

            match self
                .create_or_update_subscription(
                    target_chat_id.0,
                    TaskType::Author,
                    author_id_str,
                    Some(&author_name),
                    filter_tags.clone(),
                    None,
                    delivery.clone(),
                )
                .await
            {
                Ok(sub) => {
                    result.add_success(format!(
                        "<code>#{}</code> 画师 <b>{}</b>（<code>{}</code>）",
                        sub.id,
                        html::escape(&author_name),
                        author_id
                    ));
                }
                Err(e) => {
                    error!("Failed to subscribe to author {}: {:#}", author_id, e);
                    result.add_failure(format!("<code>{author_id}</code>（订阅失败）"));
                }
            }
        }

        let mut suffix_lines = Vec::new();
        if !filter_tags.is_empty() {
            suffix_lines.push(format!(
                "过滤：{}",
                html::escape(&filter_tags.format_plain())
            ));
        }
        if !delivery.is_empty() {
            suffix_lines.push(format!(
                "投递：{}",
                html::escape(&delivery.format_for_display())
            ));
        }
        if is_channel {
            suffix_lines.push(format!("📢 频道：<code>{}</code>", target_chat_id.0));
        }
        let suffix = (!suffix_lines.is_empty()).then(|| format!("{}\n", suffix_lines.join("\n")));

        let response = result.build_response(
            "✅ <b>已订阅 Pixiv 画师</b>",
            "❌ <b>订阅失败</b>",
            suffix.as_deref(),
        );

        bot.send_message(chat_id, response)
            .parse_mode(ParseMode::Html)
            .await?;

        Ok(())
    }
}
