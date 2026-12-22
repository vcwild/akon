//! Minimal in-process netlink (`NETLINK_ROUTE`) for rootless TUN configuration.
//!
//! See ADR 0001. A file capability (`setcap cap_net_admin+ep akon`) is NOT
//! inherited by a spawned `ip` child, so configuring the interface by shelling
//! out fails when akon runs rootless. This module performs the same operations
//! **in-process** over an `AF_NETLINK` socket, so they run under akon's own
//! capability — no `sudo`, no cap-dropping child.
//!
//! Scope is deliberately small and fixed: bring a link up, set its MTU, add an
//! address, add/delete routes (device-bound and via-gateway), read the default
//! routes, the route to one address, a link's state and the IPv4 addresses,
//! and delete the link. [`NetlinkListener`] reports changes to links,
//! addresses and routes. Message construction (`nlmsghdr` +
//! `ifinfomsg`/`ifaddrmsg`/`rtmsg` + `rtattr`s, with NLA alignment) is **pure**
//! and unit-tested byte-for-byte; only [`NetlinkSocket`] touches the kernel.
//!
//! Linux-only (gated at the module declaration in `f5/mod.rs`).
//!
//! The byte-by-byte `Vec::push` sequences below are deliberate wire-format
//! struct construction (`ifinfomsg`/`ifaddrmsg`/`rtmsg`), so we silence clippy's
//! `vec_init_then_push` lint for the module.
#![allow(clippy::vec_init_then_push)]

use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

// ---- netlink / rtnetlink constants (from <linux/netlink.h>, <linux/rtnetlink.h>) ----

const NETLINK_ROUTE: libc::c_int = 0;

/// How long a request waits for the kernel to answer. The kernel answers every
/// request at once, so the deadline only matters if that ever stops being true.
const REPLY_DEADLINE: libc::timeval = libc::timeval {
    tv_sec: 1,
    tv_usec: 0,
};

const NLMSG_ERROR: u16 = 0x2;
const NLMSG_DONE: u16 = 0x3;

// nlmsg flags
const NLM_F_REQUEST: u16 = 0x01;
const NLM_F_MULTI: u16 = 0x02;
const NLM_F_ACK: u16 = 0x04;
const NLM_F_EXCL: u16 = 0x200;
const NLM_F_CREATE: u16 = 0x400;
const NLM_F_REPLACE: u16 = 0x100;
const NLM_F_DUMP: u16 = 0x300; // ROOT|MATCH

// message types
const RTM_NEWLINK: u16 = 16;
const RTM_DELLINK: u16 = 17;
const RTM_GETLINK: u16 = 18;
const RTM_NEWADDR: u16 = 20;
const RTM_DELADDR: u16 = 21;
const RTM_GETADDR: u16 = 22;
const RTM_NEWROUTE: u16 = 24;
const RTM_DELROUTE: u16 = 25;
const RTM_GETROUTE: u16 = 26;

// multicast groups
const RTMGRP_LINK: u32 = 0x1;
const RTMGRP_IPV4_IFADDR: u32 = 0x10;
const RTMGRP_IPV4_ROUTE: u32 = 0x40;

// interface flags
const IFF_UP: u32 = 0x1;
const IFF_RUNNING: u32 = 0x40;

// link attributes
const IFLA_MTU: u16 = 4;
const IFLA_OPERSTATE: u16 = 16;

// operational states
const IF_OPER_UNKNOWN: u8 = 0;
const IF_OPER_UP: u8 = 6;

// address attributes
const IFA_LOCAL: u16 = 2;
const IFA_ADDRESS: u16 = 1;

// route attributes
const RTA_DST: u16 = 1;
const RTA_OIF: u16 = 4;
const RTA_GATEWAY: u16 = 5;
const RTA_PRIORITY: u16 = 6;
const RTA_TABLE: u16 = 15;

// route scopes / types / protocols / tables
const RT_SCOPE_UNIVERSE: u8 = 0;
const RT_SCOPE_LINK: u8 = 253;
const RT_TABLE_MAIN: u8 = 254;
const RTPROT_BOOT: u8 = 3;
const RTN_UNICAST: u8 = 1;

const AF_INET: u8 = libc::AF_INET as u8;

// ---- alignment helpers ----

/// netlink message alignment (NLMSG_ALIGNTO = 4).
fn nl_align(len: usize) -> usize {
    (len + 3) & !3
}

/// rtattr alignment (RTA_ALIGNTO = 4).
fn rta_align(len: usize) -> usize {
    (len + 3) & !3
}

/// Append a single `rtattr` (type + payload) to `buf`, padded to RTA_ALIGNTO.
/// Layout: `len:u16 | type:u16 | payload | pad`. `len` excludes padding.
fn push_rtattr(buf: &mut Vec<u8>, attr_type: u16, payload: &[u8]) {
    let len = 4 + payload.len();
    buf.extend_from_slice(&(len as u16).to_ne_bytes());
    buf.extend_from_slice(&attr_type.to_ne_bytes());
    buf.extend_from_slice(payload);
    // pad to alignment
    let pad = rta_align(len) - len;
    buf.extend(std::iter::repeat(0u8).take(pad));
}

/// Finalize a netlink message: prepend the 16-byte `nlmsghdr` with the total
/// length and pad the whole message to NLMSG_ALIGNTO. `body` is everything after
/// the header (the family struct + rtattrs). Returns the complete message bytes.
fn build_nlmsg(msg_type: u16, flags: u16, seq: u32, body: &[u8]) -> Vec<u8> {
    let total = 16 + body.len();
    let mut msg = Vec::with_capacity(nl_align(total));
    msg.extend_from_slice(&(total as u32).to_ne_bytes()); // nlmsg_len
    msg.extend_from_slice(&msg_type.to_ne_bytes()); // nlmsg_type
    msg.extend_from_slice(&flags.to_ne_bytes()); // nlmsg_flags
    msg.extend_from_slice(&seq.to_ne_bytes()); // nlmsg_seq
    msg.extend_from_slice(&0u32.to_ne_bytes()); // nlmsg_pid (kernel fills)
    msg.extend_from_slice(body);
    let pad = nl_align(total) - total;
    msg.extend(std::iter::repeat(0u8).take(pad));
    msg
}

// ---- pure message builders (unit-tested) ----

