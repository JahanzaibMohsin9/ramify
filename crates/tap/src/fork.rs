//! The user's side of `bpf/fork.bpf.c`: brings a fork up under the old addresses, with what was under way.
use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use aya::maps::{Array, HashMap, MapData, RingBuf};
use aya::programs::links::FdLink;
use aya::programs::{LinkOrder, SchedClassifier, TcAttachType, tc::TcAttachOptions};
use aya::{Ebpf, EbpfLoader, Pod};

use crate::host;
use crate::shared::Shared;
use crate::wire::{Door, Packet, word};

static FORK: &[u8] = aya::include_bytes_aligned!(concat!(env!("OUT_DIR"), "/fork.o"));
const PINS: &str = "/sys/fs/bpf/ramify-tap";

/// `struct peer` of the kernel's side.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct Peer {
    was: u32,
    is: u32,
    tap: u32,
    open: u32,
    holding: u32,
    lost: u32,
    mac: [u8; 8],
    gateway: [u8; 8],
    sent: u64,
    waited: u64,
}
// SAFETY: plain numbers, without padding.
unsafe impl Pod for Peer {}

/// The hardware address that Virtax gives the card of the net with this address.
fn mac(of: Ipv4Addr) -> [u8; 8] {
    let [a, b, c, d] = of.octets();
    [2, 0, a, b, c, d, 0, 0]
}

fn raw(of: Ipv4Addr) -> u32 {
    u32::from_ne_bytes(of.octets())
}

pub struct Paths {
    programs: Ebpf,
    peers: Array<MapData, Peer>,
    shared: Arc<Shared<Peer>>,
    out: Option<RingBuf<MapData>>,
    pins: PathBuf,
}

impl Paths {
    /// Loads the programs for a fork, which are kept under `name` until [`forget`].
    pub fn load(name: &str) -> Result<Self> {
        let mut programs = EbpfLoader::new().load(FORK).context("loading the kernel's programs")?;
        let taken = |map: Option<aya::maps::Map>| map.ok_or_else(|| anyhow!("the programs lack a map"));
        let peers = taken(programs.take_map("peers"))?;
        let shared = Arc::new(Shared::of(&peers)?);
        let out = Some(RingBuf::try_from(taken(programs.take_map("out"))?)?);
        for program in ["from_the_machine", "from_outside"] {
            let program: &mut SchedClassifier =
                programs.program_mut(program).context("a program is missing")?.try_into()?;
            program.load()?;
        }
        let pins = Path::new(PINS).join(name);
        std::fs::create_dir_all(&pins).with_context(|| format!("making {}", pins.display()))?;
        Ok(Self { programs, peers: Array::try_from(peers)?, shared, out, pins })
    }

    /// Says which addresses the fork's machines had, before any of them runs, and the gateway's.
    pub fn tell(&mut self, had: &[Ipv4Addr], gateway: Ipv4Addr) -> Result<()> {
        for (at, was) in had.iter().enumerate() {
            let peer = Peer { was: raw(*was), mac: mac(*was), gateway: mac(gateway), ..Peer::default() };
            self.peers.set(at as u32, peer, 0)?;
            self.map("were")?.insert(raw(*was), at as u32, 0)?;
        }
        Ok(())
    }

    fn map(&mut self, name: &str) -> Result<HashMap<&mut MapData, u32, u32>> {
        Ok(HashMap::try_from(self.programs.map_mut(name).context("a map is missing")?)?)
    }

    /// Puts the programs on the tap of machine `at`, which has just come, before the machine says a word.
    pub fn meet(&mut self, at: usize, tap: &str, is: Ipv4Addr) -> Result<u32> {
        let of = |file: &str| -> Result<String> {
            let path = format!("/sys/class/net/{tap}/{file}");
            Ok(std::fs::read_to_string(&path).with_context(|| format!("reading {path}"))?.trim().to_owned())
        };
        let index: u32 = of("ifindex")?.parse()?;
        self.shared.number(at, std::mem::offset_of!(Peer, is)).store(raw(is), SeqCst);
        self.shared.number(at, std::mem::offset_of!(Peer, tap)).store(index, SeqCst);
        self.map("are")?.insert(raw(is), at as u32, 0)?;
        self.map("taps")?.insert(index, at as u32, 0)?;
        for (program, way) in
            [("from_the_machine", TcAttachType::Ingress), ("from_outside", TcAttachType::Egress)]
        {
            let program: &mut SchedClassifier =
                self.programs.program_mut(program).context("a program is missing")?.try_into()?;
            let link = program.attach_with_options(tap, way, TcAttachOptions::TcxOrder(LinkOrder::first()))?;
            let link: FdLink = program.take_link(link)?.try_into()?;
            link.pin(self.pins.join(format!("{tap}-{}", if way == TcAttachType::Ingress { "in" } else { "out" })))?;
        }
        // What it sent before the programs were there went another way, and is lost.
        let (said, seen) = (of("statistics/rx_packets")?.parse::<u64>()?, self.peers.get(&(at as u32), 0)?.sent);
        if said > seen {
            bail!("a machine was heard before the fork's programs were there");
        }
        Ok(index)
    }

