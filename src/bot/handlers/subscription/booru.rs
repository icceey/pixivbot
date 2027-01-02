use super::helpers::html_error_with_example;
use super::params::{
    extract_channel, looks_like_option_token, BooruFilterPatch, DeliveryParseOpts, DeliveryPatch,
    TagFilterPatch,
};
use crate::bot::notifier::ThrottledBot;
use crate::bot::BotHandler;
use crate::db::types::{
    BooruFilter, BooruRankingMode, BooruTaskKey, OrderbyKind, SubscriptionFilter, TaskType,
};
use crate::utils::duration::{duration_to_key, parse_duration};
use booru_client::{BooruEngineType, PopularScale};
use teloxide::prelude::*;
use teloxide::types::{ChatId, ParseMode, UserId};
use teloxide::utils::html;
use tracing::error;

impl BotHandler {
    fn booru_example_site(&self) -> String {
        self.booru_registry
            .site_names()
            .into_iter()
            .next()
            .unwrap_or_else(|| "yandere".to_string())
    }

    fn site_not_found_html(&self, site_name: &str, example: &str) -> String {
        let sites = self.booru_registry.site_names();
        if sites.is_empty() {
            return "❌ 未配置任何 Booru 站点".to_string();
        }
        let available = sites
            .iter()
            .map(|s| format!("<code>{}</code>", html::escape(s)))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "❌ 未找到站点 <code>{}</code>（可用：{}）\n示例：<code>{}</code>",
            html::escape(site_name),
            available,
            html::escape(example)
        )
    }

    pub async fn handle_bsub(
        &self,
        bot: ThrottledBot,
        chat_id: ChatId,
        user_id: Option<UserId>,
        args_str: String,
    ) -> ResponseResult<()> {
        if self.booru_registry.is_empty() {
            bot.send_message(chat_id, "Booru 功能未启用")
                .parse_mode(ParseMode::Html)
                .await?;
            return Ok(());
        }

        let example = format!(
            "/bsub {}:landscape s=50 r=s -sketch",
            self.booru_example_site()
        );
        let (channel, tokens) = match extract_channel(&args_str) {
            Ok(parsed) => parsed,
            Err(err) => {
                bot.send_message(chat_id, html_error_with_example(&err, &example))
                    .parse_mode(ParseMode::Html)
                    .await?;
                return Ok(());
            }
        };

        let opts = DeliveryParseOpts {
            allow_multi: false,
            allow_size: false,
            allow_clear: false,
            has_telegraph: self.has_telegraph(),
        };
        let mut del_patch = DeliveryPatch::default();
        let mut filter_patch = BooruFilterPatch::default();
        let mut tag_patch = TagFilterPatch::default();
        let mut positionals = Vec::new();

        for &token in &tokens {
            match del_patch.try_parse_token(token, opts) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    bot.send_message(chat_id, html_error_with_example(&err, &example))
                        .parse_mode(ParseMode::Html)
                        .await?;
                    return Ok(());
                }
            }
            match filter_patch.try_parse_token(token, true, false) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    bot.send_message(chat_id, html_error_with_example(&err, &example))
                        .parse_mode(ParseMode::Html)
                        .await?;
                    return Ok(());
                }
            }
            match tag_patch.try_parse_token(token, false) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    bot.send_message(chat_id, html_error_with_example(&err, &example))
                        .parse_mode(ParseMode::Html)
                        .await?;
                    return Ok(());
                }
            }
            if looks_like_option_token(token) {
                bot.send_message(
                    chat_id,
                    html_error_with_example(&format!("不支持的参数：{token}"), &example),
                )
                .parse_mode(ParseMode::Html)
                .await?;
                return Ok(());
            }
            positionals.push(token);
        }

        let Some((&site_tags_str, extra_tags)) = positionals.split_first() else {
            let sites = self.booru_registry.site_names().join(", ");
            bot.send_message(
                chat_id,
                html_error_with_example(
                    &format!("请提供 <站点:标签>（可用站点：{sites}）"),
                    &example,
                ),
            )
            .parse_mode(ParseMode::Html)
            .await?;
            return Ok(());
        };

        let Some((site_name, first_tag)) = site_tags_str
            .split_once(':')
            .filter(|(site, _)| !site.is_empty())
        else {
            bot.send_message(
                chat_id,
                html_error_with_example("格式须为 <站点:标签>（订阅全站用 站点:）", &example),
            )
            .parse_mode(ParseMode::Html)
            .await?;
            return Ok(());
        };

        let Some(site) = self.booru_registry.get(site_name) else {
            bot.send_message(chat_id, self.site_not_found_html(site_name, &example))
                .parse_mode(ParseMode::Html)
                .await?;
            return Ok(());
        };

        let mut booru_filter = BooruFilter::default();
        filter_patch.apply_to(&mut booru_filter);

        if booru_filter.fav_count_min.is_some() && !site.config.engine_type.supports_fav_count() {
            bot.send_message(
                chat_id,
                html_error_with_example(
                    &format!("{} 不支持 fav 过滤", site.config.name),
                    &format!("/bsub {}:landscape s=50", site.config.name),
                ),
            )
            .parse_mode(ParseMode::Html)
            .await?;
            return Ok(());
        }

        if filter_patch.order == Some(OrderbyKind::Fav)
            && matches!(site.config.engine_type, BooruEngineType::Gelbooru)
        {
            bot.send_message(
                chat_id,
                html_error_with_example(
                    "Gelbooru 不支持 o=fav，请改用 o=score 或 o=rand",
                    &format!("/bsub {}:landscape o=score", site.config.name),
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

        let mut booru_query_tags: Vec<&str> = Vec::new();
        if !first_tag.is_empty() {
            booru_query_tags.push(first_tag);
        }
        booru_query_tags.extend_from_slice(extra_tags);
        booru_query_tags.sort_unstable();
        let tags = booru_query_tags.join(" ");

        let canonical_site = &site.config.name;
        let (task_type, task_value, mode_label) = match filter_patch.order {
            None => (
                TaskType::BooruTag,
                BooruTaskKey::new_tag(canonical_site, &tags, &booru_filter).to_task_value(),
                None,
            ),
            Some(kind) => (
                TaskType::BooruRanking,
                BooruTaskKey::new_ranking(
                    canonical_site,
                    &tags,
                    BooruRankingMode::Orderby(kind),
                    &booru_filter,
                )
                .to_task_value(),
                Some(kind.as_str()),
            ),
        };

        let display_name = if tags.is_empty() {
            format!("{canonical_site} (all)")
        } else {
            format!("{canonical_site}:{tags}")
        };

        let tag_filter = tag_patch.into_filter();
        let delivery = del_patch.into_preference();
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
                delivery.clone(),
            )
            .await
        {
            Ok(sub) => {
                let header = match mode_label {
                    Some(order) => format!(
                        "✅ 已订阅 <code>#{}</code> Booru 排序 <b>{}</b>（order=<code>{}</code>）",
                        sub.id,
                        html::escape(&display_name),
                        html::escape(order)
                    ),
                    None => format!(
                        "✅ 已订阅 <code>#{}</code> Booru 标签 <b>{}</b>",
                        sub.id,
                        html::escape(&display_name)
                    ),
                };
                let mut lines = vec![header];
                let mut filters = Vec::new();
                if !booru_filter.is_empty() {
                    filters.push(booru_filter.format_for_display());
                }
                if !tag_filter.is_empty() {
                    filters.push(tag_filter.format_plain());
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
                    lines.push(format!("📢 频道：<code>{}</code>", target_chat_id.0));
                }
                bot.send_message(chat_id, lines.join("\n"))
                    .parse_mode(ParseMode::Html)
                    .await?;
            }
            Err(e) => {
                error!(
                    "Failed to subscribe to booru tag {}:{} for chat {}: {:#}",
                    canonical_site, tags, target_chat_id.0, e
                );
                bot.send_message(chat_id, "❌ 创建 Booru 订阅失败，请稍后重试")
                    .parse_mode(ParseMode::Html)
                    .await?;
            }
        }

        Ok(())
    }

    /// 订阅 Booru 热门榜：`/brank [ch=...] <site:day|week|month> [s=N] [f=N] [r=...] [+tag -tag] [single=...]`
    pub async fn handle_brank(
        &self,
        bot: ThrottledBot,
        chat_id: ChatId,
        user_id: Option<UserId>,
        args_str: String,
    ) -> ResponseResult<()> {
        if self.booru_registry.is_empty() {
            bot.send_message(chat_id, "Booru 功能未启用")
                .parse_mode(ParseMode::Html)
                .await?;
            return Ok(());
        }

        let example = format!("/brank {}:day r=s", self.booru_example_site());
        let (channel, tokens) = match extract_channel(&args_str) {
            Ok(parsed) => parsed,
            Err(err) => {
                bot.send_message(chat_id, html_error_with_example(&err, &example))
                    .parse_mode(ParseMode::Html)
                    .await?;
                return Ok(());
            }
        };

        let opts = DeliveryParseOpts {
            allow_multi: false,
            allow_size: false,
            allow_clear: false,
            has_telegraph: self.has_telegraph(),
        };
        let mut del_patch = DeliveryPatch::default();
        let mut filter_patch = BooruFilterPatch::default();
        let mut tag_patch = TagFilterPatch::default();
        let mut positionals = Vec::new();

        for &token in &tokens {
            match del_patch.try_parse_token(token, opts) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    bot.send_message(chat_id, html_error_with_example(&err, &example))
                        .parse_mode(ParseMode::Html)
                        .await?;
                    return Ok(());
                }
            }
            match filter_patch.try_parse_token(token, false, false) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    bot.send_message(chat_id, html_error_with_example(&err, &example))
                        .parse_mode(ParseMode::Html)
                        .await?;
                    return Ok(());
                }
            }
            match tag_patch.try_parse_token(token, false) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    bot.send_message(chat_id, html_error_with_example(&err, &example))
                        .parse_mode(ParseMode::Html)
                        .await?;
                    return Ok(());
                }
            }
            if looks_like_option_token(token) {
                bot.send_message(
                    chat_id,
                    html_error_with_example(&format!("不支持的参数：{token}"), &example),
                )
                .parse_mode(ParseMode::Html)
                .await?;
                return Ok(());
            }
            positionals.push(token);
        }

        let [site_scale] = positionals.as_slice() else {
            let cause = if positionals.is_empty() {
                "请提供 <站点:day|week|month>"
            } else {
                "热门榜不支持服务端搜索标签，客户端过滤请使用 +tag / -tag"
            };
            bot.send_message(chat_id, html_error_with_example(cause, &example))
                .parse_mode(ParseMode::Html)
                .await?;
            return Ok(());
        };

        let Some((site_name, scale_str)) = site_scale
            .split_once(':')
            .filter(|(site, scale)| !site.is_empty() && !scale.is_empty())
        else {
            bot.send_message(
                chat_id,
                html_error_with_example("格式须为 <站点:day|week|month>", &example),
            )
            .parse_mode(ParseMode::Html)
            .await?;
            return Ok(());
        };

        let Some(scale) = PopularScale::from_str(&scale_str.to_ascii_lowercase()) else {
            bot.send_message(
                chat_id,
                html_error_with_example(
                    &format!("无效的榜单周期 {scale_str}（可选：day、week、month）"),
                    &example,
                ),
            )
            .parse_mode(ParseMode::Html)
            .await?;
            return Ok(());
        };

        let Some(site) = self.booru_registry.get(site_name) else {
            bot.send_message(chat_id, self.site_not_found_html(site_name, &example))
                .parse_mode(ParseMode::Html)
                .await?;
            return Ok(());
        };

        if matches!(site.config.engine_type, BooruEngineType::Gelbooru) {
            bot.send_message(
                chat_id,
                html_error_with_example(
                    "Gelbooru 不支持热门榜（请改用 /bsub o=score）",
                    &format!("/bsub {}: o=score", site.config.name),
                ),
            )
            .parse_mode(ParseMode::Html)
            .await?;
            return Ok(());
        }

        let mut booru_filter = BooruFilter::default();
        filter_patch.apply_to(&mut booru_filter);

        if booru_filter.fav_count_min.is_some() && !site.config.engine_type.supports_fav_count() {
            bot.send_message(
                chat_id,
                html_error_with_example(&format!("{} 不支持 fav 过滤", site.config.name), &example),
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

        let canonical_site = &site.config.name;
        let task_value = BooruTaskKey::new_ranking(
            canonical_site,
            "",
            BooruRankingMode::Popular(scale),
            &booru_filter,
        )
        .to_task_value();
        let display_name = format!("{canonical_site} ({})", scale.as_str());
        let tag_filter = tag_patch.into_filter();
        let delivery = del_patch.into_preference();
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
                delivery.clone(),
            )
            .await
        {
            Ok(sub) => {
                let mut lines = vec![format!(
                    "✅ 已订阅 <code>#{}</code> Booru 热门榜 <b>{}:{}</b>",
                    sub.id,
                    html::escape(canonical_site),
                    html::escape(scale.as_str())
                )];
                let mut filters = Vec::new();
                if !booru_filter.is_empty() {
                    filters.push(booru_filter.format_for_display());
                }
                if !tag_filter.is_empty() {
                    filters.push(tag_filter.format_plain());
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
                    lines.push(format!("📢 频道：<code>{}</code>", target_chat_id.0));
                }
                bot.send_message(chat_id, lines.join("\n"))
                    .parse_mode(ParseMode::Html)
                    .await?;
            }
            Err(e) => {
                error!(
                    "Failed to subscribe to booru ranking {}:{} for chat {}: {:#}",
                    canonical_site,
                    scale.as_str(),
                    target_chat_id.0,
                    e
                );
                bot.send_message(chat_id, "❌ 创建 Booru 热门榜订阅失败，请稍后重试")
                    .parse_mode(ParseMode::Html)
                    .await?;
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
        if self.booru_registry.is_empty() {
            bot.send_message(chat_id, "Booru 功能未启用")
                .parse_mode(ParseMode::Html)
                .await?;
            return Ok(());
        }

        let example = format!("/brand {}:2h s=30 r=s", self.booru_example_site());
        let (channel, tokens) = match extract_channel(&args_str) {
            Ok(parsed) => parsed,
            Err(err) => {
                bot.send_message(chat_id, html_error_with_example(&err, &example))
                    .parse_mode(ParseMode::Html)
                    .await?;
                return Ok(());
            }
        };

        let opts = DeliveryParseOpts {
            allow_multi: false,
            allow_size: false,
            allow_clear: false,
            has_telegraph: self.has_telegraph(),
        };
        let mut del_patch = DeliveryPatch::default();
        let mut filter_patch = BooruFilterPatch::default();
        let mut tag_patch = TagFilterPatch::default();
        let mut positionals = Vec::new();

        for &token in &tokens {
            match del_patch.try_parse_token(token, opts) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    bot.send_message(chat_id, html_error_with_example(&err, &example))
                        .parse_mode(ParseMode::Html)
                        .await?;
                    return Ok(());
                }
            }
            match filter_patch.try_parse_token(token, false, false) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    bot.send_message(chat_id, html_error_with_example(&err, &example))
                        .parse_mode(ParseMode::Html)
                        .await?;
                    return Ok(());
                }
            }
            match tag_patch.try_parse_token(token, false) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    bot.send_message(chat_id, html_error_with_example(&err, &example))
                        .parse_mode(ParseMode::Html)
                        .await?;
                    return Ok(());
                }
            }
            if looks_like_option_token(token) {
                bot.send_message(
                    chat_id,
                    html_error_with_example(&format!("不支持的参数：{token}"), &example),
                )
                .parse_mode(ParseMode::Html)
                .await?;
                return Ok(());
            }
            positionals.push(token);
        }

        let [site_interval] = positionals.as_slice() else {
            let cause = if positionals.is_empty() {
                "请提供 <站点:间隔>（例：30m、1h、2h30m、1d）"
            } else {
                "定时随机不支持服务端搜索标签，客户端过滤请使用 +tag / -tag"
            };
            bot.send_message(chat_id, html_error_with_example(cause, &example))
                .parse_mode(ParseMode::Html)
                .await?;
            return Ok(());
        };

        let Some((site_name, interval_str)) = site_interval
            .split_once(':')
            .filter(|(site, interval)| !site.is_empty() && !interval.is_empty())
        else {
            bot.send_message(
                chat_id,
                html_error_with_example("格式须为 <站点:间隔>（例：1h、30m、2h30m）", &example),
            )
            .parse_mode(ParseMode::Html)
            .await?;
            return Ok(());
        };

        let Some(site) = self.booru_registry.get(site_name) else {
            bot.send_message(chat_id, self.site_not_found_html(site_name, &example))
                .parse_mode(ParseMode::Html)
                .await?;
            return Ok(());
        };

        let Some(interval) = parse_duration(interval_str) else {
            bot.send_message(
                chat_id,
                html_error_with_example("无效的间隔格式（支持 30m、1h、2h30m、1d）", &example),
            )
            .parse_mode(ParseMode::Html)
            .await?;
            return Ok(());
        };

        let min_interval = chrono::Duration::minutes(5);
        let max_interval = chrono::Duration::days(30);
        if interval < min_interval || interval > max_interval {
            bot.send_message(
                chat_id,
                html_error_with_example("间隔须在 5 分钟到 30 天之间", &example),
            )
            .parse_mode(ParseMode::Html)
            .await?;
            return Ok(());
        }

        let mut booru_filter = BooruFilter::default();
        filter_patch.apply_to(&mut booru_filter);

        if booru_filter.fav_count_min.is_some() && !site.config.engine_type.supports_fav_count() {
            bot.send_message(
                chat_id,
                html_error_with_example(
                    &format!("{} 不支持 fav 过滤", site.config.name),
                    &format!("/brand {}:2h s=30", site.config.name),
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

        let canonical_site = &site.config.name;
        let task_value = BooruTaskKey::new_ranking(
            canonical_site,
            "",
            BooruRankingMode::Interval(duration_to_key(interval)),
            &booru_filter,
        )
        .to_task_value();
        let display_name = format!("{canonical_site} (interval:{interval_str})");
        let tag_filter = tag_patch.into_filter();
        let delivery = del_patch.into_preference();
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
                delivery.clone(),
            )
            .await
        {
            Ok(sub) => {
                let mut lines = vec![format!(
                    "✅ 已订阅 <code>#{}</code> Booru 随机推送 <b>{}</b>（每 <code>{}</code>）",
                    sub.id,
                    html::escape(canonical_site),
                    html::escape(interval_str)
                )];
                let mut filters = Vec::new();
                if !booru_filter.is_empty() {
                    filters.push(booru_filter.format_for_display());
                }
                if !tag_filter.is_empty() {
                    filters.push(tag_filter.format_plain());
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
                    lines.push(format!("📢 频道：<code>{}</code>", target_chat_id.0));
                }
                bot.send_message(chat_id, lines.join("\n"))
                    .parse_mode(ParseMode::Html)
                    .await?;
            }
            Err(e) => {
                error!(
                    "Failed to subscribe to booru interval {}:{} for chat {}: {:#}",
                    canonical_site, interval_str, target_chat_id.0, e
                );
                bot.send_message(chat_id, "❌ 创建 Booru 随机订阅失败，请稍后重试")
                    .parse_mode(ParseMode::Html)
                    .await?;
            }
        }

        Ok(())
    }
}
