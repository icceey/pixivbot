//! Unified `/queue` command (replaces `/estatus`): shows active EH download queue
//! (when EH enabled) and active collection export jobs for the current chat.

use crate::bot::notifier::ThrottledBot;
use crate::bot::BotHandler;
use crate::db::entities::collection_jobs::ActiveCollectionJob;
use crate::db::repo::eh_download_queue::{
    EhQueueSnapshot, EhQueueStatusItem, BACKGROUND_STATUS_PENDING, BACKGROUND_STATUS_RUNNING,
    STATUS_CANCELED, STATUS_DONE, STATUS_DOWNLOADED, STATUS_DOWNLOADING, STATUS_FAILED,
    STATUS_PENDING, STATUS_PUBLISHING, STATUS_UPLOADED, STATUS_UPLOADING,
};
use crate::pixiv::PixivGallery;
use crate::scheduler::CollectionSource;
use teloxide::prelude::*;
use teloxide::types::{ChatId, ParseMode};
use teloxide::utils::html;
use tracing::error;

const QUEUE_MAX_VISIBLE_EH_ITEMS: usize = 20;
const QUEUE_MAX_VISIBLE_COLLECTION_ITEMS: usize = 20;
const QUEUE_MAX_TITLE_CHARS: usize = 80;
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
    /// 查看当前聊天的异步任务队列（EH 下载队列 + 集合导出任务）
    pub async fn handle_queue(&self, bot: ThrottledBot, chat_id: ChatId) -> ResponseResult<()> {
        let eh_snapshot = if self.eh_client.is_some() {
            match self.repo.get_eh_queue_snapshot(chat_id.0).await {
                Ok(snapshot) => Some(snapshot),
                Err(e) => {
                    error!(
                        "Failed to get EH queue status for chat {}: {:#}",
                        chat_id, e
                    );
                    bot.send_message(chat_id, "❌ 获取 E-Hentai 队列状态失败，请稍后重试")
                        .parse_mode(ParseMode::Html)
                        .await?;
                    return Ok(());
                }
            }
        } else {
            None
        };

        let collection_jobs = match self
            .repo
            .list_active_collection_jobs_by_chat(chat_id.0)
            .await
        {
            Ok(jobs) => jobs,
            Err(e) => {
                error!(
                    "Failed to list active collection jobs for chat {}: {:#}",
                    chat_id, e
                );
                bot.send_message(chat_id, "❌ 获取集合导出队列失败，请稍后重试")
                    .parse_mode(ParseMode::Html)
                    .await?;
                return Ok(());
            }
        };

        let message = format_queue_status(eh_snapshot.as_ref(), &collection_jobs);
        bot.send_message(chat_id, message)
            .parse_mode(ParseMode::Html)
            .await?;

        Ok(())
    }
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

fn format_eh_item(item: &EhQueueStatusItem) -> String {
    let title: String = item.title.chars().take(QUEUE_MAX_TITLE_CHARS).collect();
    let stage = eh_queue_stage(&item.status, item.background_download_status.as_deref());
    format!(
        "<code>GID {}</code> · {} · {stage}",
        item.gid,
        html::escape(&title)
    )
}

fn format_collection_source(raw: &str) -> String {
    match serde_json::from_str::<CollectionSource>(raw) {
        Ok(CollectionSource::Pixiv(PixivGallery::Collection(id))) => format!("Pixiv 合集 {id}"),
        Ok(CollectionSource::Pixiv(PixivGallery::Author(id))) => format!("Pixiv 画师 {id}"),
        Ok(CollectionSource::Pixiv(PixivGallery::Bookmarks(id))) => format!("Pixiv 收藏 {id}"),
        Ok(CollectionSource::Pixiv(PixivGallery::Tag(tag))) => format!("Pixiv 标签 {tag}"),
        Ok(CollectionSource::Pixiv(PixivGallery::Ranking { mode, date, limit })) => {
            format!("Pixiv 榜单 {mode} {date}（上限 {limit}）")
        }
        Ok(CollectionSource::Pixiv(PixivGallery::Pixivision { id, .. })) => {
            format!("pixivision #{id}")
        }
        Ok(CollectionSource::Pool { site, id }) => format!("Booru 图池 {site}#{id}"),
        Err(_) => "集合任务".to_string(),
    }
}

