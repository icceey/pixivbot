pub mod commands;
mod handler;
mod handlers;
pub mod link_handler;
pub mod middleware;
pub mod notifier;
mod permissions;
pub mod state;

use crate::db::repo::Repo;
use crate::db::types::UserRole;
use crate::utils::channel::{BotChannelExt, ChannelIdentifier};
use anyhow::Result;
use handlers::{
    handle_settings_callback, handle_settings_cancel, handle_settings_input,
    parse_list_callback_data, ListPaginationAction, BOORU_DOWNLOAD_CALLBACK_PREFIX,
    DOWNLOAD_CALLBACK_PREFIX, LIST_CALLBACK_PREFIX, SETTINGS_CALLBACK_PREFIX,
};
use notifier::ThrottledBot;
use state::SettingsStorage;
use std::sync::Arc;
use teloxide::dispatching::{Dispatcher, DpHandlerDescription, UpdateFilterExt};
use teloxide::dptree::{self, Handler};
use teloxide::prelude::*;
use teloxide::types::BotCommandScope;
use tracing::{error, info, warn};

pub use commands::Command;
pub use handler::{BotHandler, BotHandlerConfig};
pub(crate) use handlers::{sanitize_filename, COLLECTION_MORE_PREFIX};
pub use middleware::UserChatContext;

/// Handler 返回类型
type HandlerResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

pub async fn run(
    bot: ThrottledBot,
    handler: BotHandler,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    info!("Starting Telegram Bot...");

    info!(
        "Bot mode: {} (new chats will be {} by default)",
        if handler.is_public_mode {
            "Public"
        } else {
            "Private"
        },
        if handler.is_public_mode {
            "enabled"
        } else {
            "disabled"
        }
    );

    info!(
        "Require mention in group: {}",
        handler.require_mention_in_group
    );

    let repo = handler.repo.clone();
    let notifier = handler.notifier.clone();

    info!("✅ Bot initialized, starting command handler");

    // Initialize settings dialogue storage
    let settings_storage = SettingsStorage::default();

    // 设置命令可见性
    setup_commands(&bot, &handler).await;
    if *shutdown.borrow() {
        return Ok(());
    }

    // 构建 handler 树
    let handler_tree = build_handler_tree();

    let mut dispatcher = Dispatcher::builder(bot, handler_tree)
        .dependencies(dptree::deps![handler, repo, notifier, settings_storage])
        .default_handler(|_| async {})
        .build();
    let shutdown_token = dispatcher.shutdown_token();
    let shutdown_watcher = tokio::spawn(async move {
        crate::scheduler::wait_for_shutdown(&mut shutdown).await;
        while shutdown_token.shutdown().is_err() {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    });

    dispatcher.dispatch().await;
    shutdown_watcher.abort();

    Ok(())
}

/// 构建消息处理树
fn build_handler_tree(
) -> teloxide::dispatching::UpdateHandler<Box<dyn std::error::Error + Send + Sync + 'static>> {
    // 管理员启用/禁用聊天命令 - 只检查用户权限，不检查聊天是否启用
    // 这允许管理员在禁用的聊天中使用 /enablechat 命令
    // 权限在操作入口按目标聊天实时检查，不能将群管理员提升为全局角色。
    // 注意：admin_chat_control_handler 不使用 filter_mention_requirement，因为管理员命令总是需要能够执行
    let admin_chat_control_handler = Message::filter_text()
        .chain(middleware::filter_hybrid_command::<Command, HandlerResult>())
        .filter(|cmd: Command| matches!(cmd, Command::EnableChat(_) | Command::DisableChat(_)))
        .chain(middleware::filter_user_chat())
        .endpoint(handle_command);

    // Active-dialogue cancellation/reopening must work even when a group
    // requires @bot, and must never fall through into tag input.
    let settings_control_handler = Message::filter_text()
        .chain(middleware::filter_hybrid_command::<Command, HandlerResult>())
        .filter(|cmd: Command| matches!(cmd, Command::Cancel | Command::Settings))
        .filter_async(|msg: Message, storage: SettingsStorage| async move {
            has_active_settings_state(&msg, &storage, false).await
        })
        .chain(middleware::filter_user_chat())
        .branch(
            dptree::filter(|cmd: Command| matches!(cmd, Command::Cancel)).endpoint(handle_command),
        )
        .chain(middleware::filter_chat_accessible())
        .endpoint(handle_command);

    let command_handler = Message::filter_text()
        .chain(middleware::filter_hybrid_command::<Command, HandlerResult>())
        .chain(middleware::filter_user_chat())
        .chain(middleware::filter_mention_requirement::<
            Command,
            HandlerResult,
        >())
        .chain(middleware::filter_chat_accessible())
        .endpoint(handle_command);

    let message_handler = Message::filter_text()
        .filter(|msg: Message, text: String| {
            msg.chat.is_private() || !link_handler::parse_pixiv_links(&text).is_empty()
        })
        .chain(middleware::filter_user_chat())
        .chain(middleware::filter_message_mention_requirement::<
            HandlerResult,
        >())
        .chain(middleware::filter_chat_accessible())
        .endpoint(handle_message);

    // Chat migration handler - handles group to supergroup upgrades
    let migration_handler = dptree::filter(|msg: Message| {
        // Only process migration messages
        msg.migrate_to_chat_id().is_some() || msg.migrate_from_chat_id().is_some()
    })
    .endpoint(handle_chat_migration);

    // Dialogue state handler for settings input - intercepts text messages from users
    // in a waiting state, checking storage before touching SQLite.
    let settings_dialogue_handler = Message::filter_text()
        .chain(filter_in_settings_dialogue())
        .chain(middleware::filter_user_chat())
        .chain(middleware::filter_chat_accessible())
        .endpoint(handle_settings_dialogue);

    dptree::entry().branch(build_callback_handlers()).branch(
        Update::filter_message()
            .branch(migration_handler)
            .branch(admin_chat_control_handler)
            .branch(settings_control_handler)
            .branch(command_handler)
            .branch(settings_dialogue_handler)
            .branch(message_handler),
    )
}

