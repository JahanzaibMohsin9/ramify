//! The private network of a cluster, carried by the agent itself.
//!
//! Every member has a fixed address on a TUN device. Packets go between members over UDP, to whatever real addresses
//! the members have at the moment, so a fork can get new real addresses while the app's connections see no change.
//! It needs nothing from the machine's image: no `ip`, no `nft`, no `tc`.
//!
//! The gate and the link rules live on this path too. A packet that has arrived but not been delivered waits in this
//! process's memory, so a snapshot keeps it, as a real network keeps what is on the wire.

use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::fs::File;
use std::hash::{BuildHasher, RandomState};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

const PORT: u16 = 7946;
const MAGIC: [u8; 4] = *b"rmfy";
const HEADER: usize = 4 + 2 + 2 + 8 + 8 + 8;
/// The 1450 bytes of a Virtax net device, less IPv4, UDP and our header.
const MTU: usize = 1450 - 20 - 8 - HEADER;
/// Packets held for delivery at most: past it the newest is dropped, as a full switch would.
const MOST_WAITING: usize = 65_536;

#[derive(Clone, Copy, Debug, Default)]
pub struct Rule {
    pub cut: bool,
    pub delay: Duration,
    pub jitter: Duration,
    /// In thousandths.
    pub loss: u32,
    pub duplicate: u32,
}

/// What goes before each packet on its way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Header {
    from: u16,
    /// Who it is for. A machine's snapshot has the packets its network card had yet to send, and a fork sends them on,
    /// to a real address that by then may be another member's.
    to: u16,
    universe: u64,
    /// The life of the sender's agent.
    life: u64,
    /// Counted from 1, for each receiver on its own.
    number: u64,
}

impl Header {
    fn write(self, to: &mut [u8]) {
        to[..4].copy_from_slice(&MAGIC);
        to[4..6].copy_from_slice(&self.from.to_be_bytes());
        to[6..8].copy_from_slice(&self.to.to_be_bytes());
        for (field, at) in [(self.universe, 8), (self.life, 16), (self.number, 24)] {
            to[at..at + 8].copy_from_slice(&field.to_be_bytes());
        }
    }

    /// The header of what arrived, when it is one of ours and carries something.
    fn read(arrived: &[u8]) -> Option<Self> {
        if arrived.len() <= HEADER || arrived[..4] != MAGIC {
            return None;
        }
        let short = |at: usize| u16::from_be_bytes([arrived[at], arrived[at + 1]]);
        let long = |at: usize| arrived[at..at + 8].iter().fold(0u64, |long, &byte| long << 8 | u64::from(byte));
        Some(Self { from: short(4), to: short(6), universe: long(8), life: long(16), number: long(24) })
    }
}

/// What went to and came from one other member, since the cluster was first made: forks count on.
#[derive(Clone, Copy, Debug, Default)]
pub struct Flow {
    /// Counted before a packet leaves, so that it is never behind what the other side has counted as arrived.
    pub sent: u64,
    /// Every arrival, a repeated one too.
    pub arrived: u64,
    /// The highest number that arrived. The sender numbers its packets to each member from 1, so this can never be
    /// ahead of what it has sent: not in a consistent snapshot, whatever the network loses, repeats or reorders.
    pub latest: u64,
    /// The life of the other's agent that the arrivals are from.
    pub life: u64,
}

#[derive(Debug, Default)]
pub struct Counts {
    pub sent: AtomicU64,
    pub delivered: AtomicU64,
    pub dropped: AtomicU64,
}

struct Waiting {
    due: Instant,
    order: u64,
    packet: Box<[u8]>,
}
impl PartialEq for Waiting {
    fn eq(&self, other: &Self) -> bool {
        self.order == other.order
    }
}
impl Eq for Waiting {}
impl PartialOrd for Waiting {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Waiting {
    /// The heap gives the greatest first: the one due soonest, then the one that came first.
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (other.due, other.order).cmp(&(self.due, self.order))
    }
}

#[derive(Default)]
struct Queue {
    waiting: BinaryHeap<Waiting>,
    rules: HashMap<u32, Rule>,
    /// Members whose packets wait until they are let go, and those packets.
    held: HashSet<u32>,
    kept: Vec<(u32, Box<[u8]>)>,
    order: u64,
    random: u64,
}

