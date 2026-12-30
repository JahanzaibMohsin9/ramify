//! An array of the kernel's programs, as memory of this process.
use std::marker::PhantomData;
use std::os::fd::{AsFd, AsRawFd};
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};

use anyhow::{Context, Result, bail};
use aya::maps::Map;

/// How many entries each such array has: `MEMBERS` and `PEERS` in `bpf/`.
const ENTRIES: usize = 64;

pub struct Shared<T> {
    at: *mut u8,
    length: usize,
    of: PhantomData<T>,
}
// SAFETY: the memory is only touched by atomic operations.
unsafe impl<T> Send for Shared<T> {}
// SAFETY: as above.
unsafe impl<T> Sync for Shared<T> {}

impl<T> Shared<T> {
    pub fn of(map: &Map) -> Result<Self> {
        let Map::Array(data) = map else { bail!("only an array can be mapped") };
        let length = (ENTRIES * size_of::<T>()).next_multiple_of(4096);
        // SAFETY: a new mapping, over a map that was made mappable and has this many entries.
        let at = unsafe {
            let both = libc::PROT_READ | libc::PROT_WRITE;
            libc::mmap(std::ptr::null_mut(), length, both, libc::MAP_SHARED, data.fd().as_fd().as_raw_fd(), 0)
        };
        if at == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error()).context("mapping an array");
        }
        Ok(Self { at: at.cast(), length, of: PhantomData })
    }

    /// One number of one entry, `field` bytes into it.
    pub fn number(&self, entry: usize, field: usize) -> &AtomicU32 {
        let place = entry * size_of::<T>() + field;
        assert!(entry < ENTRIES && field + 4 <= size_of::<T>() && place.is_multiple_of(4));
        // SAFETY: inside the mapping and aligned, as was just checked, and it lives as long as `self`.
        unsafe { AtomicU32::from_ptr(self.at.add(place).cast()) }
    }

    pub fn release(&self, entry: usize, field: usize, given: u32) {
        self.number(entry, field).fetch_sub(given, SeqCst);
    }
}

impl<T> Drop for Shared<T> {
    fn drop(&mut self) {
        // SAFETY: the mapping made in `of`, which nothing can refer to any more.
        unsafe { libc::munmap(self.at.cast(), self.length) };
    }
}
