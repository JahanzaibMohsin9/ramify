//! Run inside a machine that Virtax's init looks after, once, after a fork: gives it back the address that it had,
//! beside the one that init sets. A machine that boots a system of its own needs none of this.
//!
//! `ramify-dress HAD HAS`, both addresses.
//!
//! Init is told of the network again when the server is busy, and then sets anything on the machine's interface that it
//! did not put there anew, link and all. So nothing is changed there. The old address goes on the loopback interface,
//! where Linux takes packets for it just as well, and rules make the machine speak from it.
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

/// The table for the ways out from the old address, and the first of the three rules that lead there.
const TABLE: u32 = 0x7261_6d69;
const RULES: u32 = 897;

/// `RTNH_F_ONLINK`: the gateway is there, though no network says so.
const ONLINK: u32 = 4;
const REPLACE: u16 = 0x100 | 0x400;
const ONLY_NEW: u16 = 0x200 | 0x400;

/// The name of the interface that carries the address, and its index.
fn carries(address: Ipv4Addr) -> Option<(String, u32)> {
    let mut found = None;
    // SAFETY: the list is walked while it lives, and freed after.
    unsafe {
        let mut list = std::ptr::null_mut();
        if libc::getifaddrs(&raw mut list) != 0 {
            return None;
        }
        let mut at = list;
        while let Some(one) = at.as_ref() {
            if let Some(is) = one.ifa_addr.as_ref()
                && i32::from(is.sa_family) == libc::AF_INET
                && one.ifa_flags & libc::IFF_UP as u32 != 0
                && Ipv4Addr::from(
                    one.ifa_addr.cast::<libc::sockaddr_in>().read_unaligned().sin_addr.s_addr.to_ne_bytes(),
                ) == address
            {
                let name = std::ffi::CStr::from_ptr(one.ifa_name);
                found = Some((name.to_string_lossy().into_owned(), libc::if_nametoindex(one.ifa_name)));
            }
            at = one.ifa_next;
        }
        libc::freeifaddrs(list);
    }
    found
}

/// The gateway that everything goes through on this interface. Init sets it last.
fn way_out(interface: &str) -> Option<Ipv4Addr> {
    std::fs::read_to_string("/proc/net/route").ok()?.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        let (on, to, gateway) = (words.next()?, words.next()?, words.next()?);
        let gateway = u32::from_str_radix(gateway, 16).ok()?;
        (on == interface && to == "00000000").then(|| Ipv4Addr::from(gateway.to_ne_bytes()))
    })
}

/// Asks the kernel for one change of its network. What is there already is as good.
fn change(kind: u16, how: u16, body: &[u8], attributes: &[(u16, [u8; 4])]) -> io::Result<()> {
    let mut message = Vec::with_capacity(96);
    message.extend(((16 + body.len() + attributes.len() * 8) as u32).to_ne_bytes());
    message.extend(kind.to_ne_bytes());
    // Asked for, and answered.
    message.extend((0x5 | how).to_ne_bytes());
    message.extend([1, 0, 0, 0, 0, 0, 0, 0]);
    message.extend(body);
    for (what, value) in attributes {
        message.extend(8_u16.to_ne_bytes());
        message.extend(what.to_ne_bytes());
        message.extend(value);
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
    match -i32::from_ne_bytes([answer[16], answer[17], answer[18], answer[19]]) {
        0 | libc::EEXIST => Ok(()),
        error => Err(io::Error::from_raw_os_error(error)),
    }
}

/// `ip addr add HAD/32 dev lo`
fn keep(had: Ipv4Addr) -> io::Result<()> {
    // SAFETY: a name that ends as C has it.
    let loopback = unsafe { libc::if_nametoindex(c"lo".as_ptr()) };
    let mut body = vec![libc::AF_INET as u8, 32, 0, 0];
    body.extend(loopback.to_ne_bytes());
    change(libc::RTM_NEWADDR, ONLY_NEW, &body, &[(libc::IFA_LOCAL, had.octets()), (libc::IFA_ADDRESS, had.octets())])
}

/// `ip route replace default via GATEWAY dev INDEX onlink src HAD table TABLE`
fn speak(had: Ipv4Addr, index: u32, gateway: Ipv4Addr) -> io::Result<()> {
    let mut body = vec![libc::AF_INET as u8, 0, 0, 0, 0, libc::RTPROT_STATIC, libc::RT_SCOPE_UNIVERSE, 1];
    body.extend(ONLINK.to_ne_bytes());
    let attributes = [
        (libc::RTA_TABLE, TABLE.to_ne_bytes()),
        (libc::RTA_GATEWAY, gateway.octets()),
        (libc::RTA_OIF, index.to_ne_bytes()),
        (libc::RTA_PREFSRC, had.octets()),
    ];
    change(libc::RTM_NEWROUTE, REPLACE, &body, &attributes)
}

/// `ip rule add pref PLACE ... lookup TABLE`
fn rule(place: u32, table: u32, to: Option<Ipv4Addr>, only_narrow: bool) -> io::Result<()> {
    const TO: u16 = 1;
    const PLACE: u16 = 6;
    const NARROWER_THAN: u16 = 14;
    const LOOK_IN: u16 = 15;
    let body = [libc::AF_INET as u8, if to.is_some() { 32 } else { 0 }, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0];
    let mut attributes = vec![(PLACE, place.to_ne_bytes()), (LOOK_IN, table.to_ne_bytes())];
    attributes.extend(to.map(|to| (TO, to.octets())));
    if only_narrow {
        attributes.push((NARROWER_THAN, 0_u32.to_ne_bytes()));
    }
    change(libc::RTM_NEWRULE, ONLY_NEW, &body, &attributes)
}

fn main() -> io::Result<()> {
    let words: Vec<Ipv4Addr> = std::env::args().skip(1).filter_map(|word| word.parse().ok()).collect();
    let [had, has] = words[..] else {
        eprintln!("ramify-dress HAD HAS");
        std::process::exit(2)
    };
    keep(had)?;
    let begun = Instant::now();
    let (index, gateway) = loop {
        let there = carries(has).and_then(|(name, index)| Some((index, way_out(&name)?)));
        if let Some(there) = there {
            break there;
        }
        if begun.elapsed() > Duration::from_secs(20) {
            return Err(io::Error::other(format!("init has not set {has}")));
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    speak(had, index, gateway)?;
    // The gateway, then the ways of the machine's own that are narrower than "everything", then everything.
    rule(RULES, TABLE, Some(gateway), false)?;
    rule(RULES + 1, u32::from(libc::RT_TABLE_MAIN), None, true)?;
    rule(RULES + 2, TABLE, None, false)
}
