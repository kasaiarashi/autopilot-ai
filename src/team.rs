//! The team board across computers and projects.

use crate::links::Upstream;
use crate::store::Home;
use anyhow::{Result, bail};

pub fn upstream(_home: &Home, _item: &str) -> Upstream {
    Upstream::Waiting
}

pub fn other_queues(_home: &Home) -> Vec<String> {
    Vec::new()
}

pub fn request(
    _home: &Home,
    queue: &str,
    _title: &str,
    _details: &str,
    _acceptance: &str,
) -> Result<String> {
    bail!("there is no queue '{queue}'")
}
