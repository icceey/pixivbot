use super::helpers::html_error_with_example;
use super::params::extract_channel;
use super::{ListFilter, ListPaginationAction, PAGE_SIZE};
use crate::bot::notifier::ThrottledBot;
use crate::bot::BotHandler;
use crate::db::entities::{subscriptions, tasks};
use crate::db::types::{BooruRankingMode, BooruTaskKey, EhTaskKey, TaskType};
use crate::pixiv::model::RankingMode;
use eh_client::EhCategory;
use teloxide::prelude::*;
use teloxide::types::{ChatId, InlineKeyboardButton, InlineKeyboardMarkup, ParseMode, UserId};
use teloxide::utils::html;
use tracing::error;

/// Callback data prefix for list pagination
pub const LIST_CALLBACK_PREFIX: &str = "list:";

const MAX_CALLBACK_DATA_BYTES: usize = 64;
const TELEGRAM_MAX_MESSAGE_UTF16_UNITS: usize = 4096;
/// Reserve UTF-16 budget for header, footer, optional pagination notice, and safety margin.
const LIST_PAGE_BODY_MAX_UTF16_UNITS: usize = 3600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChannelGroup {
    Pixiv,
    Booru,
    Ehentai,
}

impl ChannelGroup {
    fn from_task_type(task_type: TaskType) -> Self {
        match task_type {
            TaskType::Author | TaskType::Ranking | TaskType::PixivTag => Self::Pixiv,
            TaskType::BooruTag | TaskType::BooruRanking => Self::Booru,
            TaskType::Ehentai => Self::Ehentai,
        }
    }

    fn sort_order(self) -> u8 {
        match self {
            Self::Pixiv => 0,
            Self::Booru => 1,
            Self::Ehentai => 2,
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Pixiv => "Pixiv",
            Self::Booru => "Booru",
            Self::Ehentai => "E-Hentai",
        }
    }
}

fn task_type_sort_order(task_type: TaskType) -> u8 {
    match task_type {
        TaskType::Author => 0,
        TaskType::Ranking => 1,
        TaskType::PixivTag => 2,
        TaskType::BooruTag => 3,
        TaskType::BooruRanking => 4,
        TaskType::Ehentai => 5,
    }
}

