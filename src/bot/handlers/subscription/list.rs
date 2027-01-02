use super::{ListPaginationAction, PAGE_SIZE};
use crate::bot::notifier::ThrottledBot;
use crate::bot::BotHandler;
use crate::db::entities::{subscriptions, tasks};
use crate::db::types::{BooruRankingMode, BooruTaskKey, EhTaskKey, TaskType};
use crate::pixiv::model::RankingMode;
use crate::utils::args;
use eh_client::EhCategory;
use teloxide::prelude::*;
use teloxide::types::{ChatId, InlineKeyboardButton, InlineKeyboardMarkup, ParseMode, UserId};
use teloxide::utils::html;
use tracing::error;

/// Callback data prefix for list pagination
pub const LIST_CALLBACK_PREFIX: &str = "list:";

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

impl BotHandler {
    /// 列出当前聊天的所有订阅 (从命令调用，默认第一页)
    pub async fn handle_list(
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

        self.send_subscription_list(bot, chat_id, target_chat_id, 0, None, is_channel)
            .await
    }

    /// 发送订阅列表（支持分页）
    pub async fn send_subscription_list(
        &self,
        bot: ThrottledBot,
        reply_chat_id: ChatId,
        target_chat_id: ChatId,
        page: usize,
        message_id: Option<teloxide::types::MessageId>,
        is_channel: bool,
    ) -> ResponseResult<()> {
        match self.repo.list_subscriptions_by_chat(target_chat_id.0).await {
            Ok(mut subscriptions) => {
                if subscriptions.is_empty() {
                    let msg = if is_channel {
                        format!(
                            "📭 频道 <code>{}</code> 没有生效的订阅。\n\n使用 <code>/sub ch={}</code> 开始订阅！",
                            target_chat_id.0, target_chat_id.0
                        )
                    } else {
                        "📭 您没有生效的订阅。\n\n使用 <code>/sub</code> 开始订阅！".to_string()
                    };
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
                let total_pages = total.div_ceil(PAGE_SIZE);
                let page = page.min(total_pages.saturating_sub(1));

                let start = page * PAGE_SIZE;
                let end = (start + PAGE_SIZE).min(total);
                let page_subscriptions = &subscriptions[start..end];

                let mut message = if is_channel {
                    if total_pages > 1 {
                        format!(
                            "📋 <b>频道</b> <code>{}</code> <b>的订阅</b>（第 {}/{} 页，共 {} 条）\n",
                            target_chat_id.0,
                            page + 1,
                            total_pages,
                            total
                        )
                    } else {
                        format!(
                            "📋 <b>频道</b> <code>{}</code> <b>的订阅</b>（共 {} 条）\n",
                            target_chat_id.0, total
                        )
                    }
                } else if total_pages > 1 {
                    format!(
                        "📋 <b>订阅列表</b>（第 {}/{} 页，共 {} 条）\n",
                        page + 1,
                        total_pages,
                        total
                    )
                } else {
                    format!("📋 <b>订阅列表</b>（共 {} 条）\n", total)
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
                        "\n💡 退订：<code>/unsub ch={} #id</code>（支持多个 <code>#id</code> 跨渠道退订）",
                        target_chat_id.0
                    ));
                } else {
                    message.push_str(
                        "\n💡 退订：<code>/unsub #id</code>（支持多个 <code>#id</code> 跨渠道退订）",
                    );
                }

                let keyboard = if total_pages > 1 {
                    Some(build_pagination_keyboard(
                        page,
                        total_pages,
                        target_chat_id,
                        is_channel,
                    ))
                } else {
                    None
                };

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
                let msg = "❌ 获取订阅列表失败";
                if let Some(mid) = message_id {
                    bot.edit_message_text(reply_chat_id, mid, msg).await?;
                } else {
                    bot.send_message(reply_chat_id, msg).await?;
                }
            }
        }

        Ok(())
    }
}

fn format_subscription_entry(sub: &subscriptions::Model, task: &tasks::Model) -> String {
    let mut entry = format!("<code>#{}</code> {}\n", sub.id, format_task_target(task));

    let filter_summary = format_subscription_filters(sub, task);
    if !filter_summary.is_empty() {
        entry.push_str(&format!("    过滤：{}\n", html::escape(&filter_summary)));
    }

    if !sub.delivery.is_empty() {
        let delivery_summary = sub.delivery.format_for_display();
        if !delivery_summary.is_empty() {
            entry.push_str(&format!("    投递：{}\n", html::escape(&delivery_summary)));
        }
    }

    entry
}

