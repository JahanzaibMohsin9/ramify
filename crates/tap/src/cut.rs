//! The user's side of `bpf/cut.bpf.c`: keeps what is under way at the cut, and gives back what had to wait for it.
use std::collections::{BTreeMap, VecDeque};
use std::net::Ipv4Addr;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use aya::maps::{Array, HashMap, MapData, RingBuf};
use aya::programs::{LinkOrder, SchedClassifier, TcAttachType, TracePoint, tc::TcAttachOptions};
use aya::{Ebpf, EbpfLoader, Pod};
use serde::{Deserialize, Serialize};

use crate::host::{self, Seat};
use crate::shared::Shared;
use crate::wire::{Door, Packet, long, word};

static CUT: &[u8] = aya::include_bytes_aligned!(concat!(env!("OUT_DIR"), "/cut.o"));

const KEPT: u32 = 1;
const HELD: u32 = 2;
const STOPPED: u32 = 3;
const LEFT: u32 = 4;
const GOES_ON: u32 = 5;
/// What a tap's queue holds at most.
const RING: usize = 1024;
/// `MEMBERS` of the kernel's side.
const MEMBERS: usize = 64;
/// What comes out of here has crossed Virtax's network between servers.
const TUNNEL: &str = "virtax-net-tun";
/// How long what was sent before the cut may be on its way between two servers. What is not there then is lost.
const ON_ITS_WAY: Duration = Duration::from_secs(1);

/// `struct member` of the kernel's side.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct Member {
    pairs: u32,
    after: u32,
    receive_down: u32,
    send_down: u32,
    looked: u32,
    numbers: u32,
    holding: u32,
    lost: u32,
    deaf_at: u64,
    tun: u64,
    packets: u64,
    bytes: u64,
    filled: u32,
    here: u32,
}
// SAFETY: plain numbers, without padding.
unsafe impl Pod for Member {}

/// `struct capture` of the kernel's side.
#[repr(C)]
#[derive(Clone, Copy)]
struct Capture {
    number: u32,
    colours: u32,
    gateway: [u8; 8],
    over: u32,
    unused: u32,
}
// SAFETY: plain numbers, without padding.
unsafe impl Pod for Capture {}

/// How many segments a machine has sent to one on another server before the cut.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Sent {
    pub from: usize,
    pub to: usize,
    pub segments: u64,
}

/// A machine to capture, and where it is found if it runs on this server.
#[derive(Clone, Debug)]
pub struct Place {
    pub addresses: [Ipv4Addr; 2],
    pub seat: Option<Seat>,
}

/// How the capture went for one machine.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Went {
    pub stood_still_us: u64,
    /// Since the first machine was stopped, in the time of one server.
    pub stopped_after_us: u64,
    /// By the clock of its own server, in nanoseconds.
    pub stopped_at: u64,
    /// Packets for it from other machines while the capture went on, and how many of them were under way at the cut.
    pub seen: u64,
    pub under_way: usize,
    /// Of those, the ones that lay unread in its own queues.
    pub unread: usize,
    /// Packets that waited here for it, and how many of those came from behind the cut.
    pub waited: usize,
    pub from_behind: usize,
    /// Segments sent to it from another server before the cut that never came: the network has lost them.
    pub lost_on_its_way: u64,
}

/// What was under way, and how it went for each machine.
pub type Found = (Vec<Packet>, Vec<Went>);