impl Queue {
    /// Whether something of this many in a thousand happens now (xorshift: fast, and needs no quality).
    fn chance(&mut self, thousandths: u32) -> bool {
        thousandths > 0 && self.next() % 1000 < u64::from(thousandths)
    }
    fn next(&mut self) -> u64 {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        self.random
    }
    /// Holds the packets of these members from now on, and lets go those of the others.
    fn hold(&mut self, from: impl IntoIterator<Item = u32>) {
        self.held = from.into_iter().collect();
        for (from, packet) in std::mem::take(&mut self.kept) {
            if self.held.contains(&from) {
                self.kept.push((from, packet));
            } else {
                self.push(Rule::default(), &packet);
            }
        }
    }
    fn arrive(&mut self, from: u32, rule: Rule, packet: &[u8]) {
        if self.held.contains(&from) {
            self.kept.push((from, packet.into()));
        } else {
            self.push(rule, packet);
        }
    }
    fn push(&mut self, rule: Rule, packet: &[u8]) {
        let jitter = match rule.jitter.as_micros() as u64 {
            0 => 0,
            most => self.next() % most,
        };
        self.order += 1;
        self.waiting.push(Waiting {
            due: Instant::now() + rule.delay + Duration::from_micros(jitter),
            order: self.order,
            packet: packet.into(),
        });
    }
}

#[derive(Clone, Default)]
struct Peers {
    universe: u64,
    addresses: HashMap<u32, SocketAddr>,
}