fn build_callback_handlers(
) -> teloxide::dispatching::UpdateHandler<Box<dyn std::error::Error + Send + Sync + 'static>> {
    let callback_handler = Update::filter_callback_query()
        .filter_map(|q: CallbackQuery| {
            q.data
                .as_ref()
                .filter(|data| data.starts_with(LIST_CALLBACK_PREFIX))
                .cloned()
        })
        .endpoint(handle_list_callback);

    let download_callback_handler = Update::filter_callback_query()
        .filter_map(|q: CallbackQuery| {
            q.data
                .as_ref()
                .filter(|data| data.starts_with(DOWNLOAD_CALLBACK_PREFIX))
                .cloned()
        })
        .endpoint(handle_download_callback);

    let booru_download_callback_handler = Update::filter_callback_query()
        .filter_map(|q: CallbackQuery| {
            q.data
                .as_ref()
                .filter(|data| data.starts_with(BOORU_DOWNLOAD_CALLBACK_PREFIX))
                .cloned()
        })
        .endpoint(handle_booru_download_callback);

    let collection_callback = Update::filter_callback_query()
        .filter(|q: CallbackQuery| {
            q.data
                .as_deref()
                .is_some_and(|data| data.starts_with(handlers::COLLECTION_MORE_PREFIX))
        })
        .endpoint(
            |bot: ThrottledBot, q: CallbackQuery, handler: BotHandler| async move {
                handler.handle_collection_more(&bot, &q).await?;
                Ok(())
            },
        );

    let settings_callback_handler = Update::filter_callback_query()
        .filter_map(|q: CallbackQuery| {
            q.data
                .as_ref()
                .filter(|data| data.starts_with(SETTINGS_CALLBACK_PREFIX))
                .cloned()
        })
        .endpoint(wrap_settings_callback);

    dptree::entry()
        .branch(callback_handler)
        .branch(download_callback_handler)
        .branch(booru_download_callback_handler)
        .branch(collection_callback)
        .branch(settings_callback_handler)
}

/// 处理命令
async fn handle_command(
    bot: ThrottledBot,
    msg: Message,
    cmd: Command,
    handler: BotHandler,
    ctx: UserChatContext,
    storage: SettingsStorage,
) -> HandlerResult {
    if matches!(cmd, Command::Cancel) {
        return handle_settings_cancel(bot, msg, storage).await.map(|_| ());
    }
    if matches!(cmd, Command::Settings) {
        if let Some(user) = permissions::message_actor(&msg) {
            storage.write().await.remove(&(msg.chat.id, user.id));
        }
    }
    handler.handle_command(bot, msg, cmd, ctx).await?;
    Ok(())
}

