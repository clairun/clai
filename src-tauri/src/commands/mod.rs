//! Tauri commands module.
//!
//! This module exposes Rust functionality to the JavaScript frontend.
//! Each submodule contains related commands grouped by functionality.

pub mod agent_craft;
pub mod app_info;
pub mod app_updates;
pub mod artifact_open;
pub mod assistant;
pub mod credential_storage;
pub mod fleet;
pub mod global_agents;
pub mod mcp_servers;
pub mod network_access;
pub mod path_grants;
pub mod permissions;
pub mod provider_connections;
pub mod sandbox;
pub mod skills;
pub mod system_apps;
pub mod terminal;
pub mod workspace;
pub mod workspace_agents;
pub mod workspace_connections;