fn matches_list_filter(task: &tasks::Model, filter: &ListFilter) -> bool {
    match filter {
        ListFilter::All => true,
        ListFilter::Pixiv => {
            matches!(
                task.r#type,
                TaskType::Author | TaskType::Ranking | TaskType::PixivTag
            )
        }
        ListFilter::Booru => matches!(task.r#type, TaskType::BooruTag | TaskType::BooruRanking),
        ListFilter::Ehentai => task.r#type == TaskType::Ehentai,
        ListFilter::BooruSite(site) => {
            matches!(task.r#type, TaskType::BooruTag | TaskType::BooruRanking)
                && BooruTaskKey::parse(&task.value)
                    .is_some_and(|key| key.site.eq_ignore_ascii_case(site))
        }
    }
}

impl BotHandler {
    /// 列出当前聊天的订阅（支持可选渠道/站点筛选，默认第一页）
    pub async fn handle_list(
        &self,
        bot: ThrottledBot,
        chat_id: ChatId,
        user_id: Option<UserId>,
        args_str: String,
    ) -> ResponseResult<()> {
        let (channel, tokens) = match extract_channel(&args_str) {
            Ok(parsed) => parsed,
            Err(err) => {
                bot.send_message(chat_id, html_error_with_example(&err, "/list pixiv"))
                    .parse_mode(ParseMode::Html)
                    .await?;
                return Ok(());
            }
        };

        let filter = match tokens.as_slice() {
            [] => ListFilter::All,
            [token] => match token.to_ascii_lowercase().as_str() {
                "pixiv" => ListFilter::Pixiv,
                "booru" => ListFilter::Booru,
                "eh" | "ehentai" | "e-hentai" => ListFilter::Ehentai,
                other => {
                    if other.contains(':') || other.contains('=') {
                        bot.send_message(
                            chat_id,
                            html_error_with_example(
                                &format!("无效筛选条件：{token}（可选 pixiv、booru、eh 或站点名）"),
                                "/list eh",
                            ),
                        )
                        .parse_mode(ParseMode::Html)
                        .await?;
                        return Ok(());
                    }
                    ListFilter::BooruSite(other.to_string())
                }
            },
            _ => {
                bot.send_message(
                    chat_id,
                    html_error_with_example(
                        "参数过多，最多指定一个筛选条件（pixiv、booru、eh 或站点名）",
                        "/list pixiv",
                    ),
                )
                .parse_mode(ParseMode::Html)
                .await?;
                return Ok(());
            }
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

        // If user filtered by a site name that isn't configured, check whether any
        // existing subscription in this chat belongs to it; if not, report unknown filter.
        if let ListFilter::BooruSite(ref site) = filter {
            if self.booru_registry.get(site).is_none() {
                let has_existing = self
                    .repo
                    .list_subscriptions_by_chat(target_chat_id.0)
                    .await
                    .ok()
                    .is_some_and(|subs| subs.iter().any(|(_, t)| matches_list_filter(t, &filter)));
                if !has_existing {
                    let sites = self.booru_registry.site_names();
                    let hint = if sites.is_empty() {
                        "可选筛选：pixiv、booru、eh".to_string()
                    } else {
                        format!("可选筛选：pixiv、booru、eh 或站点 {}", sites.join(", "))
                    };
                    bot.send_message(
                        chat_id,
                        html_error_with_example(
                            &format!("未知筛选条件 {site}（{hint}）"),
                            "/list eh",
                        ),
                    )
                    .parse_mode(ParseMode::Html)
                    .await?;
                    return Ok(());
                }
            }
        }

        self.send_subscription_list(bot, chat_id, target_chat_id, 0, None, is_channel, &filter)
            .await
    }

    /// 发送订阅列表（支持分页与渠道/站点筛选）
    #[allow(clippy::too_many_arguments)]
    pub async fn send_subscription_list(
        &self,
        bot: ThrottledBot,
        reply_chat_id: ChatId,
        target_chat_id: ChatId,
        page: usize,
        message_id: Option<teloxide::types::MessageId>,
        is_channel: bool,
        filter: &ListFilter,
    ) -> ResponseResult<()> {
        match self.repo.list_subscriptions_by_chat(target_chat_id.0).await {
            Ok(all_subscriptions) => {
                let mut subscriptions: Vec<_> = all_subscriptions
                    .into_iter()
                    .filter(|(_, task)| matches_list_filter(task, filter))
                    .collect();

                if subscriptions.is_empty() {
                    let msg = self.build_empty_list_message(target_chat_id, is_channel, filter);
                    if let Some(mid) = message_id {
                        bot.edit_message_text(reply_chat_id, mid, msg)
                            .parse_mode(ParseMode::Html)
                            .await?;
                    } else {
                        bot.send_message(reply_chat_id, msg)
                            .parse_mode(ParseMode::Html)
                            .await?;
                    }
                    return Ok(());
                }

                subscriptions.sort_by_key(|(sub, task)| {
                    (
                        ChannelGroup::from_task_type(task.r#type).sort_order(),
                        task_type_sort_order(task.r#type),
                        sub.id,
                    )
                });

                let total = subscriptions.len();
                let page_ranges = partition_list_pages(&subscriptions);
                let total_pages = page_ranges.len();
                let page = page.min(total_pages.saturating_sub(1));
                let page_subscriptions = &subscriptions[page_ranges[page].clone()];

                let filter_suffix = if *filter == ListFilter::All {
                    String::new()
                } else {
                    format!(" · 筛选 {}", html::escape(&filter.label()))
                };

                let mut message = if is_channel {
                    if total_pages > 1 {
                        format!(
                            "📋 <b>频道</b> <code>{}</code> <b>的订阅</b>（第 {}/{} 页，共 {} 条{filter_suffix}）\n",
                            target_chat_id.0,
                            page + 1,
                            total_pages,
                            total
                        )
                    } else {
                        format!(
                            "📋 <b>频道</b> <code>{}</code> <b>的订阅</b>（共 {} 条{filter_suffix}）\n",
                            target_chat_id.0, total
                        )
                    }
                } else if total_pages > 1 {
                    format!(
                        "📋 <b>订阅列表</b>（第 {}/{} 页，共 {} 条{filter_suffix}）\n",
                        page + 1,
                        total_pages,
                        total
                    )
                } else {
                    format!("📋 <b>订阅列表</b>（共 {} 条{filter_suffix}）\n", total)
                };

                let mut current_group: Option<ChannelGroup> = None;
                for (sub, task) in page_subscriptions {
                    let group = ChannelGroup::from_task_type(task.r#type);
                    if current_group != Some(group) {
                        message.push_str(&format!("\n<b>▎{}</b>\n", group.title()));
                        current_group = Some(group);
                    }
                    message.push_str(&format_subscription_entry(sub, task));
                }

                if is_channel {
                    message.push_str(&format!(
                        "\n💡 编辑：<code>/edit ch={} #id ...</code> · 退订：<code>/unsub ch={} #id</code>",
                        target_chat_id.0, target_chat_id.0
                    ));
                } else {
                    message.push_str(
                        "\n💡 编辑：<code>/edit #id ...</code> · 退订：<code>/unsub #id</code>",
                    );
                }

                let keyboard = if total_pages > 1 {
                    match build_pagination_keyboard(
                        page,
                        total_pages,
                        target_chat_id,
                        is_channel,
                        filter,
                    ) {
                        Some(kb) => Some(kb),
                        None => {
                            message.push_str(
                                "\n⚠️ 站点名过长，暂不支持该筛选翻页，请改用 <code>/list booru</code>",
                            );
                            None
                        }
                    }
                } else {
                    None
                };

                debug_assert!(message.encode_utf16().count() <= TELEGRAM_MAX_MESSAGE_UTF16_UNITS);

                if let Some(mid) = message_id {
                    let mut req = bot.edit_message_text(reply_chat_id, mid, &message);
                    req = req.parse_mode(ParseMode::Html);
                    if let Some(kb) = keyboard {
                        req = req.reply_markup(kb);
                    }
                    req.await?;
                } else {
                    let mut req = bot.send_message(reply_chat_id, &message);
                    req = req.parse_mode(ParseMode::Html);
                    if let Some(kb) = keyboard {
                        req = req.reply_markup(kb);
                    }
                    req.await?;
                }
            }
            Err(e) => {
                error!("Failed to list subscriptions: {:#}", e);
                let msg = "❌ 获取订阅列表失败，请稍后重试";
                if let Some(mid) = message_id {
                    bot.edit_message_text(reply_chat_id, mid, msg)
                        .parse_mode(ParseMode::Html)
                        .await?;
                } else {
                    bot.send_message(reply_chat_id, msg)
                        .parse_mode(ParseMode::Html)
                        .await?;
                }
            }
        }

        Ok(())
    }

    fn build_empty_list_message(
        &self,
        target_chat_id: ChatId,
        is_channel: bool,
        filter: &ListFilter,
    ) -> String {
        if *filter != ListFilter::All {
            let label = html::escape(&filter.label());
            return if is_channel {
                format!(
                    "📭 频道 <code>{}</code> 暂无 <b>{label}</b> 订阅。",
                    target_chat_id.0
                )
            } else {
                format!("📭 当前聊天暂无 <b>{label}</b> 订阅。")
            };
        }

        let start_cmd = if self.pixiv_client.is_some() {
            "/sub"
        } else if !self.booru_registry.is_empty() {
            "/bsub"
        } else if self.eh_client.is_some() {
            "/esub"
        } else {
            "/help"
        };

        if is_channel {
            format!(
                "📭 频道 <code>{}</code> 暂无生效的订阅。\n发送 <code>{start_cmd} ch={} ...</code> 或 <code>/help</code> 开始订阅。",
                target_chat_id.0, target_chat_id.0
            )
        } else {
            format!("📭 当前聊天暂无生效的订阅。\n发送 <code>{start_cmd}</code> 或 <code>/help</code> 开始订阅。")
        }
    }
}

/// Partition sorted subscriptions into deterministic pages bounded by both `PAGE_SIZE`
/// and Telegram's 4096 UTF-16 message length limit.
fn partition_list_pages(
    subscriptions: &[(subscriptions::Model, tasks::Model)],
) -> Vec<std::ops::Range<usize>> {
    let mut pages = Vec::new();
    let mut start = 0;

    while start < subscriptions.len() {
        let mut end = start;
        let mut units = 0usize;
        let mut current_group: Option<ChannelGroup> = None;

        while end < subscriptions.len() && (end - start) < PAGE_SIZE {
            let (sub, task) = &subscriptions[end];
            let group = ChannelGroup::from_task_type(task.r#type);
            let group_header_units = if current_group != Some(group) {
                format!("\n<b>▎{}</b>\n", group.title())
                    .encode_utf16()
                    .count()
            } else {
                0
            };
            let entry_units = format_subscription_entry(sub, task).encode_utf16().count();

            if end > start
                && units + group_header_units + entry_units > LIST_PAGE_BODY_MAX_UTF16_UNITS
            {
                break;
            }

            units += group_header_units + entry_units;
            current_group = Some(group);
            end += 1;
        }

        pages.push(start..end);
        start = end;
    }

    pages
}

fn truncate_escaped_html(raw: &str, max_utf16: usize) -> String {
    let escaped = html::escape(raw);
    if escaped.encode_utf16().count() <= max_utf16 {
        return escaped;
    }
    let suffix = "…";
    let limit = max_utf16.saturating_sub(suffix.encode_utf16().count());
    let mut units = 0;
    let mut out = String::new();
    let mut buf = [0u8; 4];
    for ch in raw.chars() {
        let piece = html::escape(ch.encode_utf8(&mut buf));
        let piece_units = piece.encode_utf16().count();
        if units + piece_units > limit {
            break;
        }
        units += piece_units;
        out.push_str(&piece);
    }
    out.push_str(suffix);
    out
}

fn format_subscription_entry(sub: &subscriptions::Model, task: &tasks::Model) -> String {
    let mut entry = format!("<code>#{}</code> {}\n", sub.id, format_task_target(task));

    let filter_summary = format_subscription_filters(sub, task);
    if !filter_summary.is_empty() {
        entry.push_str(&format!(
            "    过滤：{}\n",
            truncate_escaped_html(&filter_summary, 400)
        ));
    }

    if !sub.delivery.is_empty() {
        let delivery_summary = sub.delivery.format_for_display();
        if !delivery_summary.is_empty() {
            entry.push_str(&format!(
                "    投递：{}\n",
                truncate_escaped_html(&delivery_summary, 200)
            ));
        }
    }

    entry
}

pub(super) fn format_task_target(task: &tasks::Model) -> String {
    match task.r#type {
        TaskType::Author => {
            if let Some(ref name) = task.author_name {
                format!(
                    "画师 {}（<code>{}</code>）",
                    truncate_escaped_html(name, 200),
                    truncate_escaped_html(&task.value, 64)
                )
            } else {
                format!(
                    "画师 <code>{}</code>",
                    truncate_escaped_html(&task.value, 64)
                )
            }
        }
        TaskType::Ranking => match RankingMode::from_str(&task.value) {
            Some(mode) => format!(
                "排行榜 {}（<code>{}</code>）",
                html::escape(mode.display_name()),
                html::escape(mode.as_str())
            ),
            None => format!(
                "排行榜 <code>{}</code>",
                truncate_escaped_html(&task.value, 64)
            ),
        },
        TaskType::PixivTag => format!("标签热榜 {}", truncate_escaped_html(&task.value, 300)),
        TaskType::BooruTag => match BooruTaskKey::parse(&task.value) {
            Some(key) if key.tags.is_empty() => {
                format!("标签 {}（全站）", truncate_escaped_html(&key.site, 100))
            }
            Some(key) => format!(
                "标签 {}:{}",
                truncate_escaped_html(&key.site, 100),
                truncate_escaped_html(&key.tags, 200)
            ),
            None => format!(
                "标签 {}",
                truncate_escaped_html(task.author_name.as_deref().unwrap_or(&task.value), 300)
            ),
        },
        TaskType::BooruRanking => match BooruTaskKey::parse(&task.value) {
            Some(key) => match key.ranking {
                Some(BooruRankingMode::Popular(scale)) => format!(
                    "热门榜 {}:{}",
                    truncate_escaped_html(&key.site, 100),
                    html::escape(scale.as_str())
                ),
                Some(BooruRankingMode::Orderby(kind)) if key.tags.is_empty() => format!(
                    "排序 {}（全站 · order={}）",
                    truncate_escaped_html(&key.site, 100),
                    html::escape(kind.as_str())
                ),
                Some(BooruRankingMode::Orderby(kind)) => format!(
                    "排序 {}:{}（order={}）",
                    truncate_escaped_html(&key.site, 100),
                    truncate_escaped_html(&key.tags, 200),
                    html::escape(kind.as_str())
                ),
                Some(BooruRankingMode::Interval(iv)) => {
                    format!(
                        "随机 {}:{}",
                        truncate_escaped_html(&key.site, 100),
                        html::escape(&iv)
                    )
                }
                None => format!("排行 {}", truncate_escaped_html(&task.value, 300)),
            },
            None => format!(
                "排行 {}",
                truncate_escaped_html(task.author_name.as_deref().unwrap_or(&task.value), 300)
            ),
        },
        TaskType::Ehentai => match EhTaskKey::parse(&task.value) {
            Some(key) => format!("搜索 {}", truncate_escaped_html(&key.query, 300)),
            None => format!("搜索 {}", truncate_escaped_html(&task.value, 300)),
        },
    }
}

pub(super) fn format_subscription_filters(
    sub: &subscriptions::Model,
    task: &tasks::Model,
) -> String {
    let mut parts = Vec::new();

    match task.r#type {
        TaskType::PixivTag => match sub.pixiv_tag_filter() {
            Some(filter) => {
                let text = filter.format_for_display();
                if !text.is_empty() {
                    parts.push(text);
                }
            }
            None => parts.push("配置缺失".to_string()),
        },
        TaskType::BooruTag | TaskType::BooruRanking => {
            if let Some(bf) = sub.booru_filter() {
                if !bf.is_empty() {
                    parts.push(bf.format_for_display());
                }
            }
        }
        TaskType::Ehentai => {
            if let Some(ef) = sub.eh_filter() {
                if !ef.is_empty() {
                    parts.push(ef.format_for_display());
                }
            }
            if let Some(key) = EhTaskKey::parse(&task.value) {
                if key.category_bitmask != 0 {
                    let cats = format_eh_categories(key.category_bitmask);
                    if !cats.is_empty() {
                        parts.push(format!("分类 {cats}"));
                    }
                }
            }
        }
        TaskType::Author | TaskType::Ranking => {}
    }

    if !sub.filter_tags.is_empty() {
        parts.push(sub.filter_tags.format_plain());
    }

    parts.join(" · ")
}

pub(super) fn format_eh_categories(bitmask: u32) -> String {
    const CATEGORIES: [(EhCategory, &str); 10] = [
        (EhCategory::Doujinshi, "doujinshi"),
        (EhCategory::Manga, "manga"),
        (EhCategory::ArtistCG, "artistcg"),
        (EhCategory::GameCG, "gamecg"),
        (EhCategory::Western, "western"),
        (EhCategory::NonH, "nonh"),
        (EhCategory::ImageSet, "imageset"),
        (EhCategory::Cosplay, "cosplay"),
        (EhCategory::AsianPorn, "asianporn"),
        (EhCategory::Misc, "misc"),
    ];
    CATEGORIES
        .iter()
        .filter(|(cat, _)| (bitmask & (*cat as u32)) != 0)
        .map(|(_, name)| *name)
        .collect::<Vec<_>>()
        .join(",")
}

pub(super) fn build_list_callback_data(
    page: usize,
    target_chat_id: ChatId,
    is_channel: bool,
    filter: &ListFilter,
) -> Option<String> {
    let base = format!(
        "{}{page}:{}:{}",
        LIST_CALLBACK_PREFIX,
        target_chat_id.0,
        if is_channel { 1 } else { 0 }
    );
    let candidate = match filter {
        ListFilter::All => base,
        ListFilter::Pixiv => format!("{base}:p"),
        ListFilter::Booru => format!("{base}:b"),
        ListFilter::Ehentai => format!("{base}:e"),
        ListFilter::BooruSite(site) => format!("{base}:s:{site}"),
    };
    (candidate.len() <= MAX_CALLBACK_DATA_BYTES).then_some(candidate)
}

pub fn parse_list_callback_data(callback_data: &str) -> Option<ListPaginationAction> {
    let payload = callback_data.strip_prefix(LIST_CALLBACK_PREFIX)?;

    if payload == "noop" {
        return Some(ListPaginationAction::Noop);
    }

    let parts: Vec<_> = payload.split(':').collect();
    let page = parts.first()?.parse().ok()?;

    let parse_common = |chat_str: &str, ch_flag: &str| -> Option<(ChatId, bool)> {
        let chat_id = ChatId(chat_str.parse().ok()?);
        let is_channel = match ch_flag {
            "0" => false,
            "1" => true,
            _ => return None,
        };
        Some((chat_id, is_channel))
    };

    match parts.as_slice() {
        [_page] => Some(ListPaginationAction::Page {
            page,
            target_chat_id: None,
            is_channel: false,
            filter: ListFilter::All,
        }),
        [_page, target_chat_id, is_channel] => {
            let (target_chat_id, is_channel) = parse_common(target_chat_id, is_channel)?;
            Some(ListPaginationAction::Page {
                page,
                target_chat_id: Some(target_chat_id),
                is_channel,
                filter: ListFilter::All,
            })
        }
        [_page, target_chat_id, is_channel, code] => {
            let (target_chat_id, is_channel) = parse_common(target_chat_id, is_channel)?;
            let filter = match *code {
                "p" => ListFilter::Pixiv,
                "b" => ListFilter::Booru,
                "e" => ListFilter::Ehentai,
                _ => return None,
            };
            Some(ListPaginationAction::Page {
                page,
                target_chat_id: Some(target_chat_id),
                is_channel,
                filter,
            })
        }
        [_page, target_chat_id, is_channel, "s", site] if !site.is_empty() => {
            let (target_chat_id, is_channel) = parse_common(target_chat_id, is_channel)?;
            Some(ListPaginationAction::Page {
                page,
                target_chat_id: Some(target_chat_id),
                is_channel,
                filter: ListFilter::BooruSite((*site).to_string()),
            })
        }
        _ => None,
    }
}

fn build_pagination_keyboard(
    current_page: usize,
    total_pages: usize,
    target_chat_id: ChatId,
    is_channel: bool,
    filter: &ListFilter,
) -> Option<InlineKeyboardMarkup> {
    let mut buttons = Vec::new();

    if current_page > 0 {
        let data = build_list_callback_data(current_page - 1, target_chat_id, is_channel, filter)?;
        buttons.push(InlineKeyboardButton::callback("⬅️ 上一页", data));
    }

    buttons.push(InlineKeyboardButton::callback(
        format!("{}/{}", current_page + 1, total_pages),
        format!("{}noop", LIST_CALLBACK_PREFIX),
    ));

    if current_page + 1 < total_pages {
        let data = build_list_callback_data(current_page + 1, target_chat_id, is_channel, filter)?;
        buttons.push(InlineKeyboardButton::callback("下一页 ➡️", data));
    }

    Some(InlineKeyboardMarkup::new(vec![buttons]))
}
