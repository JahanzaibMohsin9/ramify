//! Packets as the kernel's programs hand them over, and back onto a machine's tap.
use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

use serde::{Deserialize, Serialize};

/// The size of `struct frame` of `bpf/kernel.h`.
pub const HEAD: usize = 40;
const OFFLOAD: usize = 10;
/// How many packets may wait in a tap's queue. It holds a thousand, and other traffic needs room too.
const ENOUGH: u32 = 500;

/// One packet for one machine, with what its card was still to do for it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Packet {
    pub to: u32,
    pub from: u32,
    pub number: u32,
    /// The kernel's clock when it came by.
    pub at: u64,
    pub offload: [u8; OFFLOAD],
    #[serde(with = "text")]
    pub bytes: Vec<u8>,
}

/// Bytes as base64, in a journal and between servers.
mod text {
    use base64::prelude::{BASE64_STANDARD, Engine};
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(bytes: &[u8], into: S) -> Result<S::Ok, S::Error> {
        into.serialize_str(&BASE64_STANDARD.encode(bytes))
    }

    pub fn deserialize<'a, D: Deserializer<'a>>(from: D) -> Result<Vec<u8>, D::Error> {
        BASE64_STANDARD.decode(String::deserialize(from)?).map_err(D::Error::custom)
    }
}

pub fn word(from: &[u8], at: usize) -> u32 {
    from.get(at..at + 4).and_then(|at| at.try_into().ok()).map_or(0, u32::from_ne_bytes)
}

pub fn long(from: &[u8], at: usize) -> u64 {
    from.get(at..at + 8).and_then(|at| at.try_into().ok()).map_or(0, u64::from_ne_bytes)
}

impl Packet {
    /// Reads `struct frame` of `bpf/kernel.h`.
    pub fn read(from: &[u8]) -> Option<Self> {
        let len = word(from, 24) as usize;
        let mut packet = Self {
            to: word(from, 4),
            from: word(from, 8),
            number: word(from, 12),
            at: long(from, 16),
            offload: from.get(28..28 + OFFLOAD)?.try_into().ok()?,
            bytes: from.get(HEAD..HEAD + len)?.to_vec(),
        };
        // The kernel's side says where TCP's header begins. It ends where that header says.
        let (kind, begins) = (packet.offload[1] & 0x7f, u16::from_ne_bytes([packet.offload[6], packet.offload[7]]));
        if kind != 0 {
            let own = match kind {
                1 | 4 => packet.bytes.get(usize::from(begins) + 12).map_or(20, |at| u16::from(at >> 4) * 4),
                _ => 8,
            };
            packet.offload[2..4].copy_from_slice(&(begins + own).to_ne_bytes());
        }
        Some(packet)
    }
}

/// A way to give packets to the machine behind a tap.
pub struct Door(OwnedFd);

impl Door {
    pub fn open(tap: u32) -> io::Result<Self> {
        // SAFETY: plain system calls, with arguments that outlive them. The descriptor is new and has no other owner.
        unsafe {
            let made = libc::socket(libc::AF_PACKET, libc::SOCK_RAW | libc::SOCK_CLOEXEC, 0);
            if made < 0 {
                return Err(io::Error::last_os_error());
            }
            let door = Self(OwnedFd::from_raw_fd(made));
            let (yes, room): (libc::c_int, libc::c_int) = (1, 64 << 20);
            for (level, option, value) in
                [(libc::SOL_PACKET, libc::PACKET_VNET_HDR, &yes), (libc::SOL_SOCKET, libc::SO_SNDBUFFORCE, &room)]
            {
                let size = size_of::<libc::c_int>() as libc::socklen_t;
                if libc::setsockopt(made, level, option, std::ptr::from_ref(value).cast(), size) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            let mut to: libc::sockaddr_ll = std::mem::zeroed();
            to.sll_family = libc::AF_PACKET as u16;
            to.sll_ifindex = tap as i32;
            if libc::bind(made, (&raw const to).cast(), size_of_val(&to) as libc::socklen_t) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(door)
        }
    }

    /// Gives as many as there is room for, oldest first, and says how many that were. `filled` is where the kernel's
    /// side says how many wait in the machine's queue, at each packet given: past its size a tap drops them.
    pub fn give_some(&self, packets: &mut VecDeque<Packet>, filled: &AtomicU32) -> io::Result<usize> {
        let mut given = 0;
        while let Some(packet) = packets.front() {
            self.give(packet)?;
            packets.pop_front();
            given += 1;
            if filled.load(Relaxed) > ENOUGH {
                break;
            }
        }
        Ok(given)
    }

    pub fn give(&self, packet: &Packet) -> io::Result<()> {
        let parts = [
            libc::iovec { iov_base: packet.offload.as_ptr().cast_mut().cast(), iov_len: OFFLOAD },
            libc::iovec { iov_base: packet.bytes.as_ptr().cast_mut().cast(), iov_len: packet.bytes.len() },
        ];
        // SAFETY: both parts are borrowed for the call, which only reads them.
        let gone = unsafe { libc::writev(self.0.as_raw_fd(), parts.as_ptr(), 2) };
        match gone {
            ..0 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame as the kernel's side writes it, with room after its bytes as it leaves there.
    fn frame(offload: [u8; OFFLOAD], bytes: &[u8]) -> Vec<u8> {
        let mut frame = Vec::new();
        for word in [1, 2, 3, 7_u32] {
            frame.extend(word.to_ne_bytes());
        }
        frame.extend(99_u64.to_ne_bytes());
        frame.extend((bytes.len() as u32).to_ne_bytes());
        frame.extend(offload);
        frame.resize(HEAD, 0);
        frame.extend(bytes);
        frame.resize(HEAD + 2048, 0xee);
        frame
    }

    #[test]
    fn a_frame_is_read_as_it_was_written() {
        let packet = Packet::read(&frame([0; OFFLOAD], b"some bytes")).unwrap();
        assert_eq!((packet.to, packet.from, packet.number, packet.at), (2, 3, 7, 99));
        assert_eq!(packet.bytes, b"some bytes");
    }

    #[test]
    fn a_large_packet_says_where_its_headers_end() {
        let mut bytes = vec![0; 200];
        bytes[34 + 12] = 8 << 4; // TCP's header of 32 bytes, with its options
        let mut offload = [0; OFFLOAD];
        offload[1] = 1;
        offload[6..8].copy_from_slice(&34_u16.to_ne_bytes());
        let packet = Packet::read(&frame(offload, &bytes)).unwrap();
        assert_eq!(packet.offload[2..4], 66_u16.to_ne_bytes());
    }

    #[test]
    fn a_packet_comes_out_of_a_journal_as_it_went_in() {
        let packet = Packet::read(&frame([3; OFFLOAD], &[0, 255, 7])).unwrap();
        let back: Packet = serde_json::from_str(&serde_json::to_string(&packet).unwrap()).unwrap();
        assert_eq!((back.bytes, back.offload, back.at), (packet.bytes, packet.offload, packet.at));
    }

    #[test]
    fn half_a_frame_is_none() {
        let whole = frame([0; OFFLOAD], &[1; 1000]);
        assert!(Packet::read(&whole[..HEAD + 999]).is_none());
        assert!(Packet::read(&whole[..HEAD - 5]).is_none());
        assert!(Packet::read(&[]).is_none());
    }
}
