use crate::bot::notifier::ThrottledBot;
use crate::bot::BotHandler;
use crate::config::MultiDelivery;
use crate::db::repo::eh_download_queue::{
    EhQueueSnapshot, EhQueueStatusItem, BACKGROUND_STATUS_PENDING, BACKGROUND_STATUS_RUNNING,
    SOURCE_DIRECT, STATUS_CANCELED, STATUS_DONE, STATUS_DOWNLOADED, STATUS_DOWNLOADING,
    STATUS_FAILED, STATUS_PENDING, STATUS_PUBLISHING, STATUS_UPLOADED, STATUS_UPLOADING,
};
use crate::db::repo::eh_gallery_jobs::EhGalleryVariant;
use crate::db::types::{
    DeliveryPreference, EhFilter, EhTaskKey, SubscriptionFilter, TagFilter, TaskType,
};
use crate::utils::args;
use eh_client::EhCategory;
use teloxide::prelude::*;
use teloxide::types::{ChatId, ParseMode, UserId};
use teloxide::utils::markdown;
use tracing::{error, warn};

const EH_QUEUE_MAX_VISIBLE_ACTIVE_ITEMS: usize = 20;
const EH_QUEUE_MAX_TITLE_CHARS: usize = 80;
const TELEGRAM_MAX_MESSAGE_UTF16_UNITS: usize = 4096;
const EH_QUEUE_ACTIVE_STAGE_ORDER: [&str; 8] = [
    "后台下载中",
    "后台排队",
    "排队中",
    "下载中",
    "等待上传或发送",
    "上传中",
    "等待发送",
    "发送中",
];