    /// What will keep the packets that have to wait, and then give them.
    /// `cards` are the hardware addresses that the machines have when they are ready.
    pub fn waiting(&mut self, taps: &[u32], cards: Vec<[u8; 6]>) -> Result<Waiting> {
        let out = self.out.take().context("the packets that wait are kept elsewhere already")?;
        let doors = taps.iter().map(|tap| Door::open(*tap)).collect::<Result<Vec<_>, _>>()?;
        Ok(Waiting { out, shared: Arc::clone(&self.shared), held: taps.iter().map(|_| VecDeque::new()).collect(), doors, cards })
    }

    pub fn lost(&self, machines: usize) -> Result<u32> {
        (0..machines).map(|at| Ok(self.peers.get(&(at as u32), 0)?.lost)).sum()
    }
}

pub struct Waiting {
    out: RingBuf<MapData>,
    shared: Arc<Shared<Peer>>,
    held: Vec<VecDeque<Packet>>,
    doors: Vec<Door>,
    cards: Vec<[u8; 6]>,
}

impl Waiting {
    /// Collects what waits. Machines that `ready` names get what was under way for them, and are open from then on.
    /// It ends when all are open and nothing waits any more, and says how many packets had to wait for each.
    pub fn serve(mut self, ready: &std::sync::mpsc::Receiver<usize>, mut under_way: Vec<Vec<Packet>>) -> Result<Vec<usize>> {
        let field = |field: usize| move |shared: &Shared<Peer>, at: usize| shared.number(at, field).load(SeqCst);
        let (open, holding) = (std::mem::offset_of!(Peer, open), std::mem::offset_of!(Peer, holding));
        let (is_open, waits) = (field(open), field(holding));
        let mut waited = vec![0; self.doors.len()];
        loop {
            let mut some = false;
            while let Some(item) = self.out.next() {
                some = true;
                let of = word(&item, 4) as usize;
                let card = self.cards.get(of).context("a packet for a machine that is not there")?;
                // It was held for the card as it was then, and init may have given it another address since.
                let packet = Packet::read(&item).context("a packet came broken")?.for_card(card);
                self.held[of].push_back(packet);
                waited[of] += 1;
            }
            loop {
                match ready.try_recv() {
                    Ok(at) => {
                        let card = self.cards[at];
                        let all = under_way[at].drain(..).map(|packet| packet.for_card(&card));
                        self.doors[at].give_all(all).context("giving what was under way")?;
                        self.shared.number(at, open).store(1, SeqCst);
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        if (0..self.doors.len()).any(|at| is_open(&self.shared, at) == 0) {
                            bail!("not every machine of the fork got ready");
                        }
                        break;
                    }
                }
            }
            for at in 0..self.doors.len() {
                if is_open(&self.shared, at) == 1 && !self.held[at].is_empty() {
                    let given = self.held[at].len() as u32;
                    self.doors[at].give_all(self.held[at].drain(..)).context("giving what waited")?;
                    self.shared.release(at, holding, given);
                }
            }
            if !some && (0..self.doors.len()).all(|at| is_open(&self.shared, at) == 1 && waits(&self.shared, at) == 0) {
                return Ok(waited);
            }
            if !some {
                std::thread::sleep(Duration::from_micros(200));
            }
        }
    }
}

impl Packet {
    /// The packet as the card with this hardware address takes it.
    #[must_use]
    pub fn for_card(mut self, card: &[u8; 6]) -> Self {
        self.bytes[..6].copy_from_slice(card);
        self
    }
}

/// The hardware address that a machine's card has in a fork: Virtax's init sets that of the new address, and a system
/// of its own keeps the one it had.
#[must_use]
pub fn card(own_system: bool, was: Ipv4Addr, is: Ipv4Addr) -> [u8; 6] {
    let of = mac(if own_system { was } else { is });
    [of[0], of[1], of[2], of[3], of[4], of[5]]
}

/// Waits for the tap of a machine that is about to run, and gives its name.
pub fn tap_of(machine: &str, net: &str, until: Instant) -> Result<String> {
    let names: Vec<String> = host::names(machine, net).take(4).collect();
    loop {
        if let Some(tap) = names.iter().find(|name| Path::new("/sys/class/net").join(name).exists()) {
            return Ok(tap.clone());
        }
        if Instant::now() > until {
            bail!("the tap of machine {machine} did not come");
        }
        std::thread::sleep(Duration::from_micros(50));
    }
}

/// Lets go of the programs of a fork that is gone.
pub fn forget(name: &str) -> Result<()> {
    match std::fs::remove_dir_all(Path::new(PINS).join(name)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}
