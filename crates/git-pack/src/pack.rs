//! Pack files: many objects in one file, most stored as deltas against another object, with an index (`.idx`,
//! version 2) to find them by name. This reads packs (following delta chains with a small cache of bases), indexes a
//! pack received from a server, and writes packs to send.

use crate::object::{Kind, Object};
use crate::oid::Oid;
use anyhow::{Context, Result, bail, ensure};
use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const OFS_DELTA: u8 = 6;
const REF_DELTA: u8 = 7;
const IDX_MAGIC: &[u8] = b"\xfftOc";
/// Bases kept for following delta chains: enough for a status or a log over a large history.
const CACHE_BYTES: usize = 48 << 20;

/// Something objects can be read from at a position: a pack file on disk or a pack in memory.
pub trait Source {
    fn read_at(&self, pos: u64, buf: &mut [u8]) -> std::io::Result<usize>;
}

impl Source for [u8] {
    fn read_at(&self, pos: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let start = (pos as usize).min(self.len());
        let n = buf.len().min(self.len() - start);
        buf[..n].copy_from_slice(&self[start..start + n]);
        Ok(n)
    }
}

impl Source for File {
    fn read_at(&self, pos: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::read_at(self, buf, pos)
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::FileExt::seek_read(self, buf, pos)
        }
    }
}

/// An entry's header: its type code, the size of its (delta or full) data and where the data starts.
#[derive(Debug, Clone, Copy)]
pub struct Header {
    pub code: u8,
    pub size: usize,
    pub data: u64,
    pub base: Base,
}

#[derive(Debug, Clone, Copy)]
pub enum Base {
    None,
    Offset(u64),
    Oid(Oid),
}

pub fn read_header(source: &(impl Source + ?Sized), offset: u64) -> Result<Header> {
    let mut buf = [0u8; 32];
    let got = source.read_at(offset, &mut buf)?;
    let mut at = 0;
    let next = |at: &mut usize| -> Result<u8> {
        ensure!(*at < got, "a pack entry header is cut short");
        let b = buf[*at];
        *at += 1;
        Ok(b)
    };
    let mut c = next(&mut at)?;
    let code = (c >> 4) & 7;
    let mut size = (c & 15) as usize;
    let mut shift = 4;
    while c & 0x80 != 0 {
        c = next(&mut at)?;
        ensure!(shift < 60, "a pack entry size is too large");
        size |= ((c & 0x7f) as usize) << shift;
        shift += 7;
    }
    let base = match code {
        OFS_DELTA => {
            let mut c = next(&mut at)?;
            let mut back = (c & 0x7f) as u64;
            while c & 0x80 != 0 {
                c = next(&mut at)?;
                back = ((back + 1) << 7) | (c & 0x7f) as u64;
            }
            ensure!(back <= offset && back > 0, "a delta points outside the pack");
            Base::Offset(offset - back)
        }
        REF_DELTA => {
            ensure!(at + 20 <= got, "a pack entry header is cut short");
            let oid = Oid::from_bytes(&buf[at..at + 20])?;
            at += 20;
            Base::Oid(oid)
        }
        1..=4 => Base::None,
        other => bail!("unknown pack entry type {other}"),
    };
    Ok(Header { code, size, data: offset + at as u64, base })
}

/// Inflates zlib data starting at `pos` into exactly `size` bytes; also returns how many compressed bytes it took.
pub fn inflate(source: &(impl Source + ?Sized), pos: u64, size: usize) -> Result<(Vec<u8>, u64)> {
    let mut at = pos;
    let (out, used) = extras::flate::inflate_zlib_prefix(
        |buf| {
            let got = source.read_at(at, buf)?;
            at += got as u64;
            Ok(got)
        },
        size,
    )
    .context("a packed object is damaged")?;
    ensure!(out.len() == size, "a packed object's size does not match its header");
    Ok((out, used))
}

fn delta_varint(data: &[u8], at: &mut usize) -> Result<usize> {
    let mut value = 0usize;
    let mut shift = 0;
    loop {
        let b = *data.get(*at).context("a delta is cut short")?;
        *at += 1;
        value |= ((b & 0x7f) as usize) << shift;
        shift += 7;
        if b & 0x80 == 0 {
            return Ok(value);
        }
        ensure!(shift < 64, "a delta size is too large");
    }
}