pub struct Cut {
    // Held for its links: when it goes, the programs leave the kernel.
    _programs: Ebpf,
    capture: Arc<Shared<Capture>>,
    went: Array<MapData, u64>,
    here: Vec<bool>,
    over: Arc<AtomicBool>,
    /// What other servers have sent here before the cut. It is known when every machine is captured.
    expected: Arc<Mutex<Option<Vec<Sent>>>>,
    found: Receiver<Result<Found>>,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl Cut {
    /// Puts the programs in place for the machines that are here. From then on every packet between machines is kept
    /// until it is known whether the cut finds it under way. `number` tells this capture from any other, and
    /// `captured` is told of each machine here when it goes on after its capture.
    pub fn arm(number: u32, places: &[Place], captured: impl Fn(usize) + Send + 'static) -> Result<Self> {
        if places.len() > MEMBERS {
            bail!("more than {MEMBERS} machines");
        }
        let seats: Vec<(usize, &Seat)> =
            places.iter().enumerate().filter_map(|(at, place)| Some((at, place.seat.as_ref()?))).collect();
        let (_, first) = seats.first().context("none of the machines is on this server")?;
        let [a, b, c, d] = host::gateway(&first.tap)?.octets();
        let mut programs = EbpfLoader::new().load(CUT).context("loading the kernel's programs")?;
        let taken = |map: Option<aya::maps::Map>| map.ok_or_else(|| anyhow!("the programs lack a map"));
        let map = taken(programs.take_map("captures"))?;
        let capture = Arc::new(Shared::of(&map, 1)?);
        // Held until the programs are loaded: they refer to it.
        let mut captures = Array::try_from(map)?;
        captures.set(
            0,
            Capture { number: number & 0xff_ffff, colours: 0, gateway: [2, 0, a, b, c, d, 0, 0], over: 0, unused: 0 },
            0,
        )?;
        let map = taken(programs.take_map("members"))?;
        let shared = Shared::of(&map, MEMBERS)?;
        let mut members: Array<MapData, Member> = Array::try_from(map)?;
        for (at, seat) in &seats {
            members.set(*at as u32, Member { pairs: seat.pairs, here: 1, ..Member::default() }, 0)?;
        }
        for (name, of) in [("taps", (|seat| seat.index) as fn(&Seat) -> u32), ("monitors", |seat| seat.monitor)] {
            let map = programs.map_mut(name).ok_or_else(|| anyhow!("the programs lack {name}"))?;
            let mut map: HashMap<_, u32, u32> = HashMap::try_from(map)?;
            for (at, seat) in &seats {
                map.insert(of(seat), *at as u32, 0)?;
            }
        }
        let map = programs.map_mut("addresses").context("the programs lack addresses")?;
        let mut addresses: HashMap<_, u32, u32> = HashMap::try_from(map)?;
        for (at, place) in places.iter().enumerate() {
            for address in place.addresses {
                addresses.insert(u32::from_ne_bytes(address.octets()), at as u32, 0)?;
            }
        }
        let went = Array::try_from(taken(programs.take_map("went"))?)?;
        let came = Array::try_from(taken(programs.take_map("came"))?)?;
        let out = RingBuf::try_from(taken(programs.take_map("out"))?)?;
        for (program, call) in [("asked", "sys_enter_ioctl"), ("answered", "sys_exit_ioctl")] {
            let program: &mut TracePoint = programs.program_mut(program).context("a program is missing")?.try_into()?;
            program.load()?;
            program.attach("syscalls", call)?;
        }
        // Those who receive first: whoever sends a mark must find one that reads it.
        let mut places_of = vec![("to_the_machine", TcAttachType::Egress, false)];
        if seats.len() < places.len() {
            places_of.push(("from_other_servers", TcAttachType::Ingress, true));
            places_of.push(("from_the_machine", TcAttachType::Ingress, false));
        }
        for (program, way, tunnel) in places_of {
            let program: &mut SchedClassifier =
                programs.program_mut(program).context("a program is missing")?.try_into()?;
            program.load()?;
            let first = || TcAttachOptions::TcxOrder(LinkOrder::first());
            if tunnel {
                program.attach_with_options(TUNNEL, way, first()).context("reaching Virtax's tunnel")?;
                continue;
            }
            for (_, seat) in &seats {
                program.attach_with_options(&seat.tap, way, first())?;
            }
        }
        drop(captures);
        let all = places.len();
        let mut doors = Vec::new();
        for place in places {
            doors.push(place.seat.as_ref().map(|seat| Door::open(seat.index)).transpose()?);
        }
        let over = Arc::new(AtomicBool::new(false));
        let expected = Arc::new(Mutex::new(None));
        let mut reader = Reader {
            members,
            came,
            shared,
            doors,
            kept: vec![VecDeque::new(); all],
            held: vec![VecDeque::new(); all],
            most: places
                .iter()
                .map(|place| place.seat.as_ref().map_or(0, |seat| RING * seat.pairs as usize * 2))
                .collect(),
            left: BTreeMap::new(),
            stopped: vec![0; all],
            went_on: vec![0; all],
            went: vec![Went::default(); all],
            expected: Arc::clone(&expected),
            known_since: None,
            captured: Box::new(captured),
        };
        let here = places.iter().map(|place| place.seat.is_some()).collect();
        let (ends, minds, (tells, found)) = (Arc::clone(&over), Arc::clone(&capture), channel());
        let reader = std::thread::spawn(move || {
            let mut out = out;
            let found = reader.read(&mut out, &ends);
            let whole = found.is_ok();
            if tells.send(found).is_ok() && whole {
                reader.minds(&mut out, &ends, &minds);
            }
        });
        Ok(Self { _programs: programs, capture, went, here, over, expected, found, reader: Some(reader) })
    }

    /// Lets the machines here mark what they send to other servers: when the programs are in place on all of them.
    pub fn colours(&self) {
        self.capture.number(0, std::mem::offset_of!(Capture, colours)).store(1, Relaxed);
    }

    /// What the machines here have sent to other servers before the cut. It is final when they are all captured.
    pub fn sent(&self) -> Result<Vec<Sent>> {
        let mut sent = Vec::new();
        for (from, _) in self.here.iter().enumerate().filter(|(_, here)| **here) {
            for (to, _) in self.here.iter().enumerate().filter(|(_, here)| !**here) {
                sent.push(Sent { from, to, segments: self.went.get(&((from * MEMBERS + to) as u32), 0)? });
            }
        }
        Ok(sent)
    }

    /// Says what other servers have sent here before the cut, when every machine is captured. The capture ends when
    /// all of it has come.
    pub fn expects(&self, sent: Vec<Sent>) {
        *self.expected.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sent);
    }

