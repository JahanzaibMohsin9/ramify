//! What a server knows of a machine that runs on it: its monitor's process, and the tap of its net.
use std::fs;
use std::net::Ipv4Addr;

use anyhow::{Context, Result, anyhow};

#[derive(Clone, Debug)]
pub struct Seat {
    pub monitor: u32,
    pub tap: String,
    pub index: u32,
    /// Pairs of queues.
    pub pairs: u32,
}

/// The names that Virtax's worker gives the tap of a net, the first of them unless another net has it: a prefix, and
/// the start of a hash of the machine's id and the net's name.
pub fn names(machine: &str, net: &str) -> impl Iterator<Item = String> {
    let named = format!("{machine}/{net}");
    (0..64).map(move |tries| {
        let named = if tries == 0 { named.clone() } else { format!("{named}#{tries}") };
        let hash = named.bytes().fold(0x811c_9dc5_u32, |hash, byte| (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193));
        format!("virtax-x{hash:08x}")[..15].to_owned()
    })
}

/// The gateway of Virtax's networks, which is one for all of them: a tap's own hardware address follows from it.
pub fn gateway(tap: &str) -> Result<Ipv4Addr> {
    let path = format!("/sys/class/net/{tap}/address");
    let said = fs::read_to_string(&path).with_context(|| format!("reading {path}"))?;
    let parts: Vec<u8> = said.trim().split(':').filter_map(|part| u8::from_str_radix(part, 16).ok()).collect();
    match parts[..] {
        [2, 0, a, b, c, d] => Ok(Ipv4Addr::new(a, b, c, d)),
        _ => Err(anyhow!("tap {tap} has the hardware address {}, which is not Virtax's", said.trim())),
    }
}

/// Finds where the machine runs, among this server's processes.
pub fn seat(machine: &str, net: &str) -> Result<Seat> {
    let mut open = Vec::new();
    for process in fs::read_dir("/proc")?.flatten() {
        let Some(process) = process.file_name().to_str().and_then(|name| name.parse::<u32>().ok()) else { continue };
        let line = fs::read(format!("/proc/{process}/cmdline")).unwrap_or_default();
        if !line.split(|byte| *byte == 0).next().is_some_and(|program| program.ends_with(b"virtax-vmm")) {
            continue;
        }
        for file in fs::read_dir(format!("/proc/{process}/fdinfo")).into_iter().flatten().flatten() {
            let said = fs::read_to_string(file.path()).unwrap_or_default();
            if let Some(tap) = said.lines().find_map(|line| line.strip_prefix("iff:")) {
                open.push((process, tap.trim().to_owned()));
            }
        }
    }
    for tap in names(machine, net) {
        // A tap is open once for each pair of queues.
        let pairs = open.iter().filter(|(_, name)| *name == tap).count() as u32;
        if let Some((monitor, _)) = open.iter().find(|(_, name)| *name == tap) {
            let index = fs::read_to_string(format!("/sys/class/net/{tap}/ifindex")).context("reading a tap's index")?;
            return Ok(Seat { monitor: *monitor, index: index.trim().parse()?, tap, pairs });
        }
    }
    Err(anyhow!(
        "net {net} of machine {machine} is not on this server: if it runs on another, say how ramify-tap runs there, with --worker"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tap_is_named_as_virtax_names_it() {
        // As seen on a worker of Virtax 0.1.27.
        let named: Vec<String> = names("mch_38767267dfac253750da", "main").take(2).collect();
        assert_eq!(named[0], "virtax-x348eef2");
        assert_ne!(named[1], named[0]);
        assert!(named.iter().all(|name| name.len() == 15), "the kernel takes no longer one");
    }
}
