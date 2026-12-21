//! Git's wire format for smart HTTP (protocol version 0/1): pkt-lines (four hex digits of length, then data; `0000`
//! ends a section), the reference advertisement with its capabilities, and side-band streams (1: data, 2: progress,
//! 3: an error).

use crate::oid::Oid;
use anyhow::{Context, Result, bail, ensure};

pub fn pkt(data: &[u8]) -> Vec<u8> {
    let mut out = format!("{:04x}", data.len() + 4).into_bytes();
    out.extend_from_slice(data);
    out
}

pub fn pkt_line(text: &str) -> Vec<u8> {
    pkt(text.as_bytes())
}

pub const FLUSH: &[u8] = b"0000";

/// One parsed packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Packet {
    Flush,
    Delim,
    End,
    Data(Vec<u8>),
}

/// Parses packets from a buffer that fills as data arrives; leaves an incomplete packet for later.
#[derive(Default)]
pub struct Reader {
    buf: Vec<u8>,
    at: usize,
}

impl Reader {
    pub fn feed(&mut self, data: &[u8]) {
        if self.at > 0 && self.at * 2 > self.buf.len() {
            self.buf.drain(..self.at);
            self.at = 0;
        }
        self.buf.extend_from_slice(data);
    }

    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Packet>> {
        let rest = &self.buf[self.at..];
        if rest.len() < 4 {
            return Ok(None);
        }
        let len = usize::from_str_radix(std::str::from_utf8(&rest[..4]).context("a pkt-line length is not text")?, 16)
            .context("a pkt-line length is not hex")?;
        let packet = match len {
            0 => Packet::Flush,
            1 => Packet::Delim,
            2 => Packet::End,
            3 => bail!("a pkt-line has an invalid length"),
            _ => {
                if rest.len() < len {
                    return Ok(None);
                }
                Packet::Data(rest[4..len].to_vec())
            }
        };
        self.at += if len < 4 { 4 } else { len };
        Ok(Some(packet))
    }

    /// The bytes not parsed yet.
    pub fn remaining(&self) -> &[u8] {
        &self.buf[self.at..]
    }

    /// Bytes left over that are not packets (a raw pack after the negotiation, when no side band was asked for).
    pub fn take_rest(&mut self) -> Vec<u8> {
        let out = self.buf[self.at..].to_vec();
        self.buf.clear();
        self.at = 0;
        out
    }
}

/// What a server offers: its references, its capabilities, and where its `HEAD` points.
#[derive(Debug, Clone, Default)]
pub struct Advertisement {
    pub refs: Vec<(String, Oid)>,
    /// Peeled values of annotated tags (`refs/tags/v1^{}`).
    pub peeled: Vec<(String, Oid)>,
    pub capabilities: Vec<String>,
    pub head_target: Option<String>,
}

impl Advertisement {
    pub fn has(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|c| c == capability || c.starts_with(&format!("{capability}=")))
    }

    pub fn get(&self, name: &str) -> Option<Oid> {
        self.refs.iter().find(|(n, _)| n == name).map(|(_, o)| *o)
    }

    /// Parses the body of `info/refs?service=...`.
    pub fn parse(body: &[u8], service: &str) -> Result<Self> {
        let mut reader = Reader::default();
        reader.feed(body);
        let mut out = Self::default();
        let mut first = true;
        let mut sections = 0;
        while let Some(packet) = reader.next()? {
            match packet {
                Packet::Flush => {
                    sections += 1;
                    if sections >= 2 {
                        break;
                    }
                }
                Packet::Data(data) => {
                    let line = String::from_utf8_lossy(&data);
                    let line = line.trim_end_matches('\n');
                    if let Some(name) = line.strip_prefix("# service=") {
                        ensure!(name == service, "the server answered for {name}, not {service}");
                        continue;
                    }
                    // Servers that skip the service header put the refs in the first section.
                    sections = sections.max(1);
                    let (refs_part, caps) = match line.split_once('\0') {
                        Some((r, c)) => (r, Some(c)),
                        None => (line, None),
                    };
                    if first {
                        if let Some(caps) = caps {
                            out.capabilities = caps.split(' ').filter(|c| !c.is_empty()).map(str::to_string).collect();
                            for cap in &out.capabilities {
                                if let Some(target) = cap.strip_prefix("symref=HEAD:") {
                                    out.head_target = Some(target.to_string());
                                }
                            }
                        }
                        first = false;
                    }
                    let Some((oid, name)) = refs_part.split_once(' ') else { continue };
                    let oid = Oid::from_hex(oid)?;
                    if name == "capabilities^{}" {
                        // an empty repository
                        continue;
                    }
                    if let Some(tag) = name.strip_suffix("^{}") {
                        out.peeled.push((tag.to_string(), oid));
                    } else {
                        out.refs.push((name.to_string(), oid));
                    }
                }
                _ => {}
            }
        }
        if !body.is_empty()
            && out.capabilities.is_empty()
            && out.refs.is_empty()
            && !String::from_utf8_lossy(body).contains("# service=")
        {
            bail!("the server does not speak git's smart HTTP protocol (a dumb or non-git server?)");
        }
        Ok(out)
    }
}

/// Splits a side-band stream: data (band 1) is passed on, progress (band 2) is kept, an error (band 3) stops it.
#[derive(Default)]
pub struct SideBand {
    pub progress: String,
}

impl SideBand {
    pub fn packet(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<()> {
        let Some((&band, rest)) = data.split_first() else { return Ok(()) };
        match band {
            1 => out.extend_from_slice(rest),
            2 => {
                let text = String::from_utf8_lossy(rest);
                // Keep only the last few lines: they say how it ended.
                self.progress.push_str(&text);
                if self.progress.len() > 4096 {
                    let cut = self.progress.len() - 2048;
                    let mut at = cut;
                    while !self.progress.is_char_boundary(at) {
                        at += 1;
                    }
                    self.progress.drain(..at);
                }
            }
            3 => bail!("the server stopped with an error: {}", String::from_utf8_lossy(rest).trim()),
            other => bail!("the server sent data on unknown side band {other}"),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_advertisement_is_parsed() {
        let mut body = pkt_line("# service=git-upload-pack\n");
        body.extend_from_slice(FLUSH);
        let a = "1".repeat(40);
        let b = "2".repeat(40);
        body.extend(pkt(format!(
            "{a} HEAD\0multi_ack side-band-64k ofs-delta symref=HEAD:refs/heads/main agent=git/2.40\n"
        )
        .as_bytes()));
        body.extend(pkt_line(&format!("{a} refs/heads/main\n")));
        body.extend(pkt_line(&format!("{b} refs/tags/v1\n")));
        body.extend(pkt_line(&format!("{a} refs/tags/v1^{{}}\n")));
        body.extend_from_slice(FLUSH);
        let ad = Advertisement::parse(&body, "git-upload-pack").unwrap();
        assert_eq!(ad.refs.len(), 3);
        assert!(ad.has("side-band-64k"));
        assert_eq!(ad.head_target.as_deref(), Some("refs/heads/main"));
        assert_eq!(ad.peeled.len(), 1);
    }

    #[test]
    fn packets_wait_for_their_whole_length() {
        let mut reader = Reader::default();
        let packet = pkt(b"hello");
        reader.feed(&packet[..5]);
        assert_eq!(reader.next().unwrap(), None);
        reader.feed(&packet[5..]);
        assert_eq!(reader.next().unwrap(), Some(Packet::Data(b"hello".to_vec())));
    }
}
