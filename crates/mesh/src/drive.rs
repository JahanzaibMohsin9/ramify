//! Whether an app's drive keeps its promises, and only those: what was flushed is there after a power cut, whole, and
//! what was not may be missing, in any combination.
//!
//! `ramify-mesh drive PATH` looks at what the last life of this machine left at PATH, says so, and then goes on writing
//! until it is killed or the power goes. It ends with 1 when a promise was broken. What was promised is noted on the
//! machine's own disk, which loses nothing that was flushed. `careless` after PATH writes past the
//! kernel's memory, and promises as soon as the drive has answered, without a flush: the control. On a disk that keeps
//! all it is given, that goes well.

use std::fs::{self, File, OpenOptions};
use std::io::{Error, Result};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::time::Duration;

const BLOCK: usize = 4096;
/// How many blocks each file has. One is written round and round, and never flushed.
const ROUND: u64 = 2048;
const NOTED: &str = "/ramify-drive";
const O_DIRECT: i32 = 0o40000;

/// A block of memory at an address that direct writes can start from.
#[repr(align(4096))]
struct Block([u8; BLOCK]);

/// A number, all over the block.
fn block(number: u64) -> Block {
    let mut block = Block([0; BLOCK]);
    block.0.as_chunks_mut::<8>().0.fill(number.to_le_bytes());
    block
}

/// The number that a block is full of; an error when it is not one number.
fn number(file: &File, index: u64, what: &str) -> Result<u64> {
    let mut block = [0; BLOCK];
    file.read_exact_at(&mut block, index * BLOCK as u64)?;
    let words = block.as_chunks::<8>().0;
    if words.iter().any(|word| *word != words[0]) {
        return Err(Error::other(format!("block {index} of {what} is torn")));
    }
    Ok(u64::from_le_bytes(words[0]))
}

/// Says that something is lasting, and makes that lasting too.
fn note(what: &str, number: u64) -> Result<()> {
    let file = OpenOptions::new().write(true).create(true).truncate(false).open(format!("{NOTED}-{what}"))?;
    file.write_all_at(&number.to_le_bytes(), 0)?;
    file.sync_data()
}

fn noted(what: &str) -> u64 {
    let bytes = fs::read(format!("{NOTED}-{what}")).unwrap_or_default();
    bytes.try_into().map_or(0, u64::from_le_bytes)
}

/// What the last life left. The first one left nothing, and that is well.
fn look(at: &Path) -> Result<String> {
    let (flushed, replaced) = (noted("flushed"), noted("replaced"));
    if flushed == 0 {
        return Ok("nothing was promised yet".into());
    }
    let log = File::open(at.join("log"))?;
    for index in 0..flushed {
        let found = number(&log, index, "log").unwrap_or(0);
        if found != index + 1 {
            return Err(Error::other(format!("record {} of {flushed} was flushed, and is {found}", index + 1)));
        }
    }
    let now = number(&File::open(at.join("replaced"))?, 0, "replaced")?;
    if now < replaced {
        return Err(Error::other(format!("a file was replaced by its version {replaced}, and is version {now}")));
    }
    let round = File::open(at.join("round"))?;
    let mut numbers = (0..ROUND).map(|index| number(&round, index, "round")).collect::<Result<Vec<_>>>()?;
    numbers.sort_unstable();
    // Each block had its number later than all that are lower. A gap is a write that was lost while a later one was not.
    let newest = numbers.last().copied().unwrap_or(0);
    let gaps = (newest.saturating_sub(ROUND) + 1..=newest).filter(|one| numbers.binary_search(one).is_err()).count();
    Ok(format!(
        "all {flushed} flushed records are there; of the last {ROUND} unflushed ones, {gaps} are missing before the newest"
    ))
}

pub fn run(at: &Path, careless: bool) -> Result<()> {
    fs::create_dir_all(at)?;
    match look(at) {
        Ok(says) => println!("{says}"),
        Err(error) => {
            println!("BROKEN: {error}");
            std::process::exit(1);
        }
    }
    let open = |name: &str, flags: i32| {
        OpenOptions::new().read(true).write(true).create(true).truncate(false).custom_flags(flags).open(at.join(name))
    };
    // Files of their full size, so that a later write changes nothing but its block.
    for name in ["log", "round"] {
        let whole = open(name, 0)?;
        if whole.metadata()?.len() == 0 {
            whole.write_all_at(&vec![0; ROUND as usize * BLOCK], 0)?;
            whole.sync_all()?;
            File::open(at)?.sync_all()?;
        }
    }
    let (log, round) = (open("log", if careless { O_DIRECT } else { 0 })?, open("round", O_DIRECT)?);
    let reader = File::open(at.join("round"))?;
    let newest = (0..ROUND).map(|index| number(&reader, index, "round")).collect::<Result<Vec<_>>>()?;
    let mut next = newest.into_iter().max().unwrap_or(0) + 1;
    std::thread::spawn(move || -> Result<()> {
        loop {
            round.write_all_at(&block(next).0, (next % ROUND) * BLOCK as u64)?;
            next += 1;
            std::thread::sleep(Duration::from_micros(200));
        }
    });
    let folder = at.to_owned();
    std::thread::spawn(move || -> Result<()> {
        for version in noted("replaced") + 1.. {
            let new = folder.join("new");
            fs::write(&new, block(version).0)?;
            File::open(&new)?.sync_all()?;
            fs::rename(&new, folder.join("replaced"))?;
            File::open(&folder)?.sync_all()?;
            note("replaced", version)?;
            std::thread::sleep(Duration::from_millis(40));
        }
        Ok(())
    });
    for index in noted("flushed").. {
        log.write_all_at(&block(index + 1).0, index * BLOCK as u64)?;
        if !careless {
            log.sync_data()?;
        }
        note("flushed", index + 1)?;
        // Long enough for writes of the others to be in the cache when the power goes.
        std::thread::sleep(Duration::from_millis(30));
    }
    Ok(())
}
