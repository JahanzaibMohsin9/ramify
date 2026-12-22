//! Knowing, from inside a machine, that a snapshot of it has been taken.
//!
//! `vx machine capture` answers before the snapshot is taken, and the API says only when the point is ready, which is
//! once its memory is in the pool. Waiting for that would hold a whole cluster still far longer than needed. But a
//! worker pauses a machine, takes its state, and only then resumes it, and on resuming it tells Virtax's guest module,
//! which writes "resumed N" to the kernel log. So a "resumed" since the freeze means the snapshot is taken.
//!
//! A machine started from the snapshot is not resumed but restored: its module counts up a sequence instead. That is
//! how an agent that wakes up inside a fork knows where it is.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;

use anyhow::{Context, Result};

const RESUMED: &[u8] = b"virtax_guest: resumed ";

/// The kernel log, from one moment on.
pub struct Watch {
    log: File,
}

impl Watch {
    pub fn from_now() -> Result<Self> {
        let mut log =
            OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open("/dev/kmsg").context("the kernel log")?;
        log.seek(SeekFrom::End(0))?;
        Ok(Self { log })
    }

    /// Whether the machine has been resumed since the watch began, or since this last said so.
    pub fn resumed(&mut self) -> Result<bool> {
        // Each read gives one whole record.
        let mut record = [0u8; 8192];
        loop {
            match self.log.read(&mut record) {
                Ok(length) => {
                    if is_resumed(&record[..length]) {
                        return Ok(true);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(false),
                // Records were overwritten before they were read: the next read goes on with the oldest left.
                Err(error) if error.raw_os_error() == Some(libc::EPIPE) => {}
                Err(error) => return Err(error).context("reading the kernel log"),
            }
        }
    }
}

/// A record is "priority,sequence,time,flags;text". Only the kernel's own (facility 0) count, so that no program can
/// write one.
fn is_resumed(record: &[u8]) -> bool {
    let Some(at) = record.iter().position(|&byte| byte == b';') else { return false };
    let priority = record[..at].split(|&byte| byte == b',').next().and_then(|field| std::str::from_utf8(field).ok());
    let from_kernel = priority.and_then(|field| field.parse::<u32>().ok()).is_some_and(|field| field >> 3 == 0);
    from_kernel && record[at + 1..].starts_with(RESUMED)
}

/// How often this machine's memory has been started from a point.
pub fn sequence() -> u64 {
    let text = fs::read_to_string("/sys/kernel/virtax/restored").unwrap_or_default();
    text.split_whitespace().next().and_then(|number| number.parse().ok()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::is_resumed;

    #[test]
    fn only_the_kernels_own_word_counts() {
        assert!(is_resumed(b"6,412,80381614,-;virtax_guest: resumed 1: clock set to 2026-12-22 04:41:57\n"));
        assert!(!is_resumed(b"14,412,80381614,-;virtax_guest: resumed 1: clock set\n"), "a program wrote it");
        assert!(!is_resumed(b"6,412,80381614,-;virtax_guest: ready at sequence 0\n"));
        assert!(!is_resumed(b"6,412,80381614,-;something virtax_guest: resumed 1\n"));
        assert!(!is_resumed(b""));
    }
}
