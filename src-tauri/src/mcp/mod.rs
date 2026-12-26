//! MCP (Model Context Protocol) plumbing.
//!
//! Hosts the external MCP client used to talk to configured remote MCP
//! servers (`client`), their icons (`icon`) and the shared tool error types
//! (`tools`). The agent-facing tool surface itself lives in
//! `crate::assistant::tools`.

pub mod client;
pub mod icon;
pub mod oauth;
pub mod tools;