/// Builds an object from its base and a delta.
pub fn apply_delta(base: &[u8], delta: &[u8]) -> Result<Vec<u8>> {
    let mut at = 0;
    let base_size = delta_varint(delta, &mut at)?;
    ensure!(base_size == base.len(), "a delta does not fit its base");
    let size = delta_varint(delta, &mut at)?;
    let mut out = Vec::with_capacity(size);
    while at < delta.len() {
        let op = delta[at];
        at += 1;
        if op & 0x80 != 0 {
            let mut offset = 0usize;
            let mut len = 0usize;
            for i in 0..4 {
                if op & (1 << i) != 0 {
                    offset |= (*delta.get(at).context("a delta is cut short")? as usize) << (8 * i);
                    at += 1;
                }
            }
            for i in 0..3 {
                if op & (0x10 << i) != 0 {
                    len |= (*delta.get(at).context("a delta is cut short")? as usize) << (8 * i);
                    at += 1;
                }
            }
            if len == 0 {
                len = 0x10000;
            }
            ensure!(
                offset.checked_add(len).is_some_and(|end| end <= base.len()),
                "a delta copies from outside its base"
            );
            out.extend_from_slice(&base[offset..offset + len]);
        } else if op > 0 {
            let len = op as usize;
            ensure!(at + len <= delta.len(), "a delta is cut short");
            out.extend_from_slice(&delta[at..at + len]);
            at += len;
        } else {
            bail!("a delta has a reserved instruction");
        }
    }
    ensure!(out.len() == size, "a delta built an object of the wrong size");
    Ok(out)
}

/// Bases recently built, so a chain of deltas over the same file is not rebuilt from the start each time.
#[derive(Default)]
pub struct Cache {
    items: HashMap<u64, (Kind, Arc<Vec<u8>>, u64)>,
    bytes: usize,
    tick: u64,
}

impl Cache {
    fn get(&mut self, offset: u64) -> Option<(Kind, Arc<Vec<u8>>)> {
        self.tick += 1;
        let tick = self.tick;
        self.items.get_mut(&offset).map(|(kind, data, used)| {
            *used = tick;
            (*kind, data.clone())
        })
    }

    fn put(&mut self, offset: u64, kind: Kind, data: Arc<Vec<u8>>) {
        if data.len() > CACHE_BYTES / 8 {
            return;
        }
        self.tick += 1;
        self.bytes += data.len();
        if let Some((_, old, _)) = self.items.insert(offset, (kind, data, self.tick)) {
            self.bytes -= old.len();
        }
        while self.bytes > CACHE_BYTES {
            let Some((&oldest, _)) = self.items.iter().min_by_key(|(_, (_, _, used))| *used) else { break };
            if let Some((_, data, _)) = self.items.remove(&oldest) {
                self.bytes -= data.len();
            }
        }
    }
}

/// Reads the object at `offset` of a pack, following its delta chain. `outside` finds bases by name that are not in
/// this pack (a thin pack's), returning `None` when it does not have them.
pub fn read_object(
    source: &(impl Source + ?Sized),
    offset: u64,
    find: &dyn Fn(&Oid) -> Option<u64>,
    outside: &dyn Fn(&Oid) -> Result<Option<Object>>,
    cache: &Mutex<Cache>,
) -> Result<Object> {
    if let Some((kind, data)) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(offset) {
        return Ok(Object { kind, data: data.as_ref().clone() });
    }
    // Walk down to a base, remembering the deltas on the way.
    let mut chain: Vec<(u64, Header)> = Vec::new();
    let mut at = offset;
    let (kind, mut data) = loop {
        if let Some((kind, data)) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(at) {
            break (kind, data);
        }
        let header = read_header(source, at)?;
        match header.base {
            Base::None => {
                let (data, _) = inflate(source, header.data, header.size)?;
                break (Kind::from_pack_code(header.code)?, Arc::new(data));
            }
            Base::Offset(base) => {
                chain.push((at, header));
                at = base;
            }
            Base::Oid(oid) => {
                chain.push((at, header));
                match find(&oid) {
                    Some(base) => at = base,
                    None => {
                        let object = outside(&oid)?.with_context(|| format!("the delta base {oid} is missing"))?;
                        break (object.kind, Arc::new(object.data));
                    }
                }
            }
        }
        ensure!(chain.len() < 10_000, "a delta chain is too long");
    };
    for (position, header) in chain.into_iter().rev() {
        let (delta, _) = inflate(source, header.data, header.size)?;
        data = Arc::new(apply_delta(&data, &delta)?);
        cache.lock().unwrap_or_else(|e| e.into_inner()).put(position, kind, data.clone());
    }
    Ok(Object { kind, data: Arc::try_unwrap(data).unwrap_or_else(|shared| shared.as_ref().clone()) })
}

