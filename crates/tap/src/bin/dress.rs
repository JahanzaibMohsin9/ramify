//! Run inside a machine that Virtax's init looks after, once, after a fork: gives it back the address that it had, in
//! the place of the one that init has set. A machine that boots a system of its own needs none of this.
//!
//! `ramify-dress HAD HAS`, both addresses.
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

const NEW: u16 = 20;
const GONE: u16 = 21;

/// The interface whose only address is the one that init has set.
fn dressed(has: Ipv4Addr) -> Option<u32> {
    let mut found = None;
    // SAFETY: the list is walked while it lives, and freed after.
    unsafe {
        let mut list = std::ptr::null_mut();
        if libc::getifaddrs(&raw mut list) != 0 {
            return None;
        }
        let mut at = list;
        while let Some(one) = at.as_ref() {
            if let Some(address) = one.ifa_addr.as_ref()
                && i32::from(address.sa_family) == libc::AF_INET
                && one.ifa_flags & libc::IFF_UP as u32 != 0
            {
                let address = one.ifa_addr.cast::<libc::sockaddr_in>().read_unaligned();
                if Ipv4Addr::from(address.sin_addr.s_addr.to_ne_bytes()) == has {
                    found = Some(libc::if_nametoindex(one.ifa_name));
                }
            }
            at = one.ifa_next;
        }
        libc::freeifaddrs(list);
    }
    found
}

fn change(kind: u16, index: u32, address: Ipv4Addr) -> io::Result<()> {
    let mut message = Vec::with_capacity(40);
    // Asked for, and answered; and for a new address also: made, and not there before.
    let flags: u16 = if kind == NEW { 0x5 | 0x400 | 0x200 } else { 0x5 };
    message.extend(40_u32.to_ne_bytes());
    message.extend(kind.to_ne_bytes());
    message.extend(flags.to_ne_bytes());
    message.extend([1, 0, 0, 0, 0, 0, 0, 0]);
    message.extend([libc::AF_INET as u8, 32, 0, 0]);
    message.extend(index.to_ne_bytes());
    for what in [1_u16, 2] {
        message.extend(8_u16.to_ne_bytes());
        message.extend(what.to_ne_bytes());
        message.extend(address.octets());
    }
    let mut answer = [0_u8; 256];
    // SAFETY: plain system calls on buffers that outlive them, with their true lengths.
    let read = unsafe {
        let socket = libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::NETLINK_ROUTE);
        if socket < 0 {
            return Err(io::Error::last_os_error());
        }
        let socket = OwnedFd::from_raw_fd(socket);
        if libc::send(socket.as_raw_fd(), message.as_ptr().cast(), message.len(), 0) < 0 {
            return Err(io::Error::last_os_error());
        }
        libc::recv(socket.as_raw_fd(), answer.as_mut_ptr().cast(), answer.len(), 0)
    };
    if read < 20 {
        return Err(io::Error::last_os_error());
    }
    match i32::from_ne_bytes([answer[16], answer[17], answer[18], answer[19]]) {
        0 => Ok(()),
        error => Err(io::Error::from_raw_os_error(-error)),
    }
}

fn main() -> io::Result<()> {
    let words: Vec<Ipv4Addr> = std::env::args().skip(1).filter_map(|word| word.parse().ok()).collect();
    let [had, has] = words[..] else {
        eprintln!("ramify-dress HAD HAS");
        std::process::exit(2)
    };
    let begun = Instant::now();
    let index = loop {
        if let Some(index) = dressed(has) {
            break index;
        }
        if begun.elapsed() > Duration::from_secs(20) {
            return Err(io::Error::other(format!("no interface has {has}")));
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    change(NEW, index, had)?;
    change(GONE, index, has)
}