/// Build an `RTM_NEWLINK`/`RTM_SETLINK`-style request that sets the link UP.
/// Body: `ifinfomsg { family, _pad, type, index, flags, change }`.
pub(crate) fn build_link_up(seq: u32, ifindex: u32) -> Vec<u8> {
    let mut body = Vec::new();
    body.push(AF_INET); // ifi_family (AF_UNSPEC also works; AF_INET is fine)
    body.push(0); // pad
    body.extend_from_slice(&0u16.to_ne_bytes()); // ifi_type
    body.extend_from_slice(&(ifindex as i32).to_ne_bytes()); // ifi_index
    body.extend_from_slice(&IFF_UP.to_ne_bytes()); // ifi_flags
    body.extend_from_slice(&IFF_UP.to_ne_bytes()); // ifi_change (only UP bit)
    build_nlmsg(RTM_NEWLINK, NLM_F_REQUEST | NLM_F_ACK, seq, &body)
}

/// Build an `RTM_NEWLINK` request that sets the link MTU (with an `IFLA_MTU`
/// attribute).
pub(crate) fn build_link_mtu(seq: u32, ifindex: u32, mtu: u32) -> Vec<u8> {
    let mut body = Vec::new();
    body.push(AF_INET);
    body.push(0);
    body.extend_from_slice(&0u16.to_ne_bytes());
    body.extend_from_slice(&(ifindex as i32).to_ne_bytes());
    body.extend_from_slice(&0u32.to_ne_bytes()); // flags
    body.extend_from_slice(&0u32.to_ne_bytes()); // change
    push_rtattr(&mut body, IFLA_MTU, &mtu.to_ne_bytes());
    build_nlmsg(RTM_NEWLINK, NLM_F_REQUEST | NLM_F_ACK, seq, &body)
}

/// Build an `RTM_NEWADDR` request adding `addr/prefix` to `ifindex`.
/// Body: `ifaddrmsg { family, prefixlen, flags, scope, index }` + IFA_LOCAL/ADDRESS.
pub(crate) fn build_addr_add(seq: u32, ifindex: u32, addr: Ipv4Addr, prefix: u8) -> Vec<u8> {
    let mut body = Vec::new();
    body.push(AF_INET); // ifa_family
    body.push(prefix); // ifa_prefixlen
    body.push(0); // ifa_flags
    body.push(RT_SCOPE_UNIVERSE); // ifa_scope
    body.extend_from_slice(&ifindex.to_ne_bytes()); // ifa_index
    let octets = addr.octets();
    push_rtattr(&mut body, IFA_LOCAL, &octets);
    push_rtattr(&mut body, IFA_ADDRESS, &octets);
    build_nlmsg(
        RTM_NEWADDR,
        NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_EXCL,
        seq,
        &body,
    )
}

/// Build an `RTM_NEWROUTE`/`RTM_DELROUTE` request for `dest/prefix`.
/// When `gateway` is `Some`, a via-gateway route is built (scope universe);
/// otherwise a device-scoped (link) route bound to `oif` is built. `replace`
/// adds NLM_F_REPLACE so an existing route is overwritten (mirrors `ip route
/// replace`). For deletes, `oif`/`gateway` may be omitted.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_route(
    seq: u32,
    del: bool,
    replace: bool,
    dest: Ipv4Addr,
    prefix: u8,
    oif: Option<u32>,
    gateway: Option<Ipv4Addr>,
) -> Vec<u8> {
    let mut body = Vec::new();
    body.push(AF_INET); // rtm_family
    body.push(prefix); // rtm_dst_len
    body.push(0); // rtm_src_len
    body.push(0); // rtm_tos
    body.push(RT_TABLE_MAIN); // rtm_table
    body.push(if del { 0 } else { RTPROT_BOOT }); // rtm_protocol
                                                  // scope: link for device routes, universe for gateway routes.
    let scope = if gateway.is_some() {
        RT_SCOPE_UNIVERSE
    } else {
        RT_SCOPE_LINK
    };
    body.push(if del { RT_SCOPE_UNIVERSE } else { scope }); // rtm_scope
    body.push(if del { 0 } else { RTN_UNICAST }); // rtm_type
    body.extend_from_slice(&0u32.to_ne_bytes()); // rtm_flags

    push_rtattr(&mut body, RTA_DST, &dest.octets());
    if let Some(gw) = gateway {
        push_rtattr(&mut body, RTA_GATEWAY, &gw.octets());
    }
    if let Some(oif) = oif {
        push_rtattr(&mut body, RTA_OIF, &oif.to_ne_bytes());
    }

    let (mtype, mut flags) = if del {
        (RTM_DELROUTE, NLM_F_REQUEST | NLM_F_ACK)
    } else {
        (RTM_NEWROUTE, NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE)
    };
    if !del {
        flags |= if replace { NLM_F_REPLACE } else { NLM_F_EXCL };
    }
    build_nlmsg(mtype, flags, seq, &body)
}

/// Build an `RTM_DELLINK` request deleting `ifindex` (reaps device-bound routes).
pub(crate) fn build_link_del(seq: u32, ifindex: u32) -> Vec<u8> {
    let mut body = Vec::new();
    body.push(AF_INET);
    body.push(0);
    body.extend_from_slice(&0u16.to_ne_bytes());
    body.extend_from_slice(&(ifindex as i32).to_ne_bytes());
    body.extend_from_slice(&0u32.to_ne_bytes());
    body.extend_from_slice(&0u32.to_ne_bytes());
    build_nlmsg(RTM_DELLINK, NLM_F_REQUEST | NLM_F_ACK, seq, &body)
}

/// Build an `RTM_GETROUTE` dump request (used to find the current default route).
pub(crate) fn build_route_dump(seq: u32) -> Vec<u8> {
    let mut body = Vec::new();
    body.push(AF_INET); // rtm_family
    body.extend_from_slice(&[0u8; 11]); // rest of rtmsg zeroed
    build_nlmsg(RTM_GETROUTE, NLM_F_REQUEST | NLM_F_DUMP, seq, &body)
}

/// Build an `RTM_GETROUTE` request for the route the kernel uses to `dest`.
pub(crate) fn build_route_get(seq: u32, dest: Ipv4Addr) -> Vec<u8> {
    let mut body = Vec::new();
    body.push(AF_INET); // rtm_family
    body.push(32); // rtm_dst_len
    body.extend_from_slice(&[0u8; 10]); // rest of rtmsg zeroed
    push_rtattr(&mut body, RTA_DST, &dest.octets());
    build_nlmsg(RTM_GETROUTE, NLM_F_REQUEST, seq, &body)
}

/// Build an `RTM_GETLINK` request for one interface.
pub(crate) fn build_link_get(seq: u32, ifindex: u32) -> Vec<u8> {
    let mut body = Vec::new();
    body.push(0); // ifi_family: AF_UNSPEC
    body.push(0);
    body.extend_from_slice(&0u16.to_ne_bytes());
    body.extend_from_slice(&(ifindex as i32).to_ne_bytes());
    body.extend_from_slice(&0u32.to_ne_bytes());
    body.extend_from_slice(&0u32.to_ne_bytes());
    build_nlmsg(RTM_GETLINK, NLM_F_REQUEST, seq, &body)
}