/// A pack's `.idx` file (version 2), kept as its bytes and searched in place.
pub struct Index {
    raw: Vec<u8>,
    count: usize,
}

impl Index {
    pub fn parse(raw: Vec<u8>) -> Result<Self> {
        ensure!(raw.len() >= 8 + 1024 + 40 && &raw[..4] == IDX_MAGIC, "only version 2 pack indexes are read");
        ensure!(u32::from_be_bytes(raw[4..8].try_into()?) == 2, "only version 2 pack indexes are read");
        let count = u32::from_be_bytes(raw[8 + 255 * 4..8 + 256 * 4].try_into()?) as usize;
        ensure!(raw.len() >= 8 + 1024 + count * 28 + 40, "the pack index is cut short");
        Ok(Self { raw, count })
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    fn fanout(&self, byte: usize) -> usize {
        if byte == 0 {
            return 0;
        }
        let at = 8 + (byte - 1) * 4;
        u32::from_be_bytes(self.raw[at..at + 4].try_into().unwrap_or_default()) as usize
    }

    pub fn oid_at(&self, i: usize) -> Oid {
        let at = 8 + 1024 + i * 20;
        Oid::from_bytes(&self.raw[at..at + 20]).unwrap_or_default()
    }

    pub fn offset_at(&self, i: usize) -> u64 {
        let table = 8 + 1024 + self.count * 24;
        let at = table + i * 4;
        let small = u32::from_be_bytes(self.raw[at..at + 4].try_into().unwrap_or_default());
        if small & 0x8000_0000 == 0 {
            return small as u64;
        }
        let large = table + self.count * 4 + (small & 0x7fff_ffff) as usize * 8;
        self.raw.get(large..large + 8).map_or(0, |b| u64::from_be_bytes(b.try_into().unwrap_or_default()))
    }

    pub fn find(&self, oid: &Oid) -> Option<usize> {
        let first = oid.0[0] as usize;
        let (mut lo, mut hi) = (self.fanout(first), self.fanout(first + 1));
        while lo < hi {
            let mid = (lo + hi) / 2;
            let at = 8 + 1024 + mid * 20;
            match self.raw[at..at + 20].cmp(&oid.0) {
                std::cmp::Ordering::Equal => return Some(mid),
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
            }
        }
        None
    }

    /// Names starting with the hex digits `prefix` (at most `limit`).
    pub fn with_prefix(&self, prefix: &str, limit: usize) -> Vec<Oid> {
        let Ok(first) = u8::from_str_radix(&prefix[..2.min(prefix.len())], 16) else { return Vec::new() };
        let first = if prefix.len() >= 2 { first as usize } else { (first as usize) << 4 };
        let end = if prefix.len() >= 2 { first + 1 } else { first + 16 };
        (self.fanout(first)..self.fanout(end.min(256)))
            .map(|i| self.oid_at(i))
            .filter(|o| o.starts_with_hex(prefix))
            .take(limit)
            .collect()
    }

    pub fn oids(&self) -> impl Iterator<Item = Oid> + '_ {
        (0..self.count).map(|i| self.oid_at(i))
    }
}

pub struct Pack {
    pub path: PathBuf,
    file: File,
    pub index: Index,
    cache: Mutex<Cache>,
}

impl Pack {
    /// Opens `name.pack` with its `name.idx`.
    pub fn open(pack: &Path) -> Result<Self> {
        let index = Index::parse(
            std::fs::read(pack.with_extension("idx"))
                .with_context(|| format!("could not read the index of {}", pack.display()))?,
        )?;
        let file = File::open(pack).with_context(|| format!("could not open {}", pack.display()))?;
        Ok(Self { path: pack.to_path_buf(), file, index, cache: Mutex::new(Cache::default()) })
    }

