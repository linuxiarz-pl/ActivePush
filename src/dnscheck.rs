//! Minimal DNS client for the Autodiscover diagnostics (A, AAAA, CNAME, SRV).
//! Uses the resolvers from /etc/resolv.conf (UDP, TCP fallback when truncated).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};

pub const T_A: u16 = 1;
pub const T_CNAME: u16 = 5;
pub const T_AAAA: u16 = 28;
pub const T_SRV: u16 = 33;

#[derive(Debug, Clone, PartialEq)]
pub enum Rr {
    A(Ipv4Addr),
    Aaaa(Ipv6Addr),
    Cname(String),
    Srv {
        prio: u16,
        weight: u16,
        port: u16,
        target: String,
    },
}

#[derive(Debug, Clone, Default)]
pub struct Answer {
    /// DNS RCODE (0 = NOERROR, 3 = NXDOMAIN).
    pub rcode: u8,
    pub records: Vec<Rr>,
}

impl Answer {
    pub fn nxdomain(&self) -> bool {
        self.rcode == 3
    }
    pub fn ips(&self) -> Vec<IpAddr> {
        self.records
            .iter()
            .filter_map(|r| match r {
                Rr::A(a) => Some(IpAddr::V4(*a)),
                Rr::Aaaa(a) => Some(IpAddr::V6(*a)),
                _ => None,
            })
            .collect()
    }
    pub fn cnames(&self) -> Vec<String> {
        self.records
            .iter()
            .filter_map(|r| match r {
                Rr::Cname(c) => Some(c.clone()),
                _ => None,
            })
            .collect()
    }
    pub fn srv(&self) -> Vec<(u16, u16, u16, String)> {
        let mut v: Vec<_> = self
            .records
            .iter()
            .filter_map(|r| match r {
                Rr::Srv {
                    prio,
                    weight,
                    port,
                    target,
                } => Some((*prio, *weight, *port, target.clone())),
                _ => None,
            })
            .collect();
        v.sort();
        v
    }
}

fn resolvers() -> Vec<SocketAddr> {
    let mut v = Vec::new();
    if let Ok(t) = std::fs::read_to_string("/etc/resolv.conf") {
        for l in t.lines() {
            let mut it = l.split_whitespace();
            if it.next() == Some("nameserver") {
                if let Some(ip) = it.next().and_then(|s| s.split('%').next()) {
                    if let Ok(ip) = ip.parse::<IpAddr>() {
                        v.push(SocketAddr::new(ip, 53));
                    }
                }
            }
        }
    }
    v.truncate(3);
    if v.is_empty() {
        v.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 53));
    }
    v
}

fn build_query(id: u16, name: &str, qtype: u16) -> Result<Vec<u8>> {
    let mut b = Vec::with_capacity(64);
    b.extend_from_slice(&id.to_be_bytes());
    b.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in name.trim_end_matches('.').split('.') {
        if label.is_empty() || label.len() > 63 {
            bail!("invalid DNS name");
        }
        b.push(label.len() as u8);
        b.extend_from_slice(label.as_bytes());
    }
    b.push(0);
    b.extend_from_slice(&qtype.to_be_bytes());
    b.extend_from_slice(&1u16.to_be_bytes());
    Ok(b)
}

fn read_name(msg: &[u8], pos: &mut usize) -> Result<String> {
    let mut out = String::new();
    let mut p = *pos;
    let mut jumped = false;
    let mut hops = 0;
    loop {
        let len = *msg.get(p).ok_or_else(|| anyhow!("truncated name"))? as usize;
        if len == 0 {
            p += 1;
            break;
        }
        if len & 0xC0 == 0xC0 {
            let lo = *msg.get(p + 1).ok_or_else(|| anyhow!("truncated pointer"))? as usize;
            if !jumped {
                *pos = p + 2;
            }
            jumped = true;
            p = ((len & 0x3F) << 8) | lo;
            hops += 1;
            if hops > 16 {
                bail!("compression loop");
            }
            continue;
        }
        let label = msg
            .get(p + 1..p + 1 + len)
            .ok_or_else(|| anyhow!("truncated label"))?;
        if !out.is_empty() {
            out.push('.');
        }
        out.push_str(&String::from_utf8_lossy(label));
        p += 1 + len;
    }
    if !jumped {
        *pos = p;
    }
    Ok(out)
}

