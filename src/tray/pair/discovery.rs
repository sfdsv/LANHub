//! Unsigned LAN hints populate the address field only. They cannot grant trust.
use super::{Event, valid_name};
use anyhow::{Context, Result, ensure};
use if_addrs::IfAddr;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    sync::mpsc::Sender,
    time::{Duration, Instant},
};

const PORT: u16 = 47523;
const HEADER: &[u8] = b"LANHub/1 pairing ";
const MAX_PACKET: usize = HEADER.len() + 64 * 4;

struct Link {
    ip: Ipv4Addr,
    network: Ipv4Addr,
    broadcast: Ipv4Addr,
    physical: bool,
}

impl Link {
    fn contains(&self, peer: Ipv4Addr) -> bool {
        peer > self.network && peer < self.broadcast
    }
}

/// Never guess a broadcast destination if the OS reports an incomplete prefix.
fn links() -> Vec<Link> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|entry| {
            if !entry.is_oper_up() {
                return None;
            }
            let IfAddr::V4(v4) = entry.addr else {
                return None;
            };
            if !(1..=30).contains(&v4.prefixlen) || !(v4.ip.is_private() || v4.ip.is_link_local()) {
                return None;
            }
            let mask = u32::MAX << (32 - v4.prefixlen);
            let ip = u32::from(v4.ip);
            let broadcast = Ipv4Addr::from(ip | !mask);
            if u32::from(v4.netmask) != mask || v4.broadcast != Some(broadcast) {
                return None;
            }
            #[cfg(unix)]
            let physical = std::path::Path::new("/sys/class/net")
                .join(entry.name)
                .join("device")
                .exists();
            #[cfg(windows)]
            let physical = false;
            Some(Link {
                ip: v4.ip,
                network: Ipv4Addr::from(ip & mask),
                broadcast,
                physical,
            })
        })
        .collect()
}

fn matching(links: &[Link], config: &Value) -> Option<Ipv4Addr> {
    let active = config["devices"]
        .as_array()?
        .iter()
        .find(|d| d["id"] == config["active"])?;
    let SocketAddr::V4(peer) = active["endpoint"].as_str()?.parse().ok()? else {
        return None;
    };
    links
        .iter()
        .find(|link| {
            link.ip == *peer.ip() || (active["role"] == "connect" && link.contains(*peer.ip()))
        })
        .map(|l| l.ip)
}

/// Prefer the paired LAN over a VPN route. A connected UDP socket sends no packets.
pub fn preferred_address(config: &Value) -> String {
    let list = links();
    if let Some(ip) = matching(&list, config) {
        return ip.to_string();
    }
    if let [one] = &list[..] {
        return one.ip.to_string();
    }
    if !list.is_empty()
        && let Ok(sock) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        && sock.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).is_ok()
        && let Ok(SocketAddr::V4(local)) = sock.local_addr()
        && list.iter().any(|l| l.ip == *local.ip())
    {
        return local.ip().to_string();
    }
    let mut candidates = list.iter().filter(|l| l.physical);
    match (candidates.next(), candidates.next()) {
        (Some(link), None) => link.ip.to_string(),
        _ => String::new(),
    }
}

pub(super) struct Beacon {
    sock: UdpSocket,
    destination: Ipv4Addr,
    packet: Vec<u8>,
}

impl Beacon {
    pub fn bind(ip: Ipv4Addr, name: &str) -> Result<Self> {
        let link = links()
            .into_iter()
            .find(|l| l.ip == ip)
            .context("此网卡无法广播配对信息")?;
        let sock = UdpSocket::bind((ip, 0))?;
        sock.set_nonblocking(true)?;
        sock.set_broadcast(true)?;
        sock.set_ttl(1)?;
        Ok(Self {
            sock,
            destination: link.broadcast,
            packet: [HEADER, name.as_bytes()].concat(),
        })
    }

