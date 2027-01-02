use crate::bot::notifier::ThrottledBot;
use crate::bot::BotHandler;
use std::path::Path;
use teloxide::prelude::*;
use teloxide::types::ParseMode;
use teloxide::utils::html;

/// 计算目录的总大小（递归）
fn calculate_dir_size(path: &Path) -> u64 {
    if !path.exists() || !path.is_dir() {
        return 0;
    }

    let mut total_size = 0u64;

    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let entry_path = entry.path();
            if entry_path.is_file() {
                if let Ok(metadata) = entry.metadata() {
                    total_size += metadata.len();
                }
            } else if entry_path.is_dir() {
                total_size += calculate_dir_size(&entry_path);
            }
        }
    }

    total_size
}

/// 格式化文件大小为人类可读格式
fn format_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;

    if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.2} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.2} KB", bytes as f64 / KB as f64)
    } else {
        format!("{} B", bytes)
    }
}

impl BotHandler {
    // ------------------------------------------------------------------------
    // Help Command
    // ------------------------------------------------------------------------

    /// 按当前已启用渠道动态生成帮助（ParseMode::Html + `<blockquote expandable>`）
    pub async fn handle_help(&self, bot: ThrottledBot, chat_id: ChatId) -> ResponseResult<()> {
        let has_pixiv = self.pixiv_client.is_some();
        let booru_sites = self.booru_registry.site_names();
        let has_booru = !booru_sites.is_empty();
        let has_ehentai = self.eh_client.is_some();
        let has_telegraph = self.has_telegraph();

        let mut text = String::from("📚 <b>PixivBot 使用帮助</b>\n\n<b>命令速览</b>\n");

        if has_pixiv {
            text.push_str(
                "• Pixiv：<code>/sub</code> · <code>/subrank</code> · <code>/subtag</code>\n",
            );
        }
        if has_booru {
            text.push_str(
                "• Booru：<code>/bsub</code> · <code>/brank</code> · <code>/brand</code>\n",
            );
        }
        if has_ehentai {
            text.push_str("• E-Hentai：<code>/esub</code>\n");
        }
        text.push_str(
            "• 订阅管理：<code>/list</code> · <code>/edit</code> · <code>/unsub</code>\n",
        );
        if has_telegraph {
            text.push_str("• 下载与队列：<code>/download</code> · <code>/telegraph</code> · <code>/queue</code>\n");
        } else {
            text.push_str("• 下载与队列：<code>/download</code> · <code>/queue</code>\n");
        }
        text.push_str(
            "• 设置与状态：<code>/settings</code> · <code>/info</code> · <code>/cancel</code>\n",
        );
        text.push_str("• 管理员：<code>/enablechat</code> · <code>/disablechat</code> · <code>/setadmin</code> · <code>/unsetadmin</code>\n");

        if has_pixiv {
            text.push_str(
                "\n<blockquote expandable><b>▎Pixiv 订阅</b>\n\
                 • <code>/sub [ch=...] &lt;画师ID,...&gt; [+tag -tag] [single=...] [multi=...] [size=...]</code>\n\
                 • <code>/subrank [ch=...] &lt;mode&gt; [+tag -tag] [single=...] [multi=...] [size=...]</code>\n\
                   模式：day / week / month / day_male / day_female / week_original / week_rookie / day_manga / day_r18 / week_r18 / week_r18g / day_male_r18 / day_female_r18\n\
                 • <code>/subtag [ch=...] &lt;精确标签&gt; [v=3000] [b=500] [r=0.15] [p=10] [+tag -tag] [single=...] [multi=...] [size=...]</code>\n\
                   v=浏览下限 · b=收藏下限 · r=收藏率(0-1, 须配 v 或 b) · p=页数上限（全省略默认 v=3000 r=0.15）\n\
                 • 聊天内直接发送 Pixiv 作品/画师链接可立即推送或订阅\n\
                 示例：\n\
                 <code>/sub 123456,789012 +原神 -R-18 size=orig</code>\n\
                 <code>/subtag 原神 v=3000 r=0.15 p=10 -AI生成</code></blockquote>",
            );
        }

        if has_booru {
            let first_site = html::escape(&booru_sites[0]);
            let site_list = html::escape(&booru_sites.join(", "));
            text.push_str(&format!(
                "\n<blockquote expandable><b>▎Booru 订阅</b>（已配置：{site_list}）\n\
                 • <code>/bsub [ch=...] &lt;site:tags&gt; [o=score|fav|rand] [s=N] [f=N] [r=g,s,se,q,e] [+tag -tag] [single=...]</code>\n\
                 • <code>/brank [ch=...] &lt;site:day|week|month&gt; [s=N] [f=N] [r=...] [+tag -tag] [single=...]</code>\n\
                 • <code>/brand [ch=...] &lt;site:间隔&gt; [s=N] [f=N] [r=...] [+tag -tag] [single=...]</code>（间隔如 30m / 2h / 1d）\n\
                 • s=分数下限 · f=收藏下限 · r=分级 · 仅支持 single=（Gelbooru 不支持 f / o=fav / /brank）\n\
                 示例：\n\
                 <code>/bsub {first_site}:landscape s=50 r=s -sketch</code>\n\
                 <code>/brank {first_site}:day r=s</code>\n\
                 <code>/brand {first_site}:2h s=30</code></blockquote>"
            ));
        }

        if has_ehentai {
            let tg_hint = if has_telegraph {
                " multi=tg"
            } else {
                " multi=zip"
            };
            text.push_str(&format!(
                "\n<blockquote expandable><b>▎E-Hentai 订阅</b>\n\
                 • <code>/esub [ch=...] &lt;搜索词...&gt; [r=4.5|r&gt;4.5] [p&gt;=N] [p&lt;=N] [cat=...] [single=...] [multi=...]</code>\n\
                 • 保留原生搜索语法（如 <code>-male:yaoi</code>、<code>language:chinese</code>）\n\
                 • r=评分(2-5) · p&gt;=/p&lt;=页数范围 · cat=doujinshi,manga,artistcg,gamecg,western,nonh,imageset,cosplay,asianporn,misc\n\
                 示例：\n\
                 <code>/esub female:elf -male:yaoi r=4.5 p&gt;=20 cat=doujinshi{tg_hint}</code></blockquote>"
            ));
        }

        let multi_values = if has_telegraph {
            "album,file,zip,tg"
        } else {
            "album,file,zip"
        };
        let size_line = if has_pixiv {
            "\n• <code>size=orig|large|med|sq</code>（仅 Pixiv 预览清晰度）"
        } else {
            ""
        };
        text.push_str(&format!(
            "\n<blockquote expandable><b>▎统一管理与投递参数</b>\n\
             • <code>/list [ch=...] [pixiv|booru|eh|&lt;站点&gt;]</code> 查看并筛选订阅\n\
             • <code>/edit [ch=...] #&lt;id&gt; &lt;参数...&gt;</code> 增量修改（传入 <code>+tag</code>/<code>-tag</code> 会整体替换标签过滤）；用 <code>-</code> 清除条件或恢复默认（如 <code>r=-</code>、<code>p=-</code>、<code>tags=-</code>、<code>multi=-</code>）\n\
             • <code>/unsub [ch=...] #&lt;id&gt; [#&lt;id2&gt;...]</code> 按编号批量退订，或不带参数回复推送消息退订\n\
             • <code>ch=@channel</code> / <code>ch=-100...</code> 远程管理频道订阅\n\
             • <code>single=photo,file</code>（单图） · <code>multi={multi_values}</code>（多图，Booru 不支持）{size_line}\n\
             示例：\n\
             <code>/edit #12 single=photo,file</code> · <code>/unsub #12 #15</code></blockquote>"
        ));

        let tg_dl_line = if has_telegraph {
            "\n• <code>/telegraph &lt;链接|作品ID&gt; [limit=N]</code> 快捷生成 Telegraph 阅读页（等价于 <code>out=tg</code>）"
        } else {
            ""
        };
        let out_values = if has_telegraph {
            "file,photo,album,zip,tg"
        } else {
            "file,photo,album,zip"
        };
        text.push_str(&format!(
            "\n<blockquote expandable><b>▎按需下载、队列与管理</b>\n\
             • <code>/download &lt;链接|作品ID&gt; [out={out_values}] [limit=N]</code>（也支持回复含链接消息）\n\
               单图默认原图 <code>file</code>，多图/集合/画廊默认 <code>zip</code>；集合每组 50 张，Pixiv 日期榜支持 <code>limit=1..=100</code>{tg_dl_line}\n\
             • <code>/queue</code> 查看当前聊天进行中的下载与集合导出任务\n\
             • <code>/settings</code> 管理敏感内容模糊、群组免 @ 响应、敏感/排除标签（<code>/cancel</code> 取消输入）\n\
             • <code>/enablechat</code> / <code>/disablechat</code> 启用或禁用聊天（全局或当前群管理员）\n\
             • <code>/setadmin</code> / <code>/unsetadmin &lt;id|@用户名&gt;</code> 或回复消息管理全局管理员（仅 Owner）</blockquote>"
        ));

        bot.send_message(chat_id, text)
            .parse_mode(ParseMode::Html)
            .await?;
        Ok(())
    }