/// 处理普通消息（检查 Pixiv 链接）
async fn handle_message(
    bot: ThrottledBot,
    msg: Message,
    handler: BotHandler,
    text: String,
    ctx: UserChatContext,
) -> HandlerResult {
    handler.handle_message(bot, msg, &text, ctx).await?;
    Ok(())
}

async fn has_active_settings_state(
    msg: &Message,
    storage: &SettingsStorage,
    waiting_for_tags_only: bool,
) -> bool {
    let Some(user) = permissions::message_actor(msg) else {
        return false;
    };
    let key = (msg.chat.id, user.id);
    let matches_phase = |state: &state::SettingsState| {
        !waiting_for_tags_only || matches!(state.phase, state::SettingsPhase::WaitingForTags { .. })
    };
    {
        let states = storage.read().await;
        match states.get(&key) {
            None => return false,
            Some(state) if !state.is_expired() => return matches_phase(state),
            Some(_) => {}
        }
    }
    let mut states = storage.write().await;
    if states.get(&key).is_some_and(|state| state.is_expired()) {
        states.remove(&key);
    }
    states.get(&key).is_some_and(matches_phase)
}

/// Only the input stage intercepts text; expiry is checked again at submission.
fn filter_in_settings_dialogue<Output>() -> Handler<'static, Output, DpHandlerDescription>
where
    Output: Send + Sync + 'static,
{
    dptree::filter_async(|msg: Message, storage: SettingsStorage| async move {
        has_active_settings_state(&msg, &storage, true).await
    })
}

/// Handle settings dialogue state (intercepts messages from users in waiting state)
/// This handler is only called when the user has an active settings dialogue state,
/// as verified by the filter_in_settings_dialogue filter.
async fn handle_settings_dialogue(
    bot: ThrottledBot,
    msg: Message,
    handler: BotHandler,
    storage: SettingsStorage,
    _ctx: UserChatContext,
    update: Update,
) -> HandlerResult {
    handle_settings_input(bot, msg, handler, storage, update.id.0)
        .await
        .map(|_| ())
}

async fn answer_callback_alert(
    bot: &ThrottledBot,
    query_id: teloxide::types::CallbackQueryId,
    text: &str,
) {
    if let Err(e) = bot
        .answer_callback_query(query_id)
        .text(text)
        .show_alert(true)
        .await
    {
        warn!("Failed to answer callback query with alert: {:#}", e);
    }
}

/// Verify that a callback originates from a human user in an accessible chat
/// (enabled chat, or a private chat belonging to a global Admin/Owner),
/// answering denials with an alert (or silent ack for bots).
async fn authorize_callback_chat_or_alert(
    bot: &ThrottledBot,
    q: &CallbackQuery,
    repo: &Repo,
    kind: &str,
    disabled_msg: &str,
    unavailable_msg: &str,
) -> Option<(ChatId, teloxide::types::MessageId)> {
    if q.from.is_bot {
        warn!("Bot {} attempted {kind} callback", q.from.id);
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return None;
    }
    let Some(msg) = &q.message else {
        warn!(
            "Chat unavailable for {kind} callback from user {}",
            q.from.id
        );
        answer_callback_alert(bot, q.id.clone(), unavailable_msg).await;
        return None;
    };
    let chat_id = msg.chat().id;
    let message_id = msg.id();
    let chat = match repo.get_chat(chat_id.0).await {
        Ok(Some(chat)) => chat,
        Ok(None) => {
            warn!(
                "Chat unavailable for {kind} callback from user {}",
                q.from.id
            );
            answer_callback_alert(bot, q.id.clone(), unavailable_msg).await;
            return None;
        }
        Err(e) => {
            error!(
                "Failed to get chat {} for callback authorization: {:#}",
                chat_id, e
            );
            answer_callback_alert(bot, q.id.clone(), unavailable_msg).await;
            return None;
        }
    };
    if chat.enabled {
        return Some((chat_id, message_id));
    }
    if chat_id.is_user() && q.from.id.0 as i64 == chat_id.0 {
        match repo.get_user(q.from.id.0 as i64).await {
            Ok(Some(user)) if user.role.is_admin() => return Some((chat_id, message_id)),
            Ok(_) => {}
            Err(e) => {
                error!(
                    "Failed to check user {} role for callback authorization: {:#}",
                    q.from.id, e
                );
                answer_callback_alert(bot, q.id.clone(), unavailable_msg).await;
                return None;
            }
        }
    }
    warn!("User {} attempted {kind} in disabled chat", q.from.id);
    answer_callback_alert(bot, q.id.clone(), disabled_msg).await;
    None
}