fn format_collection_job(job: &ActiveCollectionJob) -> String {
    let source = format_collection_source(&job.source);
    let outputs = job
        .effective_outputs()
        .iter()
        .map(|mode| mode.as_short_str())
        .collect::<Vec<_>>()
        .join("+");
    let stage = match job.status.as_str() {
        "queued" if job.next_retry_at.is_some() => "等待重试",
        "queued" => "排队中",
        "preparing" => "准备中",
        "publishing" => "发送中",
        "waiting" => "等待续取",
        other => other,
    };

    let mut meta = Vec::new();
    if job.delivered > 0 {
        meta.push(format!("已发 {} 张", job.delivered));
    }
    if job.retry_count > 0 {
        meta.push(format!("重试 {}", job.retry_count));
    }

    if meta.is_empty() {
        format!(
            "<code>#{}</code> {} [<code>{}</code>] · {}",
            job.id,
            html::escape(&source),
            html::escape(&outputs),
            html::escape(stage)
        )
    } else {
        format!(
            "<code>#{}</code> {} [<code>{}</code>] · {}（{}）",
            job.id,
            html::escape(&source),
            html::escape(&outputs),
            html::escape(stage),
            html::escape(&meta.join(" · "))
        )
    }
}

fn format_queue_status(
    eh_snapshot: Option<&EhQueueSnapshot>,
    collection_jobs: &[ActiveCollectionJob],
) -> String {
    let has_eh_content =
        eh_snapshot.is_some_and(|snap| !snap.active.is_empty() || snap.recent_terminal.is_some());
    if !has_eh_content && collection_jobs.is_empty() {
        return "📋 <b>任务队列</b>\n\n当前聊天没有进行中的任务。".to_string();
    }

    let max_eh = eh_snapshot
        .map(|s| s.active.len().min(QUEUE_MAX_VISIBLE_EH_ITEMS))
        .unwrap_or(0);
    let max_col = collection_jobs
        .len()
        .min(QUEUE_MAX_VISIBLE_COLLECTION_ITEMS);

    let mut visible_eh = max_eh;
    let mut visible_col = max_col;

    loop {
        let rendered = render_queue_status(eh_snapshot, collection_jobs, visible_eh, visible_col);
        if rendered.encode_utf16().count() <= TELEGRAM_MAX_MESSAGE_UTF16_UNITS {
            return rendered;
        }
        if visible_eh > 0 && visible_eh >= visible_col {
            visible_eh -= 1;
        } else if visible_col > 0 {
            visible_col -= 1;
        } else {
            return rendered;
        }
    }
}

fn render_queue_status(
    eh_snapshot: Option<&EhQueueSnapshot>,
    collection_jobs: &[ActiveCollectionJob],
    visible_eh: usize,
    visible_col: usize,
) -> String {
    let mut message = String::from("📋 <b>任务队列</b>");

    if let Some(snapshot) = eh_snapshot {
        message.push_str("\n\n<b>▎E-Hentai 下载队列</b>");
        if snapshot.active.is_empty() {
            message.push_str("\n当前没有活动中的 EH 任务");
        } else {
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
                    (count > 0).then(|| format!("{stage} <b>{count}</b>"))
                })
                .collect::<Vec<_>>()
                .join(" · ");
            message.push_str(&format!(
                "\n<blockquote>活动任务：<b>{}</b> · {stage_summary}</blockquote>",
                snapshot.active.len()
            ));
            for item in snapshot.active.iter().take(visible_eh) {
                message.push_str("\n• ");
                message.push_str(&format_eh_item(item));
            }
            let hidden = snapshot.active.len().saturating_sub(visible_eh);
            if hidden > 0 {
                message.push_str(&format!("\n另有 <b>{hidden}</b> 项未显示"));
            }
        }

        if let Some(item) = &snapshot.recent_terminal {
            message.push_str("\n最近记录：");
            message.push_str(&format_eh_item(item));
        }
    }

    if !collection_jobs.is_empty() {
        message.push_str(&format!(
            "\n\n<b>▎集合导出队列</b>（<b>{}</b>）",
            collection_jobs.len()
        ));
        for job in collection_jobs.iter().take(visible_col) {
            message.push_str("\n• ");
            message.push_str(&format_collection_job(job));
        }
        let hidden = collection_jobs.len().saturating_sub(visible_col);
        if hidden > 0 {
            message.push_str(&format!("\n另有 <b>{hidden}</b> 项未显示"));
        }
    }

    message
}