    // ------------------------------------------------------------------------
    // Info Command
    // ------------------------------------------------------------------------

    /// 显示 Bot 状态信息（ParseMode::Html）
    pub async fn handle_info(&self, bot: ThrottledBot, chat_id: ChatId) -> ResponseResult<()> {
        let admin_count = self.repo.count_admin_users().await.unwrap_or(0);
        let enabled_chat_count = self.repo.count_enabled_chats().await.unwrap_or(0);
        let subscription_count = self.repo.count_all_subscriptions().await.unwrap_or(0);
        let task_count = self.repo.count_all_tasks().await.unwrap_or(0);

        let cache_size = calculate_dir_size(Path::new(&self.cache_dir));
        let log_size = calculate_dir_size(Path::new(&self.log_dir));

        let mut channels = Vec::new();
        if self.pixiv_client.is_some() {
            channels.push("Pixiv".to_string());
        }
        if !self.booru_registry.is_empty() {
            channels.push(format!("Booru ({} 站)", self.booru_registry.len()));
        }
        if self.eh_client.is_some() {
            channels.push("E-Hentai".to_string());
        }
        if self.has_telegraph() {
            channels.push("Telegraph".to_string());
        }
        let channels_str = if channels.is_empty() {
            "无".to_string()
        } else {
            channels.join(" · ")
        };

        let mut message = format!(
            "📊 <b>PixivBot 运行状态</b>\n\n\
             <blockquote>🔌 已启用模块：{}\n\
             👥 管理员人数：<code>{}</code>\n\
             💬 已启用聊天：<code>{}</code>\n\
             📋 生效订阅数：<code>{}</code>\n\
             📝 调度任务数：<code>{}</code></blockquote>\n\n\
             💾 <b>磁盘占用</b>\n\
             • 缓存目录：<code>{}</code>\n\
             • 日志目录：<code>{}</code>",
            html::escape(&channels_str),
            admin_count,
            enabled_chat_count,
            subscription_count,
            task_count,
            format_size(cache_size),
            format_size(log_size)
        );

        if self.eh_client.is_some() {
            message.push_str("\n\n📥 <b>E-Hentai 流量统计</b>");
            for (hours, label) in [(24, "最近 24 小时"), (168, "最近 7 天")] {
                let downloaded = match self.repo.get_eh_downloaded_bytes_in_window(hours).await {
                    Ok(bytes) => format_size(bytes as u64),
                    Err(error) => {
                        tracing::error!("Failed to fetch EH downloaded bytes: {:#}", error);
                        "暂不可用".to_string()
                    }
                };
                let gp = match self.repo.get_eh_gp_cost_in_window(hours as u64).await {
                    Ok(cost) => cost.to_string(),
                    Err(error) => {
                        tracing::error!("Failed to fetch EH GP spend: {:#}", error);
                        "暂不可用".to_string()
                    }
                };
                message.push_str(&format!(
                    "\n• {label}：下载 <code>{}</code> · GP 消耗 <code>{}</code>",
                    html::escape(&downloaded),
                    html::escape(&gp)
                ));
            }
        }

        bot.send_message(chat_id, message)
            .parse_mode(ParseMode::Html)
            .await?;

        Ok(())
    }
}