/// Build an `RTM_GETADDR` dump request for the IPv4 addresses.
pub(crate) fn build_addr_dump(seq: u32) -> Vec<u8> {
    let mut body = Vec::new();
    body.push(AF_INET); // ifa_family
    body.extend_from_slice(&[0u8; 7]); // rest of ifaddrmsg zeroed
    build_nlmsg(RTM_GETADDR, NLM_F_REQUEST | NLM_F_DUMP, seq, &body)
}

// ---- pure message parsers (unit-tested) ----

/// One netlink message in a receive buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Message<'a> {
    kind: u16,
    flags: u16,
    seq: u32,
    /// The whole message, header included.
    bytes: &'a [u8],
}

/// Split a receive buffer into its messages.
fn messages(buf: &[u8]) -> io::Result<Vec<Message<'_>>> {
    let mut found = Vec::new();
    let mut off = 0usize;
    while off + 16 <= buf.len() {
        let len = u32::from_ne_bytes(buf[off..off + 4].try_into().unwrap()) as usize;
        if len < 16 || off + len > buf.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "short nlmsg"));
        }
        found.push(Message {
            kind: u16::from_ne_bytes(buf[off + 4..off + 6].try_into().unwrap()),
            flags: u16::from_ne_bytes(buf[off + 6..off + 8].try_into().unwrap()),
            seq: u32::from_ne_bytes(buf[off + 8..off + 12].try_into().unwrap()),
            bytes: &buf[off..off + len],
        });
        off += nl_align(len);
    }
    Ok(found)
}

/// The attributes of `msg`, which start `start` bytes into it.
fn attributes(msg: &[u8], start: usize) -> Vec<(u16, &[u8])> {
    let mut found = Vec::new();
    let mut p = start;
    while p + 4 <= msg.len() {
        let len = u16::from_ne_bytes(msg[p..p + 2].try_into().unwrap()) as usize;
        let kind = u16::from_ne_bytes(msg[p + 2..p + 4].try_into().unwrap());
        if len < 4 || p + len > msg.len() {
            break;
        }
        found.push((kind, &msg[p + 4..p + len]));
        p += rta_align(len);
    }
    found
}

fn ipv4(payload: &[u8]) -> Option<Ipv4Addr> {
    let octets: [u8; 4] = payload.try_into().ok()?;
    Some(Ipv4Addr::from(octets))
}

fn u32_of(payload: &[u8]) -> Option<u32> {
    Some(u32::from_ne_bytes(payload.try_into().ok()?))
}

/// An IPv4 route, as an `RTM_NEWROUTE` message describes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Route {
    pub dst_len: u8,
    pub table: u32,
    pub gateway: Option<Ipv4Addr>,
    pub oif: Option<u32>,
    /// The route metric. Lower wins.
    pub priority: u32,
}

/// A default route in the main table, with a gateway and an interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DefaultRoute {
    pub gateway: Ipv4Addr,
    pub oif: u32,
    pub priority: u32,
}

impl Route {
    /// This route as a default route in the main table, if it is one.
    pub fn as_default(&self) -> Option<DefaultRoute> {
        match (self.dst_len, self.table, self.gateway, self.oif) {
            (0, table, Some(gateway), Some(oif)) if table == u32::from(RT_TABLE_MAIN) => {
                Some(DefaultRoute {
                    gateway,
                    oif,
                    priority: self.priority,
                })
            }
            _ => None,
        }
    }
}

/// Parse an `RTM_NEWROUTE` or `RTM_DELROUTE` message.
fn parse_route(msg: &[u8]) -> Option<Route> {
    // nlmsghdr is 16 bytes; rtmsg is 12.
    if msg.len() < 16 + 12 || msg[16] != AF_INET {
        return None;
    }
    let mut route = Route {
        dst_len: msg[17],
        table: u32::from(msg[20]),
        gateway: None,
        oif: None,
        priority: 0,
    };
    for (kind, payload) in attributes(msg, 16 + 12) {
        match kind {
            RTA_GATEWAY => route.gateway = ipv4(payload),
            RTA_OIF => route.oif = u32_of(payload),
            RTA_PRIORITY => route.priority = u32_of(payload).unwrap_or(0),
            RTA_TABLE => route.table = u32_of(payload).unwrap_or(route.table),
            _ => {}
        }
    }
    Some(route)
}

/// Whether an `RTM_NEWLINK` message shows a link that can carry traffic: its
/// operational state is up, or unknown on a link that is up and running, as
/// some virtual links report.
fn parse_link_usable(msg: &[u8]) -> Option<bool> {
    // ifinfomsg is 16 bytes: family, pad, type, index, flags, change.
    if msg.len() < 16 + 16 {
        return None;
    }
    let flags = u32::from_ne_bytes(msg[24..28].try_into().ok()?);
    let operstate = attributes(msg, 16 + 16)
        .into_iter()
        .find(|(kind, _)| *kind == IFLA_OPERSTATE)
        .and_then(|(_, payload)| payload.first().copied());
    let running = flags & (IFF_UP | IFF_RUNNING) == IFF_UP | IFF_RUNNING;
    Some(match operstate {
        Some(IF_OPER_UP) => true,
        Some(IF_OPER_UNKNOWN) | None => running,
        Some(_) => false,
    })
}

/// The interface index and IPv4 address in an `RTM_NEWADDR` message.
fn parse_address(msg: &[u8]) -> Option<(u32, Ipv4Addr)> {
    // ifaddrmsg is 8 bytes: family, prefixlen, flags, scope, index.
    if msg.len() < 16 + 8 || msg[16] != AF_INET {
        return None;
    }
    let index = u32::from_ne_bytes(msg[20..24].try_into().ok()?);
    let attrs = attributes(msg, 16 + 8);
    let find = |wanted| {
        attrs
            .iter()
            .find(|(kind, _)| *kind == wanted)
            .and_then(|(_, payload)| ipv4(payload))
    };
    Some((index, find(IFA_LOCAL).or_else(|| find(IFA_ADDRESS))?))
}