/// 处理列表分页回调
async fn handle_list_callback(
    bot: ThrottledBot,
    q: CallbackQuery,
    callback_data: String,
    handler: BotHandler,
) -> HandlerResult {
    let action = match parse_list_callback_data(&callback_data) {
        Some(action) => action,
        None => {
            warn!("Invalid list callback data: {}", callback_data);
            let _ = bot.answer_callback_query(q.id).await;
            return Ok(());
        }
    };

    let ListPaginationAction::Page {
        page,
        target_chat_id,
        is_channel,
        filter,
    } = action
    else {
        let _ = bot.answer_callback_query(q.id).await;
        return Ok(());
    };

    let Some((chat_id, message_id)) = authorize_callback_chat_or_alert(
        &bot,
        &q,
        &handler.repo,
        "list",
        "❌ 此聊天未启用，无法查看订阅列表",
        "❌ 无法处理列表翻页请求",
    )
    .await
    else {
        return Ok(());
    };
    let target_chat_id = target_chat_id.unwrap_or(chat_id);

    if !is_channel {
        if target_chat_id != chat_id {
            warn!(
                "User {} attempted cross-chat list callback from {} to {}",
                q.from.id, chat_id, target_chat_id
            );
            answer_callback_alert(&bot, q.id, "❌ 无权查看其他聊天的订阅列表").await;
            return Ok(());
        }
    } else {
        let channel_chat = match handler.repo.get_chat(target_chat_id.0).await {
            Ok(Some(chat)) if chat.r#type == "channel" => chat,
            Ok(_) => {
                warn!(
                    "Channel {} not found or not a channel for list callback from user {}",
                    target_chat_id, q.from.id
                );
                answer_callback_alert(&bot, q.id, "❌ 该频道不可访问").await;
                return Ok(());
            }
            Err(e) => {
                error!(
                    "Failed to load channel {} for list callback: {:#}",
                    target_chat_id, e
                );
                answer_callback_alert(&bot, q.id, "❌ 无法处理列表翻页请求").await;
                return Ok(());
            }
        };

        if !channel_chat.enabled {
            let is_global_admin = match handler.repo.get_user(q.from.id.0 as i64).await {
                Ok(Some(user)) => user.role.is_admin(),
                Ok(None) => false,
                Err(e) => {
                    error!(
                        "Failed to check global role for user {} in list callback: {:#}",
                        q.from.id, e
                    );
                    answer_callback_alert(&bot, q.id, "❌ 无法处理列表翻页请求").await;
                    return Ok(());
                }
            };
            if !is_global_admin {
                warn!(
                    "User {} attempted list callback for disabled channel {}",
                    q.from.id, target_chat_id
                );
                answer_callback_alert(&bot, q.id, "❌ 该频道未启用，无法查看订阅列表").await;
                return Ok(());
            }
        }

        match bot
            .is_user_channel_admin(&ChannelIdentifier::Id(target_chat_id), q.from.id)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                warn!(
                    "User {} is not an admin of channel {} for list callback",
                    q.from.id, target_chat_id
                );
                answer_callback_alert(&bot, q.id, "❌ 只有频道管理员可以查看该频道订阅").await;
                return Ok(());
            }
            Err(e) => {
                warn!(
                    "Failed to verify channel {} admin for user {}: {}",
                    target_chat_id, q.from.id, e
                );
                answer_callback_alert(&bot, q.id, "❌ 无法验证频道管理员权限").await;
                return Ok(());
            }
        }
    }

    if let Err(e) = bot.answer_callback_query(q.id).await {
        warn!("Failed to answer callback query: {:#}", e);
    }

    handler
        .send_subscription_list(
            bot,
            chat_id,
            target_chat_id,
            page,
            Some(message_id),
            is_channel,
            &filter,
        )
        .await?;

    Ok(())
}

/// Authorize a download button callback, answering denials with an alert and
/// authorized clicks with a cached ack before returning the target chat ID.
async fn authorize_download_callback(
    bot: &ThrottledBot,
    q: &CallbackQuery,
    repo: &Repo,
    kind: &str,
) -> Option<ChatId> {
    let (chat_id, _) = authorize_callback_chat_or_alert(
        bot,
        q,
        repo,
        kind,
        "❌ 此聊天未启用，无法使用下载功能",
        "❌ 无法处理下载请求",
    )
    .await?;

    // Use cache_time so Telegram can reuse this answer on rapid repeated clicks.
    if let Err(e) = bot.answer_callback_query(q.id.clone()).cache_time(10).await {
        warn!("Failed to answer callback query: {:#}", e);
    }
    Some(chat_id)
}

