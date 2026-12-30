//! What a consistent capture is, beside the points that Virtax keeps: who the machines were, and what was under way.
use std::net::Ipv4Addr;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::wire::Packet;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Machine {
    pub id: String,
    pub name: String,
    pub point: String,
    /// The server that it ran on.
    pub worker: String,
    /// Its net, as the machine calls it, and the names it is found by there.
    pub net: String,
    pub names: Vec<String>,
    /// The address that the programs in it know it by.
    pub address: Ipv4Addr,
    /// The one that Virtax carries its packets under, which is another when it is in a fork itself.
    pub address_now: Ipv4Addr,
    /// Whether it boots a system of its own. If not, Virtax's init sets its address.
    pub own_system: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Journal {
    pub gateway: Ipv4Addr,
    pub machines: Vec<Machine>,
    pub under_way: Vec<Packet>,
}

impl Journal {
    pub fn read(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_slice(&bytes).with_context(|| format!("{} is no journal", path.display()))
    }

    pub fn write(&self, path: &Path) -> Result<()> {
        std::fs::write(path, serde_json::to_vec(self)?).with_context(|| format!("writing {}", path.display()))
    }
}
