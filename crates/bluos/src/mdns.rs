//! Pure-Rust Bonjour / mDNS discovery (RFC 6762 / RFC 6763) for BluOS players.
//!
//! BluOS players advertise themselves over both LSDP (UDP 11430) and mDNS
//! (UDP multicast 224.0.0.251:5353) under four service types:
//!
//! - `_musc._tcp.local.` — BluOS player (LSDP class `0:1`)
//! - `_musp._tcp.local.` — BluOS Pulse / speaker (LSDP class `0:3`)
//! - `_musz._tcp.local.` — BluOS fixed-group zone (LSDP class `0:6`)
//! - `_mush._tcp.local.` — BluOS HUB (LSDP class `0:8`)
//!
//! Running mDNS alongside LSDP finds players on networks where UDP broadcast
//! is filtered or where a device announces over Bonjour first, and converts
//! every discovered service into the same [`Announce`] type LSDP produces.

use std::collections::{BTreeMap, HashMap};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;

use crate::error::Result;
use crate::lsdp::{Announce, Record};

/// Standard mDNS multicast IPv4 address and UDP port.
pub const MDNS_ADDR: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
pub const MDNS_PORT: u16 = 5353;

/// The four BluOS Bonjour service names mapped to their LSDP `(major, minor)`
/// device classes.
pub const SERVICE_TYPES: &[(&str, (u8, u8))] = &[
    ("_musc._tcp.local", (0, 1)),
    ("_musp._tcp.local", (0, 3)),
    ("_musz._tcp.local", (0, 6)),
    ("_mush._tcp.local", (0, 8)),
];

const RECEIVE_BUFFER: usize = 65535;
const FAILURES_MEANING_THE_SOCKET: u32 = 16;

/// Live mDNS browser for BluOS service types.
pub struct MdnsDiscovery {
    socket: Mutex<Arc<UdpSocket>>,
}

impl MdnsDiscovery {
    /// Bind UDP 5353 with `SO_REUSEADDR`/`SO_REUSEPORT` and join multicast
    /// group `224.0.0.251`.
    pub fn bind() -> Result<Self> {
        Ok(Self {
            socket: Mutex::new(Arc::new(open()?)),
        })
    }

    /// Rebind the mDNS socket after a network interface change or sleep/wake.
    pub fn rebind(&self) -> Result<()> {
        let fresh = open()?;
        *self.socket.lock().unwrap() = Arc::new(fresh);
        Ok(())
    }

    fn socket(&self) -> Arc<UdpSocket> {
        self.socket.lock().unwrap().clone()
    }

    /// Send a multicast PTR query asking for all four BluOS Bonjour services.
    pub async fn query(&self) {
        let packet = build_query();
        let to = SocketAddr::from(SocketAddrV4::new(MDNS_ADDR, MDNS_PORT));
        if let Err(e) = self.socket().send_to(&packet, to).await {
            tracing::debug!("mDNS query failed: {e}");
        }
    }

    /// Wait for the next mDNS response packet containing one or more BluOS
    /// services, returning them as standard [`Announce`] records.
    pub async fn recv(&self) -> Result<Vec<Announce>> {
        let socket = self.socket();
        let mut buf = vec![0u8; RECEIVE_BUFFER];
        let mut failures = 0u32;
        loop {
            let (n, from) = match socket.recv_from(&mut buf).await {
                Ok(read) => {
                    failures = 0;
                    read
                }
                Err(e) => {
                    failures += 1;
                    if failures >= FAILURES_MEANING_THE_SOCKET {
                        return Err(e.into());
                    }
                    tracing::debug!("mDNS receive failed: {e}");
                    continue;
                }
            };
            let source_ip = match from.ip() {
                std::net::IpAddr::V4(v4) => Some(v4),
                std::net::IpAddr::V6(_) => None,
            };
            let announces = parse_response(&buf[..n], source_ip);
            if !announces.is_empty() {
                return Ok(announces);
            }
        }
    }
}

