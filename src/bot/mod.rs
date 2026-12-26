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

    let has_booru = !handler.booru_registry.is_empty();
    let has_ehentai = handler.eh_client.is_some();
    let has_telegraph = handler.has_telegraph;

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
    setup_commands(&bot, &repo, has_booru, has_ehentai, has_telegraph).await;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallbackChatAuthError {
    Bot,
    Disabled,
    Unavailable,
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
/// (enabled chat, or a private chat belonging to a global Admin/Owner).
async fn authorize_callback_chat(
    q: &CallbackQuery,
    repo: &Repo,
) -> Result<(ChatId, teloxide::types::MessageId), CallbackChatAuthError> {
    if q.from.is_bot {
        return Err(CallbackChatAuthError::Bot);
    }
    let Some(msg) = &q.message else {
        return Err(CallbackChatAuthError::Unavailable);
    };
    let chat_id = msg.chat().id;
    let message_id = msg.id();
    let chat = match repo.get_chat(chat_id.0).await {
        Ok(Some(chat)) => chat,
        Ok(None) => return Err(CallbackChatAuthError::Unavailable),
        Err(e) => {
            error!(
                "Failed to get chat {} for callback authorization: {:#}",
                chat_id, e
            );
            return Err(CallbackChatAuthError::Unavailable);
        }
    };
    if chat.enabled {
        return Ok((chat_id, message_id));
    }
    if chat_id.is_user() && q.from.id.0 as i64 == chat_id.0 {
        match repo.get_user(q.from.id.0 as i64).await {
            Ok(Some(user)) if user.role.is_admin() => return Ok((chat_id, message_id)),
            Ok(_) => {}
            Err(e) => {
                error!(
                    "Failed to check user {} role for callback authorization: {:#}",
                    q.from.id, e
                );
                return Err(CallbackChatAuthError::Unavailable);
            }
        }
    }
    Err(CallbackChatAuthError::Disabled)
}

async fn authorize_callback_chat_or_alert(
    bot: &ThrottledBot,
    q: &CallbackQuery,
    repo: &Repo,
    kind: &str,
    disabled_msg: &str,
    unavailable_msg: &str,
) -> Option<(ChatId, teloxide::types::MessageId)> {
    match authorize_callback_chat(q, repo).await {
        Ok(target) => Some(target),
        Err(CallbackChatAuthError::Bot) => {
            warn!("Bot {} attempted {kind} callback", q.from.id);
            let _ = bot.answer_callback_query(q.id.clone()).await;
            None
        }
        Err(CallbackChatAuthError::Disabled) => {
            warn!("User {} attempted {kind} in disabled chat", q.from.id);
            answer_callback_alert(bot, q.id.clone(), disabled_msg).await;
            None
        }
        Err(CallbackChatAuthError::Unavailable) => {
            warn!(
                "Chat unavailable for {kind} callback from user {}",
                q.from.id
            );
            answer_callback_alert(bot, q.id.clone(), unavailable_msg).await;
            None
        }
    }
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

/// 设置命令可见性
/// - 普通用户看到基础命令
/// - 群管理员在群内、数据库中的 Admin 在私聊看到管理员命令
/// - 数据库中的 Owner 用户看到所有命令
async fn setup_commands(
    bot: &ThrottledBot,
    repo: &Repo,
    has_booru: bool,
    has_ehentai: bool,
    has_telegraph: bool,
) {
    // 1. 设置默认命令（所有用户都能看到的基础命令）
    if let Err(e) = bot
        .set_my_commands(Command::user_commands(
            has_booru,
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
            has_booru,
            has_ehentai,
            has_telegraph,
        ))
        .scope(BotCommandScope::AllChatAdministrators)
        .await
    {
        tracing::warn!("Failed to set group administrator commands: {:#}", e);
    }

    // 2. 从数据库获取所有管理员用户，为他们设置对应的命令可见性
    match repo.get_admin_users().await {
        Ok(admin_users) => {
            for user in admin_users {
                let commands = match user.role {
                    UserRole::Owner => {
                        Command::owner_commands(has_booru, has_ehentai, has_telegraph)
                    }
                    UserRole::Admin => {
                        Command::admin_commands(has_booru, has_ehentai, has_telegraph)
                    }
                    UserRole::User => continue, // 不应该出现，但以防万一
                };

                if let Err(e) = bot
                    .set_my_commands(commands)
                    .scope(BotCommandScope::Chat {
                        chat_id: teloxide::types::Recipient::Id(teloxide::types::ChatId(user.id)),
                    })
                    .await
                {
                    tracing::warn!(
                        "Failed to set commands for {:?} {}: {:#}",
                        user.role,
                        user.id,
                        e
                    );
                } else {
                    info!("✅ Set {:?} commands for user_id: {}", user.role, user.id);
                }
            }
        }
        Err(e) => {
            tracing::warn!("Failed to get admin users from database: {:#}", e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::booru::BooruSiteRegistry;
    use crate::bot::notifier::Notifier;
    use crate::cache::FileCacheManager;
    use crate::config::{EhentaiConfig, PixivConfig};
    use crate::db::repo::tests_helpers::setup_test_db;
    use crate::db::types::{TagFilter, TaskType};
    use crate::pixiv::{client::PixivClient, downloader::Downloader};
    use serde_json::{json, Value};
    use teloxide::adaptors::throttle::Limits;
    use teloxide::types::Me;
    use wiremock::matchers::{body_partial_json, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    pub(crate) fn test_handler(
        bot: &ThrottledBot,
        repo: Arc<Repo>,
        owner_id: Option<i64>,
        eh_client: Option<Arc<eh_client::EhClient>>,
        eh_config: EhentaiConfig,
        has_telegraph: bool,
    ) -> BotHandler {
        BotHandler::new(BotHandlerConfig {
            repo,
            pixiv_client: PixivClient::new(PixivConfig {
                refresh_token: "fake".into(),
            })
            .unwrap(),
            notifier: Notifier::new(
                bot.clone(),
                Arc::new(Downloader::new(
                    reqwest::Client::new(),
                    FileCacheManager::new("/tmp/pixivbot-bot-test-cache", 7),
                )),
            ),
            default_sensitive_tags: vec![],
            owner_id,
            is_public_mode: false,
            image_size: pixiv_client::ImageSize::Large,
            download_original_threshold: 3,
            require_mention_in_group: true,
            cache_dir: String::new(),
            log_dir: String::new(),
            booru_registry: Arc::new(BooruSiteRegistry::default()),
            eh_client,
            eh_config: Arc::new(eh_config),
            has_telegraph,
            collection_wakeup: Arc::default(),
        })
    }

    async fn test_harness(
        owner_id: Option<i64>,
    ) -> (MockServer, ThrottledBot, BotHandler, Arc<Repo>) {
        let server = MockServer::start().await;
        Mock::given(path("/botfake_token/AnswerCallbackQuery"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": true})),
            )
            .mount(&server)
            .await;
        Mock::given(path("/botfake_token/SendMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": {
                    "message_id": 10,
                    "date": 1700000000,
                    "chat": {"id": -100, "type": "supergroup"}
                }
            })))
            .mount(&server)
            .await;
        Mock::given(path("/botfake_token/EditMessageText"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": {
                    "message_id": 10,
                    "date": 1700000000,
                    "chat": {"id": -100, "type": "supergroup"}
                }
            })))
            .mount(&server)
            .await;

        let bot = Bot::new("fake_token")
            .set_api_url(url::Url::parse(&server.uri()).unwrap())
            .throttle(Limits::default());
        let repo = Arc::new(setup_test_db().await.unwrap());
        let handler = test_handler(
            &bot,
            repo.clone(),
            owner_id,
            None,
            EhentaiConfig::default(),
            false,
        );
        (server, bot, handler, repo)
    }

    fn callback_query(chat_id: i64, user_id: u64, is_bot: bool, data: &str) -> CallbackQuery {
        serde_json::from_value(json!({
            "id": "cb1",
            "from": {"id": user_id, "is_bot": is_bot, "first_name": "Actor"},
            "message": {
                "message_id": 10,
                "date": 1700000000,
                "chat": {
                    "id": chat_id,
                    "type": if chat_id > 0 { "private" } else { "supergroup" }
                },
                "from": {"id": 99, "is_bot": true, "first_name": "Bot"},
                "text": "msg"
            },
            "chat_instance": "inst",
            "data": data
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn callback_authorization_blocks_cross_chat_disabled_and_unauthorized_channel_access() {
        let (server, bot, handler, repo) = test_harness(Some(1)).await;
        repo.upsert_user(1, Some("owner".into()), UserRole::Owner)
            .await
            .unwrap();
        repo.upsert_user(2, Some("alice".into()), UserRole::User)
            .await
            .unwrap();
        for (chat_id, kind, enabled) in [
            (-100_i64, "group", true),
            (-200, "group", true),
            (-100999, "channel", false),
            (1, "private", false),
        ] {
            repo.upsert_chat(chat_id, kind.into(), None, enabled, Default::default())
                .await
                .unwrap();
        }
        let task = repo
            .get_or_create_task(TaskType::Author, "12345".into(), Some("Artist".into()))
            .await
            .unwrap();
        repo.upsert_subscription(-200, task.id, TagFilter::default())
            .await
            .unwrap();
        repo.upsert_subscription(-100999, task.id, TagFilter::default())
            .await
            .unwrap();

        // 1. Cross-chat list callback forgery (-100 requesting -200's list) must be denied with alert.
        let forged = callback_query(-100, 2, false, "list:0:-200:0");
        handle_list_callback(bot.clone(), forged, "list:0:-200:0".into(), handler.clone())
            .await
            .unwrap();
        let reqs = server.received_requests().await.unwrap();
        assert!(!reqs
            .iter()
            .any(|r| r.url.path().ends_with("/EditMessageText")));
        let answer: Value = serde_json::from_slice(&reqs[0].body).unwrap();
        assert_eq!(answer["show_alert"], json!(true));

        // 2. Disabled group download callback denies even a group admin via alert without SendMessage spam.
        repo.set_chat_enabled(-100, false).await.unwrap();
        let before = server.received_requests().await.unwrap().len();
        let disabled_dl = callback_query(-100, 2, false, "dl:12345");
        handle_download_callback(
            bot.clone(),
            disabled_dl,
            "dl:12345".into(),
            handler.clone(),
            repo.clone(),
        )
        .await
        .unwrap();
        let after = server.received_requests().await.unwrap();
        let new_reqs = &after[before..];
        assert!(!new_reqs
            .iter()
            .any(|r| r.url.path().ends_with("/SendMessage")));
        assert!(new_reqs.iter().any(|r| {
            r.url.path().ends_with("/AnswerCallbackQuery")
                && serde_json::from_slice::<Value>(&r.body).unwrap()["show_alert"] == json!(true)
        }));

        // 3. Disabled private chat allows global Owner, rejects bots.
        assert_eq!(
            authorize_callback_chat(&callback_query(1, 1, false, "dl:1"), &repo).await,
            Ok((ChatId(1), teloxide::types::MessageId(10)))
        );
        assert_eq!(
            authorize_callback_chat(&callback_query(1, 1, true, "dl:1"), &repo).await,
            Err(CallbackChatAuthError::Bot)
        );

        // 4. Channel list callback blocks disabled channel for non-global-admin, and blocks non-channel-admin once enabled.
        repo.set_chat_enabled(-100, true).await.unwrap();
        let before = server.received_requests().await.unwrap().len();
        handle_list_callback(
            bot.clone(),
            callback_query(-100, 2, false, "list:0:-100999:1"),
            "list:0:-100999:1".into(),
            handler.clone(),
        )
        .await
        .unwrap();
        assert!(!server.received_requests().await.unwrap()[before..]
            .iter()
            .any(|r| r.url.path().ends_with("/EditMessageText")));

        repo.set_chat_enabled(-100999, true).await.unwrap();
        Mock::given(path("/botfake_token/GetChatMember"))
            .and(body_partial_json(json!({"chat_id": -100999, "user_id": 2})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": {
                    "status": "member",
                    "user": {"id": 2, "is_bot": false, "first_name": "Alice"}
                }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let before = server.received_requests().await.unwrap().len();
        handle_list_callback(
            bot.clone(),
            callback_query(-100, 2, false, "list:0:-100999:1"),
            "list:0:-100999:1".into(),
            handler.clone(),
        )
        .await
        .unwrap();
        assert!(!server.received_requests().await.unwrap()[before..]
            .iter()
            .any(|r| r.url.path().ends_with("/EditMessageText")));

        // Authorized channel admin on enabled channel can paginate.
        Mock::given(path("/botfake_token/GetChatMember"))
            .and(body_partial_json(json!({"chat_id": -100999, "user_id": 1})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": {
                    "status": "administrator",
                    "user": {"id": 1, "is_bot": false, "first_name": "Owner"},
                    "is_anonymous": false,
                    "can_be_edited": false,
                    "can_manage_chat": true,
                    "can_delete_messages": true,
                    "can_manage_video_chats": false,
                    "can_restrict_members": false,
                    "can_promote_members": false,
                    "can_change_info": false,
                    "can_invite_users": false
                }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let before = server.received_requests().await.unwrap().len();
        handle_list_callback(
            bot,
            callback_query(-100, 1, false, "list:0:-100999:1"),
            "list:0:-100999:1".into(),
            handler,
        )
        .await
        .unwrap();
        assert!(server.received_requests().await.unwrap()[before..]
            .iter()
            .any(|r| r.url.path().ends_with("/EditMessageText")));
    }

    #[tokio::test]
    async fn handler_tree_skips_plain_group_db_writes_while_preserving_auto_owner_and_admin_control(
    ) {
        let (server, bot, handler, repo) = test_harness(None).await;
        let storage = SettingsStorage::default();
        let me: Me = serde_json::from_value(json!({
            "id": 99,
            "is_bot": true,
            "first_name": "Bot",
            "username": "testbot",
            "can_join_groups": true,
            "can_read_all_group_messages": true,
            "supports_inline_queries": false,
            "has_main_web_app": false
        }))
        .unwrap();
        let dispatch = |chat_id: i64, user_id: u64, text: &str| {
            let msg: Message = serde_json::from_value(json!({
                "message_id": 1,
                "date": 1700000000,
                "chat": {
                    "id": chat_id,
                    "type": if chat_id > 0 { "private" } else { "supergroup" },
                    "title": if chat_id > 0 { Value::Null } else { json!("Group") }
                },
                "from": {"id": user_id, "is_bot": false, "first_name": "User"},
                "text": text
            }))
            .unwrap();
            let update = Update {
                id: teloxide::types::UpdateId(1),
                kind: teloxide::types::UpdateKind::Message(msg),
            };
            let tree = build_handler_tree();
            let deps = dptree::deps![
                bot.clone(),
                handler.clone(),
                repo.clone(),
                storage.clone(),
                me.clone(),
                update
            ];
            async move { tree.dispatch(deps).await }
        };

        // 1. Plain group chatter must not write chat or user rows to SQLite.
        let flow = dispatch(-500, 10, "plain group chatter").await;
        assert!(matches!(flow, std::ops::ControlFlow::Continue(_)));
        assert!(repo.get_chat(-500).await.unwrap().is_none());
        assert!(repo.get_user(10).await.unwrap().is_none());

        // 2. Plain private message still registers auto-owner when owner_id is None.
        let flow = dispatch(20, 20, "hello").await;
        assert!(matches!(flow, std::ops::ControlFlow::Break(Ok(()))));
        assert_eq!(
            repo.get_user(20).await.unwrap().unwrap().role,
            UserRole::Owner
        );

        // 3. Bare /enablechat in disabled group still bypasses mention and chat-access checks.
        Mock::given(path("/botfake_token/GetChatMember"))
            .and(body_partial_json(json!({"chat_id": -500, "user_id": 10})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true,
                "result": {
                    "status": "administrator",
                    "user": {"id": 10, "is_bot": false, "first_name": "Admin"},
                    "is_anonymous": false,
                    "can_be_edited": false,
                    "can_manage_chat": true,
                    "can_delete_messages": true,
                    "can_manage_video_chats": false,
                    "can_restrict_members": false,
                    "can_promote_members": false,
                    "can_change_info": false,
                    "can_invite_users": false
                }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let flow = dispatch(-500, 10, "/enablechat").await;
        assert!(matches!(flow, std::ops::ControlFlow::Break(Ok(()))));
        assert!(repo.get_chat(-500).await.unwrap().unwrap().enabled);

        // 4. Unmentioned Pixiv link in enabled group is still blocked by mention gating.
        let flow = dispatch(-500, 10, "https://www.pixiv.net/artworks/123456").await;
        assert!(matches!(flow, std::ops::ControlFlow::Continue(_)));
    }
}
