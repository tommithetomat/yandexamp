//! Finds Yandex speakers that announce themselves in the home network (mDNS,
//! `_yandexio._tcp.local`). Yandex's own list sometimes lacks an address.
//!
//! Answers come from whoever is in the network, so they only say where to look:
//! the speaker still has to prove it owns the certificate Yandex named.

use crate::yandex::safe_id;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::Duration;
use tokio::time::{sleep_until, Instant};

const SERVICE: &str = "_yandexio._tcp.local";
const GROUP: (Ipv4Addr, u16) = (Ipv4Addr::new(224, 0, 0, 251), 5353);
const WAIT: Duration = Duration::from_millis(1400);
/// UDP gets lost, so the question is repeated.
const AGAIN: Duration = Duration::from_millis(400);

const PTR: u16 = 12;
const TXT: u16 = 16;
const SRV: u16 = 33;

#[derive(Clone, Debug, PartialEq)]
pub struct Near {
    pub id: String,
    pub platform: String,
    pub addr: SocketAddr,
}

/// This computer's own addresses in the networks where speakers may be.
/// `known`: addresses of the account's speakers. They show which network to ask
/// in when there are several (VPN, virtual machines).
pub fn own_ips(known: &[IpAddr]) -> Vec<IpAddr> {
    // The router's usual addresses too: a VPN may take over the default route.
    // And one on the internet: macOS refuses the others until the user lets the
    // player into the home network. Nothing is sent to any of them.
    let usual = [[192, 168, 0, 1], [192, 168, 1, 1], [192, 168, 31, 1], [1, 1, 1, 1]].map(IpAddr::from);
    let mut from: Vec<IpAddr> = known.iter().copied().chain([IpAddr::V4(GROUP.0)]).chain(usual).filter_map(local_ip).collect();
    from.sort();
    from.dedup();
    from
}

/// One question to the home network, the answers don't matter: macOS asks the
/// user about local network access the first time an app does this. Repeated,
/// as the system may miss it while the app is still starting.
pub fn knock() {
    for wait in [1, 3, 6] {
        std::thread::sleep(Duration::from_secs(wait));
        for ip in own_ips(&[]) {
            let Ok(s) = UdpSocket::bind((ip, 0)) else { continue };
            let _ = s.send_to(&question(SERVICE, &[PTR]), GROUP);
        }
    }
}

pub async fn find(from: &[IpAddr]) -> Vec<Near> {
    let mut out: Vec<Near> = Vec::new();
    for n in futures::future::join_all(from.iter().copied().map(ask)).await.into_iter().flatten() {
        if !out.contains(&n) {
            out.push(n);
        }
    }
    out
}

/// This computer's address in the network that leads to `to`. Sends nothing.
fn local_ip(to: IpAddr) -> Option<IpAddr> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect((to, GROUP.1)).ok()?;
    Some(s.local_addr().ok()?.ip()).filter(|ip| ip.is_ipv4() && !ip.is_unspecified())
}

async fn ask(ip: IpAddr) -> Vec<Near> {
    let open = || -> std::io::Result<tokio::net::UdpSocket> {
        let s = UdpSocket::bind((ip, 0))?;
        if let IpAddr::V4(v4) = ip {
            socket2::SockRef::from(&s).set_multicast_if_v4(&v4)?;
        }
        s.set_nonblocking(true)?;
        tokio::net::UdpSocket::from_std(s)
    };
    let Ok(sock) = open() else { return Vec::new() };
    let end = Instant::now() + WAIT;
    let mut next = Instant::now();
    let mut heard: HashMap<(IpAddr, String), Service> = HashMap::new();
    let mut buf = [0u8; 9000];
    loop {
        tokio::select! {
            _ = sleep_until(end) => break,
            _ = sleep_until(next) => {
                let _ = sock.send_to(&question(SERVICE, &[PTR]), GROUP).await;
                // Some name themselves first and tell the rest when asked
                for ((_, name), s) in &heard {
                    if s.id.is_none() || s.port.is_none() {
                        let _ = sock.send_to(&question(name, &[TXT, SRV]), GROUP).await;
                    }
                }
                next = Instant::now() + AGAIN;
            }
            got = sock.recv_from(&mut buf) => {
                // Windows reports a refused packet as a receive error
                let Ok((n, who)) = got else { continue };
                for (name, s) in services(&buf[..n]) {
                    if heard.len() >= 64 { break }
                    let old = heard.entry((who.ip(), name)).or_default();
                    old.id = s.id.or(old.id.take());
                    old.platform = s.platform.or(old.platform.take());
                    old.port = s.port.or(old.port);
                }
            }
        }
    }
    heard
        .into_iter()
        .filter_map(|((ip, _), s)| {
            Some(Near { id: s.id?, platform: s.platform.unwrap_or_default(), addr: SocketAddr::new(ip, s.port?) })
        })
        .collect()
}

#[derive(Default, Debug)]
struct Service {
    id: Option<String>,
    platform: Option<String>,
    port: Option<u16>,
}

