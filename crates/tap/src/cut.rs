//! The user's side of `bpf/cut.bpf.c`: keeps what is under way at the cut, and gives back what had to wait for it.
use std::collections::{BTreeMap, VecDeque};
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use aya::maps::{Array, HashMap, MapData, RingBuf};
use aya::programs::{LinkOrder, SchedClassifier, TcAttachType, TracePoint, tc::TcAttachOptions};
use aya::{Ebpf, EbpfLoader, Pod};
use serde::Serialize;

use crate::host::Seat;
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
    unused: u32,
}
// SAFETY: plain numbers, without padding.
unsafe impl Pod for Member {}

/// How the capture went for one machine.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Went {
    pub stood_still_us: u64,
    /// Since the first machine was stopped.
    pub stopped_after_us: u64,
    /// Packets for it from other machines while the capture went on, and how many of them were under way at the cut.
    pub seen: u64,
    pub under_way: usize,
    /// Of those, the ones that lay unread in its own queues.
    pub unread: usize,
    /// Packets that waited here for it, and how many of those came from behind the cut.
    pub waited: usize,
    pub from_behind: usize,
}

pub struct Cut {
    // Held for its links: when it goes, the programs leave the kernel.
    _programs: Ebpf,
    over: Arc<AtomicBool>,
    reader: std::thread::JoinHandle<Result<(Vec<Packet>, Vec<Went>)>>,
}

impl Cut {
    /// Puts the programs in place. From here on every packet between the machines is kept until it is known whether
    /// the cut finds it under way.
    pub fn arm(seats: &[Seat]) -> Result<Self> {
        let mut programs = EbpfLoader::new().load(CUT).context("loading the kernel's programs")?;
        let taken = |map: Option<aya::maps::Map>| map.ok_or_else(|| anyhow!("the programs lack a map"));
        let map = taken(programs.take_map("members"))?;
        let shared = Shared::of(&map)?;
        let mut members: Array<MapData, Member> = Array::try_from(map)?;
        for (at, seat) in seats.iter().enumerate() {
            members.set(at as u32, Member { pairs: seat.pairs, ..Member::default() }, 0)?;
        }
        for (name, of) in [("taps", (|seat| seat.index) as fn(&Seat) -> u32), ("monitors", |seat| seat.monitor)] {
            let map = programs.map_mut(name).ok_or_else(|| anyhow!("the programs lack {name}"))?;
            let mut map: HashMap<_, u32, u32> = HashMap::try_from(map)?;
            for (at, seat) in seats.iter().enumerate() {
                map.insert(of(seat), at as u32, 0)?;
            }
        }
        let out = RingBuf::try_from(taken(programs.take_map("out"))?)?;
        for (program, call) in [("asked", "sys_enter_ioctl"), ("answered", "sys_exit_ioctl")] {
            let program: &mut TracePoint = programs.program_mut(program).context("a program is missing")?.try_into()?;
            program.load()?;
            program.attach("syscalls", call)?;
        }
        let program: &mut SchedClassifier =
            programs.program_mut("to_the_machine").context("a program is missing")?.try_into()?;
        program.load()?;
        for seat in seats {
            let first = TcAttachOptions::TcxOrder(LinkOrder::first());
            program.attach_with_options(&seat.tap, TcAttachType::Egress, first)?;
        }
        let doors = seats.iter().map(|seat| Door::open(seat.index)).collect::<Result<Vec<_>, _>>()?;
        let over = Arc::new(AtomicBool::new(false));
        let mut reader = Reader {
            members,
            shared,
            doors,
            kept: seats.iter().map(|_| VecDeque::new()).collect(),
            held: seats.iter().map(|_| VecDeque::new()).collect(),
            most: seats.iter().map(|seat| RING * seat.pairs as usize * 2).collect(),
            left: BTreeMap::new(),
            stopped: vec![0; seats.len()],
            went_on: vec![0; seats.len()],
            went: vec![Went::default(); seats.len()],
        };
        let ends = Arc::clone(&over);
        let reader = std::thread::spawn(move || reader.read(out, &ends));
        Ok(Self { _programs: programs, over, reader })
    }

