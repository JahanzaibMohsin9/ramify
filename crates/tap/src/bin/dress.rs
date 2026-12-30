//! Run inside a machine that Virtax's init looks after, once, after a fork: gives it back the address that it had, in
//! the place of the one that init has set. A machine that boots a system of its own needs none of this.
//!
//! `ramify-dress HAD HAS SECONDS`: the two addresses, and for how long it stays. It ends when the address is there for
//! the first time, and leaves a child that watches: init is told of the network again when the server is busy, and
//! then sets the new address once more.
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

const NEW: u16 = 20;
const GONE: u16 = 21;

/// The interface that carries the address that init has set.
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

/// Whether init is done with an interface: the way out through it comes last.
fn has_way_out(index: u32) -> bool {
    let mut name = [0_u8; libc::IF_NAMESIZE];
    // SAFETY: the buffer is as long as the call may write.
    if unsafe { libc::if_indextoname(index, name.as_mut_ptr().cast()) }.is_null() {
        return false;
    }
    let name = name.split(|byte| *byte == 0).next().unwrap_or_default();
    std::fs::read_to_string("/proc/net/route").unwrap_or_default().lines().any(|line| {
        let mut words = line.split_whitespace();
        words.next().is_some_and(|on| on.as_bytes() == name) && words.next() == Some("00000000")
    })
}

/// Puts the address that the machine had in the place of the new one, once init has set that. Says whether it did.
fn dress(had: Ipv4Addr, has: Ipv4Addr) -> io::Result<bool> {
    let Some(index) = dressed(has).filter(|index| has_way_out(*index)) else { return Ok(false) };
    match change(NEW, index, had) {
        Err(error) if error.raw_os_error() != Some(libc::EEXIST) => return Err(error),
        _ => change(GONE, index, has)?,
    }
    Ok(true)
}

/// A socket on which the kernel tells of every change of links, addresses and routes.
fn news() -> io::Result<OwnedFd> {
    // SAFETY: plain system calls, with arguments that outlive them. The descriptor is new and has no other owner.
    unsafe {
        let socket = libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::NETLINK_ROUTE);
        if socket < 0 {
            return Err(io::Error::last_os_error());
        }
        let socket = OwnedFd::from_raw_fd(socket);
        let mut of: libc::sockaddr_nl = std::mem::zeroed();
        of.nl_family = libc::AF_NETLINK as u16;
        of.nl_groups = (libc::RTMGRP_LINK | libc::RTMGRP_IPV4_IFADDR | libc::RTMGRP_IPV4_ROUTE) as u32;
        if libc::bind(socket.as_raw_fd(), (&raw const of).cast(), size_of_val(&of) as libc::socklen_t) < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(socket)
    }
}

/// Waits for the next change, or a moment.
fn wait(news: &OwnedFd) {
    let (mut one, mut buffer) =
        (libc::pollfd { fd: news.as_raw_fd(), events: libc::POLLIN, revents: 0 }, [0_u8; 1 << 14]);
    // SAFETY: one descriptor and one buffer, which outlive the calls.
    unsafe {
        if libc::poll(&raw mut one, 1, 20) > 0 {
            while libc::recv(news.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len(), libc::MSG_DONTWAIT) > 0 {}
        }
    }
}

fn main() -> io::Result<()> {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let read = || Some((words.first()?.parse().ok()?, words.get(1)?.parse().ok()?, words.get(2)?.parse().ok()?));
    let Some((had, has, seconds)): Option<(Ipv4Addr, Ipv4Addr, u64)> = read() else {
        eprintln!("ramify-dress HAD HAS SECONDS");
        std::process::exit(2)
    };
    let (news, begun) = (news()?, Instant::now());
    while !dress(had, has)? {
        if begun.elapsed() > Duration::from_secs(20) {
            return Err(io::Error::other(format!("init has not set {has}")));
        }
        wait(&news);
    }
    // SAFETY: there is one thread. The child leaves the session and the files of whoever waits for this program.
    unsafe {
        if libc::fork() != 0 {
            return Ok(());
        }
        libc::setsid();
        let nothing = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        for file in 0..3 {
            libc::dup2(nothing, file);
        }
    }
    let begun = Instant::now();
    while begun.elapsed() < Duration::from_secs(seconds) {
        // One that fails here is tried again at the next change.
        let _ = dress(had, has);
        wait(&news);
    }
    Ok(())
}