impl BotHandler {
    pub async fn handle_esub(
        &self,
        bot: ThrottledBot,
        chat_id: ChatId,
        user_id: Option<UserId>,
        args_str: String,
    ) -> ResponseResult<()> {
        if self.eh_client.is_none() {
            let _ = bot.send_message(chat_id, "E-Hentai 功能未启用").await;
            return Ok(());
        }

        let parsed = args::parse_args(&args_str);

        // Resolve target chat (ch= param)
        let (target_chat, _is_channel) = match self
            .resolve_subscription_target(&bot, chat_id, user_id, parsed.channel)
            .await
        {
            Ok((chat_id, is_ch)) => (chat_id, is_ch),
            Err(e) => {
                let _ = bot
                    .send_message(chat_id, format!("❌ {}", markdown::escape(&e)))
                    .parse_mode(ParseMode::MarkdownV2)
                    .await;
                return Ok(());
            }
        };
        let target_chat_id = target_chat.0;

        let remaining = parsed.remaining.trim();
        if remaining.is_empty() {
            let _ = bot
                .send_message(
                    chat_id,
                    "用法: /esub <搜索词> [过滤条件]\n\n\
                     过滤条件:\n\
                     • rating>=N / rating>N — 最低评分 (支持小数，2-5；默认扫描窗口48h)\n\
                     • pages>=N — 最低页数\n\
                     • pages<=N — 最高页数\n\
                     • cat=<类别> — 分类筛选 (逗号分隔)\n\
                     • telegraph=on|off — 开启或关闭 Telegraph 上传",
                )
                .await;
            return Ok(());
        }

        let parsed_esub = match parse_esub_remaining(remaining) {
            Ok(parsed) => parsed,
            Err(e) => {
                let _ = bot
                    .send_message(chat_id, format!("❌ {}", markdown::escape(&e)))
                    .parse_mode(ParseMode::MarkdownV2)
                    .await;
                return Ok(());
            }
        };
        let query = parsed_esub.query;
        let filter_args = parsed_esub.filter_args;
        let cat_str = parsed_esub.cat_str;
        let telegraph_override = parsed_esub.telegraph;

        // Parse filter
        let eh_filter = match parse_eh_filter(&filter_args) {
            Ok(f) => f,
            Err(e) => {
                let _ = bot
                    .send_message(chat_id, format!("❌ {}", markdown::escape(&e)))
                    .parse_mode(ParseMode::MarkdownV2)
                    .await;
                return Ok(());
            }
        };

        // Map telegraph=on|off to DeliveryPreference
        let delivery = match telegraph_override {
            Some(true) => {
                if !self.has_telegraph {
                    let _ = bot
                        .send_message(
                            chat_id,
                            "❌ Telegraph 未配置，无法启用 telegraph=on。请配置 telegraph.access_token 后重试。",
                        )
                        .await;
                    return Ok(());
                }
                DeliveryPreference {
                    add_telegraph: true,
                    ..Default::default()
                }
            }
            Some(false) => {
                if self.eh_config.default_uploads_telegraph() {
                    let remaining: Vec<MultiDelivery> = self
                        .eh_config
                        .default_multi
                        .iter()
                        .copied()
                        .filter(|mode| *mode != MultiDelivery::Telegraph)
                        .collect();
                    if remaining.is_empty() {
                        let _ = bot
                            .send_message(
                                chat_id,
                                "❌ 当前全局多图默认投递仅启用了 Telegraph，无法使用 telegraph=off 关闭。",
                            )
                            .await;
                        return Ok(());
                    }
                    DeliveryPreference {
                        multi: Some(remaining),
                        ..Default::default()
                    }
                } else {
                    DeliveryPreference::default()
                }
            }
            None => DeliveryPreference::default(),
        };

        // Parse category bitmask
        let cats = match parse_eh_category_bitmask(cat_str.as_deref()) {
            Ok(cats) => cats,
            Err(e) => {
                let _ = bot
                    .send_message(chat_id, format!("❌ {}", markdown::escape(&e)))
                    .parse_mode(ParseMode::MarkdownV2)
                    .await;
                return Ok(());
            }
        };

        // Build task key
        let task_key = EhTaskKey::new(&query, cats, &eh_filter);
        let task_value = task_key.to_task_value();
        let filter_config =
            (!eh_filter.is_empty()).then_some(SubscriptionFilter::Ehentai(eh_filter.clone()));

        // Create subscription
        if let Err(e) = self
            .create_or_update_subscription(
                target_chat_id,
                TaskType::Ehentai,
                &task_value,
                None,
                TagFilter::default(),
                filter_config,
                delivery.clone(),
            )
            .await
        {
            error!("Failed to create eh subscription: {:#}", e);
            let _ = bot
                .send_message(chat_id, "❌ 创建订阅失败，请稍后重试")
                .await;
            return Ok(());
        }

        // Build success message
        let mut lines = vec![format!(
            "✅ 已订阅 {}: {}",
            markdown::escape("E-Hentai"),
            markdown::escape(&query)
        )];
        if cats > 0 {
            lines.push(format!(
                "分类: {}",
                markdown::escape(cat_str.as_deref().unwrap_or_default())
            ));
        }
        let filter_display = eh_filter.format_for_display();
        if !filter_display.is_empty() {
            lines.push(format!("过滤: {}", markdown::escape(&filter_display)));
        }
        if !delivery.is_empty() {
            lines.push(format!(
                "投递: {}",
                markdown::escape(&delivery.format_for_display())
            ));
        }
        if target_chat_id != chat_id.0 {
            lines.push(format!("目标: `{}`", target_chat_id));
        }
        let msg = lines.join("\n");

        let _ = bot
            .send_message(chat_id, msg)
            .parse_mode(ParseMode::MarkdownV2)
            .await;

        Ok(())
    }