    /// What ends the capture when it is set, though not every machine is captured: whatever waits goes on its way.
    #[must_use]
    pub fn ends(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.over)
    }

    /// Waits until every machine is captured and has all that waited for it, and gives what was under way. Call it
    /// when Virtax has been asked for the captures. The programs are gone when it returns.
    pub fn finish(self, within: Duration) -> Result<(Vec<Packet>, Vec<Went>)> {
        let until = Instant::now() + within;
        while !self.reader.is_finished() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(1));
        }
        self.over.store(true, Relaxed);
        self.reader.join().map_err(|_| anyhow!("the reader of the cut fell over"))?
    }
}

struct Reader {
    members: Array<MapData, Member>,
    /// The same members, as memory: to count at the same moment as the kernel's side does.
    shared: Shared<Member>,
    doors: Vec<Door>,
    /// For each machine the last packets given to it, more than its queues can hold: whatever is older it has had.
    kept: Vec<VecDeque<Packet>>,
    held: Vec<VecDeque<Packet>>,
    most: Vec<usize>,
    left: BTreeMap<(u32, u32), Vec<u32>>,
    stopped: Vec<u64>,
    went_on: Vec<u64>,
    went: Vec<Went>,
}

impl Reader {
    fn read(&mut self, mut out: RingBuf<MapData>, over: &AtomicBool) -> Result<(Vec<Packet>, Vec<Went>)> {
        let result: Result<()> = (|| loop {
            let mut some = false;
            while let Some(item) = out.next() {
                some = true;
                self.take(&item)?;
            }
            self.give_back()?;
            if self.done()? {
                return Ok(());
            }
            if over.load(Relaxed) {
                return Err(anyhow!("not every machine was captured in time"));
            }
            if !some && !self.behind() {
                let mut waits = libc::pollfd { fd: out.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                // SAFETY: one descriptor, which outlives the call.
                unsafe { libc::poll(&raw mut waits, 1, 1) };
            }
        })();
        if let Err(error) = result {
            // Nobody waits here for ever: what is held goes on its way, and the capture is void.
            for (door, held) in self.doors.iter().zip(&self.held) {
                for packet in held {
                    let _ = door.give(packet);
                }
            }
            return Err(error);
        }
        self.under_way()
    }

    fn take(&mut self, item: &[u8]) -> Result<()> {
        let (kind, of) = (word(item, 0), word(item, 4) as usize);
        if of >= self.doors.len() {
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
            GOES_ON => self.went_on[of] = long(item, 8),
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
            if self.went_on[of] == 0 || self.held[of].is_empty() {
                continue;
            }
            let filled = self.shared.number(of, std::mem::offset_of!(Member, filled));
            let given = self.doors[of].give_some(&mut self.held[of], filled).context("giving back what waited")?;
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

    fn done(&self) -> Result<bool> {
        if self.went_on.contains(&0) || self.held.iter().any(|held| !held.is_empty()) {
            return Ok(false);
        }
        for of in 0..self.doors.len() {
            if self.members.get(&(of as u32), 0)?.holding > 0 {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// What each machine had not received when it was stopped, though it had been sent: what lay in its queues, and
    /// what came after it went deaf.
    fn under_way(&mut self) -> Result<(Vec<Packet>, Vec<Went>)> {
        let first = self.stopped.iter().copied().min().unwrap_or_default();
        let mut journal = Vec::new();
        for (of, went) in self.went.iter_mut().enumerate() {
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
            went.stopped_after_us = (self.stopped[of] - first) / 1000;
            went.seen = member.packets;
            went.under_way = journal.len() - before;
            went.unread = unread.len();
        }
        Ok((journal, std::mem::take(&mut self.went)))
    }
}
