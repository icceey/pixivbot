use crate::bot::{notifier::ThrottledBot, BotHandler};
use crate::config::MultiDelivery;
use crate::db::repo::collection_jobs::ResumeResult;
use crate::scheduler::{get_chat_if_should_notify, CollectionSource};
use teloxide::prelude::*;
use tracing::error;

pub(crate) const COLLECTION_MORE_PREFIX: &str = "col:";

impl BotHandler {
    pub(super) async fn enqueue_collection_export(
        &self,
        bot: &ThrottledBot,
        chat_id: ChatId,
        user_id: UserId,
        source: CollectionSource,
        outputs: &[MultiDelivery],
    ) -> ResponseResult<()> {
        let result = async {
            let json = serde_json::to_string(&source)?;
            self.repo
                .enqueue_collection_job_with_outputs(chat_id.0, user_id.0 as i64, json, outputs)
                .await
        }
        .await;
        let text = match result {
            Ok(_) => {
                self.collection_wakeup.notify_one();
                match outputs {
                    [MultiDelivery::Telegraph] => {
                        "✅ 已加入集合导出队列（<b>Telegraph</b>，每组最多 50 张静态图），使用 <code>/queue</code> 查看进度"
                            .to_string()
                    }
                    [MultiDelivery::Zip] => {
                        "✅ 已加入集合导出队列（<b>ZIP</b>，每份最多 50 张静态图），使用 <code>/queue</code> 查看进度"
                            .to_string()
                    }
                    other => {
                        let labels: Vec<&str> = other
                            .iter()
                            .map(|mode| match mode {
                                MultiDelivery::Zip => "ZIP",
                                MultiDelivery::Telegraph => "Telegraph",
                                MultiDelivery::File => "原图文件",
                                MultiDelivery::Album => "相册",
                            })
                            .collect();
                        format!(
                            "✅ 已加入集合导出队列（<b>{}</b>，每组最多 50 张静态图），使用 <code>/queue</code> 查看进度",
                            labels.join(" + ")
                        )
                    }
                }
            }
            Err(e) => {
                error!("Failed to queue collection for chat {chat_id}: {e:#}");
                "❌ 暂时无法处理这个链接，请稍后重试".to_string()
            }
        };
        bot.send_message(chat_id, text)
            .parse_mode(teloxide::types::ParseMode::Html)
            .await?;
        Ok(())
    }

    pub(crate) async fn handle_collection_more(
        &self,
        bot: &ThrottledBot,
        q: &CallbackQuery,
    ) -> ResponseResult<()> {
        let payload = q
            .data
            .as_deref()
            .and_then(|s| s.strip_prefix(COLLECTION_MORE_PREFIX))
            .and_then(|s| s.split_once(':'))
            .and_then(|(id, batch)| Some((id.parse::<i64>().ok()?, batch.parse::<i64>().ok()?)));
        let result = async {
            if let (Some((id, batch)), Some(message)) = (payload, &q.message) {
                let chat_id = message.chat().id.0;
                if !q.from.is_bot
                    && get_chat_if_should_notify(&self.repo, chat_id)
                        .await?
                        .is_some()
                {
                    return self
                        .repo
                        .resume_collection_job(id, chat_id, q.from.id.0 as i64, batch)
                        .await;
                }
            }
            Ok(ResumeResult::Unavailable)
        }
        .await;
        let text = match result {
            Ok(ResumeResult::Queued) => {
                self.collection_wakeup.notify_one();
                "已收到，下一组图片准备好后会发在这里。"
            }
            Ok(ResumeResult::Publishing) => "请稍等片刻，再点击按钮获取下一组。",
            Ok(ResumeResult::Unavailable) => {
                "这个按钮现在不可用。请由发起人在原聊天中点击最新一组的按钮。"
            }
            Err(e) => {
                error!("Could not resume collection: {e:#}");
                "暂时无法获取下一组，请稍后再试。"
            }
        };
        bot.answer_callback_query(q.id.clone()).text(text).await?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "collection_export_tests.rs"]
mod tests;
