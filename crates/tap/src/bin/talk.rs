//! The test's program, run in every machine: each sends every other a stream of numbered messages over UDP, which
//! repairs nothing, and one over TCP.
//!
//! A message holds its number, a value drawn from the clock at that moment, and a chain over all values before it. So
//! after a fork it is seen at once when a machine has forgotten something that another one heard of it, when a message
//! is gone, and when one comes twice. Running the same moment again gives other values.
//!
//! `ramify-talk run MINE PEER...` talks. `ramify-talk report` says how it stands, a line for each stream.
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 7100;
const STATE: &str = "/ramify-talk.state";
const SIZE: usize = 24;

fn chained(chain: u64, value: u64) -> u64 {
    (chain ^ value).wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(17).wrapping_add(1)
}

fn value() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |now| now.as_nanos() as u64)
}

#[derive(Default)]
struct Sender {
    number: u64,
    chain: u64,
}

impl Sender {
    fn next(&mut self) -> [u8; SIZE] {
        let value = value();
        self.number += 1;
        self.chain = chained(self.chain, value);
        let mut message = [0; SIZE];
        message[..8].copy_from_slice(&self.number.to_be_bytes());
        message[8..16].copy_from_slice(&value.to_be_bytes());
        message[16..].copy_from_slice(&self.chain.to_be_bytes());
        message
    }
}

/// What became of one stream, as its receiver has it.
#[derive(Default)]
struct Stream {
    last: AtomicU64,
    chain: AtomicU64,
    /// The numbers passed over that have not come yet.
    missing: Mutex<BTreeSet<u64>>,
    /// Those that came after a later one: UDP keeps no order.
    late: AtomicU64,
    repeated: AtomicU64,
    /// The number fits and the chain does not: its sender does not remember what it said.
    forgotten: AtomicU64,
    ended: AtomicU64,
}

impl Stream {
    fn heard(&self, message: &[u8]) {
        let word = |at: usize| message.get(at..at + 8).and_then(|at| at.try_into().ok()).map_or(0, u64::from_be_bytes);
        let (number, value, chain) = (word(0), word(8), word(16));
        let last = self.last.load(Relaxed);
        let Ok(mut missing) = self.missing.lock() else { return };
        if number <= last {
            if missing.remove(&number) {
                self.late.fetch_add(1, Relaxed);
                return;
            }
            self.repeated.fetch_add(1, Relaxed);
            return;
        }
        if number > last + 1 {
            // No more than can be listed: a stream that lost this many is lost.
            missing.extend((last + 1..number).take(100_000));
        } else if chained(self.chain.load(Relaxed), value) != chain {
            self.forgotten.fetch_add(1, Relaxed);
        }
        self.last.store(number, Relaxed);
        self.chain.store(chain, Relaxed);
    }

    /// Which numbers are missing: the first runs of them.
    fn gaps(&self) -> String {
        let mut runs = Vec::<(u64, u64)>::new();
        for number in self.missing.lock().iter().flat_map(|missing| missing.iter().copied()) {
            match runs.last_mut() {
                Some((_, to)) if *to + 1 == number => *to = number,
                _ => runs.push((number, number)),
            }
        }
        let shown: Vec<_> = runs.iter().take(6).map(|(from, to)| format!("{from}-{to}")).collect();
        if shown.is_empty() { String::new() } else { format!(" gaps {} {}", runs.len(), shown.join(" ")) }
    }

    fn said(&self) -> String {
        let of = |count: &AtomicU64| count.load(Relaxed);
        format!(
            "last {} missing {} late {} repeated {} forgotten {} ended {}{}",
            of(&self.last),
            self.missing.lock().map_or(0, |missing| missing.len()),
            of(&self.late),
            of(&self.repeated),
            of(&self.forgotten),
            of(&self.ended),
            self.gaps()
        )
    }
}

fn over_tcp(connection: TcpStream, stream: Arc<Stream>) {
    let _ = connection.set_nodelay(true);
    let Ok(mut to) = connection.try_clone() else { return };
    let ends = Arc::clone(&stream);
    // As much as goes through, rather than a steady stream.
    let bulk = std::env::var_os("BULK").is_some();
    std::thread::spawn(move || {
        let mut sender = Sender::default();
        loop {
            let batch: Vec<u8> = (0..200).flat_map(|_| sender.next()).collect();
            if let Err(error) = to.write_all(&batch) {
                eprintln!("a connection ended: {error}");
                ends.ended.store(1, Relaxed);
                return;
            }
            if !bulk {
                std::thread::sleep(Duration::from_micros(500));
            }
        }
    });
    std::thread::spawn(move || {
        let (mut from, mut message) = (std::io::BufReader::with_capacity(1 << 16, connection), [0; SIZE]);
        while from.read_exact(&mut message).is_ok() {
            stream.heard(&message);
        }
        stream.ended.store(1, Relaxed);
    });
}

