//! The user's side of `bpf/fork.bpf.c`: brings a fork up under the old addresses, with what was under way.
use std::collections::VecDeque;
use std::ffi::CString;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use aya::maps::{Array, HashMap, MapData, RingBuf};
use aya::programs::links::FdLink;
use aya::programs::{LinkOrder, SchedClassifier, TcAttachType, tc::TcAttachOptions};
use aya::{Ebpf, EbpfLoader, Pod};

use crate::host;
use crate::shared::Shared;
use crate::wire::{Door, Packet};

static FORK: &[u8] = aya::include_bytes_aligned!(concat!(env!("OUT_DIR"), "/fork.o"));
/// `PEERS` of the kernel's side.
const PEERS: usize = 64;
const PINS: &str = "/sys/fs/bpf/ramify-tap";

/// `struct peer` of the kernel's side.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Peer {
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
    there: u32,
    unused: u32,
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
        let shared = Arc::new(Shared::of(&peers, PEERS)?);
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

    /// Says which address machine `at` has got, wherever it is.
    pub fn is(&mut self, at: usize, is: Ipv4Addr) -> Result<()> {
        self.shared.number(at, std::mem::offset_of!(Peer, is)).store(raw(is), SeqCst);
        self.map("are")?.insert(raw(is), at as u32, 0)?;
        Ok(())
    }

    /// Says that machine `at` is on another server, and that the programs are in place there: from now on it is sent
    /// to.
    pub fn elsewhere(&self, at: usize) {
        self.shared.number(at, std::mem::offset_of!(Peer, there)).store(1, SeqCst);
    }

    /// Puts the programs on the tap of machine `at`, which has just come, before the machine says a word.
    pub fn meet(&mut self, at: usize, tap: &str, index: u32) -> Result<()> {
        self.shared.number(at, std::mem::offset_of!(Peer, tap)).store(index, SeqCst);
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

    /// What keeps the packets that have to wait, and then gives them.
    pub fn waiting(&mut self) -> Result<Waiting> {
        let out = self.out.take().context("the packets that wait are kept elsewhere already")?;
        Ok(Waiting { out, shared: Arc::clone(&self.shared), machines: Vec::new() })
    }

    /// Waits until a machine with a system of its own has its network again: Virtax gives it another card when it
    /// wakes, and what is given to the one before is lost. One that does not ask for its address is not waited for
    /// long.
    pub fn settles(shared: &Shared<Peer>, at: usize) {
        let (begun, mut told) = (Instant::now(), None);
        loop {
            match shared.number(at, std::mem::offset_of!(Peer, settled)).load(SeqCst) {
                0 if begun.elapsed() > Duration::from_secs(3) => return,
                0 => {}
                1 if told.get_or_insert_with(Instant::now).elapsed() > Duration::from_millis(100) => return,
                1 => {}
                _ => return,
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The same peers, to be asked while the programs are in use.
    #[must_use]
    pub fn peers(&self) -> Arc<Shared<Peer>> {
        Arc::clone(&self.shared)
    }

    pub fn lost(&self, machines: usize) -> Result<u32> {
        (0..machines).map(|at| Ok(self.peers.get(&(at as u32), 0)?.lost)).sum()
    }
}

/// What those who bring a fork up are told, and tell.
#[derive(Debug)]
pub enum Word {
    /// Machine `at` is here, behind this tap.
    Here { at: usize, tap: u32 },
    /// It is on another server, and what waits for it here goes there.
    Elsewhere { at: usize },
    /// It is ready for what was under way. `card` is its hardware address, where that is known; if not, it is the one
    /// that it last spoke with.
    Ready { at: usize, card: Option<[u8; 6]>, under_way: Vec<Packet> },
    /// A packet for a machine here that waited on another server.
    Pass(Packet),
    /// Machine `at` has all that was under way, and speaks with the others.
    Open { at: usize },
    /// No more will come.
    End,
}

#[derive(Default)]
enum Seat {
    #[default]
    Unknown,
    Here(Door),
    Elsewhere,
}

#[derive(Default)]
struct Machine {
    seat: Seat,
    ready: bool,
    open: bool,
    card: Option<[u8; 6]>,
    under_way: VecDeque<Packet>,
    held: VecDeque<Packet>,
}

pub struct Waiting {
    out: RingBuf<MapData>,
    shared: Arc<Shared<Peer>>,
    machines: Vec<Machine>,
}

impl Waiting {
    /// Keeps what waits for the fork's machines, as many as `all`. Those that are ready get what was under way for
    /// them, are open from then on, and get the rest. It ends when it is told so and nothing waits here any more.
    pub fn serve(
        mut self,
        all: usize,
        hears: &std::sync::mpsc::Receiver<Word>,
        says: &dyn Fn(Word) -> Result<()>,
    ) -> Result<()> {
        use std::sync::mpsc::TryRecvError::Disconnected;
        self.machines.resize_with(all, Machine::default);
        let shared = Arc::clone(&self.shared);
        let number = |at: usize, field: usize| shared.number(at, field);
        let (open, holding, filled) =
            (std::mem::offset_of!(Peer, open), std::mem::offset_of!(Peer, holding), std::mem::offset_of!(Peer, filled));
        let spoke_with = |at: usize| {
            let part = |from: usize| number(at, std::mem::offset_of!(Peer, mac) + from).load(SeqCst).to_ne_bytes();
            let ([a, b, c, d], [e, f, ..]) = (part(0), part(4));
            [a, b, c, d, e, f]
        };
        let mut ends = false;
        loop {
            let mut some = false;
            loop {
                match hears.try_recv() {
                    Ok(Word::Here { at, tap }) => self.machine(at)?.seat = Seat::Here(Door::open(tap)?),
                    Ok(Word::Elsewhere { at }) => self.machine(at)?.seat = Seat::Elsewhere,
                    Ok(Word::Ready { at, card, under_way }) => {
                        let card = card.unwrap_or_else(|| spoke_with(at));
                        let machine = self.machine(at)?;
                        // They were sent to its card as it was then.
                        machine.under_way = under_way.into_iter().map(|packet| packet.for_card(&card)).collect();
                        machine.held = machine.held.drain(..).map(|packet| packet.for_card(&card)).collect();
                        (machine.card, machine.ready) = (Some(card), true);
                    }
                    Ok(Word::Pass(packet)) => {
                        // The kernel's side lets nothing pass by those that wait.
                        number(packet.to as usize, holding).fetch_add(1, SeqCst);
                        self.holds(packet)?;
                    }
                    Ok(Word::Open { .. }) => {}
                    Ok(Word::End) => ends = true,
                    Err(Disconnected) if !ends => bail!("the fork was given up"),
                    Err(_) => break,
                }
                some = true;
            }
            while let Some(packet) = self.out.next().map(|item| Packet::read(&item)) {
                some = true;
                self.holds(packet.context("a packet came broken")?)?;
            }
            for (at, machine) in self.machines.iter_mut().enumerate() {
                match &machine.seat {
                    Seat::Unknown => {}
                    Seat::Elsewhere => {
                        for packet in machine.held.drain(..) {
                            some = true;
                            says(Word::Pass(packet))?;
                        }
                    }
                    Seat::Here(door) if machine.ready => {
                        let filled = number(at, filled);
                        let given = door.give_some(&mut machine.under_way, filled);
                        some |= given.context("giving what was under way")? > 0;
                        if !machine.under_way.is_empty() {
                            continue;
                        }
                        if !machine.open {
                            machine.open = true;
                            number(at, open).store(1, SeqCst);
                            says(Word::Open { at })?;
                        }
                        let given = door.give_some(&mut machine.held, filled).context("giving what waited")?;
                        number(at, holding).fetch_sub(given as u32, SeqCst);
                        some |= given > 0;
                    }
                    Seat::Here(_) => {}
                }
            }
            let nothing_waits = |(at, machine): (usize, &Machine)| match machine.seat {
                Seat::Here(_) => machine.open && number(at, holding).load(SeqCst) == 0,
                _ => machine.held.is_empty(),
            };
            if ends && !some && self.machines.iter().enumerate().all(nothing_waits) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_micros(if some { 50 } else { 200 }));
        }
    }

    fn machine(&mut self, at: usize) -> Result<&mut Machine> {
        self.machines.get_mut(at).context("a word of a machine that is not there")
    }

    fn holds(&mut self, packet: Packet) -> Result<()> {
        let machine = self.machine(packet.to as usize)?;
        let packet = match machine.card {
            Some(card) => packet.for_card(&card),
            None => packet,
        };
        machine.held.push_back(packet);
        Ok(())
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
///
/// None when `elsewhere` is set meanwhile: another server has it.
pub fn tap_of(machine: &str, net: &str, elsewhere: &AtomicBool, until: Instant) -> Result<Option<(String, u32)>> {
    let names: Vec<String> = host::names(machine, net).take(4).collect();
    loop {
        for name in &names {
            let asked = CString::new(name.as_str())?;
            // SAFETY: a string that ends, and outlives the call.
            match unsafe { libc::if_nametoindex(asked.as_ptr()) } {
                0 => {}
                index => return Ok(Some((name.clone(), index))),
            }
        }
        if elsewhere.load(SeqCst) {
            return Ok(None);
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
