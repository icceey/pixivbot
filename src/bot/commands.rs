use teloxide::types::BotCommand;
use teloxide::utils::command::BotCommands;

/// Telegram Bot API caps `BotCommand.description` at 256 characters.
const MAX_BOT_COMMAND_DESC_CHARS: usize = 256;

#[derive(BotCommands, Clone, Debug)]
#[command(rename_rule = "lowercase", description = "支持的命令:")]
pub enum Command {
    #[command(description = "显示帮助信息")]
    Help,
    #[command(description = "查看 Bot 状态与统计")]
    Info,
    #[command(description = "订阅 Pixiv 画师")]
    Sub(String),
    #[command(description = "订阅 Pixiv 排行榜")]
    SubRank(String),
    #[command(description = "订阅 Pixiv 标签热榜")]
    SubTag(String),
    #[command(description = "订阅 Booru 标签或排序流")]
    BSub(String),
    #[command(description = "订阅 Booru 热门榜")]
    BRank(String),
    #[command(description = "订阅 Booru 定时随机推送")]
    BRand(String),
    #[command(description = "订阅 E-Hentai 搜索")]
    ESub(String),
    #[command(description = "查看订阅列表")]
    List(String),
    #[command(description = "增量编辑已有订阅")]
    Edit(String),
    #[command(description = "退订订阅或回复推送消息退订")]
    Unsub(String),
    #[command(description = "按需下载作品、集合或画廊")]
    Download(String),
    #[command(description = "生成 Telegraph 阅读链接")]
    Telegraph(String),
    #[command(description = "查看当前聊天的下载与导出队列")]
    Queue,
    #[command(description = "显示和管理聊天设置")]
    Settings,
    #[command(description = "取消当前设置操作")]
    Cancel,
    #[command(description = "[Admin/当前群管理员] 启用聊天")]
    EnableChat(String),
    #[command(description = "[Admin/当前群管理员] 禁用聊天")]
    DisableChat(String),
    #[command(description = "[仅Owner] 设置用户为管理员")]
    SetAdmin(String),
    #[command(description = "[仅Owner] 移除用户管理员角色")]
    UnsetAdmin(String),
}

fn format_booru_cmd_desc(base: &str, sites: &[String]) -> String {
    if sites.is_empty() {
        return base.to_string();
    }
    let full = format!("{base} (站点: {})", sites.join(", "));
    if full.encode_utf16().count() <= MAX_BOT_COMMAND_DESC_CHARS {
        return full;
    }

    let prefix = format!("{base} (站点: ");
    let suffix = "…)";
    let max_body = MAX_BOT_COMMAND_DESC_CHARS
        .saturating_sub(prefix.encode_utf16().count() + suffix.encode_utf16().count());
    let joined = sites.join(", ");
    let mut units = 0;
    let body: String = joined
        .chars()
        .take_while(|ch| {
            units += ch.len_utf16();
            units <= max_body
        })
        .collect();
    let trimmed = body.trim_end_matches(|c: char| c == ',' || c.is_whitespace());
    format!("{prefix}{trimmed}{suffix}")
}

impl Command {
    /// 获取普通用户可见的命令列表
    pub fn user_commands(
        has_pixiv: bool,
        booru_sites: &[String],
        has_ehentai: bool,
        has_telegraph: bool,
    ) -> Vec<BotCommand> {
        let mut commands = Vec::new();
        if has_pixiv {
            commands.extend([
                BotCommand::new("sub", "订阅 Pixiv 画师 - /sub <id,...> [+tag -tag]"),
                BotCommand::new("subrank", "订阅 Pixiv 排行榜 - /subrank <mode> [+tag -tag]"),
                BotCommand::new(
                    "subtag",
                    "订阅 Pixiv 标签热榜 - /subtag <标签> [v=N] [b=N] [r=0.15] [p=N]",
                ),
            ]);
        }

        if !booru_sites.is_empty() {
            commands.extend([
                BotCommand::new("bsub", format_booru_cmd_desc("订阅Booru标签", booru_sites)),
                BotCommand::new(
                    "brank",
                    format_booru_cmd_desc("订阅Booru热门榜", booru_sites),
                ),
                BotCommand::new(
                    "brand",
                    format_booru_cmd_desc("订阅Booru随机推送", booru_sites),
                ),
            ]);
        }

        if has_ehentai {
            commands.push(BotCommand::new(
                "esub",
                "订阅 E-Hentai 搜索 - /esub <搜索词> [r=4.5] [p>=N] [cat=...]",
            ));
        }

        commands.extend([
            BotCommand::new("list", "查看订阅列表 - /list [pixiv|booru|eh|<站点>]"),
            BotCommand::new("edit", "增量编辑订阅 - /edit #<id> <参数...>"),
            BotCommand::new("unsub", "退订 - /unsub <#id...> 或回复推送消息"),
            BotCommand::new(
                "download",
                "按需下载 - /download <链接|作品ID> [out=...] [limit=N]",
            ),
        ]);

        if has_telegraph {
            commands.push(BotCommand::new(
                "telegraph",
                "生成 Telegraph 阅读页 - /telegraph <链接|作品ID> [limit=N]",
            ));
        }

        commands.extend([
            BotCommand::new("queue", "查看当前聊天的下载与导出队列"),
            BotCommand::new("settings", "显示和管理聊天设置"),
            BotCommand::new("info", "查看 Bot 状态与统计"),
            BotCommand::new("help", "显示帮助与参数说明"),
        ]);

        commands
    }

    /// 获取管理员可见的命令列表（包含普通命令 + 管理员命令）
    pub fn admin_commands(
        has_pixiv: bool,
        booru_sites: &[String],
        has_ehentai: bool,
        has_telegraph: bool,
    ) -> Vec<BotCommand> {
        let mut cmds = Self::user_commands(has_pixiv, booru_sites, has_ehentai, has_telegraph);
        cmds.extend([
            BotCommand::new(
                "enablechat",
                "[Admin/群管理员] 启用聊天 - /enablechat [chat_id]",
            ),
            BotCommand::new(
                "disablechat",
                "[Admin/群管理员] 禁用聊天 - /disablechat [chat_id]",
            ),
        ]);
        cmds
    }

    /// 获取 Owner 可见的完整命令列表（包含所有命令）
    pub fn owner_commands(
        has_pixiv: bool,
        booru_sites: &[String],
        has_ehentai: bool,
        has_telegraph: bool,
    ) -> Vec<BotCommand> {
        let mut cmds = Self::admin_commands(has_pixiv, booru_sites, has_ehentai, has_telegraph);
        cmds.extend([
            BotCommand::new(
                "setadmin",
                "[Owner] 设置管理员 - /setadmin <user_id|@username> 或回复消息",
            ),
            BotCommand::new(
                "unsetadmin",
                "[Owner] 移除管理员 - /unsetadmin <user_id|@username> 或回复消息",
            ),
        ]);
        cmds
    }
}