    pub fn contains(&self, oid: &Oid) -> bool {
        self.index.find(oid).is_some()
    }

    pub fn read(&self, oid: &Oid, outside: &dyn Fn(&Oid) -> Result<Option<Object>>) -> Result<Option<Object>> {
        let Some(i) = self.index.find(oid) else { return Ok(None) };
        let find = |o: &Oid| self.index.find(o).map(|i| self.index.offset_at(i));
        read_object(&self.file, self.index.offset_at(i), &find, outside, &self.cache).map(Some)
    }

    /// The kind and size of an object without building it (a delta's kind comes from its base).
    pub fn header(&self, oid: &Oid) -> Result<Option<(u8, usize)>> {
        let Some(i) = self.index.find(oid) else { return Ok(None) };
        let header = read_header(&self.file, self.index.offset_at(i))?;
        Ok(Some((header.code, header.size)))
    }
}

/// Writes a pack holding `objects` whole (no deltas): what a push sends.
pub fn write(objects: &[(Kind, Vec<u8>)]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    out.extend_from_slice(b"PACK");
    out.extend_from_slice(&2u32.to_be_bytes());
    out.extend_from_slice(&(objects.len() as u32).to_be_bytes());
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    let share = objects.len().div_ceil(threads).max(1);
    std::thread::scope(|scope| {
        let running: Vec<_> = objects.chunks(share).map(|part| scope.spawn(move || pack_entries(part))).collect();
        for thread in running {
            out.append(&mut thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))?);
        }
        Ok::<(), anyhow::Error>(())
    })?;
    let sum: [u8; 20] = extras::digest::sha1(&out);
    out.extend_from_slice(&sum);
    Ok(out)
}

fn pack_entries(objects: &[(Kind, Vec<u8>)]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for (kind, data) in objects {
        let mut size = data.len();
        let mut c = (kind.pack_code() << 4) | (size & 15) as u8;
        size >>= 4;
        while size > 0 {
            out.push(c | 0x80);
            c = (size & 0x7f) as u8;
            size >>= 7;
        }
        out.push(c);
        let mut z = extras::flate::write::ZlibEncoder::new(Vec::new(), extras::flate::Compression::fast());
        std::io::Write::write_all(&mut z, data)?;
        out.extend_from_slice(&z.finish()?);
    }
    Ok(out)
}

/// What indexing a received pack found.
pub struct Indexed {
    pub idx: Vec<u8>,
    /// The pack's own checksum, which names the files.
    pub checksum: Oid,
    pub objects: Vec<Oid>,
}

