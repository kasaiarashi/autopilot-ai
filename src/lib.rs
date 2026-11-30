//! autopilot: runs AI coding agents unattended, one fresh session per task, until a goal is met.

pub mod agents;
pub mod cleanup;
pub mod cli;
pub mod git;
pub mod integrate;
pub mod notify;
pub mod notify_command;
pub mod perforce;
pub mod store;
pub mod ui;
pub mod worker;