fn open() -> Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(not(windows))]
    let _ = socket.set_reuse_port(true);
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, MDNS_PORT).into())?;

    // Join multicast on every usable IPv4 interface; fall back to UNSPECIFIED
    // so a single-interface host still receives multicast packets.
    let mut joined = false;
    for (_, ip) in crate::discovery::interface_signature() {
        if socket.join_multicast_v4(&MDNS_ADDR, &ip).is_ok() {
            joined = true;
        }
    }
    if !joined {
        let _ = socket.join_multicast_v4(&MDNS_ADDR, &Ipv4Addr::UNSPECIFIED);
    }

    let std_sock: std::net::UdpSocket = socket.into();
    Ok(UdpSocket::from_std(std_sock)?)
}

/// Build an RFC 6762 mDNS standard query (QDCOUNT = 4, PTR IN) for the four
/// BluOS Bonjour service types.
pub fn build_query() -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    // Header: ID=0, Flags=0 (standard query), QDCOUNT=4, ANCOUNT=0, NSCOUNT=0, ARCOUNT=0
    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
    out.extend_from_slice(&(SERVICE_TYPES.len() as u16).to_be_bytes());
    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);

    for (service, _) in SERVICE_TYPES {
        encode_name(service, &mut out);
        // QTYPE = PTR (12), QCLASS = IN (1) with unicast-response bit cleared.
        out.extend_from_slice(&12u16.to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes());
    }
    out
}

fn encode_name(name: &str, out: &mut Vec<u8>) {
    for label in name.trim_end_matches('.').split('.') {
        if !label.is_empty() && label.len() <= 63 {
            out.push(label.len() as u8);
            out.extend_from_slice(label.as_bytes());
        }
    }
    out.push(0);
}