    /// The TCP accept future owns this future and drops it immediately on connection.
    pub async fn announce(self, events: &Sender<Event>) {
        loop {
            if self
                .sock
                .send_to(&self.packet, (self.destination, PORT))
                .is_err()
            {
                let _ = events.send(Event::NoDiscovery);
                return;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
}

pub(super) struct Listener {
    sock: UdpSocket,
    links: Vec<Link>,
    peers: BTreeMap<Ipv4Addr, (String, Instant)>,
}

impl Listener {
    pub fn bind() -> Result<Self> {
        let links = links();
        ensure!(!links.is_empty(), "没有可用局域网接口");
        let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, PORT))?;
        sock.set_nonblocking(true)?;
        Ok(Self {
            sock,
            links,
            peers: BTreeMap::new(),
        })
    }

    fn record(&mut self, ip: Ipv4Addr, packet: &[u8], now: Instant) {
        if packet.len() > MAX_PACKET
            || self.links.iter().any(|link| link.ip == ip)
            || !self.links.iter().any(|link| link.contains(ip))
            || (self.peers.len() >= 32 && !self.peers.contains_key(&ip))
        {
            return;
        }
        if let Some(label) = packet.strip_prefix(HEADER)
            && let Ok(name) = std::str::from_utf8(label)
            && valid_name(name)
        {
            self.peers
                .insert(ip, (name.to_owned(), now + Duration::from_secs(7)));
        }
    }

    pub fn poll(&mut self) -> Vec<Value> {
        let now = Instant::now();
        self.peers.retain(|_, (_, expires)| *expires > now);
        let mut buf = [0; MAX_PACKET + 1];
        for _ in 0..16 {
            let Ok((size, SocketAddr::V4(source))) = self.sock.recv_from(&mut buf) else {
                break;
            };
            self.record(*source.ip(), &buf[..size], now);
        }
        self.peers
            .iter()
            .map(|(ip, (name, _))| json!({"ip":ip,"name":name}))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(ip: [u8; 4]) -> Link {
        let [a, b, c, _] = ip;
        Link {
            ip: ip.into(),
            network: Ipv4Addr::new(a, b, c, 0),
            broadcast: Ipv4Addr::new(a, b, c, 255),
            physical: false,
        }
    }

    #[test]
    fn prefer_matching_peer_on_multi_interface_lan() {
        let list = [link([192, 168, 5, 2]), link([10, 1, 1, 9])];
        for (role, address) in [("listen", "10.1.1.9:47521"), ("connect", "10.1.1.4:47521")] {
            let config =
                json!({"devices":[{"id":"a","role":role,"endpoint":address}],"active":"a"});
            assert_eq!(matching(&list, &config), Some(list[1].ip));
        }
    }

    #[test]
    fn discovery_admits_only_bounded_current_same_subnet_hints() {
        let mut listener = Listener {
            sock: UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap(),
            links: vec![link([10, 2, 3, 4])],
            peers: BTreeMap::new(),
        };
        listener.sock.set_nonblocking(true).unwrap();
        let now = Instant::now();
        let packet = [HEADER, "开发机 5".as_bytes()].concat();
        for ip in [[10, 2, 3, 4], [10, 2, 3, 255], [10, 2, 3, 0], [10, 7, 3, 5]] {
            listener.record(ip.into(), &packet, now);
        }
        let other = Ipv4Addr::new(10, 2, 3, 5);
        for invalid in ["", "\nname", "\u{202e}alias", "  host", &"x".repeat(65)] {
            listener.record(other, &[HEADER, invalid.as_bytes()].concat(), now);
        }
        assert!(listener.poll().is_empty());
        listener.record(other, &packet, now - Duration::from_secs(8));
        assert!(listener.poll().is_empty());
        listener.record(other, &packet, now);
        assert_eq!(
            listener.poll(),
            vec![json!({"name":"开发机 5","ip":"10.2.3.5"})]
        );
        for i in 6..90 {
            listener.record(Ipv4Addr::new(10, 2, 3, i), &packet, now);
        }
        assert_eq!(listener.poll().len(), 32);
    }
}
