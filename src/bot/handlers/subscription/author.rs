use super::BatchResult;
use crate::bot::notifier::ThrottledBot;
use crate::bot::BotHandler;
use crate::db::entities::tasks;
use crate::db::types::{BooruTaskKey, DeliveryPreference, EhTaskKey, TagFilter, TaskType};
use crate::pixiv::model::RankingMode;
use crate::utils::args;
use teloxide::prelude::*;
use teloxide::types::{ChatAction, ChatId, ParseMode, UserId};
use teloxide::utils::markdown;
use tracing::{error, warn};

impl BotHandler {
    /// 订阅 Pixiv 作者
    pub async fn handle_sub_author(
        &self,
        bot: ThrottledBot,
        chat_id: ChatId,
        user_id: Option<UserId>,
        args_str: String,
    ) -> ResponseResult<()> {
        let Some(pixiv_client) = &self.pixiv_client else {
            bot.send_message(chat_id, "Pixiv 功能未启用").await?;
            return Ok(());
        };

        if let Err(e) = bot.send_chat_action(chat_id, ChatAction::Typing).await {
            warn!("Failed to set chat action for chat {}: {:#}", chat_id, e);
        }

        let parsed = args::parse_args(&args_str);

        let (target_chat_id, is_channel) = match self
            .resolve_subscription_target(&bot, chat_id, user_id, parsed.channel)
            .await
        {
            Ok(result) => result,
            Err(e) => {
                error!(
                    "Failed to resolve subscription target in chat {}: {:#}",
                    chat_id, e
                );
                bot.send_message(chat_id, "❌ 频道ID无效或无法访问").await?;
                return Ok(());
            }
        };

        let parts: Vec<&str> = parsed.remaining.split_whitespace().collect();

        if parts.is_empty() {
            bot.send_message(
                chat_id,
                "❌ 用法: `/sub [ch=<频道ID>] <id,...> [+tag1 -tag2]`",
            )
            .parse_mode(ParseMode::MarkdownV2)
            .await?;
            return Ok(());
        }

        let author_ids: Vec<&str> = parts[0]
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();

        if author_ids.is_empty() {
            bot.send_message(chat_id, "❌ 请提供至少一个作者 ID")
                .await?;
            return Ok(());
        }

        let filter_tags = TagFilter::parse_from_args(&parts[1..]);

        let mut result = BatchResult::new();

        for author_id_str in author_ids {
            let author_id = match author_id_str.parse::<u64>() {
                Ok(id) => id,
                Err(_) => {
                    result.add_failure(format!("`{}` \\(无效 ID\\)", author_id_str));
                    continue;
                }
            };

            let author_name = match pixiv_client.get_user_detail(author_id).await {
                Ok(user) => user.name,
                Err(e) => {
                    error!("Failed to get user detail for {}: {:#}", author_id, e);
                    result.add_failure(format!("`{}` \\(未找到\\)", author_id));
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
                    DeliveryPreference::default(),
                )
                .await
            {
                Ok(_) => {
                    result.add_success(format!(
                        "*{}* \\(ID: `{}`\\)",
                        markdown::escape(&author_name),
                        author_id
                    ));
                }
                Err(e) => {
                    error!("Failed to subscribe to author {}: {:#}", author_id, e);
                    result.add_failure(format!("`{}` \\(订阅失败\\)", author_id));
                }
            }
        }

        let mut suffix_parts = Vec::new();
        if !filter_tags.is_empty() {
            suffix_parts.push(format!("🏷 {}", filter_tags.format_for_display()));
        }
        if is_channel {
            suffix_parts.push(format!("📢 频道: `{}`", target_chat_id.0));
        }
        let filter_suffix = if suffix_parts.is_empty() {
            None
        } else {
            Some(format!("\n{}", suffix_parts.join("\n")))
        };

        let response =
            result.build_response("✅ 成功订阅:", "❌ 订阅失败:", filter_suffix.as_deref());

        bot.send_message(chat_id, response)
            .parse_mode(ParseMode::MarkdownV2)
            .await?;

        Ok(())
    }

    /// 取消订阅（支持跨渠道 `#<id>` 批量退订，并兼容裸 Pixiv 作者 ID）
    pub async fn handle_unsub_author(
        &self,
        bot: ThrottledBot,
        chat_id: ChatId,
        user_id: Option<UserId>,
        args_str: String,
    ) -> ResponseResult<()> {
        let parsed = args::parse_args(&args_str);

        let (target_chat_id, is_channel) = match self
            .resolve_subscription_target(&bot, chat_id, user_id, parsed.channel)
            .await
        {
            Ok(result) => result,
            Err(e) => {
                error!(
                    "Failed to resolve subscription target in chat {}: {:#}",
                    chat_id, e
                );
                bot.send_message(chat_id, "❌ 频道ID无效或无法访问").await?;
                return Ok(());
            }
        };

        let ids_str = parsed.remaining.trim();

        if ids_str.is_empty() {
            bot.send_message(
                chat_id,
                "❌ 用法: `/unsub [ch=<频道ID>] <#id ...>` 或 `<author_id,...>`",
            )
            .parse_mode(ParseMode::MarkdownV2)
            .await?;
            return Ok(());
        }

        let tokens: Vec<&str> = ids_str
            .split(|c: char| c == ',' || c.is_whitespace())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();

        let mut result = BatchResult::new();

        for token in tokens {
            if let Some(raw_id) = token.strip_prefix('#') {
                let Some(sub_id) = raw_id.parse::<i32>().ok().filter(|id| *id > 0) else {
                    result.add_failure(format!("`{}` \\(无效订阅 ID\\)", escape_md_code(token)));
                    continue;
                };
                match self
                    .delete_subscription_by_id(target_chat_id.0, sub_id)
                    .await
                {
                    Ok(Some((sub, task))) => {
                        result.add_success(format!(
                            "`#{}` {}",
                            sub.id,
                            format_deleted_task_display(&task)
                        ));
                    }
                    Ok(None) => {
                        result.add_failure(format!("`#{}` \\(未找到订阅\\)", sub_id));
                    }
                    Err(e) => {
                        error!(
                            "Failed to unsubscribe #{} in chat {}: {:#}",
                            sub_id, target_chat_id.0, e
                        );
                        result.add_failure(format!("`#{}` \\(取消订阅失败\\)", sub_id));
                    }
                }
            } else {
                match self
                    .delete_subscription(target_chat_id.0, TaskType::Author, token)
                    .await
                {
                    Ok(author_name) => {
                        let display = if let Some(name) = author_name {
                            format!(
                                "*{}* \\(ID: `{}`\\)",
                                markdown::escape(&name),
                                escape_md_code(token)
                            )
                        } else {
                            format!("`{}`", escape_md_code(token))
                        };
                        result.add_success(display);
                    }
                    Err(e) => {
                        error!("Failed to unsubscribe from author {}: {:#}", token, e);
                        result.add_failure(format!("`{}` \\(未找到订阅\\)", escape_md_code(token)));
                    }
                }
            }
        }

        let mut response = result.build_response("✅ 成功取消订阅:", "❌ 取消订阅失败:", None);
        if is_channel && result.has_success() {
            response.push_str(&format!("\n📢 频道: `{}`", target_chat_id.0));
        }
        bot.send_message(chat_id, response)
            .parse_mode(ParseMode::MarkdownV2)
            .await?;

        Ok(())
    }

    /// 通过回复消息取消订阅
    pub async fn handle_unsub_this(
        &self,
        bot: ThrottledBot,
        msg: Message,
        chat_id: ChatId,
    ) -> ResponseResult<()> {
        let reply_to = match msg.reply_to_message() {
            Some(reply) => reply,
            None => {
                bot.send_message(chat_id, "❌ 请回复一条订阅推送消息来取消对应的订阅")
                    .await?;
                return Ok(());
            }
        };

        let reply_message_id = reply_to.id.0;

        let message_info = match self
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
                bot.send_message(chat_id, "❌ 该订阅已不存在").await?;
                return Ok(());
            }
            Ok(None) => {
                warn!(
                    "No message record found for message {} in chat {}",
                    reply_message_id, chat_id
                );
                bot.send_message(chat_id, "❌ 未找到该消息对应的订阅记录")
                    .await?;
                return Ok(());
            }
            Err(e) => {
                error!("Failed to get message: {:#}", e);
                bot.send_message(chat_id, "❌ 查询订阅记录失败").await?;
                return Ok(());
            }
        };