    pub async fn handle_eunsub(
        &self,
        bot: ThrottledBot,
        chat_id: ChatId,
        user_id: Option<UserId>,
        args_str: String,
    ) -> ResponseResult<()> {
        let parsed = args::parse_args(&args_str);

        let (target_chat, _is_channel) = match self
            .resolve_subscription_target(&bot, chat_id, user_id, parsed.channel)
            .await
        {
            Ok((chat_id, is_ch)) => (chat_id, is_ch),
            Err(e) => {
                let _ = bot
                    .send_message(chat_id, format!("❌ {}", markdown::escape(&e)))
                    .parse_mode(ParseMode::MarkdownV2)
                    .await;
                return Ok(());
            }
        };
        let target_chat_id = target_chat.0;

        let remaining = parsed.remaining.trim();
        if remaining.is_empty() {
            let _ = bot
                .send_message(
                    chat_id,
                    "用法: /eunsub [ch=<频道ID>] <ID或搜索词>\n\nID 请复制 /list 中代码格式的内容，无需输入反引号。合法 eh:/ehq: ID 只做精确匹配，未找到不会按搜索词重试；搜索词本身看起来像 ID 时，请使用它在 /list 中的完整 ID。",
                )
                .await;
            return Ok(());
        }

        let subscriptions = match self.repo.list_subscriptions_by_chat(target_chat_id).await {
            Ok(subscriptions) => subscriptions,
            Err(e) => {
                error!(
                    "Failed to list EH subscriptions for chat {}: {:#}",
                    target_chat_id, e
                );
                let _ = bot
                    .send_message(chat_id, "❌ 查询订阅失败，请稍后重试")
                    .await;
                return Ok(());
            }
        };

        let task_value = if EhTaskKey::parse(remaining).is_some() {
            match subscriptions
                .iter()
                .find(|(_, task)| task.r#type == TaskType::Ehentai && task.value == remaining)
            {
                Some((_, task)) => task.value.clone(),
                None => {
                    let _ = bot.send_message(chat_id, "❌ 未找到对应的订阅").await;
                    return Ok(());
                }
            }
        } else if remaining.contains('|') {
            let _ = bot.send_message(chat_id, "❌ 无效的订阅标识").await;
            return Ok(());
        } else {
            let matching: Vec<_> = subscriptions
                .iter()
                .filter(|(_, task)| task.r#type == TaskType::Ehentai)
                .filter_map(|(_, task)| {
                    let key = EhTaskKey::parse(&task.value)?;
                    (key.query == remaining).then(|| task.value.clone())
                })
                .collect();

            match matching.len() {
                0 => {
                    let _ = bot.send_message(chat_id, "❌ 未找到对应的订阅").await;
                    return Ok(());
                }
                1 => matching[0].clone(),
                _ => {
                    let _ = bot
                        .send_message(
                            chat_id,
                            "❌ 找到多个匹配的订阅，请使用 /list 查看完整标识后用 /eunsub <标识>",
                        )
                        .await;
                    return Ok(());
                }
            }
        };

        match self
            .delete_subscription(target_chat_id, TaskType::Ehentai, &task_value)
            .await
        {
            Ok(_) => {
                let _ = bot.send_message(chat_id, "✅ 已取消 E-Hentai 订阅").await;
            }
            Err(e) => {
                error!(
                    "Failed to unsubscribe EH task {} for chat {}: {:#}",
                    task_value, target_chat_id, e
                );
                let error_message = e.root_cause().to_string();
                let user_message = if matches!(error_message.as_str(), "未找到" | "未订阅") {
                    "❌ 未找到对应的订阅"
                } else {
                    "❌ 取消订阅失败，请稍后重试"
                };
                let _ = bot.send_message(chat_id, user_message).await;
            }
        }

        Ok(())
    }

    pub async fn handle_estatus(&self, bot: ThrottledBot, chat_id: ChatId) -> ResponseResult<()> {
        if self.eh_client.is_none() {
            let _ = bot.send_message(chat_id, "E-Hentai 功能未启用").await;
            return Ok(());
        }

        let snapshot = match self.repo.get_eh_queue_snapshot(chat_id.0).await {
            Ok(snapshot) => snapshot,
            Err(e) => {
                error!(
                    "Failed to get EH queue status for chat {}: {:#}",
                    chat_id, e
                );
                let _ = bot
                    .send_message(chat_id, "❌ 获取 EH 下载队列状态失败，请稍后重试")
                    .await;
                return Ok(());
            }
        };

        bot.send_message(chat_id, format_eh_queue_status(&snapshot))
            .parse_mode(ParseMode::MarkdownV2)
            .await?;

        Ok(())
    }

    pub async fn handle_edl(
        &self,
        bot: ThrottledBot,
        msg: teloxide::types::Message,
        chat_id: ChatId,
        args_str: String,
    ) -> ResponseResult<()> {
        let eh_client = match &self.eh_client {
            Some(c) => c.clone(),
            None => {
                let _ = bot.send_message(chat_id, "E-Hentai 功能未启用").await;
                return Ok(());
            }
        };

        let (remaining, telegraph) = parse_edl_args(&args_str);
        let remaining = remaining.trim();

        // If no args, extract gallery URL from replied message (text, caption, and entity links).
        let reply_gallery = if remaining.is_empty() {
            match super::super::download::extract_eh_galleries_from_reply(&msg)
                .into_iter()
                .next()
            {
                Some(gallery) => Some(gallery),
                None => {
                    let _ = bot
                        .send_message(
                            chat_id,
                            "用法: /edl <画廊URL> [telegraph=on]\n\n\
                             支持:\n\
                             • 画廊 URL: https://e-hentai.org/g/12345/token/\n\
                             • 回复包含画廊链接的消息使用 /edl",
                        )
                        .await;
                    return Ok(());
                }
            }
        } else {
            None
        };

        // Reject telegraph=on when Telegraph is not configured
        if telegraph && !self.has_telegraph {
            let _ = bot
                .send_message(
                    chat_id,
                    "❌ Telegraph 未配置，无法启用 telegraph=on。请配置 telegraph.access_token 后重试。",
                )
                .await;
            return Ok(());
        }

        let sends_archive = self.eh_config.default_sends_archive();
        if !sends_archive && !telegraph {
            let _ = bot
                .send_message(
                    chat_id,
                    "❌ 本次请求没有可用的投递方式。请启用 ZIP 投递或使用 telegraph=on。",
                )
                .await;
            return Ok(());
        }

        // Parse gallery URL
        let (gid, token) = match reply_gallery.or_else(|| parse_gallery_ref(remaining)) {
            Some(g) => g,
            None => {
                let _ = bot
                    .send_message(chat_id, "❌ 无法解析画廊标识。请提供画廊 URL。")
                    .await;
                return Ok(());
            }
        };

        // Send "processing" message
        let status_msg = bot
            .send_message(chat_id, "⏳ 正在获取画廊信息...")
            .await
            .ok();

        // Fetch metadata
        let metadata = match eh_client.get_metadata(&[(gid, &token)]).await {
            Ok(m) if !m.is_empty() => m.into_iter().next().unwrap(),
            Ok(_) => {
                let _ = bot.send_message(chat_id, "❌ 未找到画廊").await;
                return Ok(());
            }
            Err(e) => {
                warn!("Failed to fetch eh metadata: {:#}", e);
                let _ = bot.send_message(chat_id, "❌ 获取画廊信息失败").await;
                return Ok(());
            }
        };

        // Enqueue download
        let variant = EhGalleryVariant::for_request(
            eh_client.is_logged_in(),
            SOURCE_DIRECT,
            self.eh_config.as_ref(),
        );
        let fingerprint = metadata.source_fingerprint();
        match self
            .repo
            .enqueue_eh_download(
                chat_id.0,
                gid as i64,
                &token,
                &metadata.title,
                telegraph,
                SOURCE_DIRECT,
                &variant,
                Some(&fingerprint),
                sends_archive,
                None,
            )
            .await
        {
            Ok(Some(_)) => {}
            Ok(None) => {
                error!("Direct EH enqueue from /edl returned no delivery");
                let _ = bot.send_message(chat_id, "❌ 加入下载队列失败").await;
                return Ok(());
            }
            Err(e) => {
                error!("Failed to enqueue eh download: {:#}", e);
                let _ = bot.send_message(chat_id, "❌ 加入下载队列失败").await;
                return Ok(());
            }
        }

        // Delete status message
        if let Some(msg) = status_msg {
            let _ = bot.delete_message(chat_id, msg.id).await;
        }

        let _ = bot
            .send_message(
                chat_id,
                format!(
                    "✅ 已加入下载队列: {}\n_gid: {}_",
                    markdown::escape(&metadata.title),
                    gid
                ),
            )
            .parse_mode(ParseMode::MarkdownV2)
            .await;

        Ok(())
    }

    /// Publish an E-Hentai gallery or supported collection to Telegraph.
    pub async fn handle_telegraph(
        &self,
        bot: ThrottledBot,
        msg: teloxide::types::Message,
        chat_id: ChatId,
        args_str: String,
    ) -> ResponseResult<()> {
        if self
            .try_collection_export(&bot, &msg, chat_id, &args_str, true)
            .await?
        {
            return Ok(());
        }

        let eh_client = match &self.eh_client {
            Some(c) => c.clone(),
            None => {
                let _ = bot
                    .send_message(
                        chat_id,
                        "E-Hentai 功能未启用。要获取集合的阅读链接，请发送 /telegraph <集合链接>，或用 /telegraph 回复含一个集合链接的消息。\n\
                         集合每组最多 50 张静态图片。要继续阅读，由发起人在原聊天点击「生成下一组阅读链接」。仅 Pixiv 日期榜可在链接后加 limit=N 设置总张数上限（1 到 100，默认 100）。",
                    )
                    .await;
                return Ok(());
            }
        };

        // Reject Telegraph request when no token is configured
        if !self.has_telegraph {
            let _ = bot
                .send_message(
                    chat_id,
                    "❌ Telegraph 未配置。请配置 telegraph.access_token 后重试。",
                )
                .await;
            return Ok(());
        }

        let remaining = args_str.trim();

        // If no args, extract gallery URL from replied message (text, caption, and entity links).
        let (gid, token) = if remaining.is_empty() {
            match super::super::download::extract_eh_galleries_from_reply(&msg)
                .into_iter()
                .next()
            {
                Some(gallery) => gallery,
                None => {
                    let _ = bot
                        .send_message(
                            chat_id,
                            "用法：/telegraph <E-Hentai 画廊链接或集合链接>，或用 /telegraph 回复含链接的消息。\n\n\
                             要获取集合的阅读链接，每次只发一个集合链接。支持的链接见 /help。\n\
                             集合每组最多 50 张静态图片。要继续阅读，由发起人在原聊天点击「生成下一组阅读链接」。\n\
                             仅 Pixiv 日期榜可在链接后加 limit=N 设置总张数上限（1 到 100，默认 100）。",
                        )
                        .await;
                    return Ok(());
                }
            }
        } else {
            match parse_gallery_ref(remaining) {
                Some(g) => g,
                None => {
                    let _ = bot
                        .send_message(chat_id, "❌ 无法解析画廊标识。请提供画廊 URL。")
                        .await;
                    return Ok(());
                }
            }
        };

        // Send "processing" message
        let status_msg = bot
            .send_message(chat_id, "⏳ 正在获取画廊信息...")
            .await
            .ok();

        // Fetch metadata
        let metadata = match eh_client.get_metadata(&[(gid, &token)]).await {
            Ok(m) if !m.is_empty() => m.into_iter().next().unwrap(),
            Ok(_) => {
                let _ = bot.send_message(chat_id, "❌ 未找到画廊").await;
                return Ok(());
            }
            Err(e) => {
                warn!("Failed to fetch eh metadata: {:#}", e);
                let _ = bot.send_message(chat_id, "❌ 获取画廊信息失败").await;
                return Ok(());
            }
        };

        // Enqueue download with telegraph=true (processor handles upload)
        let variant = EhGalleryVariant::for_request(
            eh_client.is_logged_in(),
            SOURCE_DIRECT,
            self.eh_config.as_ref(),
        );
        let fingerprint = metadata.source_fingerprint();
        match self
            .repo
            .enqueue_eh_download(
                chat_id.0,
                gid as i64,
                &token,
                &metadata.title,
                true, // always telegraph
                SOURCE_DIRECT,
                &variant,
                Some(&fingerprint),
                self.eh_config.default_sends_archive(),
                None,
            )
            .await
        {
            Ok(Some(_)) => {}
            Ok(None) => {
                error!("Direct EH enqueue from /telegraph returned no delivery");
                let _ = bot.send_message(chat_id, "❌ 加入下载队列失败").await;
                return Ok(());
            }
            Err(e) => {
                error!("Failed to enqueue eh download: {:#}", e);
                let _ = bot.send_message(chat_id, "❌ 加入下载队列失败").await;
                return Ok(());
            }
        }

        // Delete status message
        if let Some(msg) = status_msg {
            let _ = bot.delete_message(chat_id, msg.id).await;
        }

        let _ = bot
            .send_message(
                chat_id,
                format!(
                    "✅ 已加入 Telegraph 下载队列: {}\n_gid: {}_",
                    markdown::escape(&metadata.title),
                    gid
                ),
            )
            .parse_mode(ParseMode::MarkdownV2)
            .await;

        Ok(())
    }
}

/// Parse filter args into EhFilter.
fn parse_eh_filter(args: &[String]) -> Result<EhFilter, String> {
    let mut filter = EhFilter::default();

    for arg in args {
        if let Some(val) = arg.strip_prefix("rating>=") {
            let n: f64 = val.parse().map_err(|_| format!("无效的评分值: {}", val))?;
            if !n.is_finite() || !(2.0..=5.0).contains(&n) {
                return Err(format!("评分范围: 2-5, 得到: {}", n));
            }
            filter.min_rating = Some(n);
            filter.min_rating_strict = false;
        } else if let Some(val) = arg.strip_prefix("rating>") {
            let n: f64 = val.parse().map_err(|_| format!("无效的评分值: {}", val))?;
            if !n.is_finite() || !(2.0..=5.0).contains(&n) {
                return Err(format!("评分范围: 2-5, 得到: {}", n));
            }
            filter.min_rating = Some(n);
            filter.min_rating_strict = true;
        } else if let Some(val) = arg.strip_prefix("pages>=") {
            let n: u32 = val.parse().map_err(|_| format!("无效的页数: {}", val))?;
            filter.min_pages = Some(n);
        } else if let Some(val) = arg.strip_prefix("pages<=") {
            let n: u32 = val.parse().map_err(|_| format!("无效的页数: {}", val))?;
            filter.max_pages = Some(n);
        }
    }

    Ok(filter)
}

fn parse_eh_category_bitmask(cat_str: Option<&str>) -> Result<u32, String> {
    let Some(cat_str) = cat_str else {
        return Ok(0);
    };
    let mut bitmask = 0u32;
    for raw in cat_str.split(',') {
        let cat = raw.trim();
        if cat.is_empty() || cat.eq_ignore_ascii_case("all") {
            continue;
        }
        let parsed =
            EhCategory::parse_str(cat).ok_or_else(|| format!("未知的 E-Hentai 分类: {}", cat))?;
        bitmask |= parsed as u32;
    }
    Ok(bitmask)
}

#[derive(Debug)]
struct ParsedEhSubscriptionArgs {
    query: String,
    filter_args: Vec<String>,
    cat_str: Option<String>,
    telegraph: Option<bool>,
}

fn parse_telegraph_flag(value: &str) -> Option<bool> {
    if value.eq_ignore_ascii_case("on") || value.eq_ignore_ascii_case("true") || value == "1" {
        Some(true)
    } else if value.eq_ignore_ascii_case("off")
        || value.eq_ignore_ascii_case("false")
        || value == "0"
    {
        Some(false)
    } else {
        None
    }
}

fn parse_esub_remaining(remaining: &str) -> Result<ParsedEhSubscriptionArgs, String> {
    let mut query_parts = Vec::new();
    let mut filter_args = Vec::new();
    let mut cat_str: Option<String> = None;
    let mut telegraph: Option<bool> = None;

    for part in remaining.split_whitespace() {
        if let Some(val) = part.strip_prefix("rating>=") {
            filter_args.push(format!("rating>={val}"));
        } else if let Some(val) = part.strip_prefix("rating>") {
            filter_args.push(format!("rating>{val}"));
        } else if let Some(val) = part.strip_prefix("pages>=") {
            filter_args.push(format!("pages>={val}"));
        } else if let Some(val) = part.strip_prefix("pages>") {
            let n = val
                .parse::<u32>()
                .map_err(|_| format!("无效的页数: {val}"))?;
            filter_args.push(format!("pages>={}", n.saturating_add(1)));
        } else if let Some(val) = part.strip_prefix("pages<=") {
            filter_args.push(format!("pages<={val}"));
        } else if let Some(val) = part.strip_prefix("pages<") {
            let n = val
                .parse::<u32>()
                .map_err(|_| format!("无效的页数: {val}"))?;
            filter_args.push(format!("pages<={}", n.saturating_sub(1)));
        } else if let Some(val) = part.strip_prefix("cat=") {
            cat_str = Some(val.to_string());
        } else if let Some((key, val)) = part.split_once('=') {
            if key.eq_ignore_ascii_case("telegraph") {
                telegraph = Some(parse_telegraph_flag(val).ok_or_else(|| {
                    format!("无效的 telegraph 参数值: {val}（可用: on/off/true/false/1/0）")
                })?);
            } else {
                query_parts.push(part);
            }
        } else {
            query_parts.push(part);
        }
    }

    if query_parts.is_empty() {
        return Err("请提供搜索词".to_string());
    }

    Ok(ParsedEhSubscriptionArgs {
        query: query_parts.join(" "),
        filter_args,
        cat_str,
        telegraph,
    })
}

/// Parse a gallery URL into (gid, token).
fn parse_gallery_ref(s: &str) -> Option<(u64, String)> {
    let s = s.trim();

    // Try URL format: https://e-hentai.org/g/{gid}/{token}/
    if s.contains("/g/") {
        let after_g = s.split("/g/").nth(1)?;
        let parts: Vec<&str> = after_g.split('/').take(2).collect();
        if parts.len() == 2 {
            let gid: u64 = parts[0].parse().ok()?;
            let token = parts[1].to_string();
            if token.len() >= 8
                && token
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                return Some((gid, token));
            }
        }
        return None;
    }

    None
}

fn parse_edl_args(args: &str) -> (String, bool) {
    let mut telegraph = false;
    let gallery_parts = args
        .split_whitespace()
        .filter(|part| {
            if let Some((key, value)) = part.split_once('=') {
                if key.eq_ignore_ascii_case("telegraph") {
                    telegraph = parse_telegraph_flag(value) == Some(true);
                    return false;
                }
            }
            true
        })
        .collect::<Vec<_>>();

    (gallery_parts.join(" "), telegraph)
}

fn eh_queue_stage(status: &str, background_status: Option<&str>) -> &'static str {
    match status {
        STATUS_PENDING => match background_status {
            Some(BACKGROUND_STATUS_RUNNING) => "后台下载中",
            Some(BACKGROUND_STATUS_PENDING) => "后台排队",
            _ => "排队中",
        },
        STATUS_DOWNLOADING => "下载中",
        STATUS_DOWNLOADED => "等待上传或发送",
        STATUS_UPLOADING => "上传中",
        STATUS_UPLOADED => "等待发送",
        STATUS_PUBLISHING => "发送中",
        STATUS_DONE => "已完成",
        STATUS_FAILED => "失败",
        STATUS_CANCELED => "已取消",
        _ => "未知状态",
    }
}