/// Whether a buffer from [`NetlinkListener`] holds news about an interface
/// other than `skip`. A route without an output interface counts as news.
pub(crate) fn concerns_other(buf: &[u8], skip: u32) -> bool {
    let Ok(found) = messages(buf) else {
        return true;
    };
    found.iter().any(|msg| {
        let index = match msg.kind {
            RTM_NEWLINK | RTM_DELLINK | RTM_NEWADDR | RTM_DELADDR if msg.bytes.len() >= 24 => {
                Some(u32::from_ne_bytes(msg.bytes[20..24].try_into().unwrap()))
            }
            RTM_NEWROUTE | RTM_DELROUTE => parse_route(msg.bytes).and_then(|route| route.oif),
            _ => return false,
        };
        index != Some(skip)
    })
}

/// Resolve an interface index to its name (e.g. for a tun-skip check).
pub fn if_indextoname(index: u32) -> Option<String> {
    let mut buf = [0u8; libc::IF_NAMESIZE];
    // SAFETY: buf is IF_NAMESIZE bytes; if_indextoname writes a NUL-terminated name.
    let p = unsafe { libc::if_indextoname(index, buf.as_mut_ptr() as *mut libc::c_char) };
    if p.is_null() {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8(buf[..end].to_vec()).ok()
}

/// Resolve an interface name to its kernel index.
pub fn if_nametoindex(name: &str) -> io::Result<u32> {
    let cname = std::ffi::CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interface name has NUL"))?;
    // SAFETY: cname is a valid NUL-terminated C string.
    let idx = unsafe { libc::if_nametoindex(cname.as_ptr()) };
    if idx == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(idx)
    }
}

/// Whether a network interface with the given name currently exists.
///
/// This is the ground-truth signal for "is the tunnel up?" — it reflects kernel
/// state, not a recorded PID or a state file. Requires no privilege.
pub fn interface_exists(name: &str) -> bool {
    if_nametoindex(name).is_ok()
}

/// Read the first IPv4 address currently assigned to `name`, live from the
/// kernel via `getifaddrs`. Returns `None` if the interface is absent or has no
/// IPv4 address. Requires no privilege.
pub fn interface_ipv4(name: &str) -> Option<std::net::Ipv4Addr> {
    use std::net::Ipv4Addr;

    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs allocates a linked list that we free below.
    if unsafe { libc::getifaddrs(&mut ifap) } != 0 {
        return None;
    }
    let mut result: Option<Ipv4Addr> = None;
    let mut cur = ifap;
    // SAFETY: walk the NULL-terminated list; nodes are valid until freeifaddrs.
    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        if !ifa.ifa_addr.is_null() {
            let sa = unsafe { &*ifa.ifa_addr };
            if sa.sa_family as i32 == libc::AF_INET {
                let cname = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) };
                if cname.to_str().map(|n| n == name).unwrap_or(false) {
                    let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                    result = Some(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)));
                    break;
                }
            }
        }
        cur = ifa.ifa_next;
    }
    // SAFETY: ifap came from getifaddrs and is freed exactly once.
    unsafe { libc::freeifaddrs(ifap) };
    result
}

// ---- socket adapter (thin) ----

/// A `NETLINK_ROUTE` socket for issuing rtnetlink requests in-process.
pub struct NetlinkSocket {
    fd: OwnedFd,
    seq: u32,
}

