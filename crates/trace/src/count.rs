//! Counting calls in the kernel: a small BPF program is attached to the first instruction of every function, through the
//! program's file. So it counts in every process that runs that file, also in one that is started later.

use std::ffi::{CStr, CString};
use std::io::Error;
use std::ops::Range;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

use anyhow::{Context, Result};

use crate::symbols::{Function, Program};

const MAP_CREATE: libc::c_long = 0;
const MAP_LOOKUP: libc::c_long = 1;
const PROG_LOAD: libc::c_long = 5;
const LINK_CREATE: libc::c_long = 28;
const ARRAY: u32 = 2;
const STACKS: u32 = 7;
/// What the kernel says of an instruction that it cannot stand in for. It has no name outside the kernel.
const NOT_SUPPORTED: i32 = 524;
/// With more of them than this, something else is wrong.
const MOST_LEFT: usize = 200;
/// How many callers are looked at.
const DEEP: usize = 64;
const KPROBE: u32 = 2;
const UPROBE_MULTI: u32 = 48;

/// How often a function was called, and when first and last, in the nanoseconds of the machine's monotonic clock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct Calls {
    pub count: u64,
    pub first_ns: u64,
    pub last_ns: u64,
    /// The stack of the last call, or an error, and the address that call returns to.
    pub stack: i64,
    pub caller: u64,
}

pub struct Counter {
    map: OwnedFd,
    stacks: OwnedFd,
    /// The functions that the kernel cannot watch, by their place among those given.
    pub left: Vec<usize>,
    next: OwnedFd,
    log: OwnedFd,
    _links: Vec<OwnedFd>,
    size: usize,
}

/// One call to the kernel's BPF, whose argument is the start of a union of 144 bytes.
fn bpf(command: libc::c_long, words: &[u32]) -> std::io::Result<i32> {
    let mut argument = [0u32; 36];
    argument[..words.len()].copy_from_slice(words);
    // SAFETY: the argument outlives the call, and every address in it is one of the caller's, which outlive it too.
    let answer = unsafe {
        libc::syscall(libc::SYS_bpf, command, argument.as_mut_ptr(), std::mem::size_of_val(&argument) as libc::c_ulong)
    };
    if answer < 0 { Err(Error::last_os_error()) } else { Ok(answer as i32) }
}

/// The machine's monotonic clock, as the kernel's program reads it.
pub fn now() -> u64 {
    // SAFETY: the call gets a timespec of its own.
    let now = unsafe {
        let mut now: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now);
        now
    };
    now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
}

