//! Requests a run makes that wait for the user: what is asked, how it can be
//! answered, and the in-memory registries of requests still waiting.
//!
//! `ask_user` questions keep their own registry in
//! [`tools::ask_user`](super::tools::ask_user).

pub mod network_access;
pub mod path_grants;
pub mod permissions;
