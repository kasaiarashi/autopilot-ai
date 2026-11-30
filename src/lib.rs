//! autopilot: runs AI coding agents unattended, one fresh session per task, until a goal is met.

pub mod agents;
pub mod cli;
pub mod integrate;
pub mod notify;
pub mod store;
pub mod worker;