/// Checks a pack received from a server and builds its `.idx`. `outside` supplies bases a thin pack leaves out.
pub fn index(pack: &[u8], outside: &dyn Fn(&Oid) -> Result<Option<Object>>) -> Result<Indexed> {
    ensure!(pack.len() >= 32 && &pack[..4] == b"PACK", "the server did not send a pack");
    let version = u32::from_be_bytes(pack[4..8].try_into()?);
    ensure!(version == 2 || version == 3, "pack version {version} is not supported");
    let count = u32::from_be_bytes(pack[8..12].try_into()?) as usize;
    let body = pack.len() - 20;
    let sum: [u8; 20] = extras::digest::sha1(&pack[..body]);
    ensure!(sum == pack[body..], "the pack is damaged (its checksum does not match)");
    // First pass: where every entry is, its checksum, and the names of the objects stored whole.
    let mut entries: Vec<(u64, u32, Option<Oid>, Header)> = Vec::with_capacity(count);
    let mut at = 12u64;
    for _ in 0..count {
        ensure!((at as usize) < body, "the pack holds fewer objects than it says");
        let header = read_header(pack, at)?;
        let (data, used) = inflate(pack, header.data, header.size)?;
        let end = header.data + used;
        let crc = {
            let mut crc = extras::flate::Crc::new();
            crc.update(&pack[at as usize..end as usize]);
            crc.sum()
        };
        let oid = matches!(header.base, Base::None)
            .then(|| Kind::from_pack_code(header.code).map(|k| Oid::hash(k.name(), &data)))
            .transpose()?;
        entries.push((at, crc, oid, header));
        at = end;
    }
    ensure!(at as usize == body, "the pack has data after its last object");
    // Then the deltas, in rounds: a delta by name can only be built once its base's name is known.
    let cache = Mutex::new(Cache::default());
    let mut by_oid: HashMap<Oid, u64> = entries.iter().filter_map(|(at, _, oid, _)| oid.map(|o| (o, *at))).collect();
    let mut by_offset: HashMap<u64, usize> = entries.iter().enumerate().map(|(i, e)| (e.0, i)).collect();
    loop {
        let mut progress = false;
        let mut waiting = false;
        for i in 0..entries.len() {
            if entries[i].2.is_some() {
                continue;
            }
            let ready = match entries[i].3.base {
                Base::Offset(base) => by_offset
                    .get(&base)
                    .is_some_and(|j| entries[*j].2.is_some() || matches!(entries[*j].3.base, Base::Offset(_))),
                Base::Oid(oid) => by_oid.contains_key(&oid) || outside(&oid)?.is_some(),
                Base::None => true,
            };
            if !ready {
                waiting = true;
                continue;
            }
            let find = |o: &Oid| by_oid.get(o).copied();
            let object = read_object(pack, entries[i].0, &find, outside, &cache)?;
            let oid = object.oid();
            entries[i].2 = Some(oid);
            by_oid.insert(oid, entries[i].0);
            progress = true;
        }
        if !waiting {
            break;
        }
        ensure!(progress, "the pack has deltas whose bases are missing");
    }
    by_offset.clear();
    let mut sorted: Vec<(Oid, u32, u64)> =
        entries.iter().map(|(at, crc, oid, _)| (oid.unwrap_or_default(), *crc, *at)).collect();
    sorted.sort_by_key(|a| a.0);
    let mut idx = Vec::with_capacity(8 + 1024 + sorted.len() * 28 + 40);
    idx.extend_from_slice(IDX_MAGIC);
    idx.extend_from_slice(&2u32.to_be_bytes());
    let mut fan = [0u32; 256];
    for (oid, ..) in &sorted {
        fan[oid.0[0] as usize] += 1;
    }
    let mut total = 0;
    for n in fan {
        total += n;
        idx.extend_from_slice(&total.to_be_bytes());
    }
    for (oid, ..) in &sorted {
        idx.extend_from_slice(&oid.0);
    }
    for (_, crc, _) in &sorted {
        idx.extend_from_slice(&crc.to_be_bytes());
    }
    let mut large = Vec::new();
    for (_, _, offset) in &sorted {
        if *offset < 0x8000_0000 {
            idx.extend_from_slice(&(*offset as u32).to_be_bytes());
        } else {
            idx.extend_from_slice(&(0x8000_0000u32 | large.len() as u32).to_be_bytes());
            large.push(*offset);
        }
    }
    for offset in large {
        idx.extend_from_slice(&offset.to_be_bytes());
    }
    idx.extend_from_slice(&sum);
    let idx_sum: [u8; 20] = extras::digest::sha1(&idx);
    idx.extend_from_slice(&idx_sum);
    Ok(Indexed { idx, checksum: Oid(sum), objects: sorted.into_iter().map(|e| e.0).collect() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_written_pack_indexes_and_reads_back() {
        let objects = vec![(Kind::Blob, b"hello\n".to_vec()), (Kind::Blob, vec![7u8; 100_000])];
        let pack = write(&objects).unwrap();
        let indexed = index(&pack, &|_| Ok(None)).unwrap();
        let idx = Index::parse(indexed.idx).unwrap();
        let hello = Oid::hash("blob", b"hello\n");
        let i = idx.find(&hello).unwrap();
        let cache = Mutex::new(Cache::default());
        let object = read_object(pack.as_slice(), idx.offset_at(i), &|_| None, &|_| Ok(None), &cache).unwrap();
        assert_eq!(object.data, b"hello\n");
        assert_eq!(idx.with_prefix(&hello.short(6), 5), vec![hello]);
    }

    #[test]
    fn deltas_copy_and_insert() {
        let base = b"the quick brown fox";
        // Copy 10 bytes from 4, then insert "cat".
        let delta = [19, 13, 0x80 | 0x01 | 0x10, 4, 10, 3, b'c', b'a', b't'];
        assert_eq!(apply_delta(base, &delta).unwrap(), b"quick browcat");
    }
}
