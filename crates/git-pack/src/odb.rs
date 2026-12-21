//! The object store: loose objects (one zlib file per object under `objects/xx/`), packs under `objects/pack/`, and
//! other stores listed in `objects/info/alternates`. New objects are written loose, through a temporary file renamed
//! into place so a reader never sees half an object.

use crate::object::{Kind, Object};
use crate::oid::{Oid, is_hex_prefix};
use crate::pack::{self, Pack};
use anyhow::{Context, Result, bail, ensure};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

pub struct Odb {
    pub dir: PathBuf,
    packs: RwLock<Arc<Vec<Pack>>>,
    alternates: Vec<Odb>,
}

impl Odb {
    pub fn open(dir: &Path) -> Result<Self> {
        Self::open_depth(dir, 0)
    }

    fn open_depth(dir: &Path, depth: usize) -> Result<Self> {
        let mut alternates = Vec::new();
        if depth < 5
            && let Ok(text) = std::fs::read_to_string(dir.join("info").join("alternates"))
        {
            for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
                let path = if Path::new(line).is_absolute() { PathBuf::from(line) } else { dir.join(line) };
                if path.is_dir() {
                    alternates.push(Self::open_depth(&path, depth + 1)?);
                }
            }
        }
        let odb = Self { dir: dir.to_path_buf(), packs: RwLock::new(Arc::new(Vec::new())), alternates };
        odb.reload_packs()?;
        Ok(odb)
    }

    /// Looks for packs again (after a fetch or a repack by another program).
    pub fn reload_packs(&self) -> Result<()> {
        let mut found = Vec::new();
        if let Ok(entries) = std::fs::read_dir(self.dir.join("pack")) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|e| e == "pack") && path.with_extension("idx").exists() {
                    found.push(Pack::open(&path)?);
                }
            }
        }
        // The largest packs first: they hold most objects.
        found.sort_by_key(|p| std::cmp::Reverse(p.index.len()));
        *self.packs.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(found);
        Ok(())
    }

    /// The packs as they are now; the list is replaced, never changed, so a reader holds no lock while it reads.
    fn packs(&self) -> Arc<Vec<Pack>> {
        self.packs.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn loose_path(&self, oid: &Oid) -> PathBuf {
        let hex = oid.hex();
        self.dir.join(&hex[..2]).join(&hex[2..])
    }

    fn read_loose(&self, oid: &Oid) -> Result<Option<Object>> {
        let raw = match std::fs::read(self.loose_path(oid)) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut data = Vec::new();
        extras::flate::read::ZlibDecoder::new(raw.as_slice())
            .read_to_end(&mut data)
            .with_context(|| format!("the object {oid} is damaged"))?;
        let nul = data.iter().position(|b| *b == 0).context("a loose object has no header")?;
        let header = std::str::from_utf8(&data[..nul])?;
        let (kind, size) = header.split_once(' ').context("a loose object has a bad header")?;
        let size: usize = size.parse()?;
        ensure!(data.len() - nul - 1 == size, "the object {oid} is the wrong size");
        let object = Object { kind: Kind::parse(kind)?, data: data.split_off(nul + 1) };
        Ok(Some(object))
    }

    /// The object named `oid`, wherever it is stored.
    pub fn find(&self, oid: &Oid) -> Result<Option<Object>> {
        if let Some(object) = self.read_loose(oid)? {
            return Ok(Some(object));
        }
        for pack in self.packs().iter() {
            if pack.contains(oid) {
                return pack.read(oid, &|base| self.find(base));
            }
        }
        for alternate in &self.alternates {
            if let Some(object) = alternate.find(oid)? {
                return Ok(Some(object));
            }
        }
        Ok(None)
    }

    pub fn read(&self, oid: &Oid) -> Result<Object> {
        match self.find(oid)? {
            Some(object) => Ok(object),
            None => {
                // Another program may have just packed it.
                self.reload_packs()?;
                self.find(oid)?.with_context(|| format!("the object {oid} is missing"))
            }
        }
    }

    pub fn read_kind(&self, oid: &Oid, kind: Kind) -> Result<Vec<u8>> {
        let object = self.read(oid)?;
        ensure!(object.kind == kind, "{oid} is a {}, not a {}", object.kind.name(), kind.name());
        Ok(object.data)
    }

    pub fn contains(&self, oid: &Oid) -> bool {
        self.loose_path(oid).exists()
            || self.packs().iter().any(|p| p.contains(oid))
            || self.alternates.iter().any(|a| a.contains(oid))
    }

    /// Stores an object and returns its name; an object already there is not written again.
    pub fn write(&self, kind: Kind, data: &[u8]) -> Result<Oid> {
        let oid = Oid::hash(kind.name(), data);
        if self.contains(&oid) {
            return Ok(oid);
        }
        let path = self.loose_path(&oid);
        let folder = path.parent().context("bad object path")?;
        let temp = folder.join(format!("tmp_obj_{}_{}", std::process::id(), unique()));
        {
            let file = match std::fs::File::create(&temp) {
                Ok(file) => file,
                Err(_) => {
                    std::fs::create_dir_all(folder)?;
                    std::fs::File::create(&temp)?
                }
            };
            let mut z = extras::flate::write::ZlibEncoder::new(
                std::io::BufWriter::new(file),
                extras::flate::Compression::new(1),
            );
            z.write_all(format!("{} {}\0", kind.name(), data.len()).as_bytes())?;
            z.write_all(data)?;
            let mut buffered = z.finish()?;
            buffered.flush()?;
            let mut permissions = buffered.get_ref().metadata()?.permissions();
            permissions.set_readonly(true);
            let _ = buffered.get_ref().set_permissions(permissions);
        }
        match std::fs::rename(&temp, &path) {
            Ok(()) => {}
            // Another writer stored the same object first.
            Err(_) if path.exists() => {
                let _ = std::fs::remove_file(&temp);
            }
            Err(e) => {
                let _ = std::fs::remove_file(&temp);
                return Err(e.into());
            }
        }
        Ok(oid)
    }

    pub fn write_blobs(&self, mut blobs: Vec<(Oid, Vec<u8>)>) -> Result<()> {
        let mut seen = std::collections::HashSet::new();
        blobs.retain(|(oid, _)| seen.insert(*oid));
        if blobs.len() <= 64 {
            for (_, data) in &blobs {
                self.write(Kind::Blob, data)?;
            }
            return Ok(());
        }
        let objects: Vec<(Kind, Vec<u8>)> = blobs.into_iter().map(|(_, data)| (Kind::Blob, data)).collect();
        let pack = crate::pack::write(&objects)?;
        let indexed = crate::pack::index(&pack, &|_| Ok(None))?;
        self.add_pack(&pack, &indexed)
    }

    /// Stores a received pack (already checked) with its index.
    pub fn add_pack(&self, pack: &[u8], indexed: &pack::Indexed) -> Result<()> {
        let folder = self.dir.join("pack");
        std::fs::create_dir_all(&folder)?;
        let name = format!("pack-{}", indexed.checksum);
        let pack_path = folder.join(format!("{name}.pack"));
        if !pack_path.exists() {
            let temp = folder.join(format!("tmp_pack_{}_{}", std::process::id(), unique()));
            std::fs::write(&temp, pack)?;
            set_read_only(&temp);
            std::fs::rename(&temp, &pack_path)?;
            let temp = folder.join(format!("tmp_idx_{}_{}", std::process::id(), unique()));
            std::fs::write(&temp, &indexed.idx)?;
            set_read_only(&temp);
            std::fs::rename(&temp, folder.join(format!("{name}.idx")))?;
        }
        self.reload_packs()
    }

    /// Full names starting with the hex digits `prefix`.
    pub fn with_prefix(&self, prefix: &str) -> Result<Vec<Oid>> {
        ensure!(is_hex_prefix(prefix), "{prefix} is not an object name");
        let prefix = prefix.to_ascii_lowercase();
        let mut out = Vec::new();
        if prefix.len() == 40 {
            let oid = Oid::from_hex(&prefix)?;
            if self.contains(&oid) {
                out.push(oid);
            }
            return Ok(out);
        }
        if let Ok(entries) = std::fs::read_dir(self.dir.join(&prefix[..2])) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                let hex = format!("{}{name}", &prefix[..2]);
                if hex.len() == 40 && hex.starts_with(&prefix) {
                    out.push(Oid::from_hex(&hex)?);
                }
            }
        }
        for pack in self.packs().iter() {
            out.extend(pack.index.with_prefix(&prefix, 16));
        }
        for alternate in &self.alternates {
            out.extend(alternate.with_prefix(&prefix)?);
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    /// The shortest prefix of `oid` (at least `min` digits) that names only it.
    pub fn shortest(&self, oid: &Oid, min: usize) -> String {
        let mut len = min.clamp(4, 40);
        while len < 40 {
            let prefix = oid.short(len);
            if self.with_prefix(&prefix).map(|found| found.len() <= 1).unwrap_or(true) {
                break;
            }
            len += 1;
        }
        oid.short(len)
    }

    /// Every object name in the loose store and the packs (for checks and garbage counting).
    pub fn all(&self) -> Result<Vec<Oid>> {
        let mut out = Vec::new();
        if let Ok(folders) = std::fs::read_dir(&self.dir) {
            for folder in folders.flatten() {
                let name = folder.file_name().to_string_lossy().to_string();
                if name.len() != 2 || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
                    continue;
                }
                for entry in std::fs::read_dir(folder.path())?.flatten() {
                    let rest = entry.file_name().to_string_lossy().to_string();
                    if let Ok(oid) = Oid::from_hex(&format!("{name}{rest}")) {
                        out.push(oid);
                    }
                }
            }
        }
        for pack in self.packs().iter() {
            out.extend(pack.index.oids());
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    pub fn pack_count(&self) -> usize {
        self.packs().len()
    }

    /// Kind and size of an object, cheaper than reading it for loose objects and packed non-deltas.
    pub fn header(&self, oid: &Oid) -> Result<(Kind, usize)> {
        for pack in self.packs().iter() {
            if let Some((code, size)) = pack.header(oid)?
                && (1..=4).contains(&code)
            {
                return Ok((Kind::from_pack_code(code)?, size));
            }
        }
        let object = self.read(oid)?;
        Ok((object.kind, object.data.len()))
    }
}

fn unique() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    nanos ^ (NEXT.fetch_add(1, Ordering::Relaxed) << 32)
}

/// Objects are never changed once written, as git keeps them.
fn set_read_only(path: &Path) {
    if let Ok(meta) = std::fs::metadata(path) {
        let mut permissions = meta.permissions();
        permissions.set_readonly(true);
        let _ = std::fs::set_permissions(path, permissions);
    }
}

pub fn check_kind(object: &Object, kind: Kind, oid: &Oid) -> Result<()> {
    if object.kind != kind {
        bail!("{oid} is a {}, not a {}", object.kind.name(), kind.name());
    }
    Ok(())
}