fn run(mine: Ipv4Addr, peers: &[Ipv4Addr], pause: Duration) -> std::io::Result<()> {
    let socket = UdpSocket::bind(SocketAddrV4::new(mine, PORT))?;
    let room: libc::c_int = 64 << 20;
    // SAFETY: the option takes one int, which outlives the call.
    unsafe {
        use std::os::fd::AsRawFd;
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVBUFFORCE,
            (&raw const room).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
    let new = || -> Vec<Arc<Stream>> { peers.iter().map(|_| Arc::default()).collect() };
    let (udp, tcp) = (new(), new());
    // Over TCP the one with the lower address listens.
    let listener = TcpListener::bind(SocketAddrV4::new(mine, PORT))?;
    let (known, streams) = (peers.to_vec(), tcp.clone());
    std::thread::spawn(move || {
        for connection in listener.incoming().flatten() {
            let from = connection.peer_addr().ok().map(|from| from.ip());
            if let Some(at) = known.iter().position(|peer| Some((*peer).into()) == from) {
                over_tcp(connection, Arc::clone(&streams[at]));
            }
        }
    });
    for (peer, stream) in peers.iter().zip(&tcp).filter(|(peer, _)| **peer < mine) {
        let connection = loop {
            match TcpStream::connect_timeout(&SocketAddrV4::new(*peer, PORT).into(), Duration::from_secs(1)) {
                Ok(connection) => break connection,
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        };
        over_tcp(connection, Arc::clone(stream));
    }
    // UDP begins when everybody listens, so that nothing is missing from the start.
    while tcp.iter().any(|stream| stream.last.load(Relaxed) == 0) {
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_secs(2));
    let refused = Arc::new(AtomicU64::new(0));
    for peer in peers.iter().copied() {
        let (socket, refused) = (socket.try_clone()?, Arc::clone(&refused));
        std::thread::spawn(move || {
            let mut sender = Sender::default();
            loop {
                let message = sender.next();
                // A message that this machine's own kernel does not take was not sent, and is tried again.
                while socket.send_to(&message, SocketAddrV4::new(peer, PORT)).is_err() {
                    refused.fetch_add(1, Relaxed);
                    std::thread::sleep(Duration::from_millis(1));
                }
                std::thread::sleep(pause);
            }
        });
    }
    let (known, streams, hearing) = (peers.to_vec(), udp.clone(), socket.try_clone()?);
    std::thread::spawn(move || {
        let mut message = [0; 2048];
        loop {
            if let Ok((size, std::net::SocketAddr::V4(from))) = hearing.recv_from(&mut message)
                && let Some(at) = known.iter().position(|peer| peer == from.ip())
            {
                streams[at].heard(&message[..size]);
            }
        }
    });
    let longest = Arc::new(Mutex::new(Duration::ZERO));
    let watched = Arc::clone(&longest);
    // How long this machine stood still at most, by its own clock, since the last look.
    std::thread::spawn(move || {
        let mut last = Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(1));
            let gone = last.elapsed();
            last = Instant::now();
            if let Ok(mut longest) = watched.lock() {
                *longest = gone.max(*longest);
            }
        }
    });
    loop {
        std::thread::sleep(Duration::from_millis(50));
        let mut said = String::new();
        for (at, peer) in peers.iter().enumerate() {
            said += &format!("udp {peer} {}\ntcp {peer} {}\n", udp[at].said(), tcp[at].said());
        }
        let still = longest.lock().map_or(0, |longest| longest.as_micros());
        said += &format!("refused {} still_us {still}\n", refused.load(Relaxed));
        std::fs::write(format!("{STATE}.new"), said)?;
        std::fs::rename(format!("{STATE}.new"), STATE)?;
    }
}

fn main() -> std::io::Result<()> {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let addresses = || words[1..].iter().filter_map(|word| word.parse().ok()).collect::<Vec<Ipv4Addr>>();
    match words.first().map(String::as_str) {
        Some("run") if addresses().len() > 1 => {
            let pause = std::env::var("PAUSE_US").ok().and_then(|word| word.parse().ok()).unwrap_or(100);
            run(addresses()[0], &addresses()[1..], Duration::from_micros(pause))
        }
        Some("report") => {
            print!("{}", std::fs::read_to_string(STATE)?);
            Ok(())
        }
        _ => {
            eprintln!("ramify-talk run MINE PEER... | ramify-talk report");
            std::process::exit(2)
        }
    }
}
