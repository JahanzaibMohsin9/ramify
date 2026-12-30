//! The user's side of `bpf/fork.bpf.c`: brings a fork up under the old addresses, with what was under way.
use std::collections::VecDeque;
use std::ffi::CString;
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
    filled: u32,
    settled: u32,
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
    pub fn meet(&mut self, at: usize, tap: &str, index: u32, is: Ipv4Addr) -> Result<()> {
        self.shared.number(at, std::mem::offset_of!(Peer, is)).store(raw(is), SeqCst);
        self.shared.number(at, std::mem::offset_of!(Peer, tap)).store(index, SeqCst);
        self.map("are")?.insert(raw(is), at as u32, 0)?;
        self.map("taps")?.insert(index, at as u32, 0)?;
        for (program, way) in [("from_the_machine", TcAttachType::Ingress), ("from_outside", TcAttachType::Egress)] {
            let program: &mut SchedClassifier =
                self.programs.program_mut(program).context("a program is missing")?.try_into()?;
            let link = program.attach_with_options(tap, way, TcAttachOptions::TcxOrder(LinkOrder::first()))?;
            let link: FdLink = program.take_link(link)?.try_into()?;
            link.pin(self.pins.join(format!("{tap}-{}", if way == TcAttachType::Ingress { "in" } else { "out" })))?;
        }
        // What it sent before the programs were there went another way, and is lost.
        let path = format!("/sys/class/net/{tap}/statistics/rx_packets");
        let said = std::fs::read_to_string(&path).with_context(|| format!("reading {path}"))?;
        if said.trim().parse::<u64>()? > self.peers.get(&(at as u32), 0)?.sent {
            bail!("a machine was heard before the fork's programs were there");
        }
        Ok(())
    }

    /// What will keep the packets that have to wait, and then give them.
    /// `cards` are the hardware addresses that the machines have when they are ready, where that is known. Any other
    /// is the one that the machine last spoke with.
    pub fn waiting(&mut self, taps: &[u32], cards: Vec<Option<[u8; 6]>>) -> Result<Waiting> {
        let out = self.out.take().context("the packets that wait are kept elsewhere already")?;
        let doors = taps.iter().map(|tap| Door::open(*tap)).collect::<Result<Vec<_>, _>>()?;
        Ok(Waiting {
            out,
            shared: Arc::clone(&self.shared),
            held: taps.iter().map(|_| VecDeque::new()).collect(),
            doors,
            cards,
        })
    }

    /// Waits until a machine with a system of its own has its network again: Virtax gives it another card when it
    /// wakes, and what is given to the one before is lost. One that does not ask for its address is not waited for
    /// long.
    pub async fn settles(&self, at: usize) {
        let (begun, mut told) = (Instant::now(), None);
        loop {
            match self.shared.number(at, std::mem::offset_of!(Peer, settled)).load(SeqCst) {
                0 if begun.elapsed() > Duration::from_secs(3) => return,
                0 => {}
                1 if told.get_or_insert_with(Instant::now).elapsed() > Duration::from_millis(100) => return,
                1 => {}
                _ => return,
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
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
    cards: Vec<Option<[u8; 6]>>,
}

impl Waiting {
    /// Collects what waits. Machines that `ready` names get what was under way for them, and are open from then on.
    /// It ends when all are open and nothing waits any more, and says how many packets had to wait for each.
    pub fn serve(
        mut self,
        ready: &std::sync::mpsc::Receiver<usize>,
        mut under_way: Vec<VecDeque<Packet>>,
    ) -> Result<Vec<usize>> {
        use std::sync::mpsc::TryRecvError::Disconnected;
        let machines = self.doors.len();
        let shared = Arc::clone(&self.shared);
        let number = |at: usize, field: usize| shared.number(at, field);
        let (open, holding, filled) =
            (std::mem::offset_of!(Peer, open), std::mem::offset_of!(Peer, holding), std::mem::offset_of!(Peer, filled));
        let cards = std::mem::take(&mut self.cards);
        let card = |at: usize| {
            cards[at].unwrap_or_else(|| {
                let part = |from: usize| number(at, std::mem::offset_of!(Peer, mac) + from).load(SeqCst).to_ne_bytes();
                let ([a, b, c, d], [e, f, ..]) = (part(0), part(4));
                [a, b, c, d, e, f]
            })
        };
        let (mut waited, mut is_ready) = (vec![0; machines], vec![false; machines]);
        loop {
            let mut some = false;
            while let Some(item) = self.out.next() {
                some = true;
                let of = word(&item, 4) as usize;
                if of >= machines {
                    bail!("a packet for a machine that is not there");
                }
                let packet = Packet::read(&item).context("a packet came broken")?;
                let packet = if is_ready[of] { packet.for_card(&card(of)) } else { packet };
                self.held[of].push_back(packet);
                waited[of] += 1;
            }
            match ready.try_recv() {
                Ok(at) => {
                    is_ready[at] = true;
                    // They were sent to its card as it was then.
                    let card = card(at);
                    for packets in [&mut under_way[at], &mut self.held[at]] {
                        *packets = packets.drain(..).map(|packet| packet.for_card(&card)).collect();
                    }
                }
                Err(Disconnected) if is_ready.contains(&false) => bail!("not every machine of the fork got ready"),
                Err(_) => {}
            }
            for at in (0..machines).filter(|at| is_ready[*at]) {
                let filled = number(at, filled);
                some |= self.doors[at].give_some(&mut under_way[at], filled).context("giving what was under way")? > 0;
                if under_way[at].is_empty() {
                    number(at, open).store(1, SeqCst);
                    let given = self.doors[at].give_some(&mut self.held[at], filled).context("giving what waited")?;
                    number(at, holding).fetch_sub(given as u32, SeqCst);
                    some |= given > 0;
                }
            }
            if (0..machines).all(|at| number(at, open).load(SeqCst) == 1 && number(at, holding).load(SeqCst) == 0) {
                return Ok(waited);
            }
            std::thread::sleep(Duration::from_micros(if some { 50 } else { 200 }));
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

/// The hardware address that Virtax's init gives a machine's card in a fork: that of the new address.
#[must_use]
pub fn card(is: Ipv4Addr) -> [u8; 6] {
    let of = mac(is);
    [of[0], of[1], of[2], of[3], of[4], of[5]]
}

/// Waits for the tap of a machine that is about to run, and gives its name and index.
pub fn tap_of(machine: &str, net: &str, until: Instant) -> Result<(String, u32)> {
    let names: Vec<String> = host::names(machine, net).take(4).collect();
    loop {
        for name in &names {
            let asked = CString::new(name.as_str())?;
            // SAFETY: a string that ends, and outlives the call.
            match unsafe { libc::if_nametoindex(asked.as_ptr()) } {
                0 => {}
                index => return Ok((name.clone(), index)),
            }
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