    /// Waits until every machine here is captured, and has all that waited for it and all that was still on its way,
    /// and gives what was under way.
    ///
    /// The programs stay until this is dropped. Without them here, what the machines here send would look to other
    /// servers as if it were from before the cut. And a machine is slow for a while after its capture: until then they
    /// see to it that its queues do not run over.
    pub fn finish(&mut self) -> Result<Found> {
        self.found.recv().context("the reader of the cut fell over")?
    }
}

impl Drop for Cut {
    /// Lets everything go that waits. Before its end the capture is given up.
    fn drop(&mut self) {
        self.over.store(true, Relaxed);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

struct Reader {
    members: Array<MapData, Member>,
    /// The same members, as memory: to count at the same moment as the kernel's side does.
    shared: Shared<Member>,
    came: Array<MapData, u64>,
    /// To the machines that are here.
    doors: Vec<Option<Door>>,
    /// For each machine the last packets given to it, more than its queues can hold: whatever is older it has had.
    kept: Vec<VecDeque<Packet>>,
    held: Vec<VecDeque<Packet>>,
    most: Vec<usize>,
    left: BTreeMap<(u32, u32), Vec<u32>>,
    stopped: Vec<u64>,
    went_on: Vec<u64>,
    went: Vec<Went>,
    expected: Arc<Mutex<Option<Vec<Sent>>>>,
    known_since: Option<Instant>,
    captured: Box<dyn Fn(usize) + Send>,
}

/// Waits a millisecond for the kernel's side to say something.
fn rests(out: &RingBuf<MapData>) {
    let mut waits = libc::pollfd { fd: out.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: one descriptor, which outlives the call.
    unsafe { libc::poll(&raw mut waits, 1, 1) };
}

impl Reader {
    fn read(&mut self, out: &mut RingBuf<MapData>, over: &AtomicBool) -> Result<Found> {
        let result: Result<()> = (|| loop {
            let some = self.drain(out)?;
            self.give_back()?;
            if self.done()? {
                // A packet is counted a moment before it is handed over.
                std::thread::sleep(Duration::from_millis(2));
                if !self.drain(out)? && self.done()? {
                    return Ok(());
                }
            }
            if over.load(Relaxed) {
                return Err(anyhow!("not every machine was captured"));
            }
            if !some && !self.behind() {
                rests(out);
            }
        })();
        if let Err(error) = result {
            // Nobody waits here for ever: what is held goes on its way, and the capture is void.
            for (door, held) in self.doors.iter().zip(&self.held) {
                for packet in held {
                    let _ = door.as_ref().map(|door| door.give(packet));
                }
            }
            return Err(error);
        }
        self.under_way()
    }

    /// Goes on giving the machines what found no room in their queues, until it is over and nothing waits any more.
    fn minds(&mut self, out: &mut RingBuf<MapData>, over: &AtomicBool, capture: &Shared<Capture>) {
        let mut empty = 0;
        while empty < 2 {
            let ends = over.load(Relaxed);
            if ends {
                capture.number(0, std::mem::offset_of!(Capture, over)).store(1, Relaxed);
            }
            match self.drain(out).and_then(|some| self.give_back().map(|()| some)) {
                Err(error) => {
                    // The machines run, so what they are sent must not wait for good.
                    let waited: usize = self.held.iter().map(VecDeque::len).sum();
                    eprintln!("{waited} packets that waited for a machine are lost: {error:#}");
                    for (of, held) in self.held.iter_mut().enumerate() {
                        self.shared.release(of, std::mem::offset_of!(Member, holding), held.len() as u32);
                        held.clear();
                    }
                }
                Ok(some) if some || self.behind() => empty = 0,
                // Twice, for a packet is counted a moment before it is handed over.
                Ok(_) => {
                    empty += u32::from(ends);
                    rests(out);
                }
            }
        }
    }

    fn drain(&mut self, out: &mut RingBuf<MapData>) -> Result<bool> {
        let mut some = false;
        while let Some(item) = out.next() {
            some = true;
            self.take(&item)?;
        }
        Ok(some)
    }

    fn take(&mut self, item: &[u8]) -> Result<()> {
        let (kind, of) = (word(item, 0), word(item, 4) as usize);
        if self.doors.get(of).is_none_or(Option::is_none) {
            bail!("the kernel's side spoke of a machine that is not there");
        }
        match kind {
            KEPT | HELD => {
                let packet = Packet::read(item).context("a packet came broken")?;
                if packet.number > 0 {
                    self.kept[of].push_back(packet.clone());
                    // Once it is stopped, all that comes counts.
                    if self.stopped[of] == 0 && self.kept[of].len() > self.most[of] {
                        self.kept[of].pop_front();
                    }
                }
                if kind == HELD {
                    self.went[of].waited += 1;
                    self.went[of].from_behind += usize::from(packet.number == 0);
                    self.held[of].push_back(packet);
                }
            }
            STOPPED => self.stopped[of] = long(item, 8),
            GOES_ON => {
                self.went_on[of] = long(item, 8);
                (self.captured)(of);
            }
            LEFT => {
                let (queue, count, size) = (word(item, 8), word(item, 12) as usize, word(item, 16) as usize);
                if count >= size.min(RING) {
                    bail!("a queue of machine {of} ran over: the cut cannot be told");
                }
                self.left.insert((of as u32, queue), (0..count).map(|at| word(item, 20 + at * 4)).collect());
            }
            other => bail!("the kernel's side said {other}"),
        }
        Ok(())
    }

    /// Gives a machine that goes on what has waited for it, in the order that it came.
    fn give_back(&mut self) -> Result<()> {
        for of in 0..self.doors.len() {
            let Some(door) = self.doors[of].as_ref().filter(|_| self.went_on[of] > 0 && !self.held[of].is_empty())
            else {
                continue;
            };
            let filled = self.shared.number(of, std::mem::offset_of!(Member, filled));
            let given = door.give_some(&mut self.held[of], filled).context("giving back what waited")?;
            self.shared.release(of, std::mem::offset_of!(Member, holding), given as u32);
        }
        Ok(())
    }

    /// Whether a machine that goes on has not all yet that waited for it.
    fn behind(&self) -> bool {
        let busy = |of: usize| self.went_on[of] > 0 && !self.held[of].is_empty();
        let behind = (0..self.doors.len()).any(busy);
        if behind {
            std::thread::sleep(Duration::from_micros(100));
        }
        behind
    }

    fn done(&mut self) -> Result<bool> {
        let here = |of: &usize| self.doors[*of].is_some();
        if (0..self.doors.len()).filter(here).any(|of| self.went_on[of] == 0 || !self.held[of].is_empty()) {
            return Ok(false);
        }
        for of in (0..self.doors.len()).filter(here) {
            if self.members.get(&(of as u32), 0)?.holding > 0 {
                return Ok(false);
            }
        }
        // It waits for what was sent before the cut and is on its way from another server.
        let expected = self.expected.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(expected) = expected.as_ref() else { return Ok(false) };
        let waited = self.known_since.get_or_insert_with(Instant::now).elapsed();
        let mut lost = vec![0; self.went.len()];
        for Sent { from, to, segments } in expected.iter().copied().filter(|sent| here(&sent.to)) {
            lost[to] += segments.saturating_sub(self.came.get(&((from * MEMBERS + to) as u32), 0)?);
        }
        if lost.iter().any(|lost| *lost > 0) && waited < ON_ITS_WAY {
            return Ok(false);
        }
        for (went, lost) in self.went.iter_mut().zip(lost) {
            went.lost_on_its_way = lost;
        }
        Ok(true)
    }

    /// What each machine had not received when it was stopped, though it had been sent: what lay in its queues, and
    /// what came after it went deaf.
    fn under_way(&mut self) -> Result<Found> {
        let mut journal = Vec::new();
        for (of, went) in self.went.iter_mut().enumerate().filter(|(of, _)| self.doors[*of].is_some()) {
            let member = self.members.get(&(of as u32), 0)?;
            if member.lost > 0 {
                bail!("{} packets for machine {of} found no room: the capture is void", member.lost);
            }
            let unread: Vec<u32> = self
                .left
                .iter()
                .filter(|((machine, _), _)| *machine == of as u32)
                .flat_map(|(_, numbers)| numbers.iter().copied())
                .filter(|number| *number > 0)
                .collect();
            if let Some(gone) =
                unread.iter().find(|number| !self.kept[of].iter().any(|packet| packet.number == **number))
            {
                bail!("packet {gone} lay in a queue of machine {of}, and is not known here");
            }
            let before = journal.len();
            journal.extend(
                self.kept[of].drain(..).filter(|packet| packet.at >= member.deaf_at || unread.contains(&packet.number)),
            );
            went.stood_still_us = (self.went_on[of] - self.stopped[of]) / 1000;
            went.stopped_at = self.stopped[of];
            went.seen = member.packets;
            went.under_way = journal.len() - before;
            went.unread = unread.len();
        }
        Ok((journal, self.went.clone()))
    }
}
