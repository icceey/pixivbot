use crate::bot::notifier::ThrottledBot;
use crate::bot::BotHandler;
use crate::db::types::{
    BooruFilter, BooruRankingMode, BooruTaskKey, DeliveryPreference, OrderbyKind,
    SubscriptionFilter, TagFilter, TaskType,
};
use crate::utils::args;
use crate::utils::duration::{duration_to_key, parse_duration};
use booru_client::{BooruEngineType, BooruRating, PopularScale};
use teloxide::prelude::*;
use teloxide::types::{ChatId, ParseMode, UserId};
use teloxide::utils::markdown;
use tracing::{error, warn};

impl BotHandler {
    pub async fn handle_bsub(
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

        let parts: Vec<&str> = parsed.remaining.split_whitespace().collect();

        let Some((site_tags_str, rest)) = take_first_positional(&parts, |part| {
            part.starts_with("order=") || is_booru_filter_token(part)
        }) else {
            let available: Vec<&str> = self
                .booru_registry
                .iter()
                .map(|s| s.config.name.as_str())
                .collect();

            bot.send_message(chat_id, build_bsub_usage_message(&available))
                .parse_mode(ParseMode::MarkdownV2)
                .await?;
            return Ok(());
        };

        let (site_name, first_tag) = match site_tags_str.split_once(':') {
            Some((site, tags)) => (site, tags),
            None => {
                let available: Vec<&str> = self
                    .booru_registry
                    .iter()
                    .map(|site| site.config.name.as_str())
                    .collect();

                bot.send_message(chat_id, build_bsub_usage_message(&available))
                    .parse_mode(ParseMode::MarkdownV2)
                    .await?;
                return Ok(());
            }
        };

        let site_config = self.booru_registry.get(site_name);

        if site_config.is_none() {
            let available: Vec<String> = self
                .booru_registry
                .iter()
                .map(|s| s.config.name.clone())
                .collect();
            let msg = if available.is_empty() {
                "❌ 未配置任何 Booru 站点".to_string()
            } else {
                format!(
                    "❌ 未找到站点 `{}`\n可用站点: {}",
                    markdown::escape(site_name),
                    available
                        .iter()
                        .map(|s| format!("`{}`", markdown::escape(s)))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            bot.send_message(chat_id, msg)
                .parse_mode(ParseMode::MarkdownV2)
                .await?;
            return Ok(());
        }

        let mut booru_query_tags: Vec<&str> = Vec::new();
        if !first_tag.is_empty() {
            booru_query_tags.push(first_tag);
        }
        let mut filter_arg_parts: Vec<&str> = Vec::new();
        let mut orderby: Option<OrderbyKind> = None;

        for &part in &rest {
            if let Some(val) = part.strip_prefix("order=") {
                match OrderbyKind::from_str(val) {
                    Some(k) => {
                        orderby = Some(k);
                    }
                    None => {
                        bot.send_message(
                            chat_id,
                            format!("❌ order 值无效: `{}`，可用: score, fav, random", val),
                        )
                        .await?;
                        return Ok(());
                    }
                }
                continue;
            }
            if is_booru_filter_token(part) {
                filter_arg_parts.push(part);
            } else {
                booru_query_tags.push(part);
            }
        }

        let (booru_filter, tag_filter) = match parse_booru_filter_args(&filter_arg_parts) {
            Ok(result) => result,
            Err(msg) => {
                bot.send_message(chat_id, format!("❌ {}", msg)).await?;
                return Ok(());
            }
        };
        if let Some(msg) = unsupported_fav_filter_message(
            site_name,
            site_config.expect("site checked").config.engine_type,
            &booru_filter,
        ) {
            bot.send_message(chat_id, msg)
                .parse_mode(ParseMode::MarkdownV2)
                .await?;
            return Ok(());
        }
        booru_query_tags.sort_unstable();
        let tags = booru_query_tags.join(" ");

        // Gelbooru does not support fav-ordered queries; the scheduler would
        // silently fall back to sort:score. Reject early with a clear message
        // (mirrors the equivalent check in handle_brank).
        if orderby == Some(OrderbyKind::Fav) {
            if let Some(site) = site_config {
                if matches!(site.config.engine_type, BooruEngineType::Gelbooru) {
                    bot.send_message(
                        chat_id,
                        "❌ Gelbooru 不支持 order=fav，请使用 order=score 或 order=random",
                    )
                    .await?;
                    return Ok(());
                }
            }
        }

        let (task_type, task_value, mode_label) = match orderby {
            None => (
                TaskType::BooruTag,
                BooruTaskKey::new_tag(site_name, &tags, &booru_filter).to_task_value(),
                None,
            ),
            Some(kind) => (
                TaskType::BooruRanking,
                BooruTaskKey::new_ranking(
                    site_name,
                    &tags,
                    BooruRankingMode::Orderby(kind),
                    &booru_filter,
                )
                .to_task_value(),
                Some(format!("order={}", kind.as_str())),
            ),
        };

        let display_name = if tags.is_empty() {
            format!("{} (all)", site_name)
        } else {
            format!("{}:{}", site_name, tags)
        };

        let filter_config =
            (!booru_filter.is_empty()).then_some(SubscriptionFilter::Booru(booru_filter.clone()));
        match self
            .create_or_update_subscription(
                target_chat_id.0,
                task_type,
                &task_value,
                Some(&display_name),
                tag_filter.clone(),
                filter_config,
                DeliveryPreference::default(),
            )
            .await
        {
            Ok(_) => {
                let label = if mode_label.is_some() {
                    "Booru 排序"
                } else {
                    "Booru 标签"
                };
                let mut msg = format!("✅ 已订阅 {}: *{}*", label, markdown::escape(&display_name));
                if let Some(label) = &mode_label {
                    msg.push_str(&format!("\n🏆 模式: `{}`", markdown::escape(label)));
                }

                if !booru_filter.is_empty() {
                    msg.push_str(&format!(
                        "\n🔧 {}",
                        markdown::escape(&booru_filter.format_for_display())
                    ));
                }
                if !tag_filter.is_empty() {
                    msg.push_str(&format!("\n🏷 {}", tag_filter.format_for_display()));
                }
                if is_channel {
                    msg.push_str(&format!("\n📢 频道: `{}`", target_chat_id.0));
                }

                bot.send_message(chat_id, msg)
                    .parse_mode(ParseMode::MarkdownV2)
                    .await?;
            }
            Err(e) => {
                error!(
                    "Failed to subscribe to booru tag {}:{} for chat {}: {:#}",
                    site_name, tags, target_chat_id.0, e
                );
                bot.send_message(chat_id, "❌ 订阅失败").await?;
            }
        }

        Ok(())
    }

    pub async fn handle_bunsub(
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

        let remaining = parsed.remaining.trim();
        if remaining.is_empty() {
            let available: Vec<&str> = self
                .booru_registry
                .iter()
                .map(|s| s.config.name.as_str())
                .collect();

            bot.send_message(chat_id, build_bunsub_usage_message(&available))
                .parse_mode(ParseMode::MarkdownV2)
                .await?;
            return Ok(());
        }

        let subscriptions = match self.repo.list_subscriptions_by_chat(target_chat_id.0).await {
            Ok(subscriptions) => subscriptions,
            Err(e) => {
                error!(
                    "Failed to list Booru subscriptions for chat {}: {:#}",
                    target_chat_id.0, e
                );
                bot.send_message(chat_id, "❌ 查询订阅失败，请稍后重试")
                    .await?;
                return Ok(());
            }
        };

        let exact_target = subscriptions.iter().find_map(|(_, task)| {
            matches!(task.r#type, TaskType::BooruTag | TaskType::BooruRanking)
                .then_some(task)
                .filter(|task| task.value == remaining)
                .map(|task| (task.r#type, task.value.clone()))
        });

        let (task_type, task_value) = if let Some(target) =
            exact_target.or_else(|| parse_bunsub_internal_key(remaining))
        {
            target
        } else {
            let parts: Vec<&str> = remaining.split_whitespace().collect();
            let Some((site_tags_str, rest)) = take_first_positional(&parts, |part| {
                part.starts_with("order=")
                    || part.starts_with("scale=")
                    || part.starts_with("interval=")
                    || is_booru_filter_token(part)
            }) else {
                let available: Vec<&str> = self
                    .booru_registry
                    .iter()
                    .map(|site| site.config.name.as_str())
                    .collect();

                bot.send_message(chat_id, build_bunsub_usage_message(&available))
                    .parse_mode(ParseMode::MarkdownV2)
                    .await?;
                return Ok(());
            };
            let (site_name, first_tag) = match site_tags_str.split_once(':') {
                Some((site, tags)) => (site, tags),
                None => {
                    let available: Vec<&str> = self
                        .booru_registry
                        .iter()
                        .map(|site| site.config.name.as_str())
                        .collect();

                    bot.send_message(chat_id, build_bunsub_usage_message(&available))
                        .parse_mode(ParseMode::MarkdownV2)
                        .await?;
                    return Ok(());
                }
            };

            let mut booru_query_tags: Vec<&str> = Vec::new();
            let mut filter_arg_parts: Vec<&str> = Vec::new();
            let mut orderby: Option<OrderbyKind> = None;
            let mut popular_scale: Option<PopularScale> = None;
            let mut interval_key: Option<String> = None;
            for &part in &rest {
                if let Some(val) = part.strip_prefix("order=") {
                    if val.is_empty() {
                        bot.send_message(chat_id, "❌ `order=` 需要值")
                            .parse_mode(ParseMode::MarkdownV2)
                            .await?;
                        return Ok(());
                    }
                    match OrderbyKind::from_str(val) {
                        Some(k) => orderby = Some(k),
                        None => {
                            bot.send_message(
                                chat_id,
                                format!("❌ order 值无效: `{}`，可用: score, fav, random", val),
                            )
                            .parse_mode(ParseMode::MarkdownV2)
                            .await?;
                            return Ok(());
                        }
                    }
                    continue;
                }
                if let Some(val) = part.strip_prefix("scale=") {
                    if val.is_empty() {
                        bot.send_message(chat_id, "❌ `scale=` 需要值")
                            .parse_mode(ParseMode::MarkdownV2)
                            .await?;
                        return Ok(());
                    }
                    match PopularScale::from_str(val) {
                        Some(s) => popular_scale = Some(s),
                        None => {
                            bot.send_message(
                                chat_id,
                                format!("❌ scale 值无效: `{}`，可用: day, week, month", val),
                            )
                            .parse_mode(ParseMode::MarkdownV2)
                            .await?;
                            return Ok(());
                        }
                    }
                    continue;
                }
                if let Some(val) = part.strip_prefix("interval=") {
                    if val.is_empty() {
                        bot.send_message(chat_id, "❌ `interval=` 需要值，例如 `interval=1h`")
                            .parse_mode(ParseMode::MarkdownV2)
                            .await?;
                        return Ok(());
                    }
                    let Some(interval) = parse_duration(val) else {
                        bot.send_message(chat_id, "❌ `interval=` 值无效（例: `1h` `30m` `1d2h`）")
                            .parse_mode(ParseMode::MarkdownV2)
                            .await?;
                        return Ok(());
                    };
                    interval_key = Some(duration_to_key(interval));
                    continue;
                }
                if is_booru_filter_token(part) {
                    filter_arg_parts.push(part);
                    continue;
                }
                booru_query_tags.push(part);
            }
            // Interval mode requires explicit `interval=...` to disambiguate from
            // tag subscriptions whose tag happens to look like a duration (e.g.
            // a tag literally named "1h"). Prior auto-detection made it
            // impossible to unsubscribe such tags.
            if !first_tag.is_empty() {
                booru_query_tags.push(first_tag);
            }
            let (booru_filter, _tag_filter) = match parse_booru_filter_args(&filter_arg_parts) {
                Ok(result) => result,
                Err(msg) => {
                    bot.send_message(chat_id, format!("❌ {}", msg)).await?;
                    return Ok(());
                }
            };
            booru_query_tags.sort_unstable();
            let tags = booru_query_tags.join(" ");

            if let Some(interval) = interval_key {
                // Interval mode does not support search tags; reject ambiguous input
                // like `site:1h landscape` rather than silently dropping them.
                if !booru_query_tags.is_empty() {
                    bot.send_message(
                        chat_id,
                        "❌ 间隔模式不支持搜索标签，请只填站点和 `interval=`，例如 `konachan: interval=1h`",
                    )
                    .parse_mode(ParseMode::MarkdownV2)
                    .await?;
                    return Ok(());
                }
                (
                    TaskType::BooruRanking,
                    BooruTaskKey::new_ranking(
                        site_name,
                        "",
                        BooruRankingMode::Interval(interval),
                        &booru_filter,
                    )
                    .to_task_value(),
                )
            } else if let Some(scale) = popular_scale {
                (
                    TaskType::BooruRanking,
                    BooruTaskKey::new_ranking(
                        site_name,
                        &tags,
                        BooruRankingMode::Popular(scale),
                        &booru_filter,
                    )
                    .to_task_value(),
                )
            } else if let Some(kind) = orderby {
                (
                    TaskType::BooruRanking,
                    BooruTaskKey::new_ranking(
                        site_name,
                        &tags,
                        BooruRankingMode::Orderby(kind),
                        &booru_filter,
                    )
                    .to_task_value(),
                )
            } else {
                (
                    TaskType::BooruTag,
                    BooruTaskKey::new_tag(site_name, &tags, &booru_filter).to_task_value(),
                )
            }
        };

        match self
            .delete_subscription(target_chat_id.0, task_type, &task_value)
            .await
        {
            Ok(display) => {
                let name = display.unwrap_or_else(|| task_value.clone());
                let mut msg = format!("✅ 已取消订阅: *{}*", markdown::escape(&name));
                if is_channel {
                    msg.push_str(&format!("\n📢 频道: `{}`", target_chat_id.0));
                }
                bot.send_message(chat_id, msg)
                    .parse_mode(ParseMode::MarkdownV2)
                    .await?;
            }
            Err(e) => {
                warn!(
                    "Failed to unsubscribe booru tag {} for chat {}: {:#}",
                    task_value, target_chat_id.0, e
                );
                let error_message = e.to_string();
                let user_message = if e.chain().len() == 1
                    && matches!(error_message.as_str(), "未找到" | "未订阅")
                {
                    "❌ 未找到该订阅"
                } else {
                    "❌ 取消订阅失败，请稍后重试"
                };
                bot.send_message(chat_id, user_message).await?;
            }
        }

        Ok(())
    }

    pub async fn handle_brank(
        &self,
        bot: ThrottledBot,
        chat_id: ChatId,
        user_id: Option<UserId>,
        args_str: String,
        fixed_scale: Option<PopularScale>,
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

        let parts: Vec<&str> = parsed.remaining.split_whitespace().collect();
        let Some((site_tags_str, rest)) = take_first_positional(&parts, |part| {
            part.starts_with("scale=") || is_booru_filter_token(part)
        }) else {
            let usage = if fixed_scale.is_some() {
                "❌ 用法: `/brankday|/brankweek|/brankmonth [ch=<频道ID>] <站点名:> [score>=N] [fav>=N] [rating=s,q,e] [+tag -tag]`"
            } else {
                "❌ 用法: `/brank [ch=<频道ID>] <站点名:> scale=day|week|month [score>=N] [fav>=N] [rating=s,q,e] [+tag -tag]`"
            };
            bot.send_message(chat_id, usage)
                .parse_mode(ParseMode::MarkdownV2)
                .await?;
            return Ok(());
        };

        let (site_name, first_tag) = match site_tags_str.split_once(':') {
            Some((site, tags)) if !site.is_empty() => (site, tags),
            _ => {
                bot.send_message(chat_id, "❌ 站点名后必须带 `:`，例如 `konachan:`")
                    .parse_mode(ParseMode::MarkdownV2)
                    .await?;
                return Ok(());
            }
        };

        let site = match self.booru_registry.get(site_name) {
            Some(site) => site,
            None => {
                let available: Vec<String> = self
                    .booru_registry
                    .iter()
                    .map(|s| s.config.name.clone())
                    .collect();
                let msg = if available.is_empty() {
                    "❌ 未配置任何 Booru 站点".to_string()
                } else {
                    format!(
                        "❌ 未找到站点 `{}`\n可用站点: {}",
                        markdown::escape(site_name),
                        available
                            .iter()
                            .map(|s| format!("`{}`", markdown::escape(s)))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                bot.send_message(chat_id, msg)
                    .parse_mode(ParseMode::MarkdownV2)
                    .await?;
                return Ok(());
            }
        };

        if matches!(site.config.engine_type, BooruEngineType::Gelbooru) {
            bot.send_message(chat_id, "❌ Gelbooru 不支持周榜/日榜/月榜")
                .await?;
            return Ok(());
        }

        let mut booru_query_tags: Vec<&str> = Vec::new();
        if !first_tag.is_empty() {
            booru_query_tags.push(first_tag);
        }
        let mut filter_arg_parts: Vec<&str> = Vec::new();
        let mut dynamic_scale: Option<PopularScale> = None;

        for &part in &rest {
            if let Some(val) = part.strip_prefix("scale=") {
                if fixed_scale.is_some() {
                    bot.send_message(
                        chat_id,
                        format!(
                            "❌ 此命令已固定榜单类型，不支持 `scale=` 参数\n\
                             如需选择榜单类型，请使用 `/brank {} scale={}`",
                            markdown::escape(site_tags_str),
                            markdown::escape(val)
                        ),
                    )
                    .parse_mode(ParseMode::MarkdownV2)
                    .await?;
                    return Ok(());
                }
                dynamic_scale = PopularScale::from_str(val);
                if dynamic_scale.is_none() {
                    bot.send_message(
                        chat_id,
                        format!(
                            "❌ scale 值无效: `{}`，可用值: day, week, month",
                            markdown::escape(val)
                        ),
                    )
                    .parse_mode(ParseMode::MarkdownV2)
                    .await?;
                    return Ok(());
                }
                continue;
            }

            if is_booru_filter_token(part) {
                filter_arg_parts.push(part);
            } else {
                booru_query_tags.push(part);
            }
        }

        let scale = if let Some(scale) = fixed_scale {
            scale
        } else {
            let Some(scale) = dynamic_scale else {
                bot.send_message(chat_id, "❌ 缺少参数 `scale=day|week|month`")
                    .parse_mode(ParseMode::MarkdownV2)
                    .await?;
                return Ok(());
            };
            scale
        };

        let (booru_filter, tag_filter) = match parse_booru_filter_args(&filter_arg_parts) {
            Ok(result) => result,
            Err(msg) => {
                bot.send_message(chat_id, format!("❌ {}", msg)).await?;
                return Ok(());
            }
        };
        if let Some(msg) =
            unsupported_fav_filter_message(site_name, site.config.engine_type, &booru_filter)
        {
            bot.send_message(chat_id, msg)
                .parse_mode(ParseMode::MarkdownV2)
                .await?;
            return Ok(());
        }

        booru_query_tags.sort_unstable();
        let tags = booru_query_tags.join(" ");

        if !tags.is_empty() {
            bot.send_message(
                chat_id,
                "❌ 排行榜模式不支持搜索标签 (Booru 热门排行 API 仅按时间窗口返回作品)\n\
                 如需按标签过滤，请使用 `+tag` / `-tag` 进行客户端过滤",
            )
            .parse_mode(ParseMode::MarkdownV2)
            .await?;
            return Ok(());
        }

        let task_value = BooruTaskKey::new_ranking(
            site_name,
            &tags,
            BooruRankingMode::Popular(scale),
            &booru_filter,
        )
        .to_task_value();

        let display_name = format!("{} ({})", site_name, scale.as_str());

        let filter_config =
            (!booru_filter.is_empty()).then_some(SubscriptionFilter::Booru(booru_filter.clone()));
        match self
            .create_or_update_subscription(
                target_chat_id.0,
                TaskType::BooruRanking,
                &task_value,
                Some(&display_name),
                tag_filter.clone(),
                filter_config,
                DeliveryPreference::default(),
            )
            .await
        {
            Ok(_) => {
                let mut msg = format!(
                    "✅ 已订阅 {} {}榜",
                    markdown::escape(site_name),
                    markdown::escape(scale.as_str())
                );
                if !tags.is_empty() {
                    msg.push_str(&format!("\n🏷 标签: `{}`", markdown::escape(&tags)));
                }
                if !booru_filter.is_empty() {
                    msg.push_str(&format!(
                        "\n🔧 {}",
                        markdown::escape(&booru_filter.format_for_display())
                    ));
                }
                if !tag_filter.is_empty() {
                    msg.push_str(&format!("\n🏷 {}", tag_filter.format_for_display()));
                }
                if is_channel {
                    msg.push_str(&format!("\n📢 频道: `{}`", target_chat_id.0));
                }
                bot.send_message(chat_id, msg)
                    .parse_mode(ParseMode::MarkdownV2)
                    .await?;
            }
            Err(e) => {
                error!(
                    "Failed to subscribe to booru ranking {}:{} ({}) for chat {}: {:#}",
                    site_name,
                    tags,
                    scale.as_str(),
                    target_chat_id.0,
                    e
                );
                bot.send_message(chat_id, "❌ 订阅失败").await?;
            }
        }

        Ok(())
    }

    pub async fn handle_brand(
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

        let parts: Vec<&str> = parsed.remaining.split_whitespace().collect();
        let Some((site_interval, rest)) = take_first_positional(&parts, is_booru_filter_token)
        else {
            bot.send_message(
                chat_id,
                "❌ 用法: `/brand [ch=<频道ID>] <站点名:间隔> [score>=N] [fav>=N] [rating=s,q,e] [+tag -tag]`\n\
                  间隔支持简易格式 `1h` `30m` `1d2h`",
            )
            .parse_mode(ParseMode::MarkdownV2)
            .await?;
            return Ok(());
        };

        let (site_name, interval_str) = match site_interval.split_once(':') {
            Some((site, interval)) if !site.is_empty() && !interval.is_empty() => (site, interval),
            _ => {
                bot.send_message(chat_id, "❌ 格式: `站点名:间隔`，例如 `konachan:1h`")
                    .parse_mode(ParseMode::MarkdownV2)
                    .await?;
                return Ok(());
            }
        };

        if self.booru_registry.get(site_name).is_none() {
            let available: Vec<String> = self
                .booru_registry
                .iter()
                .map(|s| s.config.name.clone())
                .collect();
            let msg = if available.is_empty() {
                "❌ 未配置任何 Booru 站点".to_string()
            } else {
                format!(
                    "❌ 未找到站点 `{}`\n可用站点: {}",
                    markdown::escape(site_name),
                    available
                        .iter()
                        .map(|s| format!("`{}`", markdown::escape(s)))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            bot.send_message(chat_id, msg)
                .parse_mode(ParseMode::MarkdownV2)
                .await?;
            return Ok(());
        }

        let interval = match parse_duration(interval_str) {
            Some(d) => d,
            None => {
                bot.send_message(chat_id, "❌ 无效的间隔格式（例: `1h` `30m` `1d` `2h30m`）")
                    .parse_mode(ParseMode::MarkdownV2)
                    .await?;
                return Ok(());
            }
        };

        let min_interval = chrono::Duration::minutes(5);
        let max_interval = chrono::Duration::days(30);
        if interval < min_interval || interval > max_interval {
            bot.send_message(chat_id, "❌ 间隔超出范围，需在 5 分钟到 30 天之间")
                .await?;
            return Ok(());
        }

        let (booru_filter, tag_filter) = match parse_booru_filter_args(&rest) {
            Ok(result) => result,
            Err(msg) => {
                bot.send_message(chat_id, format!("❌ {}", msg)).await?;
                return Ok(());
            }
        };
        if let Some(msg) = unsupported_fav_filter_message(
            site_name,
            self.booru_registry
                .get(site_name)
                .expect("site checked")
                .config
                .engine_type,
            &booru_filter,
        ) {
            bot.send_message(chat_id, msg)
                .parse_mode(ParseMode::MarkdownV2)
                .await?;
            return Ok(());
        }

        let task_value = BooruTaskKey::new_ranking(
            site_name,
            "",
            BooruRankingMode::Interval(duration_to_key(interval)),
            &booru_filter,
        )
        .to_task_value();
        let display_name = format!("{} (interval:{})", site_name, interval_str);

        let filter_config =
            (!booru_filter.is_empty()).then_some(SubscriptionFilter::Booru(booru_filter.clone()));
        match self
            .create_or_update_subscription(
                target_chat_id.0,
                TaskType::BooruRanking,
                &task_value,
                Some(&display_name),
                tag_filter.clone(),
                filter_config,
                DeliveryPreference::default(),
            )
            .await
        {
            Ok(_) => {
                let mut msg = format!(
                    "✅ 已订阅 {} 随机推送（每 {}）",
                    markdown::escape(site_name),
                    markdown::escape(interval_str)
                );
                if !booru_filter.is_empty() {
                    msg.push_str(&format!(
                        "\n🔧 {}",
                        markdown::escape(&booru_filter.format_for_display())
                    ));
                }
                if !tag_filter.is_empty() {
                    msg.push_str(&format!("\n🏷 {}", tag_filter.format_for_display()));
                }
                if is_channel {
                    msg.push_str(&format!("\n📢 频道: `{}`", target_chat_id.0));
                }
                bot.send_message(chat_id, msg)
                    .parse_mode(ParseMode::MarkdownV2)
                    .await?;
            }
            Err(e) => {
                error!(
                    "Failed to subscribe to booru interval {}:{} for chat {}: {:#}",
                    site_name, interval_str, target_chat_id.0, e
                );
                bot.send_message(chat_id, "❌ 订阅失败").await?;
            }
        }

        Ok(())
    }
}

fn is_booru_filter_token(part: &str) -> bool {
    part.starts_with("score>")
        || part.starts_with("fav>")
        || part.starts_with("rating=")
        || part.starts_with('+')
        || part.starts_with('-')
}

fn take_first_positional<'a>(
    parts: &[&'a str],
    is_option: impl Fn(&str) -> bool,
) -> Option<(&'a str, Vec<&'a str>)> {
    let idx = parts.iter().position(|part| !is_option(part))?;
    let mut rest = Vec::with_capacity(parts.len() - 1);
    rest.extend_from_slice(&parts[..idx]);
    rest.extend_from_slice(&parts[idx + 1..]);
    Some((parts[idx], rest))
}

fn parse_booru_filter_args(args: &[&str]) -> Result<(BooruFilter, TagFilter), String> {
    let mut score_min = None;
    let mut fav_count_min = None;
    let mut allowed_ratings = Vec::new();
    let mut tag_parts = Vec::new();

    for &arg in args {
        // score>=N means "score >= N", score>N means "score > N" (stored as N+1)
        if let Some(val) = arg.strip_prefix("score>=") {
            score_min =
                Some(val.parse::<i32>().map_err(|_| {
                    format!("score 参数无效: `{}`，需要整数，例如 `score>=50`", arg)
                })?);
            continue;
        }
        if let Some(val) = arg.strip_prefix("score>") {
            let v = val
                .parse::<i32>()
                .map_err(|_| format!("score 参数无效: `{}`，需要整数，例如 `score>=50`", arg))?;
            score_min = Some(v.saturating_add(1));
            continue;
        }
        // fav>=N means "fav >= N", fav>N means "fav > N" (stored as N+1)
        if let Some(val) = arg.strip_prefix("fav>=") {
            fav_count_min = Some(
                val.parse::<i32>()
                    .map_err(|_| format!("fav 参数无效: `{}`，需要整数，例如 `fav>=10`", arg))?,
            );
            continue;
        }
        if let Some(val) = arg.strip_prefix("fav>") {
            let v = val
                .parse::<i32>()
                .map_err(|_| format!("fav 参数无效: `{}`，需要整数，例如 `fav>=10`", arg))?;
            fav_count_min = Some(v.saturating_add(1));
            continue;
        }
        if let Some(val) = arg.strip_prefix("rating=") {
            for r in val.split(',') {
                match r.trim() {
                    "s" | "safe" => allowed_ratings.push(BooruRating::Safe),
                    "g" | "general" => allowed_ratings.push(BooruRating::General),
                    "se" | "sensitive" => allowed_ratings.push(BooruRating::Sensitive),
                    "q" | "questionable" => allowed_ratings.push(BooruRating::Questionable),
                    "e" | "explicit" => allowed_ratings.push(BooruRating::Explicit),
                    other => {
                        return Err(format!(
                            "rating 值无效: `{}`，可用值: s/safe, g/general, se/sensitive, q/questionable, e/explicit",
                            other
                        ));
                    }
                }
            }
            continue;
        }
        tag_parts.push(arg);
    }

    let booru_filter = BooruFilter::new(score_min, fav_count_min, allowed_ratings);
    let tag_filter = TagFilter::parse_from_args(&tag_parts);

    Ok((booru_filter, tag_filter))
}

fn unsupported_fav_filter_message(
    site_name: &str,
    engine_type: BooruEngineType,
    filter: &BooruFilter,
) -> Option<String> {
    if filter.fav_count_min.is_some() && !engine_type.supports_fav_count() {
        Some(format!(
            "❌ {} 不支持 fav 过滤",
            markdown::escape(site_name)
        ))
    } else {
        None
    }
}

fn parse_bunsub_internal_key(value: &str) -> Option<(TaskType, String)> {
    if !value.contains('|') {
        return None;
    }

    let key = BooruTaskKey::parse(value)?;
    let task_type = if key.ranking.is_some() {
        TaskType::BooruRanking
    } else {
        TaskType::BooruTag
    };

    Some((task_type, value.to_string()))
}

fn build_bsub_usage_message(site_names: &[&str]) -> String {
    let Some(first_site) = site_names.first() else {
        return "❌ 未配置任何 Booru 站点".to_string();
    };

    let available_sites = site_names
        .iter()
        .map(|site| markdown::escape(site))
        .collect::<Vec<_>>()
        .join(", ");
    let first_site = markdown::escape(first_site);

    format!(
        "❌ 用法: `/bsub [ch=<频道ID>] <站点名:标签 [标签2 ...]> [score>=N] [fav>=N] [rating=s,q,e]`\n\n可用站点: {}\n\n示例:\n`/bsub {}:landscape`\n`/bsub {}:blue_sky clouds`\n`/bsub {}: score>=50`\n`/bsub {}:blue_sky rating=s`",
        available_sites, first_site, first_site, first_site, first_site
    )
}

fn build_bunsub_usage_message(site_names: &[&str]) -> String {
    let Some(first_site) = site_names.first() else {
        return "❌ 用法: `/bunsub [ch=<频道ID>] <ID或站点参数>`\n\n优先精确匹配目标聊天中 /list 显示的完整 ID；复制代码格式中的内容即可，无需输入反引号。未匹配时才按原站点、标签和参数语法解析。\n\n当前未配置 Booru 站点。".to_string();
    };

    let available_sites = site_names
        .iter()
        .map(|site| markdown::escape(site))
        .collect::<Vec<_>>()
        .join(", ");
    let first_site = markdown::escape(first_site);

    format!(
        "❌ 用法: `/bunsub [ch=<频道ID>] <ID或站点参数>`\n\n优先精确匹配目标聊天中 /list 显示的完整 ID；复制代码格式中的内容即可，无需输入反引号。未匹配时才按原站点、标签和参数语法解析。\n\n可用站点: {}\n\n示例:\n`/bunsub {}:landscape`\n`/bunsub {}:landscape scale=day`\n`/bunsub {}: interval=1h`",
        available_sites, first_site, first_site, first_site
    )
}