fn owned(fd: i32) -> OwnedFd {
    // SAFETY: the kernel has just made it for us, and nobody else knows it.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

/// An address, as the two halves the argument takes.
fn halves<T>(of: *const T) -> [u32; 2] {
    let address = of as u64;
    [address as u32, (address >> 32) as u32]
}

const fn op(code: u8, to: u8, from: u8, offset: i16, value: i32) -> u64 {
    code as u64 | (to as u64) << 8 | (from as u64) << 12 | (offset as u16 as u64) << 16 | (value as u32 as u64) << 32
}

/// How many calls are kept with their time. Those after them are only counted.
pub const KEPT: usize = 1 << 17;

/// Adds one to the calls of the function whose number was given with the place, notes when that was, and writes both
/// down as the next line of the log, while there is room in it.
#[rustfmt::skip]
fn program(map: i32, stacks: i32, next: i32, log: i32) -> [u64; 53] {
    [
        op(0xbf, 6, 1, 0, 0),    // r6 = the registers of the program that made the call
        op(0x85, 0, 0, 0, 174),  // r0 = the number that was given with this place
        op(0xbf, 7, 0, 0, 0),
        op(0x63, 10, 0, -4, 0),
        op(0x85, 0, 0, 0, 5),    // r0 = now
        op(0xbf, 8, 0, 0, 0),
        op(0xbf, 2, 10, 0, 0),
        op(0x07, 2, 0, 0, -4),
        op(0x18, 1, 1, 0, map),
        op(0x00, 0, 0, 0, 0),
        op(0x85, 0, 0, 0, 1),    // r0 = the function's entry
        op(0x15, 0, 0, 39, 0),
        op(0xb7, 1, 0, 0, 1),
        op(0xdb, 0, 1, 0, 0),    // count += 1, whoever else counts too
        op(0x7b, 0, 8, 16, 0),   // the last
        op(0x79, 1, 0, 8, 0),
        op(0x55, 1, 0, 1, 0),
        op(0x7b, 0, 8, 8, 0),    // the first
        op(0xbf, 9, 0, 0, 0),
        op(0xbf, 1, 6, 0, 0),
        op(0x18, 2, 1, 0, stacks),
        op(0x00, 0, 0, 0, 0),
        op(0xb7, 3, 0, 0, 256),  // the program's own stack, and not the kernel's
        op(0x85, 0, 0, 0, 27),   // r0 = its number
        op(0x7b, 9, 0, 24, 0),
        op(0x79, 3, 6, 152, 0),  // the function has made no frame yet, so its caller is only on top of the stack
        op(0xbf, 1, 10, 0, 0),
        op(0x07, 1, 0, 0, -16),
        op(0xb7, 2, 0, 0, 8),
        op(0x85, 0, 0, 0, 112),
        op(0x79, 1, 10, -16, 0),
        op(0x7b, 9, 1, 32, 0),
        op(0x62, 10, 0, -4, 0),
        op(0xbf, 2, 10, 0, 0),
        op(0x07, 2, 0, 0, -4),
        op(0x18, 1, 1, 0, next),
        op(0x00, 0, 0, 0, 0),
        op(0x85, 0, 0, 0, 1),    // r0 = how many lines the log has
        op(0x15, 0, 0, 12, 0),
        op(0xb7, 1, 0, 0, 1),
        op(0xdb, 0, 1, 0, 1),    // r1 = that, and one more from now on
        op(0x35, 1, 0, 9, KEPT as i32),
        op(0x63, 10, 1, -4, 0),
        op(0xbf, 2, 10, 0, 0),
        op(0x07, 2, 0, 0, -4),
        op(0x18, 1, 1, 0, log),
        op(0x00, 0, 0, 0, 0),
        op(0x85, 0, 0, 0, 1),    // r0 = the line
        op(0x15, 0, 0, 2, 0),
        op(0x7b, 0, 8, 0, 0),
        op(0x7b, 0, 7, 8, 0),
        op(0xb7, 0, 0, 0, 0),
        op(0x95, 0, 0, 0, 0),
    ]
}

/// One value of an array in the kernel.
fn look_up<T>(map: &OwnedFd, number: u32, value: &mut T) -> Result<()> {
    let (key, value) = (halves(&raw const number), halves(&raw mut *value));
    bpf(MAP_LOOKUP, &[map.as_raw_fd() as u32, 0, key[0], key[1], value[0], value[1]])
        .context("reading the counters")?;
    Ok(())
}

/// Has the kernel run the program at the beginning of some of the functions.
fn link(program: &OwnedFd, path: &CStr, functions: &[Function], part: Range<usize>) -> std::io::Result<OwnedFd> {
    let offsets: Vec<u64> = functions[part.clone()].iter().map(|one| one.offset).collect();
    let numbers: Vec<u64> = part.map(|number| number as u64).collect();
    let [path, offsets_at, numbers_at] = [halves(path.as_ptr()), halves(offsets.as_ptr()), halves(numbers.as_ptr())];
    #[rustfmt::skip]
    let link = [
        program.as_raw_fd() as u32, 0, UPROBE_MULTI, 0,
        path[0], path[1], offsets_at[0], offsets_at[1], 0, 0, numbers_at[0], numbers_at[1],
        offsets.len() as u32, 0, 0,
    ];
    bpf(LINK_CREATE, &link).map(owned)
}

impl Counter {
    pub fn attach(path: &Path, functions: &[Function]) -> Result<Self> {
        let array = |size: u32, count: usize| {
            bpf(MAP_CREATE, &[ARRAY, 4, size, count as u32]).map(owned).context("making the counters")
        };
        let (map, next, calls) = (array(40, functions.len())?, array(8, 1)?, array(16, KEPT)?);
        let stacks = [STACKS, 4, 8 * DEEP as u32, 1 << 14];
        let stacks = owned(bpf(MAP_CREATE, &stacks).context("making room for the stacks")?);
        let program = program(map.as_raw_fd(), stacks.as_raw_fd(), next.as_raw_fd(), calls.as_raw_fd());
        let mut log = vec![0u8; 64 << 10];
        let licence = c"Dual MIT/GPL";
        let [code, licence] = [halves(program.as_ptr()), halves(licence.as_ptr())];
        let [log_low, log_high] = halves(log.as_mut_ptr());
        let mut load = [0u32; 18];
        load[..12].copy_from_slice(&[
            KPROBE,
            program.len() as u32,
            code[0],
            code[1],
            licence[0],
            licence[1],
            1,
            log.len() as u32,
            log_low,
            log_high,
            0,
            0,
        ]);
        load[17] = UPROBE_MULTI;
        let loaded = bpf(PROG_LOAD, &load).with_context(|| {
            let end = log.iter().position(|byte| *byte == 0).unwrap_or(log.len());
            format!("loading the program that counts: {}", String::from_utf8_lossy(&log[..end]).trim())
        })?;
        let loaded = owned(loaded);

        let path = CString::new(path.as_os_str().as_encoded_bytes())?;
        // The kernel refuses all of them for one that begins with an instruction it cannot stand in for. So those that it
        // refuses are halved, until each such function is found by itself.
        let (mut links, mut left) = (Vec::new(), Vec::new());
        let mut parts = vec![(0, functions.len())];
        while let Some((start, end)) = parts.pop() {
            match link(&loaded, &path, functions, start..end) {
                Ok(link) => links.push(link),
                Err(error) if error.raw_os_error() == Some(NOT_SUPPORTED) && left.len() < MOST_LEFT => {
                    if end - start == 1 {
                        left.push(start);
                    } else {
                        let middle = usize::midpoint(start, end);
                        parts.extend([(middle, end), (start, middle)]);
                    }
                }
                Err(error) => return Err(error).context("attaching to the program's functions"),
            }
        }
        links.push(loaded);
        Ok(Self { map, stacks, next, log: calls, _links: links, left, size: functions.len() })
    }

    /// The calls of every function so far, in the order they were given.
    pub fn read(&self) -> Result<Vec<Calls>> {
        let mut all = vec![Calls::default(); self.size];
        for (number, calls) in all.iter_mut().enumerate() {
            look_up(&self.map, number as u32, calls)?;
        }
        Ok(all)
    }

    /// Where the last call of a function came from: the addresses its callers go on at, the nearest first, as they are
    /// in the program's file. Nothing when that cannot be told.
    pub fn callers(&self, calls: &Calls, function: &Function, program: &Program) -> Vec<u64> {
        let mut stack = [0u64; DEEP];
        if let Ok(number) = u32::try_from(calls.stack) {
            let _ = look_up(&self.stacks, number, &mut stack);
        }
        // The first is the function itself, which tells where the program was put: always at the start of a page.
        let put = if program.moves { stack[0].checked_sub(function.address) } else { Some(0) };
        let Some(put) = put.filter(|put| put % 4096 == 0) else {
            return Vec::new();
        };
        let mut all = vec![calls.caller];
        if program.framed {
            // Some kernels find the caller by themselves.
            let others = stack.iter().skip(1).copied().take_while(|at| *at != 0);
            all.extend(others.skip_while(|at| *at == calls.caller));
        }
        all.into_iter().filter_map(|at| at.checked_sub(put)).collect()
    }

    /// Every call that was kept, as its time and the number of its function, and how many were not kept.
    pub fn log(&self) -> Result<(Vec<[u64; 2]>, u64)> {
        let mut lines = 0u64;
        look_up(&self.next, 0, &mut lines)?;
        let mut all = vec![[0; 2]; KEPT.min(lines as usize)];
        for (number, call) in all.iter_mut().enumerate() {
            look_up(&self.log, number as u32, call)?;
        }
        // One that is being written just now has no time yet.
        all.retain(|call| call[0] != 0);
        all.sort_unstable();
        Ok((all, lines.saturating_sub(KEPT as u64)))
    }
}
