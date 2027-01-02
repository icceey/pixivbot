use crate::bot::notifier::ThrottledBot;
use crate::bot::BotHandler;
use crate::config::MultiDelivery;
use crate::db::repo::eh_download_queue::{
    EhQueueSnapshot, EhQueueStatusItem, BACKGROUND_STATUS_PENDING, BACKGROUND_STATUS_RUNNING,
    STATUS_CANCELED, STATUS_DONE, STATUS_DOWNLOADED, STATUS_DOWNLOADING, STATUS_FAILED,
    STATUS_PENDING, STATUS_PUBLISHING, STATUS_UPLOADED, STATUS_UPLOADING,
};
use crate::db::types::{
    DeliveryPreference, EhFilter, EhTaskKey, SubscriptionFilter, TagFilter, TaskType,
};
use crate::utils::args;
use eh_client::EhCategory;
use teloxide::prelude::*;
use teloxide::types::{ChatId, ParseMode, UserId};
use teloxide::utils::markdown;
use tracing::error;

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
                if !self.has_telegraph() {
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