fn format_eh_queue_status_item(item: &EhQueueStatusItem) -> String {
    let title = item
        .title
        .chars()
        .take(EH_QUEUE_MAX_TITLE_CHARS)
        .collect::<String>();
    let stage = eh_queue_stage(&item.status, item.background_download_status.as_deref());

    format!(
        "GID `{}` · {} · {stage}",
        item.gid,
        markdown::escape(&title)
    )
}

fn format_eh_queue_status(snapshot: &EhQueueSnapshot) -> String {
    for visible_active_count in
        (0..=snapshot.active.len().min(EH_QUEUE_MAX_VISIBLE_ACTIVE_ITEMS)).rev()
    {
        let message =
            format_eh_queue_status_with_visible_active_count(snapshot, visible_active_count);
        if message.encode_utf16().count() <= TELEGRAM_MAX_MESSAGE_UTF16_UNITS {
            return message;
        }
    }

    unreachable!("a queue status without active details always fits Telegram's message limit")
}

fn format_eh_queue_status_with_visible_active_count(
    snapshot: &EhQueueSnapshot,
    visible_active_count: usize,
) -> String {
    let mut message = "📥 *EH 下载队列*".to_string();

    if snapshot.active.is_empty() {
        message.push_str("\n\n当前聊天没有活动中的 EH 下载任务");
    } else {
        message.push_str(&format!("\n\n活动任务：`{}`", snapshot.active.len()));

        let stage_summary = EH_QUEUE_ACTIVE_STAGE_ORDER
            .iter()
            .filter_map(|stage| {
                let count = snapshot
                    .active
                    .iter()
                    .filter(|item| {
                        eh_queue_stage(&item.status, item.background_download_status.as_deref())
                            == *stage
                    })
                    .count();
                (count > 0).then(|| format!("{stage} `{count}`"))
            })
            .collect::<Vec<_>>()
            .join(" · ");
        message.push_str(&format!("\n阶段：{stage_summary}\n\n*任务*"));

        for item in snapshot.active.iter().take(visible_active_count) {
            message.push_str("\n• ");
            message.push_str(&format_eh_queue_status_item(item));
        }

        let hidden_count = snapshot.active.len() - visible_active_count;
        if hidden_count > 0 {
            message.push_str(&format!("\n另有 `{hidden_count}` 项未显示"));
        }
    }

    if let Some(item) = &snapshot.recent_terminal {
        message.push_str("\n\n*最近记录*\n• ");
        message.push_str(&format_eh_queue_status_item(item));
    }

    message
}