/// Decode an mDNS response packet into zero or more BluOS [`Announce`]s.
///
/// Malformed, truncated, or non-BluOS packets return an empty vector rather
/// than an error so unrelated Bonjour traffic on the LAN is ignored cheaply.
pub fn parse_response(packet: &[u8], fallback_ip: Option<Ipv4Addr>) -> Vec<Announce> {
    if packet.len() < 12 {
        return Vec::new();
    }
    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    // Must be a response (QR bit = 1).
    if (flags & 0x8000) == 0 {
        return Vec::new();
    }
    let qdcount = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    let ancount = u16::from_be_bytes([packet[6], packet[7]]) as usize;
    let nscount = u16::from_be_bytes([packet[8], packet[9]]) as usize;
    let arcount = u16::from_be_bytes([packet[10], packet[11]]) as usize;
    let total_rr = ancount.saturating_add(nscount).saturating_add(arcount);
    if total_rr == 0 || total_rr > 256 || qdcount > 64 {
        return Vec::new();
    }

    let mut pos = 12usize;
    for _ in 0..qdcount {
        let Some((_, next)) = read_name(packet, pos) else {
            return Vec::new();
        };
        if next + 4 > packet.len() {
            return Vec::new();
        }
        pos = next + 4;
    }

    // Collect PTR (service -> instance), SRV (instance -> (port, host)),
    // TXT (instance -> map), and A (host -> IPv4).
    let mut ptrs: Vec<(String, (u8, u8))> = Vec::new();
    let mut srvs: HashMap<String, (u16, String)> = HashMap::new();
    let mut txts: HashMap<String, BTreeMap<String, String>> = HashMap::new();
    let mut addrs: HashMap<String, Ipv4Addr> = HashMap::new();

    for _ in 0..total_rr {
        let Some((rr_name, after_name)) = read_name(packet, pos) else {
            break;
        };
        if after_name + 10 > packet.len() {
            break;
        }
        let rtype = u16::from_be_bytes([packet[after_name], packet[after_name + 1]]);
        let rdlen = u16::from_be_bytes([packet[after_name + 8], packet[after_name + 9]]) as usize;
        let rdata_start = after_name + 10;
        let Some(rdata_end) = rdata_start.checked_add(rdlen) else {
            break;
        };
        if rdata_end > packet.len() {
            break;
        }
        pos = rdata_end;

        let lower_name = rr_name.to_ascii_lowercase();
        match rtype {
            // A record
            1 if rdlen == 4 => {
                let ip = Ipv4Addr::new(
                    packet[rdata_start],
                    packet[rdata_start + 1],
                    packet[rdata_start + 2],
                    packet[rdata_start + 3],
                );
                addrs.insert(lower_name, ip);
            }
            // PTR record
            12 => {
                if let Some(class) = class_for_service(&lower_name)
                    && let Some((instance, _)) = read_name(packet, rdata_start)
                {
                    ptrs.push((instance, class));
                }
            }
            // TXT record
            16 => {
                let txt = parse_txt(&packet[rdata_start..rdata_end]);
                txts.entry(lower_name).or_default().extend(txt);
            }
            // SRV record
            33 if rdlen >= 6 => {
                let port = u16::from_be_bytes([packet[rdata_start + 4], packet[rdata_start + 5]]);
                if let Some((target, _)) = read_name(packet, rdata_start + 6) {
                    srvs.insert(lower_name.clone(), (port, target.to_ascii_lowercase()));
                    // Also recognize unsolicited SRV announcements even without a PTR.
                    if let Some(class) = class_for_instance(&lower_name) {
                        ptrs.push((rr_name, class));
                    }
                }
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    let mut seen_instances = std::collections::HashSet::new();
    for (instance, class) in ptrs {
        let key = instance.to_ascii_lowercase();
        if !seen_instances.insert(key.clone()) {
            continue;
        }
        let Some((port, host)) = srvs.get(&key) else {
            continue;
        };
        let Some(&ip) = addrs.get(host).or(fallback_ip.as_ref()) else {
            continue;
        };
        if ip.is_unspecified() || ip.is_multicast() {
            continue;
        }
        let mut txt = txts.remove(&key).unwrap_or_default();
        txt.entry("port".to_owned())
            .or_insert_with(|| port.to_string());
        if !txt.contains_key("name")
            && let Some(label) = instance.split('.').next()
            && !label.is_empty()
        {
            txt.insert("name".to_owned(), label.to_owned());
        }
        let node_id = txt
            .get("mac")
            .and_then(|mac| parse_mac_bytes(mac))
            .unwrap_or_default();
        out.push(Announce {
            node_id,
            address: ip,
            records: vec![Record { class, txt }],
        });
    }
    out
}

fn class_for_service(lower_name: &str) -> Option<(u8, u8)> {
    let trimmed = lower_name.trim_end_matches('.');
    SERVICE_TYPES
        .iter()
        .find(|(svc, _)| *svc == trimmed)
        .map(|(_, class)| *class)
}

fn class_for_instance(lower_name: &str) -> Option<(u8, u8)> {
    let trimmed = lower_name.trim_end_matches('.');
    SERVICE_TYPES
        .iter()
        .find(|(svc, _)| trimmed.ends_with(&format!(".{svc}")))
        .map(|(_, class)| *class)
}

fn parse_txt(rdata: &[u8]) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let mut i = 0usize;
    while i < rdata.len() {
        let len = rdata[i] as usize;
        i += 1;
        if len == 0 || i + len > rdata.len() {
            break;
        }
        let entry = String::from_utf8_lossy(&rdata[i..i + len]);
        if let Some((k, v)) = entry.split_once('=')
            && !k.is_empty()
        {
            map.insert(k.to_owned(), v.to_owned());
        }
        i += len;
    }
    map
}

fn parse_mac_bytes(mac: &str) -> Option<Vec<u8>> {
    let hex: String = mac.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if hex.len() != 12 {
        return None;
    }
    let mut bytes = Vec::with_capacity(6);
    let (chunks, _) = hex.as_bytes().as_chunks::<2>();
    for chunk in chunks {
        let s = std::str::from_utf8(chunk).ok()?;
        bytes.push(u8::from_str_radix(s, 16).ok()?);
    }
    Some(bytes)
}

/// Read an RFC 1035 domain name with compression-pointer cycle protection.
fn read_name(packet: &[u8], start: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut pos = start;
    let mut end_pos: Option<usize> = None;
    let mut jumps = 0u8;

    loop {
        let len = *packet.get(pos)?;
        if len == 0 {
            if end_pos.is_none() {
                end_pos = Some(pos + 1);
            }
            break;
        }
        if (len & 0xC0) == 0xC0 {
            let b2 = *packet.get(pos + 1)?;
            let offset = (((len & 0x3F) as usize) << 8) | (b2 as usize);
            if offset >= packet.len() || jumps >= 16 {
                return None;
            }
            if end_pos.is_none() {
                end_pos = Some(pos + 2);
            }
            pos = offset;
            jumps += 1;
            continue;
        }
        if (len & 0xC0) != 0 {
            return None;
        }
        let label_start = pos + 1;
        let label_end = label_start.checked_add(len as usize)?;
        let bytes = packet.get(label_start..label_end)?;
        labels.push(String::from_utf8_lossy(bytes).into_owned());
        pos = label_end;
        if labels.len() > 64 {
            return None;
        }
    }

    Some((labels.join("."), end_pos.unwrap_or(pos)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_rr(out: &mut Vec<u8>, name: &str, rtype: u16, rdata: &[u8]) {
        encode_name(name, out);
        out.extend_from_slice(&rtype.to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes()); // IN
        out.extend_from_slice(&120u32.to_be_bytes()); // TTL
        out.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
        out.extend_from_slice(rdata);
    }

    #[test]
    fn builds_four_service_ptr_query() {
        let q = build_query();
        assert!(q.len() > 12);
        assert_eq!(u16::from_be_bytes([q[4], q[5]]), 4);
        assert!(q.windows(5).any(|w| w == b"_musc"));
        assert!(q.windows(5).any(|w| w == b"_mush"));
    }

    #[test]
    fn decodes_mdns_response_into_bluos_announce() {
        let mut pkt = vec![
            0x00, 0x00, 0x84, 0x00, // response + AA
            0x00, 0x00, // QD=0
            0x00, 0x01, // AN=1 (PTR)
            0x00, 0x00, // NS=0
            0x00, 0x03, // AR=3 (SRV, TXT, A)
        ];

        let mut ptr_data = Vec::new();
        encode_name("Living Room._musc._tcp.local", &mut ptr_data);
        push_rr(&mut pkt, "_musc._tcp.local", 12, &ptr_data);

        let mut srv_data = Vec::new();
        srv_data.extend_from_slice(&0u16.to_be_bytes());
        srv_data.extend_from_slice(&0u16.to_be_bytes());
        srv_data.extend_from_slice(&11000u16.to_be_bytes());
        encode_name("powernode.local", &mut srv_data);
        push_rr(&mut pkt, "Living Room._musc._tcp.local", 33, &srv_data);

        let mut txt_data = Vec::new();
        for kv in ["model=N330", "mac=AA:BB:CC:DD:EE:FF", "version=4.18.1"] {
            txt_data.push(kv.len() as u8);
            txt_data.extend_from_slice(kv.as_bytes());
        }
        push_rr(&mut pkt, "Living Room._musc._tcp.local", 16, &txt_data);

        push_rr(&mut pkt, "powernode.local", 1, &[192, 0, 2, 42]);

        let announces = parse_response(&pkt, None);
        assert_eq!(announces.len(), 1);
        let a = &announces[0];
        assert_eq!(a.address, Ipv4Addr::new(192, 0, 2, 42));
        assert_eq!(a.node_id, vec![0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
        let player = a.player().expect("player record");
        assert_eq!(player.class, (0, 1));
        assert_eq!(player.port(), 11000);
        assert_eq!(player.get("model"), Some("N330"));
        assert_eq!(player.get("name"), Some("Living Room"));
    }

    #[test]
    fn rejects_cyclic_compression_pointers_without_panicking() {
        // Self-referencing compression pointer at offset 12 -> 0xC0 0x0C.
        let pkt = vec![
            0x00, 0x00, 0x84, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x0C,
        ];
        assert!(parse_response(&pkt, None).is_empty());
    }
}
