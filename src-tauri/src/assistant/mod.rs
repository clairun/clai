//! Assistant runtime modules.
//!
//! This subsystem owns the app-native assistant session model, provider
//! abstraction, event protocol, and persistence foundations.

mod api_turn;
pub mod approvals;
pub mod auth;
pub mod codex_app_server;
pub mod compaction;
pub mod compaction_budget;
pub mod compaction_pause;
pub mod compaction_service;
pub mod conversation;
pub mod dispatcher;
pub mod display;
pub mod engine;
pub mod events;
pub mod host;
pub mod image_store;
pub mod local_agent;
pub mod local_mcp;
pub mod network;
pub mod no_user_host;
pub mod providers;
pub mod quiet;
pub mod repository;
pub mod run_context;
pub mod run_lifecycle;
pub mod runtime;
pub mod sandbox;
pub mod signals;
pub mod system_prompt;
pub mod token_estimate;
pub mod tools;
mod turn_common;
pub mod types;
pub(crate) mod usage;
pub mod workspace_agents;
pub mod workspace_tasks_repo;

#[cfg(test)]
pub(crate) mod host_tests;
#[cfg(test)]
mod repository_tests;

#[cfg(test)]
mod workspace_messages_tests;