impl NetlinkSocket {
    /// Open and bind a `NETLINK_ROUTE` socket.
    pub fn open() -> io::Result<Self> {
        // SAFETY: standard socket(2) call with valid args.
        let raw = unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_RAW, NETLINK_ROUTE) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: raw is a freshly-created, owned fd.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };

        // Bind with pid=0 so the kernel assigns the port id.
        let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        addr.nl_family = libc::AF_NETLINK as u16;
        // SAFETY: addr is a valid sockaddr_nl for the lifetime of the call.
        let rc = unsafe {
            libc::bind(
                fd.as_raw_fd(),
                &addr as *const _ as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: REPLY_DEADLINE is a valid timeval for the lifetime of the call.
        let rc = unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                (&REPLY_DEADLINE as *const libc::timeval).cast(),
                std::mem::size_of::<libc::timeval>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd, seq: 1 })
    }

    fn next_seq(&mut self) -> u32 {
        let s = self.seq;
        self.seq = self.seq.wrapping_add(1);
        s
    }

    /// Send a pre-built request and wait for its ACK (NLMSG_ERROR with err==0)
    /// or a kernel error. Returns the error code as an `io::Error` on failure.
    fn send_ack(&mut self, msg: &[u8]) -> io::Result<()> {
        self.request(msg).map(drop)
    }

    /// Send a pre-built request and collect the kernel's answer: every message
    /// of a dump up to `NLMSG_DONE`, or the single reply. Messages that answer
    /// an earlier request are skipped by their sequence number.
    fn request(&mut self, msg: &[u8]) -> io::Result<Vec<Vec<u8>>> {
        let seq = u32::from_ne_bytes(msg[8..12].try_into().unwrap());
        self.send_raw(msg)?;
        let mut answer = Vec::new();
        let mut buf = vec![0u8; 32768];
        loop {
            let n = self.recv_raw(&mut buf)?;
            for reply in messages(&buf[..n])? {
                if reply.seq != seq {
                    continue;
                }
                match reply.kind {
                    NLMSG_ERROR => {
                        // struct nlmsgerr { s32 error; struct nlmsghdr orig; }
                        let err = reply
                            .bytes
                            .get(16..20)
                            .map(|b| i32::from_ne_bytes(b.try_into().unwrap()))
                            .unwrap_or(0);
                        return match err {
                            0 => Ok(answer),
                            err => Err(io::Error::from_raw_os_error(-err)),
                        };
                    }
                    NLMSG_DONE => return Ok(answer),
                    _ => {
                        answer.push(reply.bytes.to_vec());
                        if reply.flags & NLM_F_MULTI == 0 {
                            return Ok(answer);
                        }
                    }
                }
            }
        }
    }

    fn send_raw(&self, msg: &[u8]) -> io::Result<()> {
        // SAFETY: msg points to `msg.len()` valid bytes; fd is open.
        let rc = unsafe {
            libc::send(
                self.fd.as_raw_fd(),
                msg.as_ptr() as *const libc::c_void,
                msg.len(),
                0,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn recv_raw(&self, buf: &mut [u8]) -> io::Result<usize> {
        // SAFETY: buf is a valid writable slice; fd is open.
        let rc = unsafe {
            libc::recv(
                self.fd.as_raw_fd(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
                0,
            )
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            return Err(match err.kind() {
                io::ErrorKind::WouldBlock => io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the kernel did not answer the netlink request within 1 s",
                ),
                _ => err,
            });
        }
        Ok(rc as usize)
    }

    /// Bring the link up.
    pub fn link_up(&mut self, ifindex: u32) -> io::Result<()> {
        let seq = self.next_seq();
        self.send_ack(&build_link_up(seq, ifindex))
    }

    /// Set the link MTU.
    pub fn link_set_mtu(&mut self, ifindex: u32, mtu: u32) -> io::Result<()> {
        let seq = self.next_seq();
        self.send_ack(&build_link_mtu(seq, ifindex, mtu))
    }

    /// Add an IPv4 address to the interface.
    pub fn addr_add(&mut self, ifindex: u32, addr: Ipv4Addr, prefix: u8) -> io::Result<()> {
        let seq = self.next_seq();
        self.send_ack(&build_addr_add(seq, ifindex, addr, prefix))
    }

    /// Add (or replace) a device-bound route `dest/prefix` out of `ifindex`.
    pub fn route_add_dev(
        &mut self,
        dest: Ipv4Addr,
        prefix: u8,
        ifindex: u32,
        replace: bool,
    ) -> io::Result<()> {
        let seq = self.next_seq();
        self.send_ack(&build_route(
            seq,
            false,
            replace,
            dest,
            prefix,
            Some(ifindex),
            None,
        ))
    }

    /// Add (or replace) a via-gateway route `dest/prefix` via `gateway` out of
    /// `ifindex` (used to pin the VPN server to the original default gateway).
    pub fn route_add_via(
        &mut self,
        dest: Ipv4Addr,
        prefix: u8,
        gateway: Ipv4Addr,
        ifindex: u32,
        replace: bool,
    ) -> io::Result<()> {
        let seq = self.next_seq();
        self.send_ack(&build_route(
            seq,
            false,
            replace,
            dest,
            prefix,
            Some(ifindex),
            Some(gateway),
        ))
    }

    /// Delete a route `dest/prefix` (matches regardless of nexthop).
    pub fn route_del(&mut self, dest: Ipv4Addr, prefix: u8) -> io::Result<()> {
        let seq = self.next_seq();
        // Deleting a missing route returns ESRCH; callers treat that as success.
        match self.send_ack(&build_route(seq, true, false, dest, prefix, None, None)) {
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => Ok(()),
            other => other,
        }
    }

    /// Delete the interface (reaps device-bound routes). Treats a missing
    /// interface (ENODEV) as success.
    pub fn link_del(&mut self, ifindex: u32) -> io::Result<()> {
        let seq = self.next_seq();
        match self.send_ack(&build_link_del(seq, ifindex)) {
            Err(e) if e.raw_os_error() == Some(libc::ENODEV) => Ok(()),
            other => other,
        }
    }

    /// The default routes of the main table that have a gateway and an
    /// interface, lowest metric first.
    pub fn default_routes(&mut self) -> io::Result<Vec<DefaultRoute>> {
        let seq = self.next_seq();
        let mut found: Vec<DefaultRoute> = self
            .request(&build_route_dump(seq))?
            .iter()
            .filter_map(|msg| parse_route(msg)?.as_default())
            .collect();
        found.sort_by_key(|route| route.priority);
        Ok(found)
    }

    /// The route the kernel uses for packets to `dest`, or `None` when `dest`
    /// is unreachable.
    pub fn route_to(&mut self, dest: Ipv4Addr) -> io::Result<Option<Route>> {
        let seq = self.next_seq();
        match self.request(&build_route_get(seq, dest)) {
            Ok(answer) => Ok(answer.iter().find_map(|msg| parse_route(msg))),
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::ENETUNREACH | libc::EHOSTUNREACH)
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Whether interface `ifindex` can carry traffic. A missing interface
    /// cannot.
    pub fn link_usable(&mut self, ifindex: u32) -> io::Result<bool> {
        let seq = self.next_seq();
        match self.request(&build_link_get(seq, ifindex)) {
            Ok(answer) => Ok(answer
                .iter()
                .find_map(|msg| parse_link_usable(msg))
                .unwrap_or(false)),
            Err(e) if e.raw_os_error() == Some(libc::ENODEV) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Every IPv4 address on the host, with the index of its interface.
    pub fn ipv4_addresses(&mut self) -> io::Result<Vec<(u32, Ipv4Addr)>> {
        let seq = self.next_seq();
        Ok(self
            .request(&build_addr_dump(seq))?
            .iter()
            .filter_map(|msg| parse_address(msg))
            .collect())
    }
}

/// A `NETLINK_ROUTE` socket that receives the kernel's notices about links,
/// IPv4 addresses and IPv4 routes. Joining these groups needs no privilege.
pub struct NetlinkListener {
    fd: tokio::io::unix::AsyncFd<OwnedFd>,
}

impl NetlinkListener {
    /// Open the socket and join the link, address and route groups.
    pub fn open() -> io::Result<Self> {
        // SAFETY: standard socket(2) call with valid args.
        let raw = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                NETLINK_ROUTE,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: raw is a freshly-created, owned fd.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: an all-zero sockaddr_nl is valid; the fields are set below.
        let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        addr.nl_family = libc::AF_NETLINK as u16;
        addr.nl_groups = RTMGRP_LINK | RTMGRP_IPV4_IFADDR | RTMGRP_IPV4_ROUTE;
        // SAFETY: addr is a valid sockaddr_nl for the lifetime of the call.
        let rc = unsafe {
            libc::bind(
                fd.as_raw_fd(),
                &addr as *const _ as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is an open, non-blocking socket and the `AsyncFd` takes
        // ownership of it. Its raw fd stays the same until the `AsyncFd` drops
        // the `OwnedFd`, which is the only place the fd is closed.
        let fd = unsafe { tokio::io::unix::AsyncFd::register(fd) }.map_err(|e| e.into_parts().1)?;
        Ok(Self { fd })
    }

    /// Wait for news about an interface other than `skip`. A lost-message
    /// error counts as news, since the missed message may have been some.
    pub async fn changed(&self, skip: u32) -> io::Result<()> {
        let mut buf = vec![0u8; 32768];
        loop {
            let mut guard = self.fd.readable().await?;
            match guard.try_io(|fd| recv_nonblocking(fd.get_ref(), &mut buf)) {
                Ok(Ok(n)) if concerns_other(&buf[..n], skip) => return Ok(()),
                Ok(Ok(_)) => {}
                Ok(Err(e)) if e.raw_os_error() == Some(libc::ENOBUFS) => return Ok(()),
                Ok(Err(e)) => return Err(e),
                Err(_would_block) => {}
            }
        }
    }

    /// Discard every queued message.
    pub fn drain(&self) {
        let mut buf = vec![0u8; 32768];
        loop {
            match recv_nonblocking(self.fd.get_ref(), &mut buf) {
                Ok(_) => {}
                Err(e) if e.raw_os_error() == Some(libc::ENOBUFS) => {}
                Err(_) => return,
            }
        }
    }
}

fn recv_nonblocking(fd: &OwnedFd, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: buf is a valid writable slice; fd is open.
    let rc = unsafe {
        libc::recv(
            fd.as_raw_fd(),
            buf.as_mut_ptr() as *mut libc::c_void,
            buf.len(),
            libc::MSG_DONTWAIT,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(rc as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_without_an_answer_times_out() {
        let sock = NetlinkSocket::open().unwrap();
        let started = std::time::Instant::now();
        let mut buf = [0u8; 64];

        let err = sock.recv_raw(&mut buf).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
    }

    #[test]
    fn alignment_helpers() {
        assert_eq!(nl_align(0), 0);
        assert_eq!(nl_align(1), 4);
        assert_eq!(nl_align(4), 4);
        assert_eq!(nl_align(5), 8);
        assert_eq!(rta_align(6), 8);
    }

    #[test]
    fn nlmsg_header_has_correct_length_and_fields() {
        let body = vec![0u8; 16];
        let msg = build_nlmsg(RTM_NEWLINK, NLM_F_REQUEST | NLM_F_ACK, 7, &body);
        // total length = 16 (header) + 16 (body) = 32, already aligned.
        assert_eq!(msg.len(), 32);
        let len = u32::from_ne_bytes(msg[0..4].try_into().unwrap());
        assert_eq!(len, 32);
        let mtype = u16::from_ne_bytes(msg[4..6].try_into().unwrap());
        assert_eq!(mtype, RTM_NEWLINK);
        let flags = u16::from_ne_bytes(msg[6..8].try_into().unwrap());
        assert_eq!(flags, NLM_F_REQUEST | NLM_F_ACK);
        let seq = u32::from_ne_bytes(msg[8..12].try_into().unwrap());
        assert_eq!(seq, 7);
    }

    #[test]
    fn rtattr_is_aligned_and_well_formed() {
        let mut buf = Vec::new();
        // 4-byte payload -> len 8, already aligned.
        push_rtattr(&mut buf, IFLA_MTU, &1411u32.to_ne_bytes());
        assert_eq!(buf.len(), 8);
        let alen = u16::from_ne_bytes(buf[0..2].try_into().unwrap());
        assert_eq!(alen, 8);
        let atype = u16::from_ne_bytes(buf[2..4].try_into().unwrap());
        assert_eq!(atype, IFLA_MTU);
        let val = u32::from_ne_bytes(buf[4..8].try_into().unwrap());
        assert_eq!(val, 1411);

        // 1-byte payload -> len 5, padded to 8.
        let mut buf2 = Vec::new();
        push_rtattr(&mut buf2, 1, &[0xaa]);
        assert_eq!(buf2.len(), 8, "must pad to RTA_ALIGNTO");
        let alen2 = u16::from_ne_bytes(buf2[0..2].try_into().unwrap());
        assert_eq!(alen2, 5, "len field excludes padding");
    }

    #[test]
    fn link_up_sets_only_up_bit() {
        let msg = build_link_up(1, 42);
        // body starts at offset 16: ifinfomsg.
        let body = &msg[16..];
        // ifi_index at body[4..8].
        let idx = i32::from_ne_bytes(body[4..8].try_into().unwrap());
        assert_eq!(idx, 42);
        let flags = u32::from_ne_bytes(body[8..12].try_into().unwrap());
        let change = u32::from_ne_bytes(body[12..16].try_into().unwrap());
        assert_eq!(flags & IFF_UP, IFF_UP);
        assert_eq!(change, IFF_UP, "change mask must touch only the UP bit");
    }

    #[test]
    fn addr_add_carries_prefix_and_address() {
        let msg = build_addr_add(1, 7, Ipv4Addr::new(10, 10, 99, 2), 32);
        let body = &msg[16..];
        assert_eq!(body[0], AF_INET); // ifa_family
        assert_eq!(body[1], 32); // ifa_prefixlen
        let idx = u32::from_ne_bytes(body[4..8].try_into().unwrap());
        assert_eq!(idx, 7);
        // The 10.10.99.2 octets must appear (IFA_LOCAL payload).
        assert!(msg.windows(4).any(|w| w == [10, 10, 99, 2]));
    }

    #[test]
    fn device_route_is_link_scoped_with_oif() {
        let msg = build_route(1, false, true, Ipv4Addr::new(0, 0, 0, 0), 1, Some(9), None);
        let body = &msg[16..];
        assert_eq!(body[0], AF_INET); // rtm_family
        assert_eq!(body[1], 1); // rtm_dst_len (0.0.0.0/1)
                                // rtmsg layout: family,dst_len,src_len,tos,table,protocol,scope,type
        assert_eq!(body[6], RT_SCOPE_LINK); // rtm_scope for device routes
                                            // REPLACE flag present.
        let flags = u16::from_ne_bytes(msg[6..8].try_into().unwrap());
        assert_eq!(flags & NLM_F_REPLACE, NLM_F_REPLACE);
        let mtype = u16::from_ne_bytes(msg[4..6].try_into().unwrap());
        assert_eq!(mtype, RTM_NEWROUTE);
    }

    #[test]
    fn gateway_route_is_universe_scoped_with_gateway() {
        let msg = build_route(
            1,
            false,
            true,
            Ipv4Addr::new(98, 128, 165, 149),
            32,
            Some(3),
            Some(Ipv4Addr::new(192, 168, 0, 1)),
        );
        let body = &msg[16..];
        assert_eq!(body[6], RT_SCOPE_UNIVERSE); // gateway routes are universe-scoped
                                                // Gateway octets present.
        assert!(msg.windows(4).any(|w| w == [192, 168, 0, 1]));
        // Destination octets present.
        assert!(msg.windows(4).any(|w| w == [98, 128, 165, 149]));
    }

    #[test]
    fn delete_route_uses_delroute_type() {
        let msg = build_route(5, true, false, Ipv4Addr::new(10, 0, 0, 0), 8, None, None);
        let mtype = u16::from_ne_bytes(msg[4..6].try_into().unwrap());
        assert_eq!(mtype, RTM_DELROUTE);
        let seq = u32::from_ne_bytes(msg[8..12].try_into().unwrap());
        assert_eq!(seq, 5);
    }

    #[test]
    fn link_del_uses_dellink_type_and_index() {
        let msg = build_link_del(2, 11);
        let mtype = u16::from_ne_bytes(msg[4..6].try_into().unwrap());
        assert_eq!(mtype, RTM_DELLINK);
        let body = &msg[16..];
        let idx = i32::from_ne_bytes(body[4..8].try_into().unwrap());
        assert_eq!(idx, 11);
    }

    fn route_msg(dst_len: u8, attrs: &[(u16, Vec<u8>)]) -> Vec<u8> {
        let mut body = Vec::new();
        body.push(AF_INET); // family
        body.push(dst_len);
        body.push(0); // src_len
        body.push(0); // tos
        body.push(RT_TABLE_MAIN); // table
        body.push(RTPROT_BOOT); // protocol
        body.push(RT_SCOPE_UNIVERSE); // scope
        body.push(RTN_UNICAST); // type
        body.extend_from_slice(&0u32.to_ne_bytes()); // flags
        for (kind, payload) in attrs {
            push_rtattr(&mut body, *kind, payload);
        }
        build_nlmsg(RTM_NEWROUTE, 0, 1, &body)
    }

    #[test]
    fn a_default_route_has_its_gateway_interface_and_metric() {
        let msg = route_msg(
            0,
            &[
                (RTA_GATEWAY, vec![192, 168, 0, 1]),
                (RTA_OIF, 7u32.to_ne_bytes().to_vec()),
                (RTA_PRIORITY, 600u32.to_ne_bytes().to_vec()),
            ],
        );

        let route = parse_route(&msg).unwrap();

        assert_eq!(
            route.as_default(),
            Some(DefaultRoute {
                gateway: Ipv4Addr::new(192, 168, 0, 1),
                oif: 7,
                priority: 600,
            })
        );
    }

    #[test]
    fn a_network_route_is_not_a_default_route() {
        let msg = route_msg(
            24,
            &[
                (RTA_GATEWAY, vec![10, 0, 0, 1]),
                (RTA_OIF, 3u32.to_ne_bytes().to_vec()),
            ],
        );
        assert_eq!(parse_route(&msg).unwrap().as_default(), None);
    }

    #[test]
    fn a_link_is_usable_when_up_or_unknown_and_running() {
        let link = |flags: u32, operstate: Option<u8>| {
            let mut body = Vec::new();
            body.push(0);
            body.push(0);
            body.extend_from_slice(&0u16.to_ne_bytes());
            body.extend_from_slice(&3i32.to_ne_bytes());
            body.extend_from_slice(&flags.to_ne_bytes());
            body.extend_from_slice(&0u32.to_ne_bytes());
            if let Some(state) = operstate {
                push_rtattr(&mut body, IFLA_OPERSTATE, &[state]);
            }
            build_nlmsg(RTM_NEWLINK, 0, 1, &body)
        };
        let running = IFF_UP | IFF_RUNNING;
        const DORMANT: u8 = 5;
        const DOWN: u8 = 2;

        assert_eq!(
            parse_link_usable(&link(running, Some(IF_OPER_UP))),
            Some(true)
        );
        assert_eq!(
            parse_link_usable(&link(running, Some(IF_OPER_UNKNOWN))),
            Some(true)
        );
        assert_eq!(
            parse_link_usable(&link(running, Some(DORMANT))),
            Some(false)
        );
        assert_eq!(parse_link_usable(&link(IFF_UP, Some(DOWN))), Some(false));
        assert_eq!(
            parse_link_usable(&link(IFF_UP, Some(IF_OPER_UNKNOWN))),
            Some(false)
        );
    }

    #[test]
    fn an_address_message_gives_its_interface_and_address() {
        let mut body = Vec::new();
        body.push(AF_INET);
        body.push(24);
        body.push(0);
        body.push(RT_SCOPE_UNIVERSE);
        body.extend_from_slice(&4u32.to_ne_bytes());
        push_rtattr(&mut body, IFA_ADDRESS, &[192, 168, 0, 20]);
        push_rtattr(&mut body, IFA_LOCAL, &[192, 168, 0, 20]);
        let msg = build_nlmsg(RTM_NEWADDR, 0, 1, &body);

        assert_eq!(
            parse_address(&msg),
            Some((4, Ipv4Addr::new(192, 168, 0, 20)))
        );
    }

    #[test]
    fn news_about_the_tun_alone_is_ignored() {
        let tun = 9u32;
        let on = |oif: u32| route_msg(1, &[(RTA_OIF, oif.to_ne_bytes().to_vec())]);
        let mut both = on(tun);
        both.extend(on(3));

        assert!(!concerns_other(&on(tun), tun));
        assert!(concerns_other(&on(3), tun));
        assert!(concerns_other(&both, tun));
        assert!(concerns_other(&route_msg(32, &[]), tun), "no interface");
    }

    #[test]
    fn a_reply_to_an_earlier_request_is_skipped() {
        let mut sock = NetlinkSocket::open().unwrap();
        // A dump left unread on the socket, as an early return used to leave it.
        let stale = sock.next_seq();
        sock.send_raw(&build_route_dump(stale)).unwrap();

        let route = sock.route_to(Ipv4Addr::new(127, 0, 0, 1)).unwrap();

        assert_eq!(
            route.and_then(|r| r.oif),
            Some(if_nametoindex("lo").unwrap())
        );
    }

    #[test]
    fn the_host_addresses_include_loopback() {
        let mut sock = NetlinkSocket::open().unwrap();

        let addresses = sock.ipv4_addresses().unwrap();

        assert!(addresses.contains(&(if_nametoindex("lo").unwrap(), Ipv4Addr::new(127, 0, 0, 1))));
    }

    #[test]
    fn the_kernel_answers_route_link_and_default_queries() {
        let mut sock = NetlinkSocket::open().unwrap();
        let lo = if_nametoindex("lo").unwrap();

        let route = sock.route_to(Ipv4Addr::new(127, 0, 0, 1)).unwrap().unwrap();
        assert_eq!(route.oif, Some(lo));
        assert!(sock.link_usable(lo).unwrap(), "loopback is up");
        assert!(!sock.link_usable(999_999).unwrap(), "no such link");
        sock.default_routes().unwrap();
    }

    #[tokio::test]
    async fn the_listener_joins_its_groups_without_privilege() {
        let listener = NetlinkListener::open().unwrap();
        listener.drain();
        let quiet =
            tokio::time::timeout(std::time::Duration::from_millis(50), listener.changed(0)).await;
        // Whatever the host does meanwhile, the socket works.
        assert!(matches!(quiet, Err(_) | Ok(Ok(()))));
    }

    // T002 — bounded real adapter test for the status ground-truth helpers.
    // Uses the loopback interface, which always exists and carries 127.0.0.1.

    #[test]
    fn interface_exists_for_loopback_not_for_bogus() {
        assert!(interface_exists("lo"), "loopback must exist");
        assert!(
            !interface_exists("akon-no-such-iface0"),
            "a clearly-absent interface must not exist"
        );
    }

    #[test]
    fn interface_ipv4_reads_loopback_address() {
        assert_eq!(
            interface_ipv4("lo"),
            Some(std::net::Ipv4Addr::new(127, 0, 0, 1))
        );
        assert_eq!(interface_ipv4("akon-no-such-iface0"), None);
    }
}

#[cfg(test)]
mod properties {
    use super::*;
    use proptest::collection::vec;
    use proptest::prelude::*;

    fn address() -> impl Strategy<Value = Ipv4Addr> {
        any::<[u8; 4]>().prop_map(Ipv4Addr::from)
    }

    /// The kind, flags, sequence number and body of a message.
    type Parts = (u16, u16, u32, Vec<u8>);

    fn message() -> impl Strategy<Value = Parts> {
        (
            any::<u16>(),
            any::<u16>(),
            any::<u32>(),
            vec(any::<u8>(), 0..60),
        )
    }

    fn build(messages: &[Parts]) -> Vec<u8> {
        messages
            .iter()
            .flat_map(|(kind, flags, seq, body)| build_nlmsg(*kind, *flags, *seq, body))
            .collect()
    }

    /// A message the parsers look at, with a body that is close to a real one.
    fn news() -> impl Strategy<Value = Vec<u8>> {
        let kind = prop_oneof![
            Just(RTM_NEWLINK),
            Just(RTM_DELLINK),
            Just(RTM_NEWADDR),
            Just(RTM_DELADDR),
            Just(RTM_NEWROUTE),
            Just(RTM_DELROUTE),
            any::<u16>(),
        ];
        let family = prop_oneof![Just(AF_INET), any::<u8>()];
        let attrs = vec((0u16..32, vec(any::<u8>(), 0..10)), 0..6);
        (kind, family, vec(any::<u8>(), 0..20), attrs).prop_map(|(kind, family, head, attrs)| {
            let mut body = vec![family];
            body.extend(head);
            for (attr, payload) in attrs {
                push_rtattr(&mut body, attr, &payload);
            }
            build_nlmsg(kind, 0, 1, &body)
        })
    }

    /// Run every parser over `buf`.
    fn parse_all(buf: &[u8]) {
        let whole = std::iter::once(buf);
        let found = messages(buf).unwrap_or_default();
        for msg in whole.chain(found.iter().map(|msg| msg.bytes)) {
            let _ = parse_route(msg).and_then(|route| route.as_default());
            let _ = parse_link_usable(msg);
            let _ = parse_address(msg);
        }
        concerns_other(buf, 1);
    }

    proptest! {
        #[test]
        fn a_buffer_splits_back_into_the_messages_it_was_built_from(
            built in vec(message(), 0..6),
        ) {
            let buf = build(&built);
            let found: Vec<Parts> = messages(&buf)
                .unwrap()
                .into_iter()
                .map(|msg| (msg.kind, msg.flags, msg.seq, msg.bytes[16..].to_vec()))
                .collect();
            prop_assert_eq!(found, built);
        }

        #[test]
        fn a_cut_buffer_gives_only_whole_messages_or_an_error(
            built in vec(message(), 1..5),
            cut in any::<prop::sample::Index>(),
        ) {
            let buf = build(&built);
            let whole = messages(&buf).unwrap();
            if let Ok(found) = messages(&buf[..cut.index(buf.len())]) {
                prop_assert_eq!(&found[..], &whole[..found.len()]);
            }
        }

        #[test]
        fn attributes_read_back_as_they_were_written(
            words in 0usize..5,
            attrs in vec((any::<u16>(), vec(any::<u8>(), 0..20)), 0..6),
        ) {
            // Every family header is a multiple of 4 bytes.
            let start = words * 4;
            let mut msg = vec![0; start];
            for (kind, payload) in &attrs {
                push_rtattr(&mut msg, *kind, payload);
            }
            let found: Vec<(u16, Vec<u8>)> = attributes(&msg, start)
                .into_iter()
                .map(|(kind, payload)| (kind, payload.to_vec()))
                .collect();
            prop_assert_eq!(found, attrs);
        }

        #[test]
        fn no_bytes_panic_or_hang_the_parsers(
            noise in vec(any::<u8>(), 0..100),
            mut news in vec(news(), 1..4).prop_map(|n| n.concat()),
            cut in any::<prop::sample::Index>(),
            damage in vec((any::<prop::sample::Index>(), any::<u8>()), 1..4),
        ) {
            parse_all(&noise);
            parse_all(&news);
            parse_all(&news[..cut.index(news.len())]);
            for (at, byte) in damage {
                let at = at.index(news.len());
                news[at] = byte;
            }
            parse_all(&news);
        }

        #[test]
        fn a_built_route_reads_back_with_its_destination_gateway_and_interface(
            dest in address(),
            prefix in 0u8..=32,
            oif in proptest::option::of(any::<u32>()),
            gateway in proptest::option::of(address()),
            del in any::<bool>(),
        ) {
            let msg = build_route(1, del, false, dest, prefix, oif, gateway);
            let route = Route {
                dst_len: prefix,
                table: u32::from(RT_TABLE_MAIN),
                gateway,
                oif,
                priority: 0,
            };
            prop_assert_eq!(parse_route(&msg), Some(route));
            let dst = attributes(&msg, 16 + 12)
                .into_iter()
                .find(|(kind, _)| *kind == RTA_DST)
                .and_then(|(_, payload)| ipv4(payload));
            prop_assert_eq!(dst, Some(dest));
        }

        #[test]
        fn a_built_address_reads_back(
            index in any::<u32>(),
            addr in address(),
            prefix in 0u8..=32,
        ) {
            prop_assert_eq!(
                parse_address(&build_addr_add(1, index, addr, prefix)),
                Some((index, addr))
            );
        }

        #[test]
        fn only_news_about_another_interface_counts(
            interfaces in vec((1u32..4, 0usize..4), 0..6),
            skip in 1u32..4,
        ) {
            let addr = Ipv4Addr::new(192, 0, 2, 1);
            let buf: Vec<u8> = interfaces
                .iter()
                .flat_map(|(index, what)| match what {
                    0 => build_link_up(1, *index),
                    1 => build_link_del(1, *index),
                    2 => build_addr_add(1, *index, addr, 24),
                    _ => build_route(1, false, false, addr, 32, Some(*index), None),
                })
                .collect();
            prop_assert_eq!(
                concerns_other(&buf, skip),
                interfaces.iter().any(|(index, _)| *index != skip)
            );
        }
    }
}
