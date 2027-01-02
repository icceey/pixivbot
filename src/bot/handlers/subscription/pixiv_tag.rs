use super::helpers::html_error_with_example;
use super::params::{
    extract_channel, looks_like_option_token, DeliveryParseOpts, DeliveryPatch,
    PixivTagFilterPatch, TagFilterPatch,
};
use crate::bot::{notifier::ThrottledBot, BotHandler};
use crate::db::types::{SubscriptionFilter, TaskType};
use teloxide::prelude::*;
use teloxide::types::{ParseMode, UserId};
use teloxide::utils::html;
use tracing::error;

const SUBTAG_EXAMPLE: &str = "/subtag 原神 v=3000 r=0.15 p=10 -AI生成";

impl BotHandler {
    pub async fn handle_sub_tag(
        &self,
        bot: ThrottledBot,
        chat_id: ChatId,
        user_id: Option<UserId>,
        args_str: String,
    ) -> ResponseResult<()> {
        if self.pixiv_client.is_none() {
            bot.send_message(chat_id, "Pixiv 功能未启用")
                .parse_mode(ParseMode::Html)
                .await?;
            return Ok(());
        }

        let (channel, tokens) = match extract_channel(&args_str) {
            Ok(parsed) => parsed,
            Err(err) => {
                bot.send_message(chat_id, html_error_with_example(&err, SUBTAG_EXAMPLE))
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
        let mut filter_patch = PixivTagFilterPatch::default();
        let mut tag_patch = TagFilterPatch::default();
        let mut words = Vec::new();

        for &token in &tokens {
            match del_patch.try_parse_token(token, opts) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    bot.send_message(chat_id, html_error_with_example(&err, SUBTAG_EXAMPLE))
                        .parse_mode(ParseMode::Html)
                        .await?;
                    return Ok(());
                }
            }
            match filter_patch.try_parse_token(token, false) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    bot.send_message(chat_id, html_error_with_example(&err, SUBTAG_EXAMPLE))
                        .parse_mode(ParseMode::Html)
                        .await?;
                    return Ok(());
                }
            }
            match tag_patch.try_parse_token(token, false) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    bot.send_message(chat_id, html_error_with_example(&err, SUBTAG_EXAMPLE))
                        .parse_mode(ParseMode::Html)
                        .await?;
                    return Ok(());
                }
            }
            if looks_like_option_token(token) {
                bot.send_message(
                    chat_id,
                    html_error_with_example(&format!("不支持的参数：{token}"), SUBTAG_EXAMPLE),
                )
                .parse_mode(ParseMode::Html)
                .await?;
                return Ok(());
            }
            words.push(token);
        }

        if words.is_empty() {
            bot.send_message(
                chat_id,
                html_error_with_example("请指定要订阅的精确标签", SUBTAG_EXAMPLE),
            )
            .parse_mode(ParseMode::Html)
            .await?;
            return Ok(());
        }

        let query = words.join(" ");
        let tag_filter = match filter_patch.into_initial_filter() {
            Ok(f) => f,
            Err(err) => {
                bot.send_message(chat_id, html_error_with_example(err, SUBTAG_EXAMPLE))
                    .parse_mode(ParseMode::Html)
                    .await?;
                return Ok(());
            }
        };

        let (target, is_channel) = match self
            .resolve_subscription_target(&bot, chat_id, user_id, channel)
            .await
        {
            Ok(target) => target,
            Err(e) => {
                error!("Tag subscription target failed: {:#}", e);
                bot.send_message(chat_id, format!("❌ {}", html::escape(&e)))
                    .parse_mode(ParseMode::Html)
                    .await?;
                return Ok(());
            }
        };

        let filter_tags = tag_patch.into_filter();
        let delivery = del_patch.into_preference();

        match self
            .create_or_update_subscription(
                target.0,
                TaskType::PixivTag,
                &query,
                None,
                filter_tags.clone(),
                Some(SubscriptionFilter::PixivTag(tag_filter.clone())),
                delivery.clone(),
            )
            .await
        {
            Ok(sub) => {
                let mut lines = vec![format!(
                    "✅ 已订阅 <code>#{}</code> Pixiv 标签热榜 <b>{}</b>",
                    sub.id,
                    html::escape(&query)
                )];
                let mut filter_parts = vec![tag_filter.format_for_display()];
                if !filter_tags.is_empty() {
                    filter_parts.push(filter_tags.format_plain());
                }
                lines.push(format!("过滤：{}", html::escape(&filter_parts.join(" · "))));
                if !delivery.is_empty() {
                    lines.push(format!(
                        "投递：{}",
                        html::escape(&delivery.format_for_display())
                    ));
                }
                if is_channel {
                    lines.push(format!("📢 频道：<code>{}</code>", target.0));
                }
                bot.send_message(chat_id, lines.join("\n"))
                    .parse_mode(ParseMode::Html)
                    .await?;
            }
            Err(e) => {
                error!("Failed to save tag subscription: {:#}", e);
                bot.send_message(chat_id, "❌ 保存标签热榜订阅失败，请稍后重试")
                    .parse_mode(ParseMode::Html)
                    .await?;
            }
        }
        Ok(())
    }
}