fn format_task_target(task: &tasks::Model) -> String {
    match task.r#type {
        TaskType::Author => {
            if let Some(ref name) = task.author_name {
                format!(
                    "画师 {}（<code>{}</code>）",
                    html::escape(name),
                    html::escape(&task.value)
                )
            } else {
                format!("画师 <code>{}</code>", html::escape(&task.value))
            }
        }
        TaskType::Ranking => match RankingMode::from_str(&task.value) {
            Some(mode) => format!(
                "排行榜 {}（<code>{}</code>）",
                html::escape(mode.display_name()),
                html::escape(mode.as_str())
            ),
            None => format!("排行榜 <code>{}</code>", html::escape(&task.value)),
        },
        TaskType::PixivTag => format!("标签热榜 {}", html::escape(&task.value)),
        TaskType::BooruTag => match BooruTaskKey::parse(&task.value) {
            Some(key) if key.tags.is_empty() => {
                format!("标签 {}（全站）", html::escape(&key.site))
            }
            Some(key) => format!(
                "标签 {}:{}",
                html::escape(&key.site),
                html::escape(&key.tags)
            ),
            None => format!(
                "标签 {}",
                html::escape(task.author_name.as_deref().unwrap_or(&task.value))
            ),
        },
        TaskType::BooruRanking => match BooruTaskKey::parse(&task.value) {
            Some(key) => match key.ranking {
                Some(BooruRankingMode::Popular(scale)) => format!(
                    "热门榜 {}:{}",
                    html::escape(&key.site),
                    html::escape(scale.as_str())
                ),
                Some(BooruRankingMode::Orderby(kind)) if key.tags.is_empty() => format!(
                    "排序 {}（全站 · order={}）",
                    html::escape(&key.site),
                    html::escape(kind.as_str())
                ),
                Some(BooruRankingMode::Orderby(kind)) => format!(
                    "排序 {}:{}（order={}）",
                    html::escape(&key.site),
                    html::escape(&key.tags),
                    html::escape(kind.as_str())
                ),
                Some(BooruRankingMode::Interval(iv)) => {
                    format!("随机 {}:{}", html::escape(&key.site), html::escape(&iv))
                }
                None => format!("排行 {}", html::escape(&task.value)),
            },
            None => format!(
                "排行 {}",
                html::escape(task.author_name.as_deref().unwrap_or(&task.value))
            ),
        },
        TaskType::Ehentai => match EhTaskKey::parse(&task.value) {
            Some(key) => format!("搜索 {}", html::escape(&key.query)),
            None => format!("搜索 {}", html::escape(&task.value)),
        },
    }
}

fn format_subscription_filters(sub: &subscriptions::Model, task: &tasks::Model) -> String {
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

fn format_eh_categories(bitmask: u32) -> String {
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

fn build_list_callback_data(page: usize, target_chat_id: ChatId, is_channel: bool) -> String {
    format!(
        "{}{page}:{}:{}",
        LIST_CALLBACK_PREFIX,
        target_chat_id.0,
        if is_channel { 1 } else { 0 }
    )
}

pub fn parse_list_callback_data(callback_data: &str) -> Option<ListPaginationAction> {
    let payload = callback_data.strip_prefix(LIST_CALLBACK_PREFIX)?;

    if payload == "noop" {
        return Some(ListPaginationAction::Noop);
    }

    let parts: Vec<_> = payload.split(':').collect();
    let page = parts.first()?.parse().ok()?;

    match parts.as_slice() {
        [_page] => Some(ListPaginationAction::Page {
            page,
            target_chat_id: None,
            is_channel: false,
        }),
        [_page, target_chat_id, is_channel] => Some(ListPaginationAction::Page {
            page,
            target_chat_id: Some(ChatId(target_chat_id.parse().ok()?)),
            is_channel: match *is_channel {
                "0" => false,
                "1" => true,
                _ => return None,
            },
        }),
        _ => None,
    }
}

fn build_pagination_keyboard(
    current_page: usize,
    total_pages: usize,
    target_chat_id: ChatId,
    is_channel: bool,
) -> InlineKeyboardMarkup {
    let mut buttons = Vec::new();

    if current_page > 0 {
        buttons.push(InlineKeyboardButton::callback(
            "⬅️ 上一页",
            build_list_callback_data(current_page - 1, target_chat_id, is_channel),
        ));
    }

    buttons.push(InlineKeyboardButton::callback(
        format!("{}/{}", current_page + 1, total_pages),
        format!("{}noop", LIST_CALLBACK_PREFIX),
    ));

    if current_page + 1 < total_pages {
        buttons.push(InlineKeyboardButton::callback(
            "下一页 ➡️",
            build_list_callback_data(current_page + 1, target_chat_id, is_channel),
        ));
    }

    InlineKeyboardMarkup::new(vec![buttons])
}
