use super::helpers::html_error_with_example;
use super::params::{
    extract_channel, looks_like_option_token, DeliveryParseOpts, DeliveryPatch, TagFilterPatch,
};
use crate::bot::notifier::ThrottledBot;
use crate::bot::BotHandler;
use crate::db::types::TaskType;
use crate::pixiv::model::RankingMode;
use teloxide::prelude::*;
use teloxide::types::{ChatAction, ChatId, ParseMode, UserId};
use teloxide::utils::html;
use tracing::{error, warn};

const SUBRANK_EXAMPLE: &str = "/subrank day -AI生成 multi=album";

impl BotHandler {
    /// 订阅 Pixiv 排行榜
    pub async fn handle_sub_ranking(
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

        if let Err(e) = bot.send_chat_action(chat_id, ChatAction::Typing).await {
            warn!("Failed to set chat action for chat {}: {:#}", chat_id, e);
        }

        let (channel, tokens) = match extract_channel(&args_str) {
            Ok(parsed) => parsed,
            Err(err) => {
                bot.send_message(chat_id, html_error_with_example(&err, SUBRANK_EXAMPLE))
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
                    bot.send_message(chat_id, html_error_with_example(&err, SUBRANK_EXAMPLE))
                        .parse_mode(ParseMode::Html)
                        .await?;
                    return Ok(());
                }
            }
            match tag_patch.try_parse_token(token, false) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    bot.send_message(chat_id, html_error_with_example(&err, SUBRANK_EXAMPLE))
                        .parse_mode(ParseMode::Html)
                        .await?;
                    return Ok(());
                }
            }
            if looks_like_option_token(token) {
                bot.send_message(
                    chat_id,
                    html_error_with_example(&format!("不支持的参数：{token}"), SUBRANK_EXAMPLE),
                )
                .parse_mode(ParseMode::Html)
                .await?;
                return Ok(());
            }
            positionals.push(token);
        }

        let [mode_token] = positionals.as_slice() else {
            let modes = RankingMode::all_modes().join(", ");
            bot.send_message(
                chat_id,
                format!(
                    "❌ 请指定一个排行榜模式（可用：<code>{}</code>）\n示例：<code>{}</code>",
                    html::escape(&modes),
                    html::escape(SUBRANK_EXAMPLE)
                ),
            )
            .parse_mode(ParseMode::Html)
            .await?;
            return Ok(());
        };

        let Some(mode) = RankingMode::from_str(mode_token) else {
            let modes = RankingMode::all_modes().join(", ");
            bot.send_message(
                chat_id,
                format!(
                    "❌ 无效的排行榜模式 <code>{}</code>（可用：<code>{}</code>）\n示例：<code>{}</code>",
                    html::escape(mode_token),
                    html::escape(&modes),
                    html::escape(SUBRANK_EXAMPLE)
                ),
            )
            .parse_mode(ParseMode::Html)
            .await?;
            return Ok(());
        };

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

        match self
            .create_or_update_subscription(
                target_chat_id.0,
                TaskType::Ranking,
                mode.as_str(),
                None,
                filter_tags.clone(),
                None,
                delivery.clone(),
            )
            .await
        {
            Ok(sub) => {
                let mut lines = vec![format!(
                    "✅ 已订阅 <code>#{}</code> Pixiv 排行榜 <b>{}</b>（<code>{}</code>）",
                    sub.id,
                    html::escape(mode.display_name()),
                    html::escape(mode.as_str())
                )];
                if !filter_tags.is_empty() {
                    lines.push(format!(
                        "过滤：{}",
                        html::escape(&filter_tags.format_plain())
                    ));
                }
                if !delivery.is_empty() {
                    lines.push(format!(
                        "投递：{}",
                        html::escape(&delivery.format_for_display())
                    ));
                }
                if is_channel {
                    lines.push(format!("📢 频道：<code>{}</code>", target_chat_id.0));
                }
                bot.send_message(chat_id, lines.join("\n"))
                    .parse_mode(ParseMode::Html)
                    .await?;
            }
            Err(e) => {
                error!("Failed to subscribe to ranking {}: {:#}", mode.as_str(), e);
                bot.send_message(chat_id, "❌ 创建排行榜订阅失败，请稍后重试")
                    .parse_mode(ParseMode::Html)
                    .await?;
            }
        }

        Ok(())
    }
}
