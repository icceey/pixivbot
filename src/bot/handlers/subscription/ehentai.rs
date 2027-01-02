use super::helpers::html_error_with_example;
use super::list::format_eh_categories;
use super::params::{
    extract_channel, looks_like_option_token, split_key_op_val, DeliveryParseOpts, DeliveryPatch,
    EhFilterPatch,
};
use crate::bot::notifier::ThrottledBot;
use crate::bot::BotHandler;
use crate::db::types::{EhFilter, EhTaskKey, SubscriptionFilter, TagFilter, TaskType};
use teloxide::prelude::*;
use teloxide::types::{ChatId, ParseMode, UserId};
use teloxide::utils::html;
use tracing::error;

const ESUB_EXAMPLE: &str = "/esub female:elf -male:yaoi r=4.5 p>=20 cat=doujinshi";

impl BotHandler {
    pub async fn handle_esub(
        &self,
        bot: ThrottledBot,
        chat_id: ChatId,
        user_id: Option<UserId>,
        args_str: String,
    ) -> ResponseResult<()> {
        if self.eh_client.is_none() {
            bot.send_message(chat_id, "E-Hentai 功能未启用")
                .parse_mode(ParseMode::Html)
                .await?;
            return Ok(());
        }

        let (channel, tokens) = match extract_channel(&args_str) {
            Ok(parsed) => parsed,
            Err(err) => {
                bot.send_message(chat_id, html_error_with_example(&err, ESUB_EXAMPLE))
                    .parse_mode(ParseMode::Html)
                    .await?;
                return Ok(());
            }
        };

        let opts = DeliveryParseOpts {
            allow_multi: true,
            allow_size: false,
            allow_clear: false,
            has_telegraph: self.has_telegraph(),
        };
        let mut del_patch = DeliveryPatch::default();
        let mut filter_patch = EhFilterPatch::default();
        let mut query_parts = Vec::new();

        for &token in &tokens {
            match del_patch.try_parse_token(token, opts) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    bot.send_message(chat_id, html_error_with_example(&err, ESUB_EXAMPLE))
                        .parse_mode(ParseMode::Html)
                        .await?;
                    return Ok(());
                }
            }
            match filter_patch.try_parse_token(token, false) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    bot.send_message(chat_id, html_error_with_example(&err, ESUB_EXAMPLE))
                        .parse_mode(ParseMode::Html)
                        .await?;
                    return Ok(());
                }
            }
            if let Some((key, _, _)) = split_key_op_val(token) {
                if key.eq_ignore_ascii_case("telegraph") {
                    bot.send_message(
                        chat_id,
                        html_error_with_example(
                            "telegraph= 已移除，请改用统一多图投递参数 multi=tg 或 multi=zip,tg",
                            "/esub female:elf multi=zip,tg",
                        ),
                    )
                    .parse_mode(ParseMode::Html)
                    .await?;
                    return Ok(());
                }
                if looks_like_option_token(token) {
                    bot.send_message(
                        chat_id,
                        html_error_with_example(&format!("不支持的参数：{token}"), ESUB_EXAMPLE),
                    )
                    .parse_mode(ParseMode::Html)
                    .await?;
                    return Ok(());
                }
            }
            // Preserve all native E-Hentai search terms including `-namespace:tag`.
            query_parts.push(token);
        }

        if query_parts.is_empty() {
            bot.send_message(
                chat_id,
                html_error_with_example("请提供 E-Hentai 搜索词", ESUB_EXAMPLE),
            )
            .parse_mode(ParseMode::Html)
            .await?;
            return Ok(());
        }

        let mut eh_filter = EhFilter::default();
        let mut cats = 0u32;
        if let Err(err) = filter_patch.apply_to(&mut eh_filter, &mut cats) {
            bot.send_message(chat_id, html_error_with_example(&err, ESUB_EXAMPLE))
                .parse_mode(ParseMode::Html)
                .await?;
            return Ok(());
        }

        let (target_chat, is_channel) = match self
            .resolve_subscription_target(&bot, chat_id, user_id, channel)
            .await
        {
            Ok(result) => result,
            Err(e) => {
                bot.send_message(chat_id, format!("❌ {}", html::escape(&e)))
                    .parse_mode(ParseMode::Html)
                    .await?;
                return Ok(());
            }
        };

        let query = query_parts.join(" ");
        let task_value = EhTaskKey::new(&query, cats, &eh_filter).to_task_value();
        let filter_config =
            (!eh_filter.is_empty()).then_some(SubscriptionFilter::Ehentai(eh_filter.clone()));
        let delivery = del_patch.into_preference();

        let sub = match self
            .create_or_update_subscription(
                target_chat.0,
                TaskType::Ehentai,
                &task_value,
                None,
                TagFilter::default(),
                filter_config,
                delivery.clone(),
            )
            .await
        {
            Ok(sub) => sub,
            Err(e) => {
                error!("Failed to create eh subscription: {:#}", e);
                bot.send_message(chat_id, "❌ 创建 E-Hentai 订阅失败，请稍后重试")
                    .parse_mode(ParseMode::Html)
                    .await?;
                return Ok(());
            }
        };

        let mut lines = vec![format!(
            "✅ 已订阅 <code>#{}</code> E-Hentai 搜索 <b>{}</b>",
            sub.id,
            html::escape(&query)
        )];
        let mut filters = Vec::new();
        let filter_display = eh_filter.format_for_display();
        if !filter_display.is_empty() {
            filters.push(filter_display);
        }
        if cats != 0 {
            let cat_display = format_eh_categories(cats);
            if !cat_display.is_empty() {
                filters.push(format!("分类 {cat_display}"));
            }
        }
        if !filters.is_empty() {
            lines.push(format!("过滤：{}", html::escape(&filters.join(" · "))));
        }
        if !delivery.is_empty() {
            lines.push(format!(
                "投递：{}",
                html::escape(&delivery.format_for_display())
            ));
        }
        if is_channel {
            lines.push(format!("📢 频道：<code>{}</code>", target_chat.0));
        }

        bot.send_message(chat_id, lines.join("\n"))
            .parse_mode(ParseMode::Html)
            .await?;

        Ok(())
    }
}