pub struct Overlay {
    pub index: u32,
    pub life: u64,
    tun: File,
    socket: UdpSocket,
    peers: Mutex<Peers>,
    flows: Mutex<BTreeMap<u32, Flow>>,
    queue: Mutex<Queue>,
    arrived: Condvar,
    /// True while open. Every packet that passes in or out does so with this held, so once it has been closed nothing
    /// is under way.
    gate: Mutex<bool>,
    opened: Condvar,
    pub counts: Counts,
}

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Overlay {
    pub fn start(index: u32) -> Result<Arc<Self>> {
        let tun = open_tun("ramify0", ramify_wire::overlay_address(index)).context("the overlay's TUN device")?;
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, PORT)).context("the overlay's UDP port")?;
        grow_buffers(&socket);
        let overlay = Arc::new(Self {
            index,
            life: RandomState::new().hash_one(index),
            tun,
            socket,
            peers: Mutex::default(),
            flows: Mutex::default(),
            queue: Mutex::new(Queue { random: 0x9e37_79b9_7f4a_7c15 ^ u64::from(index), ..Queue::default() }),
            arrived: Condvar::new(),
            gate: Mutex::new(true),
            opened: Condvar::new(),
            counts: Counts::default(),
        });
        for (name, run) in [
            ("overlay-out", Self::carry_out as fn(&Self) -> Result<()>),
            ("overlay-in", Self::take_in),
            ("overlay-deliver", Self::deliver),
        ] {
            let overlay = Arc::clone(&overlay);
            std::thread::Builder::new().name(name.into()).spawn(move || {
                if let Err(error) = run(&overlay) {
                    // Without its network the machine would only look partitioned: better to end and be seen.
                    eprintln!("{name} ended: {error:#}");
                    std::process::exit(1);
                }
            })?;
        }
        Ok(overlay)
    }

    pub fn set_peers(&self, universe: u64, members: impl IntoIterator<Item = (u32, Ipv4Addr)>) {
        let addresses =
            members.into_iter().map(|(index, address)| (index, SocketAddr::from((address, PORT)))).collect();
        *lock(&self.peers) = Peers { universe, addresses };
    }

    pub fn universe(&self) -> u64 {
        lock(&self.peers).universe
    }

    pub fn flows(&self) -> BTreeMap<u32, Flow> {
        lock(&self.flows).clone()
    }

    pub fn set_rules(&self, rules: HashMap<u32, Rule>) {
        lock(&self.queue).rules = rules;
        self.arrived.notify_all();
    }

    pub fn hold(&self, from: impl IntoIterator<Item = u32>) {
        lock(&self.queue).hold(from);
        self.arrived.notify_all();
    }

    /// Once this returns, no packet of the app's leaves the machine and none reaches the app, until
    /// [`open`](Self::open). What still arrives was sent before its sender closed, and waits in the queue.
    pub fn close(&self) {
        *lock(&self.gate) = false;
    }

    pub fn open(&self) {
        *lock(&self.gate) = true;
        self.opened.notify_all();
    }

    pub fn waiting(&self) -> usize {
        let queue = lock(&self.queue);
        queue.waiting.len() + queue.kept.len()
    }

    fn pass(&self) -> MutexGuard<'_, bool> {
        let gate = lock(&self.gate);
        self.opened.wait_while(gate, |open| !*open).unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn carry_out(&self) -> Result<()> {
        let mut buffer = [0u8; HEADER + 2048];
        loop {
            wait_readable(self.tun.as_raw_fd())?;
            // The packet is read with the gate held open, so one the app sent is either still in the device's own
            // queue, which the snapshot keeps, or already on its way.
            let _open = self.pass();
            let length = match (&self.tun).read(&mut buffer[HEADER..]) {
                Ok(length) => length,
                Err(error) if again(&error) => continue,
                Err(error) => return Err(error).context("reading the TUN device"),
            };
            let packet = &buffer[HEADER..HEADER + length];
            if length < 20 || packet[0] >> 4 != 4 || packet[16..19] != [10, 200, 0] {
                continue;
            }
            let to = u32::from(packet[19]);
            let (universe, address) = {
                let peers = lock(&self.peers);
                (peers.universe, peers.addresses.get(&to).copied())
            };
            let Some(address) = address else {
                self.counts.dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            let number = {
                let mut flows = lock(&self.flows);
                let flow = flows.entry(to).or_default();
                flow.sent += 1;
                flow.sent
            };
            Header { from: self.index as u16, to: to as u16, universe, life: self.life, number }.write(&mut buffer);
            // A send that fails is a packet lost on the way, which every app on a network has to live with.
            let sent = self.socket.send_to(&buffer[..HEADER + length], address).is_ok();
            let count = if sent { &self.counts.sent } else { &self.counts.dropped };
            count.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn take_in(&self) -> Result<()> {
        let mut buffer = [0u8; HEADER + 2048];
        loop {
            let length = match self.socket.recv_from(&mut buffer) {
                Ok((length, _)) => length,
                // An ICMP answer to something sent earlier: nothing to do with what arrives.
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused || again(&error) => continue,
                Err(error) => return Err(error).context("receiving on the overlay's port"),
            };
            let Some(header) = Header::read(&buffer[..length]) else { continue };
            // Real addresses are used again once a fork is gone, so a packet has to say whom it is for, and in which
            // universe.
            if u32::from(header.to) != self.index || header.universe != self.universe() {
                self.counts.dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let from = u32::from(header.from);
            let mut queue = lock(&self.queue);
            let rule = queue.rules.get(&from).copied().unwrap_or_default();
            {
                let mut flows = lock(&self.flows);
                let flow = flows.entry(from).or_default();
                if flow.life != header.life {
                    (flow.life, flow.arrived, flow.latest) = (header.life, 0, 0);
                }
                flow.arrived += 1;
                flow.latest = flow.latest.max(header.number);
            }
            if rule.cut || queue.waiting.len() + queue.kept.len() >= MOST_WAITING || queue.chance(rule.loss) {
                self.counts.dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let packet = &buffer[HEADER..length];
            queue.arrive(from, rule, packet);
            if queue.chance(rule.duplicate) {
                queue.arrive(from, rule, packet);
            }
            drop(queue);
            self.arrived.notify_one();
        }
    }

    fn deliver(&self) -> Result<()> {
        loop {
            {
                let mut queue = lock(&self.queue);
                loop {
                    let now = Instant::now();
                    match queue.waiting.peek().map(|next| next.due) {
                        Some(due) if due <= now => break,
                        Some(due) => {
                            let waited = self.arrived.wait_timeout(queue, due - now);
                            queue = waited.unwrap_or_else(std::sync::PoisonError::into_inner).0;
                        }
                        None => {
                            queue = self.arrived.wait(queue).unwrap_or_else(std::sync::PoisonError::into_inner);
                        }
                    }
                }
            }
            // Taken off the queue only with the gate open: a packet is always either in the queue or in the machine.
            let _open = self.pass();
            let Some(next) = lock(&self.queue).waiting.pop() else { continue };
            match (&self.tun).write(&next.packet) {
                // The device takes a packet whole or not at all.
                Ok(written) if written == next.packet.len() => self.counts.delivered.fetch_add(1, Ordering::Relaxed),
                _ => self.counts.dropped.fetch_add(1, Ordering::Relaxed),
            };
        }
    }
}

fn again(error: &std::io::Error) -> bool {
    matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted)
}

fn wait_readable(fd: i32) -> Result<()> {
    let mut poll = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    // SAFETY: one pollfd, valid for the call.
    let answer = unsafe { libc::poll(&mut poll, 1, -1) };
    if answer < 0 {
        let error = std::io::Error::last_os_error();
        if !again(&error) {
            return Err(error).context("waiting for the TUN device");
        }
    }
    Ok(())
}

fn grow_buffers(socket: &UdpSocket) {
    let size: libc::c_int = 4 << 20;
    for option in [libc::SO_RCVBUFFORCE, libc::SO_SNDBUFFORCE] {
        // SAFETY: the option takes an int, which is what it is given. A refusal leaves the default size.
        unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                option,
                (&raw const size).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
}

fn open_tun(name: &str, address: Ipv4Addr) -> Result<File> {
    let check = |answer: libc::c_int, what: &str| match answer {
        ..0 => bail!("{what}: {}", std::io::Error::last_os_error()),
        _ => Ok(answer),
    };
    let inet = |address: Ipv4Addr| {
        // SAFETY: sockaddr_in is plain data, and sockaddr is the same size.
        unsafe {
            let mut at: libc::sockaddr_in = std::mem::zeroed();
            at.sin_family = libc::AF_INET as libc::sa_family_t;
            at.sin_addr.s_addr = u32::from(address).to_be();
            std::mem::transmute::<libc::sockaddr_in, libc::sockaddr>(at)
        }
    };
    // SAFETY: each ioctl is given the ifreq it reads, with the field it reads set; the descriptors are checked, and
    // the TUN one is owned by the File from then on.
    unsafe {
        let tun = check(
            libc::open(c"/dev/net/tun".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC | libc::O_NONBLOCK),
            "/dev/net/tun",
        )?;
        let tun = File::from_raw_fd(tun);
        let mut request: libc::ifreq = std::mem::zeroed();
        for (to, from) in request.ifr_name.iter_mut().zip(name.bytes()) {
            *to = from as libc::c_char;
        }
        request.ifr_ifru.ifru_flags = (libc::IFF_TUN | libc::IFF_NO_PI) as libc::c_short;
        check(libc::ioctl(tun.as_raw_fd(), libc::TUNSETIFF as _, &mut request), "TUNSETIFF")?;
        let control = check(libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0), "a socket")?;
        let _control = std::os::fd::OwnedFd::from_raw_fd(control);
        request.ifr_ifru.ifru_addr = inet(address);
        check(libc::ioctl(control, libc::SIOCSIFADDR as _, &mut request), "the address")?;
        request.ifr_ifru.ifru_addr = inet(Ipv4Addr::new(255, 255, 255, 0));
        check(libc::ioctl(control, libc::SIOCSIFNETMASK as _, &mut request), "the netmask")?;
        request.ifr_ifru.ifru_mtu = MTU as libc::c_int;
        check(libc::ioctl(control, libc::SIOCSIFMTU as _, &mut request), "the MTU")?;
        request.ifr_ifru.ifru_flags = (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short;
        check(libc::ioctl(control, libc::SIOCSIFFLAGS as _, &mut request), "bringing it up")?;
        Ok(tun)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_header_reads_back_as_it_was_written() {
        let header = Header { from: 3, to: 254, universe: u64::MAX - 1, life: 1 << 40, number: 7390 };
        let mut packet = [0u8; HEADER + 1];
        header.write(&mut packet);
        assert_eq!(Header::read(&packet), Some(header));
        assert_eq!(Header::read(&packet[..HEADER]), None, "it carries nothing");
        packet[0] = 0;
        assert_eq!(Header::read(&packet), None, "it is not ours");
    }

    #[test]
    fn packets_come_out_in_the_order_they_came_in_when_no_rule_delays_them() {
        let mut queue = Queue { random: 7, ..Queue::default() };
        for byte in 0..50u8 {
            queue.push(Rule::default(), &[byte]);
        }
        let out: Vec<u8> = std::iter::from_fn(|| queue.waiting.pop()).map(|next| next.packet[0]).collect();
        assert_eq!(out, (0..50).collect::<Vec<u8>>());
    }

    #[test]
    fn a_delayed_packet_waits_behind_one_that_came_later() {
        let mut queue = Queue { random: 7, ..Queue::default() };
        queue.push(Rule { delay: Duration::from_secs(1), ..Rule::default() }, &[1]);
        queue.push(Rule::default(), &[2]);
        assert_eq!(queue.waiting.pop().map(|next| next.packet[0]), Some(2));
    }

    #[test]
    fn what_was_held_comes_out_in_order_once_it_is_let_go() {
        let mut queue = Queue { random: 7, ..Queue::default() };
        queue.hold([1, 2]);
        for (from, byte) in [(1, 1), (2, 2), (3, 3), (1, 4), (2, 5)] {
            queue.arrive(from, Rule::default(), &[byte]);
        }
        let out = |queue: &mut Queue| -> Vec<u8> {
            std::iter::from_fn(|| queue.waiting.pop()).map(|next| next.packet[0]).collect()
        };
        assert_eq!(out(&mut queue), [3]);
        queue.hold([2]);
        assert_eq!(out(&mut queue), [1, 4]);
        queue.hold([]);
        queue.arrive(2, Rule::default(), &[6]);
        assert_eq!(out(&mut queue), [2, 5, 6]);
    }

    #[test]
    fn chance_is_never_at_nought_always_at_a_thousand_and_about_right_between() {
        let mut queue = Queue { random: 7, ..Queue::default() };
        assert!((0..1000).all(|_| !queue.chance(0)));
        assert!((0..1000).all(|_| queue.chance(1000)));
        let hits = (0..100_000).filter(|_| queue.chance(100)).count();
        assert!((9_000..11_000).contains(&hits), "{hits}");
    }
}