/// Returns (truncated, answer).
pub fn parse_response(msg: &[u8], id: u16) -> Result<(bool, Answer)> {
    if msg.len() < 12 {
        bail!("short DNS response");
    }
    if u16::from_be_bytes([msg[0], msg[1]]) != id {
        bail!("DNS id mismatch");
    }
    let flags = u16::from_be_bytes([msg[2], msg[3]]);
    let truncated = flags & 0x0200 != 0;
    let rcode = (flags & 0x000F) as u8;
    let qd = u16::from_be_bytes([msg[4], msg[5]]) as usize;
    let an = u16::from_be_bytes([msg[6], msg[7]]) as usize;
    let mut pos = 12;
    for _ in 0..qd {
        read_name(msg, &mut pos)?;
        pos += 4;
    }
    let mut records = Vec::new();
    for _ in 0..an {
        read_name(msg, &mut pos)?;
        let h = msg
            .get(pos..pos + 10)
            .ok_or_else(|| anyhow!("truncated RR"))?;
        let rtype = u16::from_be_bytes([h[0], h[1]]);
        let rdlen = u16::from_be_bytes([h[8], h[9]]) as usize;
        pos += 10;
        let rd_start = pos;
        let rd = msg
            .get(pos..pos + rdlen)
            .ok_or_else(|| anyhow!("truncated RDATA"))?;
        match rtype {
            T_A if rdlen == 4 => records.push(Rr::A(Ipv4Addr::new(rd[0], rd[1], rd[2], rd[3]))),
            T_AAAA if rdlen == 16 => {
                let mut o = [0u8; 16];
                o.copy_from_slice(rd);
                records.push(Rr::Aaaa(Ipv6Addr::from(o)));
            }
            T_CNAME => {
                let mut p = rd_start;
                records.push(Rr::Cname(read_name(msg, &mut p)?));
            }
            T_SRV if rdlen >= 7 => {
                let mut p = rd_start + 6;
                records.push(Rr::Srv {
                    prio: u16::from_be_bytes([rd[0], rd[1]]),
                    weight: u16::from_be_bytes([rd[2], rd[3]]),
                    port: u16::from_be_bytes([rd[4], rd[5]]),
                    target: read_name(msg, &mut p)?,
                });
            }
            _ => {}
        }
        pos = rd_start + rdlen;
    }
    Ok((truncated, Answer { rcode, records }))
}

async fn ask(server: SocketAddr, q: &[u8], id: u16) -> Result<Answer> {
    let bind = if server.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let sock = UdpSocket::bind(bind).await?;
    sock.connect(server).await?;
    sock.send(q).await?;
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(3), sock.recv(&mut buf))
        .await
        .context("timeout")??;
    let (trunc, ans) = parse_response(&buf[..n], id)?;
    if !trunc {
        return Ok(ans);
    }
    let mut tcp = tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(server))
        .await
        .context("tcp timeout")??;
    let mut framed = (q.len() as u16).to_be_bytes().to_vec();
    framed.extend_from_slice(q);
    tcp.write_all(&framed).await?;
    let mut len = [0u8; 2];
    tokio::time::timeout(Duration::from_secs(3), tcp.read_exact(&mut len)).await??;
    let mut body = vec![0u8; u16::from_be_bytes(len) as usize];
    tokio::time::timeout(Duration::from_secs(3), tcp.read_exact(&mut body)).await??;
    Ok(parse_response(&body, id)?.1)
}

pub async fn query(name: &str, qtype: u16) -> Result<Answer> {
    let id: u16 = rand::random();
    let q = build_query(id, name, qtype)?;
    let mut last = anyhow!("no resolver");
    for s in resolvers() {
        match ask(s, &q, id).await {
            Ok(a) => return Ok(a),
            Err(e) => last = e.context(format!("resolver {s}")),
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_srv_with_compression() {
        // header: id 0x1234, QR+RD+RA, 1 question, 1 answer
        let mut m = vec![0x12, 0x34, 0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0];
        for l in ["_autodiscover", "_tcp", "example", "com"] {
            m.push(l.len() as u8);
            m.extend_from_slice(l.as_bytes());
        }
        m.push(0);
        m.extend_from_slice(&[0, 33, 0, 1]);
        m.extend_from_slice(&[0xC0, 12, 0, 33, 0, 1, 0, 0, 1, 44]);
        // rdata: prio 0 weight 0 port 443 target mail.<pointer to example.com @ 12+1+13+1+4 = 31>
        let mut rd = vec![0, 0, 0, 0, 0x01, 0xBB, 4];
        rd.extend_from_slice(b"mail");
        rd.extend_from_slice(&[0xC0, 31]);
        m.extend_from_slice(&(rd.len() as u16).to_be_bytes());
        m.extend_from_slice(&rd);
        let (tr, a) = parse_response(&m, 0x1234).unwrap();
        assert!(!tr);
        assert_eq!(a.srv(), vec![(0, 0, 443, "mail.example.com".to_string())]);
    }

    #[test]
    fn query_roundtrip_header() {
        let q = build_query(7, "a.b.", T_A).unwrap();
        assert_eq!(&q[..2], &[0, 7]);
        assert_eq!(q[12], 1);
        assert!(build_query(1, "a..b", T_A).is_err());
    }
}

#[cfg(test)]
mod fixture_tests {
    use super::*;

    // Real responses captured from a public resolver (DoH wire format, id 0).
    #[test]
    fn parses_real_srv_response() {
        let m = include_bytes!("../tests/fixtures/dns-srv.bin");
        let (tr, a) = parse_response(m, 0).unwrap();
        assert!(!tr);
        assert_eq!(a.srv()[0].2, 443);
        assert_eq!(a.srv()[0].3, "autodiscover.linuxiarz.pl");
    }

    #[test]
    fn parses_real_a_response() {
        let m = include_bytes!("../tests/fixtures/dns-a.bin");
        let (_, a) = parse_response(m, 0).unwrap();
        assert_eq!(a.ips(), vec![IpAddr::V4(Ipv4Addr::new(188, 68, 237, 167))]);
    }
}