fn question(name: &str, kinds: &[u16]) -> Vec<u8> {
    let mut q = vec![0, 0, 0, 0, 0, kinds.len() as u8, 0, 0, 0, 0, 0, 0];
    for kind in kinds {
        for part in name.split('.') {
            q.push(part.len() as u8);
            q.extend(part.as_bytes());
        }
        q.push(0);
        q.extend(kind.to_be_bytes());
        q.extend([0x80, 1]); // answer to us alone
    }
    q
}

/// Speakers named in an answer, by service name.
fn services(d: &[u8]) -> HashMap<String, Service> {
    let mut out = HashMap::new();
    let _ = read(d, &mut out); // whatever was read before a broken record counts
    out
}

fn u16_at(d: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*d.get(i)?, *d.get(i + 1)?]))
}

fn read(d: &[u8], out: &mut HashMap<String, Service>) -> Option<()> {
    let records = (6..12).step_by(2).map(|i| u16_at(d, i).unwrap_or(0) as usize).sum::<usize>();
    let mut at = 12;
    for _ in 0..u16_at(d, 4)? {
        at = name(d, at)?.1 + 4;
    }
    for _ in 0..records {
        let (owner, i) = name(d, at)?;
        let (kind, start) = (u16_at(d, i)?, i + 10);
        at = start + u16_at(d, i + 8)? as usize;
        let data = d.get(start..at)?;
        let ours = |n: &str| n.strip_suffix(SERVICE).is_some_and(|x| x.ends_with('.'));
        match kind {
            PTR if owner == SERVICE => {
                let (n, _) = name(d, start)?;
                if ours(&n) {
                    out.entry(n).or_default();
                }
            }
            SRV if ours(&owner) => out.entry(owner).or_default().port = u16_at(data, 4).filter(|p| *p > 0),
            TXT if ours(&owner) => {
                let s = out.entry(owner).or_default();
                let mut rest = data;
                while let Some((len, tail)) = rest.split_first() {
                    let Some(item) = tail.get(..*len as usize) else { break };
                    rest = &tail[*len as usize..];
                    let Some((k, v)) = std::str::from_utf8(item).ok().and_then(|t| t.split_once('=')) else { continue };
                    let v = safe_id(v).ok().map(String::from);
                    match k.to_ascii_lowercase().as_str() {
                        "deviceid" => s.id = v,
                        "platform" => s.platform = v,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    Some(())
}

/// The name at `i` in lower case and where it ends. Names may point back to
/// earlier ones; the length limit also stops a loop.
fn name(d: &[u8], mut i: usize) -> Option<(String, usize)> {
    let (mut out, mut end, mut jumps) = (String::new(), None, 0);
    loop {
        let len = *d.get(i)? as usize;
        if len == 0 {
            return Some((out, end.unwrap_or(i + 1)));
        }
        if len & 0xc0 == 0xc0 {
            end = end.or(Some(i + 2));
            i = (len & 0x3f) << 8 | *d.get(i + 1)? as usize;
            jumps += 1;
            if jumps > 16 { return None }
            continue;
        }
        let part = std::str::from_utf8(d.get(i + 1..i + 1 + len)?).ok()?;
        if len > 63 || out.len() + len > 255 { return None }
        if !out.is_empty() { out.push('.') }
        out.push_str(&part.to_ascii_lowercase());
        i += 1 + len;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(owner: &[u8], kind: u16, data: &[u8]) -> Vec<u8> {
        let mut r = owner.to_vec();
        r.extend(kind.to_be_bytes());
        r.extend([0, 1, 0, 0, 0, 120]);
        r.extend((data.len() as u16).to_be_bytes());
        r.extend(data);
        r
    }

    fn answer() -> Vec<u8> {
        // The service name is at 12, the speaker's own one points to it
        let mut d = vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 2];
        let q = question(SERVICE, &[PTR]);
        let service = &q[12..q.len() - 4];
        let own_at = 12 + service.len() + 10;
        d.extend(record(service, PTR, b"\x04Kuh1\xc0\x0c"));
        let own = [0xc0, own_at as u8];
        d.extend(record(&own, SRV, &[0, 0, 0, 0, 0x07, 0xa9, 0]));
        d.extend(record(&own, TXT, b"\x0cdeviceId=XyZ\x16platform=yandexstation\x05a=b/c"));
        d
    }

    #[test]
    fn reads_an_answer() {
        let got = services(&answer());
        let s = &got["kuh1._yandexio._tcp.local"];
        assert_eq!((s.id.as_deref(), s.platform.as_deref(), s.port), (Some("XyZ"), Some("yandexstation"), Some(1961)));
        assert_eq!(got.len(), 1);
    }

    #[test]
    fn survives_broken_answers() {
        let whole = answer();
        for n in 0..whole.len() {
            services(&whole[..n]);
        }
        for i in 0..whole.len() {
            for v in [0, 0x3f, 0xc0, 0xff] {
                let mut d = whole.clone();
                d[i] = v;
                services(&d);
            }
        }
        assert!(name(&[0xc0, 0], 0).is_none());
    }
}