/// 处理下载按钮回调
async fn handle_download_callback(
    bot: ThrottledBot,
    q: CallbackQuery,
    callback_data: String,
    handler: BotHandler,
    repo: Arc<Repo>,
) -> HandlerResult {
    let Some(illust_id_str) = callback_data.strip_prefix(DOWNLOAD_CALLBACK_PREFIX) else {
        warn!("Callback data missing expected prefix: {}", callback_data);
        let _ = bot.answer_callback_query(q.id).await;
        return Ok(());
    };

    let illust_id: u64 = match illust_id_str.parse() {
        Ok(id) => id,
        Err(_) => {
            warn!("Invalid illust_id in callback data: {}", illust_id_str);
            let _ = bot.answer_callback_query(q.id).await;
            return Ok(());
        }
    };

    let Some(chat_id) = authorize_download_callback(&bot, &q, &repo, "download").await else {
        return Ok(());
    };

    info!(
        "Download button clicked: illust_id={} chat_id={} user={:?}",
        illust_id, chat_id, q.from.id
    );

    if let Err(e) = handler
        .handle_download_callback(bot.clone(), chat_id, illust_id)
        .await
    {
        error!(
            "Failed to handle download callback for illust {} in chat {}: {:#}",
            illust_id, chat_id, e
        );
        if let Err(send_err) = bot.send_message(chat_id, "❌ 下载失败，请稍后重试").await
        {
            error!(
                "Failed to send download error message to chat {}: {:#}",
                chat_id, send_err
            );
        }
    }

    Ok(())
}

async fn handle_booru_download_callback(
    bot: ThrottledBot,
    q: CallbackQuery,
    callback_data: String,
    handler: BotHandler,
    repo: Arc<Repo>,
) -> HandlerResult {
    let Some(payload) = callback_data.strip_prefix(BOORU_DOWNLOAD_CALLBACK_PREFIX) else {
        warn!("Callback data missing expected prefix: {}", callback_data);
        let _ = bot.answer_callback_query(q.id).await;
        return Ok(());
    };

    let Some((site_name, post_id_str)) = payload.rsplit_once(':') else {
        warn!("Invalid booru download callback payload: {}", payload);
        let _ = bot.answer_callback_query(q.id).await;
        return Ok(());
    };

    let post_id: u64 = match post_id_str.parse() {
        Ok(id) => id,
        Err(_) => {
            warn!("Invalid post_id in booru callback data: {}", post_id_str);
            let _ = bot.answer_callback_query(q.id).await;
            return Ok(());
        }
    };

    let Some(chat_id) = authorize_download_callback(&bot, &q, &repo, "booru download").await else {
        return Ok(());
    };

    info!(
        "Booru download button clicked: site={} post_id={} chat_id={} user={:?}",
        site_name, post_id, chat_id, q.from.id
    );

    if let Err(e) = handler
        .handle_booru_download_callback(bot.clone(), chat_id, site_name.to_string(), post_id)
        .await
    {
        error!(
            "Failed to handle booru download callback for site={} post={} in chat {}: {:#}",
            site_name, post_id, chat_id, e
        );
        if let Err(send_err) = bot.send_message(chat_id, "❌ 下载失败，请稍后重试").await
        {
            error!(
                "Failed to send download error message to chat {}: {:#}",
                chat_id, send_err
            );
        }
    }

    Ok(())
}

/// Wrapper for settings callback handler
async fn wrap_settings_callback(
    bot: ThrottledBot,
    q: CallbackQuery,
    callback_data: String,
    handler: BotHandler,
    storage: SettingsStorage,
    update: Update,
) -> HandlerResult {
    handle_settings_callback(bot, q, callback_data, handler, storage, update.id.0).await
}

