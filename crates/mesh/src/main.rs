//! The self-test's app: every member streams records to every other, over connections that are never made again.
//!
//! No record can be sent twice alike. Each holds a value drawn from the clock at that moment, and a chain over every
//! value before it. So when one side of a connection remembers something the other side no longer has done, as after
//! an inconsistent snapshot, the bytes sent anew differ from those received, and the chain breaks. With records that
//! repeat, TCP would quietly mend the damage and the test would see nothing.
//!
//! `ramify-mesh run INDEX MEMBERS` streams; `ramify-mesh report` says how it stands. `ramify-mesh drive PATH` is another
//! test, of the drive that an app can have: see [`drive`].

mod drive;

use std::io::{BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

const PORT: u16 = 7000;
const STATE: &str = "/ramify-mesh.state";
/// A record is its value, then the chain up to and with it.
const RECORD: usize = 16;
const BATCH: u64 = 64;

fn chained(chain: u64, value: u64) -> u64 {
    (chain ^ value).wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(17).wrapping_add(1)
}

/// A value that running the same moment again would not give again.
fn value() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    chained(0x5157, now.map_or(0, |now| now.as_nanos() as u64))
}

fn address(index: u32) -> SocketAddr {
    (Ipv4Addr::new(10, 200, 0, index as u8), PORT).into()
}

#[derive(Default)]
struct Shared {
    received: Vec<AtomicU64>,
    broken: AtomicBool,
}

fn stream(shared: &Arc<Shared>, connection: TcpStream, peer: u32) -> std::io::Result<()> {
    connection.set_nodelay(true)?;
    let mut to = connection.try_clone()?;
    let sending = Arc::clone(shared);
    std::thread::spawn(move || {
        let mut chain = 0u64;
        loop {
            let mut batch = Vec::with_capacity(BATCH as usize * RECORD);
            for _ in 0..BATCH {
                let value = value();
                chain = chained(chain, value);
                batch.extend_from_slice(&value.to_be_bytes());
                batch.extend_from_slice(&chain.to_be_bytes());
            }
            if let Err(error) = to.write_all(&batch) {
                eprintln!("sending to {peer}: {error}");
                return sending.broken.store(true, Relaxed);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    let receiving = Arc::clone(shared);
    std::thread::spawn(move || {
        let mut from = BufReader::with_capacity(1 << 16, connection);
        let mut record = [0u8; RECORD];
        let mut chain = 0u64;
        for number in 0u64.. {
            let whole = from.read_exact(&mut record);
            let (value, says) = record.split_at(RECORD / 2);
            chain = chained(chain, value.try_into().map_or(0, u64::from_be_bytes));
            if whole.is_err() || says != chain.to_be_bytes() {
                eprintln!("from {peer}: record {number} is wrong or missing ({whole:?})");
                return receiving.broken.store(true, Relaxed);
            }
            receiving.received[peer as usize].store(number + 1, Relaxed);
        }
    });
    Ok(())
}

fn run(index: u32, members: u32) -> std::io::Result<()> {
    let shared = Arc::new(Shared {
        received: (0..=members).map(|_| AtomicU64::new(0)).collect(),
        broken: AtomicBool::new(false),
    });
    let listener = TcpListener::bind(address(index))?;
    let accepting = Arc::clone(&shared);
    std::thread::spawn(move || {
        for connection in listener.incoming().flatten() {
            if let Ok(SocketAddr::V4(from)) = connection.peer_addr() {
                let _ = stream(&accepting, connection, u32::from(from.ip().octets()[3]));
            }
        }
    });
    for peer in 1..index {
        loop {
            match TcpStream::connect_timeout(&address(peer), Duration::from_secs(1)) {
                Ok(connection) => break stream(&shared, connection, peer)?,
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        }
    }
    // The last time this program was held still for longer than a scheduler would.
    let (mut last, mut gap) = (Instant::now(), Duration::ZERO);
    loop {
        std::thread::sleep(Duration::from_millis(10));
        if last.elapsed() > Duration::from_millis(50) {
            gap = last.elapsed();
        }
        last = Instant::now();
        let received: Vec<String> = (1..=members)
            .filter(|&peer| peer != index)
            .map(|peer| shared.received[peer as usize].load(Relaxed).to_string())
            .collect();
        let broken = u8::from(shared.broken.load(Relaxed));
        std::fs::write(format!("{STATE}.new"), format!("{broken} {} {}", gap.as_millis(), received.join(" ")))?;
        std::fs::rename(format!("{STATE}.new"), STATE)?;
    }
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["run", index, members] => match (index.parse(), members.parse()) {
            (Ok(index), Ok(members)) => run(index, members),
            _ => Err(std::io::Error::other("the index and the number of members are numbers")),
        },
        ["report"] => {
            println!("{}", std::fs::read_to_string(STATE)?);
            Ok(())
        }
        ["drive", path] => drive::run(path.as_ref(), false),
        ["drive", path, "careless"] => drive::run(path.as_ref(), true),
        _ => Err(std::io::Error::other("usage: ramify-mesh run INDEX MEMBERS | report | drive PATH")),
    }
}