        let (_msg_record, subscription, task) = message_info;
        if task.is_none() {
            warn!(
                "Task not found for subscription {} in chat {}",
                subscription.id, chat_id
            );
            bot.send_message(chat_id, "❌ 该订阅的任务已不存在").await?;
            return Ok(());
        }

        let deleted_task = match self
            .delete_subscription_by_id(chat_id.0, subscription.id)
            .await
        {
            Ok(Some((_, deleted_task))) => deleted_task,
            Ok(None) => {
                bot.send_message(chat_id, "❌ 该订阅已不存在").await?;
                return Ok(());
            }
            Err(e) => {
                error!(
                    "Failed to delete subscription {} in chat {}: {:#}",
                    subscription.id, chat_id, e
                );
                bot.send_message(chat_id, "❌ 取消订阅失败").await?;
                return Ok(());
            }
        };

        let display_name = format_deleted_task_display(&deleted_task);

        bot.send_message(chat_id, format!("✅ 成功取消订阅 {}", display_name))
            .parse_mode(ParseMode::MarkdownV2)
            .await?;

        Ok(())
    }
}

fn escape_md_code(value: &str) -> String {
    value.replace('\\', "\\\\").replace('`', "\\`")
}

fn format_deleted_task_display(task: &tasks::Model) -> String {
    match task.r#type {
        TaskType::Author => {
            if let Some(ref name) = task.author_name {
                format!(
                    "作者 *{}* \\(ID: `{}`\\)",
                    markdown::escape(name),
                    escape_md_code(&task.value)
                )
            } else {
                format!("作者 `{}`", escape_md_code(&task.value))
            }
        }
        TaskType::Ranking => match RankingMode::from_str(&task.value) {
            Some(mode) => markdown::escape(mode.display_name()),
            None => format!("排行榜 `{}`", escape_md_code(&task.value)),
        },
        TaskType::PixivTag => format!("标签热榜 {}", markdown::escape(&task.value)),
        TaskType::BooruTag => {
            let label = BooruTaskKey::parse(&task.value)
                .map(|key| {
                    if key.tags.is_empty() {
                        format!("{} (all)", key.site)
                    } else {
                        format!("{}:{}", key.site, key.tags)
                    }
                })
                .unwrap_or_else(|| task.value.clone());
            format!("Booru标签 `{}`", escape_md_code(&label))
        }
        TaskType::BooruRanking => {
            let label = task
                .author_name
                .clone()
                .unwrap_or_else(|| task.value.clone());
            format!("Booru排行 `{}`", escape_md_code(&label))
        }
        TaskType::Ehentai => {
            let query = EhTaskKey::parse(&task.value)
                .map(|key| key.query)
                .unwrap_or_else(|| task.value.clone());
            format!(
                "{} `{}`",
                markdown::escape("E-Hentai"),
                escape_md_code(&query)
            )
        }
    }
}
