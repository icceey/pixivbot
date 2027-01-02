//! `/edit [ch=...] #<id> <args...>` — incremental patch on an existing subscription.

use super::helpers::html_error_with_example;
use super::list::{format_subscription_filters, format_task_target};
use super::params::{
    extract_channel, BooruFilterPatch, DeliveryParseOpts, DeliveryPatch, EhFilterPatch,
    PixivTagFilterPatch, TagFilterPatch,
};
use crate::bot::notifier::ThrottledBot;
use crate::bot::BotHandler;
use crate::db::entities::tasks;
use crate::db::repo::SubscriptionCollisionError;
use crate::db::types::{BooruTaskKey, EhTaskKey, SubscriptionFilter, TaskType};
use teloxide::prelude::*;
use teloxide::types::{ChatId, ParseMode, UserId};
use teloxide::utils::html;
use tracing::error;

const EDIT_EXAMPLE: &str = "/edit #12 +原神 single=photo,file";

impl BotHandler {
    /// 增量编辑已有订阅的过滤条件或投递策略
    pub async fn handle_edit(
        &self,
        bot: ThrottledBot,
        chat_id: ChatId,
        user_id: Option<UserId>,
        args_str: String,
    ) -> ResponseResult<()> {
        let (channel, tokens) = match extract_channel(&args_str) {
            Ok(parsed) => parsed,
            Err(err) => {
                bot.send_message(chat_id, html_error_with_example(&err, EDIT_EXAMPLE))
                    .parse_mode(ParseMode::Html)
                    .await?;
                return Ok(());
            }
        };

        let Some((&id_token, patch_tokens)) = tokens.split_first() else {
            bot.send_message(
                chat_id,
                html_error_with_example("请提供订阅编号和要修改的参数", EDIT_EXAMPLE),
            )
            .parse_mode(ParseMode::Html)
            .await?;
            return Ok(());
        };

        let sub_id = match parse_hash_sub_id(id_token) {
            Ok(id) => id,
            Err(cause) => {
                bot.send_message(chat_id, html_error_with_example(&cause, EDIT_EXAMPLE))
                    .parse_mode(ParseMode::Html)
                    .await?;
                return Ok(());
            }
        };

        if patch_tokens.is_empty() {
            bot.send_message(
                chat_id,
                html_error_with_example(
                    "请至少指定一项要修改或清除（-）的参数",
                    &format!("/edit #{sub_id} single=photo,file"),
                ),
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

        let (sub, task) = match self
            .repo
            .get_subscription_with_task(target_chat_id.0, sub_id)
            .await
        {
            Ok(Some(found)) => found,
            Ok(None) => {
                bot.send_message(
                    chat_id,
                    format!(
                        "❌ 未找到订阅 <code>#{sub_id}</code>，请使用 <code>/list</code> 查看编号"
                    ),
                )
                .parse_mode(ParseMode::Html)
                .await?;
                return Ok(());
            }
            Err(e) => {
                error!(
                    "Failed to load subscription #{} in chat {}: {:#}",
                    sub_id, target_chat_id.0, e
                );
                bot.send_message(chat_id, "❌ 查询订阅失败，请稍后重试")
                    .parse_mode(ParseMode::Html)
                    .await?;
                return Ok(());
            }
        };

        let mut new_filter_tags = sub.filter_tags.clone();
        let mut new_filter_config = sub.filter_config.clone();
        let mut new_delivery = sub.delivery.clone();
        let mut new_task_value = task.value.clone();

        let patch_result = match task.r#type {
            TaskType::Author | TaskType::Ranking => {
                self.patch_pixiv_basic(patch_tokens, &mut new_filter_tags, &mut new_delivery)
            }
            TaskType::PixivTag => self.patch_pixiv_tag(
                patch_tokens,
                sub.pixiv_tag_filter().cloned().unwrap_or_default(),
                &mut new_filter_tags,
                &mut new_filter_config,
                &mut new_delivery,
            ),
            TaskType::BooruTag | TaskType::BooruRanking => self.patch_booru(
                &task,
                patch_tokens,
                sub.booru_filter().cloned().unwrap_or_default(),
                &mut new_filter_tags,
                &mut new_filter_config,
                &mut new_delivery,
                &mut new_task_value,
            ),
            TaskType::Ehentai => self.patch_ehentai(
                &task,
                patch_tokens,
                sub.eh_filter().cloned().unwrap_or_default(),
                &mut new_filter_config,
                &mut new_delivery,
                &mut new_task_value,
            ),
        };

        if let Err((cause, example)) = patch_result {
            bot.send_message(chat_id, html_error_with_example(&cause, &example))
                .parse_mode(ParseMode::Html)
                .await?;
            return Ok(());
        }

        let (updated_sub, updated_task) = if new_task_value == task.value {
            match self
                .repo
                .update_subscription_config(
                    target_chat_id.0,
                    sub.id,
                    new_filter_tags,
                    new_filter_config,
                    new_delivery,
                )
                .await
            {
                Ok(updated) => (updated, task),
                Err(e) => {
                    error!(
                        "Failed to update subscription #{} in chat {}: {:#}",
                        sub.id, target_chat_id.0, e
                    );
                    bot.send_message(chat_id, "❌ 保存订阅修改失败，请稍后重试")
                        .parse_mode(ParseMode::Html)
                        .await?;
                    return Ok(());
                }
            }
        } else {
            let new_task = match self
                .repo
                .get_or_create_task(task.r#type, new_task_value, task.author_name.clone())
                .await
            {
                Ok(t) => t,
                Err(e) => {
                    error!(
                        "Failed to create target task for /edit #{} in chat {}: {:#}",
                        sub.id, target_chat_id.0, e
                    );
                    bot.send_message(chat_id, "❌ 保存订阅修改失败，请稍后重试")
                        .parse_mode(ParseMode::Html)
                        .await?;
                    return Ok(());
                }
            };

            match self
                .repo
                .rebind_subscription_task_and_config(
                    target_chat_id.0,
                    sub.id,
                    new_task.id,
                    new_filter_tags,
                    new_filter_config,
                    new_delivery,
                )
                .await
            {
                Ok(updated) => {
                    self.cleanup_orphaned_task(task.id, task.r#type, &task.value)
                        .await;
                    (updated, new_task)
                }
                Err(e) => {
                    if new_task.id != task.id {
                        self.cleanup_orphaned_task(new_task.id, new_task.r#type, &new_task.value)
                            .await;
                    }
                    if e.downcast_ref::<SubscriptionCollisionError>().is_some() {
                        bot.send_message(
                            chat_id,
                            "❌ 修改后的筛选条件与当前聊天的另一条订阅重复，请改用 <code>/list</code> 查看现有订阅",
                        )
                        .parse_mode(ParseMode::Html)
                        .await?;
                        return Ok(());
                    }
                    error!(
                        "Failed to rebind subscription #{} in chat {}: {:#}",
                        sub.id, target_chat_id.0, e
                    );
                    bot.send_message(chat_id, "❌ 保存订阅修改失败，请稍后重试")
                        .parse_mode(ParseMode::Html)
                        .await?;
                    return Ok(());
                }
            }
        };

        let mut lines = vec![format!(
            "✅ 已更新 <code>#{}</code> {}",
            updated_sub.id,
            format_task_target(&updated_task)
        )];
        let filter_summary = format_subscription_filters(&updated_sub, &updated_task);
        if !filter_summary.is_empty() {
            lines.push(format!("过滤：{}", html::escape(&filter_summary)));
        }
        let delivery_summary = updated_sub.delivery.format_for_display();
        if !delivery_summary.is_empty() {
            lines.push(format!("投递：{}", html::escape(&delivery_summary)));
        }
        if is_channel {
            lines.push(format!("频道：<code>{}</code>", target_chat_id.0));
        }

        bot.send_message(chat_id, lines.join("\n"))
            .parse_mode(ParseMode::Html)
            .await?;

        Ok(())
    }

    fn patch_pixiv_basic(
        &self,
        tokens: &[&str],
        filter_tags: &mut crate::db::types::TagFilter,
        delivery: &mut crate::db::types::DeliveryPreference,
    ) -> Result<(), (String, String)> {
        let example = "/edit #12 +原神 -R-18 single=photo,file size=orig".to_string();
        let opts = DeliveryParseOpts {
            allow_multi: true,
            allow_size: true,
            allow_clear: true,
            has_telegraph: self.has_telegraph(),
        };
        let mut del_patch = DeliveryPatch::default();
        let mut tag_patch = TagFilterPatch::default();

        for &token in tokens {
            if del_patch
                .try_parse_token(token, opts)
                .map_err(|e| (e, example.clone()))?
            {
                continue;
            }
            if tag_patch
                .try_parse_token(token, true)
                .map_err(|e| (e, example.clone()))?
            {
                continue;
            }
            return Err((format!("不支持的参数：{token}"), example));
        }

        tag_patch.apply_to(filter_tags);
        del_patch.apply_to(delivery);
        Ok(())
    }

    fn patch_pixiv_tag(
        &self,
        tokens: &[&str],
        mut current: crate::db::types::PixivTagFilter,
        filter_tags: &mut crate::db::types::TagFilter,
        filter_config: &mut Option<SubscriptionFilter>,
        delivery: &mut crate::db::types::DeliveryPreference,
    ) -> Result<(), (String, String)> {
        let example = "/edit #15 v=5000 r=0.2 p=- -AI生成".to_string();
        let opts = DeliveryParseOpts {
            allow_multi: true,
            allow_size: true,
            allow_clear: true,
            has_telegraph: self.has_telegraph(),
        };
        let mut del_patch = DeliveryPatch::default();
        let mut tag_patch = TagFilterPatch::default();
        let mut filter_patch = PixivTagFilterPatch::default();

        for &token in tokens {
            if del_patch
                .try_parse_token(token, opts)
                .map_err(|e| (e, example.clone()))?
            {
                continue;
            }
            if filter_patch
                .try_parse_token(token, true)
                .map_err(|e| (e, example.clone()))?
            {
                continue;
            }
            if tag_patch
                .try_parse_token(token, true)
                .map_err(|e| (e, example.clone()))?
            {
                continue;
            }
            return Err((format!("不支持的参数：{token}"), example));
        }

        filter_patch.apply_to(&mut current);
        current
            .validate()
            .map_err(|e| (e.to_string(), example.clone()))?;
        tag_patch.apply_to(filter_tags);
        del_patch.apply_to(delivery);
        *filter_config = Some(SubscriptionFilter::PixivTag(current));
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn patch_booru(
        &self,
        task: &tasks::Model,
        tokens: &[&str],
        mut current: crate::db::types::BooruFilter,
        filter_tags: &mut crate::db::types::TagFilter,
        filter_config: &mut Option<SubscriptionFilter>,
        delivery: &mut crate::db::types::DeliveryPreference,
        new_task_value: &mut String,
    ) -> Result<(), (String, String)> {
        let example = "/edit #18 s=80 r=s -sketch single=photo,file".to_string();
        let key = BooruTaskKey::parse(&task.value)
            .ok_or_else(|| ("无法解析当前 Booru 订阅任务".to_string(), example.clone()))?;

        let opts = DeliveryParseOpts {
            allow_multi: false,
            allow_size: false,
            allow_clear: true,
            has_telegraph: self.has_telegraph(),
        };
        let mut del_patch = DeliveryPatch::default();
        let mut tag_patch = TagFilterPatch::default();
        let mut filter_patch = BooruFilterPatch::default();

        for &token in tokens {
            if del_patch
                .try_parse_token(token, opts)
                .map_err(|e| (e, example.clone()))?
            {
                continue;
            }
            if filter_patch
                .try_parse_token(token, false, true)
                .map_err(|e| (e, example.clone()))?
            {
                continue;
            }
            if tag_patch
                .try_parse_token(token, true)
                .map_err(|e| (e, example.clone()))?
            {
                continue;
            }
            return Err((format!("不支持的参数：{token}"), example));
        }

        filter_patch.apply_to(&mut current);

        if current.fav_count_min.is_some() {
            if let Some(site) = self.booru_registry.get(&key.site) {
                if !site.config.engine_type.supports_fav_count() {
                    return Err((format!("{} 不支持 fav 过滤", key.site), example));
                }
            }
        }

        let updated_key = match task.r#type {
            TaskType::BooruTag => BooruTaskKey::new_tag(&key.site, &key.tags, &current),
            TaskType::BooruRanking => {
                let mode = key
                    .ranking
                    .ok_or_else(|| ("无法解析当前 Booru 排行模式".to_string(), example.clone()))?;
                BooruTaskKey::new_ranking(&key.site, &key.tags, mode, &current)
            }
            _ => unreachable!("checked above"),
        };

        tag_patch.apply_to(filter_tags);
        del_patch.apply_to(delivery);
        *filter_config = (!current.is_empty()).then_some(SubscriptionFilter::Booru(current));
        *new_task_value = updated_key.to_task_value();
        Ok(())
    }

    fn patch_ehentai(
        &self,
        task: &tasks::Model,
        tokens: &[&str],
        mut current: crate::db::types::EhFilter,
        filter_config: &mut Option<SubscriptionFilter>,
        delivery: &mut crate::db::types::DeliveryPreference,
        new_task_value: &mut String,
    ) -> Result<(), (String, String)> {
        let example = "/edit #21 r=4.8 p>=20 multi=zip,tg".to_string();
        let key = EhTaskKey::parse(&task.value).ok_or_else(|| {
            (
                "无法解析当前 E-Hentai 订阅任务".to_string(),
                example.clone(),
            )
        })?;
        let mut categories = key.category_bitmask;

        let opts = DeliveryParseOpts {
            allow_multi: true,
            allow_size: false,
            allow_clear: true,
            has_telegraph: self.has_telegraph(),
        };
        let mut del_patch = DeliveryPatch::default();
        let mut filter_patch = EhFilterPatch::default();

        for &token in tokens {
            if del_patch
                .try_parse_token(token, opts)
                .map_err(|e| (e, example.clone()))?
            {
                continue;
            }
            if filter_patch
                .try_parse_token(token, true)
                .map_err(|e| (e, example.clone()))?
            {
                continue;
            }
            return Err((
                format!(
                    "E-Hentai 订阅不支持参数：{token}（支持 r=、p>=/p<=、cat=、single=、multi=）"
                ),
                example,
            ));
        }

        filter_patch
            .apply_to(&mut current, &mut categories)
            .map_err(|e| (e, example.clone()))?;
        del_patch.apply_to(delivery);
        *filter_config =
            (!current.is_empty()).then_some(SubscriptionFilter::Ehentai(current.clone()));
        *new_task_value = EhTaskKey::new(&key.query, categories, &current).to_task_value();
        Ok(())
    }
}

fn parse_hash_sub_id(token: &str) -> Result<i32, String> {
    if let Some(raw) = token.strip_prefix('#') {
        raw.parse::<i32>()
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(|| format!("无效的订阅编号：{token}，请使用 /list 中的 #<id>"))
    } else if !token.is_empty() && token.bytes().all(|b| b.is_ascii_digit()) {
        Err(format!(
            "订阅编号须带 # 前缀（请先用 /list 确认编号，例如 #{token}）"
        ))
    } else {
        Err(format!("首个参数须为订阅编号 #<id>，收到：{token}"))
    }
}