/// 处理聊天迁移（普通群组升级为超级群组）
async fn handle_chat_migration(msg: Message, repo: Arc<Repo>) -> HandlerResult {
    let chat_id = msg.chat.id;

    // Handle migrate_to_chat_id (old group → new supergroup)
    if let Some(new_chat_id) = msg.migrate_to_chat_id() {
        info!(
            "Chat migration detected: old chat {} → new supergroup {}",
            chat_id, new_chat_id
        );

        // Migrate all data from old chat_id to new chat_id
        if let Err(e) = repo.migrate_chat(chat_id.0, new_chat_id.0).await {
            error!(
                "Failed to migrate chat {} to {}: {:#}",
                chat_id, new_chat_id, e
            );
        } else {
            info!(
                "✅ Successfully migrated chat data from {} to {}",
                chat_id, new_chat_id
            );
        }
    }

    // Handle migrate_from_chat_id (new supergroup ← old group)
    if let Some(old_chat_id) = msg.migrate_from_chat_id() {
        info!(
            "Supergroup {} created from old chat {}",
            chat_id, old_chat_id
        );
        // This is the notification from the new supergroup side
        // The actual migration is already handled by migrate_to_chat_id
        // We just log it for debugging purposes
    }

    Ok(())
}

/// Sync chat-scoped command menu for a single user after role changes or at startup.
///
/// - `Owner` / `Admin`: applies role-specific commands to `BotCommandScope::Chat { chat_id }`.
/// - `User`: deletes the chat-scoped override so the user falls back to `Default`.
///
/// Logs `warn!` on Telegram API failure without failing the caller.
pub(crate) async fn sync_user_commands(
    bot: &ThrottledBot,
    handler: &BotHandler,
    user_id: i64,
    role: UserRole,
) {
    let has_pixiv = handler.pixiv_client.is_some();
    let booru_sites = handler.booru_registry.site_names();
    let has_ehentai = handler.eh_client.is_some();
    let has_telegraph = handler.has_telegraph();
    let scope = BotCommandScope::Chat {
        chat_id: teloxide::types::Recipient::Id(ChatId(user_id)),
    };

    match role {
        UserRole::Owner => {
            let commands =
                Command::owner_commands(has_pixiv, &booru_sites, has_ehentai, has_telegraph);
            if let Err(e) = bot.set_my_commands(commands).scope(scope).await {
                warn!("Failed to set commands for Owner {}: {:#}", user_id, e);
            } else {
                info!("✅ Set Owner commands for user_id: {}", user_id);
            }
        }
        UserRole::Admin => {
            let commands =
                Command::admin_commands(has_pixiv, &booru_sites, has_ehentai, has_telegraph);
            if let Err(e) = bot.set_my_commands(commands).scope(scope).await {
                warn!("Failed to set commands for Admin {}: {:#}", user_id, e);
            } else {
                info!("✅ Set Admin commands for user_id: {}", user_id);
            }
        }
        UserRole::User => {
            if let Err(e) = bot.delete_my_commands().scope(scope).await {
                warn!(
                    "Failed to delete chat-scoped commands for user {}: {:#}",
                    user_id, e
                );
            } else {
                info!("✅ Reset commands to default for user_id: {}", user_id);
            }
        }
    }
}

/// 设置命令可见性
/// - 普通用户看到基础命令
/// - 群管理员在群内、数据库中的 Admin 在私聊看到管理员命令
/// - 数据库中的 Owner 用户看到所有命令
async fn setup_commands(bot: &ThrottledBot, handler: &BotHandler) {
    let has_pixiv = handler.pixiv_client.is_some();
    let booru_sites = handler.booru_registry.site_names();
    let has_ehentai = handler.eh_client.is_some();
    let has_telegraph = handler.has_telegraph();

    // 1. 设置默认命令（所有用户都能看到的基础命令）
    if let Err(e) = bot
        .set_my_commands(Command::user_commands(
            has_pixiv,
            &booru_sites,
            has_ehentai,
            has_telegraph,
        ))
        .scope(BotCommandScope::Default)
        .await
    {
        tracing::warn!("Failed to set default commands: {:#}", e);
    } else {
        info!("✅ Set default commands for all users");
    }

    if let Err(e) = bot
        .set_my_commands(Command::admin_commands(
            has_pixiv,
            &booru_sites,
            has_ehentai,
            has_telegraph,
        ))
        .scope(BotCommandScope::AllChatAdministrators)
        .await
    {
        tracing::warn!("Failed to set group administrator commands: {:#}", e);
    }

    // 2. 从数据库获取所有管理员用户，为他们设置对应的命令可见性
    match handler.repo.get_admin_users().await {
        Ok(admin_users) => {
            for user in admin_users {
                if matches!(user.role, UserRole::User) {
                    continue;
                }
                sync_user_commands(bot, handler, user.id, user.role).await;
            }
        }
        Err(e) => {
            tracing::warn!("Failed to get admin users from database: {:#}", e);
        }
    }
}
