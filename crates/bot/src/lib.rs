//! Discord gateway, moderation and bot-owned action execution.
pub use jmodguard::{
    bot_actions, config, db, defaults, health, ids, init_tracing, log_shutdown_finished, normalize,
    process_ready, set_process_ready, set_shutdown_context, shutdown_signal, templates, tenant,
    types,
};
pub mod access_marks;
pub mod action_worker;
pub mod activation;
pub(crate) mod activity_log;
pub(crate) mod automod;
pub(crate) mod automod_delete_marks;
pub(crate) mod backup_control;
pub mod boot_mismatch_alert;
pub mod cases;
pub mod commands;
pub mod control_server;
pub mod discord;
pub mod enrollment_repair;
pub mod gateway_budget;
pub(crate) mod guild_directory;
pub mod handlers;
pub(crate) mod image_spam;
pub mod logging;
pub(crate) mod member_directory;
pub(crate) mod member_rejoin;
pub mod member_sync;
pub mod nickname_worker;
mod onboarding_trap;
mod recent_messages;
pub(crate) mod recovery;
pub mod resources;
pub(crate) mod server_names;
pub(crate) mod snapshot_capture;
pub(crate) mod spam_actions;
mod spam_detector;
pub mod startup;
pub mod state;
pub(crate) mod text_spam;
pub mod update_reminder;

pub mod gateway_ban_persistence;
