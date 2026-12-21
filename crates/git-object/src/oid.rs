//! Object names: the 20-byte SHA-1 of an object's header and content, written as 40 hex digits.

use anyhow::{Result, bail};
use extras::digest::Sha1;
use std::fmt;

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Oid(pub [u8; 20]);

impl Oid {
    pub const ZERO: Oid = Oid([0; 20]);

    pub fn from_hex(hex: &str) -> Result<Self> {
        let hex = hex.trim();
        if hex.len() != 40 {
            bail!("{hex} is not a full object name");
        }
        let mut out = [0u8; 20];
        for (i, pair) in hex.as_bytes().chunks(2).enumerate() {
            out[i] = (nibble(pair[0])? << 4) | nibble(pair[1])?;
        }
        Ok(Self(out))
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let array: [u8; 20] = bytes.try_into().map_err(|_| anyhow::anyhow!("an object name is 20 bytes"))?;
        Ok(Self(array))
    }

    pub fn hex(&self) -> String {
        let mut out = String::with_capacity(40);
        for b in self.0 {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 15) as usize] as char);
        }
        out
    }

    /// The first `len` hex digits.
    pub fn short(&self, len: usize) -> String {
        let mut hex = self.hex();
        hex.truncate(len.clamp(4, 40));
        hex
    }

    pub fn is_zero(&self) -> bool {
        self.0 == [0; 20]
    }

    /// The name git gives an object of `kind` holding `data`.
    pub fn hash(kind: &str, data: &[u8]) -> Self {
        let mut hash = Sha1::new();
        hash.update(format!("{kind} {}\0", data.len()).as_bytes());
        hash.update(data);
        Self(hash.finalize())
    }

    /// True when the hex digits `prefix` start this name.
    pub fn starts_with_hex(&self, prefix: &str) -> bool {
        self.hex().starts_with(&prefix.to_ascii_lowercase())
    }
}

const HEX: &[u8; 16] = b"0123456789abcdef";

fn nibble(c: u8) -> Result<u8> {
    Ok(match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        b'A'..=b'F' => c - b'A' + 10,
        _ => bail!("{} is not a hex digit", c as char),
    })
}

impl fmt::Display for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.hex())
    }
}

impl fmt::Debug for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Oid({})", self.short(12))
    }
}

/// True for a string of 4 to 40 hex digits.
pub fn is_hex_prefix(text: &str) -> bool {
    (4..=40).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_empty_blob_has_its_well_known_name() {
        assert_eq!(Oid::hash("blob", b"").hex(), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
        assert_eq!(Oid::hash("tree", b"").hex(), "4b825dc642cb6eb9a060e54bf8d69288fbee4904");
        let oid = Oid::from_hex("e69de29bb2d1d6434b8b29ae775ad8c2e48c5391").unwrap();
        assert_eq!(oid.short(7), "e69de29");
    }
}
