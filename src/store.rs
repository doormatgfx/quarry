//! Where a world's files come from: a plain folder, or a zip that stays zipped.
//! Strictly read-only.

use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// A folder of world files.
#[derive(Clone)]
pub enum Store {
    Dir(PathBuf),
    Zip(Arc<Archive>, String),
}

pub struct Item {
    pub name: String,
    pub len: u64,
}

impl Store {
    /// Opens a world folder, a `level.dat`, a zip, or a folder inside a zip.
    pub fn open(path: &Path) -> Result<Self> {
        for zip in path.ancestors() {
            if zip.is_file()
                && zip
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
            {
                let inner = path
                    .strip_prefix(zip)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                return Ok(Self::Zip(Archive::shared(zip)?, inner));
            }
        }
        Ok(Self::Dir(path.to_path_buf()))
    }

    pub fn join(&self, sub: &str) -> Self {
        match self {
            Self::Dir(d) => Self::Dir(d.join(sub)),
            Self::Zip(a, d) if d.is_empty() => Self::Zip(a.clone(), sub.into()),
            Self::Zip(a, d) => Self::Zip(a.clone(), format!("{d}/{sub}")),
        }
    }

    /// A folder next to this one whose name only differs in its ending.
    pub fn sibling(&self, suffix: &str) -> Option<Self> {
        match self {
            Self::Dir(d) => {
                let mut n = d.file_name()?.to_os_string();
                n.push(suffix);
                Some(Self::Dir(d.with_file_name(n)))
            }
            Self::Zip(_, d) if d.is_empty() => None,
            Self::Zip(a, d) => Some(Self::Zip(a.clone(), format!("{d}{suffix}"))),
        }
    }

    pub fn parent(&self) -> Option<Self> {
        match self {
            Self::Dir(d) => Some(Self::Dir(d.parent()?.to_path_buf())),
            Self::Zip(_, d) if d.is_empty() => None,
            Self::Zip(a, d) => {
                let up = d.rsplit_once('/').map_or("", |p| p.0);
                Some(Self::Zip(a.clone(), up.into()))
            }
        }
    }

    pub fn path(&self) -> PathBuf {
        match self {
            Self::Dir(d) => d.clone(),
            Self::Zip(a, d) if d.is_empty() => a.path.clone(),
            Self::Zip(a, d) => a.path.join(d),
        }
    }

    pub fn has(&self, name: &str) -> bool {
        match self {
            Self::Dir(d) => d.join(name).is_file(),
            Self::Zip(a, d) => a.entry(d, name).is_some(),
        }
    }

    /// Changes whenever the file does.
    pub fn stamp(&self, name: &str) -> Option<u64> {
        match self {
            Self::Dir(d) => stamp_of(&std::fs::metadata(d.join(name)).ok()?),
            Self::Zip(a, d) => a.entry(d, name).map(|e| e.stamp()),
        }
    }

    /// Where the file sits inside its zip. Reading in this order is far quicker on a hard disk.
    pub fn place(&self, name: &str) -> u64 {
        match self {
            Self::Dir(_) => 0,
            Self::Zip(a, d) => a.entry(d, name).map_or(0, |e| e.at),
        }
    }

    /// `None` when there is no such file.
    pub fn read(&self, name: &str) -> Result<Option<Arc<Vec<u8>>>> {
        match self {
            Self::Dir(d) => {
                let p = d.join(name);
                match std::fs::read(&p) {
                    Ok(v) => Ok(Some(Arc::new(v))),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
                }
            }
            Self::Zip(a, d) => {
                let Some(e) = a.entry(d, name) else {
                    return Ok(None);
                };
                a.read(e)
                    .map(Some)
                    .with_context(|| format!("reading {d}/{name} from the zip"))
            }
        }
    }

    /// The files directly inside.
    pub fn files(&self) -> Vec<Item> {
        match self {
            Self::Dir(d) => std::fs::read_dir(d)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| {
                    let m = std::fs::metadata(e.path()).ok().filter(|m| m.is_file())?;
                    Some(Item {
                        name: e.file_name().to_string_lossy().into_owned(),
                        len: m.len(),
                    })
                })
                .collect(),
            Self::Zip(a, d) => a
                .dirs
                .get(d)
                .into_iter()
                .flatten()
                .map(|(n, e)| Item {
                    name: n.clone(),
                    len: e.len,
                })
                .collect(),
        }
    }

    /// Every folder called `region` up to six levels down, as `a/b/region`.
    pub fn region_dirs(&self) -> Vec<String> {
        match self {
            Self::Dir(base) => {
                let mut out = Vec::new();
                let mut stack = vec![(base.clone(), String::new(), 0)];
                while let Some((dir, rel, depth)) = stack.pop() {
                    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                        let p = e.path();
                        if !p.is_dir() {
                            continue;
                        }
                        let rel = format!("{rel}{}", e.file_name().to_string_lossy());
                        if e.file_name() == "region" {
                            out.push(rel);
                        } else if depth < 6 {
                            stack.push((p, rel + "/", depth + 1));
                        }
                    }
                }
                out
            }
            Self::Zip(a, d) => {
                let d = format!("{d}/");
                a.dirs
                    .range(d.clone()..)
                    .take_while(|(k, _)| k.starts_with(&d))
                    .filter(|(k, _)| k.ends_with("/region"))
                    .map(|(k, _)| k[d.len()..].to_string())
                    .collect()
            }
        }
    }
}

fn stamp_of(m: &std::fs::Metadata) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let mut h = rustc_hash::FxHasher::default();
    (m.len(), m.modified().ok()).hash(&mut h);
    Some(h.finish())
}

// ------------------------------------------------------------------------ zip

#[derive(Clone, Copy)]
pub struct Entry {
    at: u64,
    packed: u64,
    len: u64,
    crc: u32,
    deflated: bool,
}

impl Entry {
    fn stamp(&self) -> u64 {
        (self.crc as u64) << 32 ^ self.len
    }
}

/// A zip's table of contents, holding only the files a world is made of.
pub struct Archive {
    pub path: PathBuf,
    file: Mutex<File>,
    dirs: BTreeMap<String, FxHashMap<String, Entry>>,
    /// Regions unpacked last, so that looking around one area stays quick.
    recent: Mutex<VecDeque<(u64, Arc<Vec<u8>>)>>,
    /// Memory of regions that are done with, for the next ones. Asking the system
    /// for so much every time is slow, and leaves the program with far more than it uses.
    spare: Mutex<Vec<Vec<u8>>>,
}

const RECENT_BYTES: usize = 192 << 20;
const SPARE_BYTES: usize = 64 << 20;
/// No region file comes near this; a claim of more means a broken or hostile zip.
const LARGEST: u64 = 1 << 30;

fn wanted(dir: &str, name: &str) -> bool {
    let folder = dir.rsplit('/').next().unwrap_or(dir);
    match name.rsplit_once('.').map(|n| n.1) {
        Some("mca" | "mcc") => folder == "region",
        Some("dat") => {
            name == "level.dat" || folder == "playerdata" || dir.ends_with("players/data")
        }
        Some("png") => matches!(name, "icon.png" | "server-icon.png"),
        _ => false,
    }
}

fn int(b: &[u8], at: usize, n: usize) -> Result<u64> {
    let b = b
        .get(at..at + n)
        .context("the zip's file list is damaged")?;
    Ok(b.iter().rev().fold(0, |v, &x| v << 8 | x as u64))
}

impl Archive {
    /// The table of contents is read once per zip, for as long as the zip stays the same.
    fn shared(path: &Path) -> Result<Arc<Self>> {
        type Open = FxHashMap<PathBuf, (Option<u64>, Arc<Archive>)>;
        static OPEN: OnceLock<Mutex<Open>> = OnceLock::new();
        let path = path.canonicalize()?;
        let stamp = stamp_of(&std::fs::metadata(&path)?);
        let mut open = OPEN.get_or_init(Default::default).lock();
        if let Some((s, a)) = open.get(&path)
            && *s == stamp
        {
            return Ok(a.clone());
        }
        let a = Arc::new(Self::open(&path).with_context(|| format!("opening {}", path.display()))?);
        open.insert(path, (stamp, a.clone()));
        Ok(a)
    }

    fn open(path: &Path) -> Result<Self> {
        let mut f = File::open(path)?;
        let size = f.metadata()?.len();
        // The end record sits in the last 64 KB, before an optional comment.
        let tail_at = size.saturating_sub(66_000);
        let mut tail = Vec::new();
        f.seek(SeekFrom::Start(tail_at))?;
        f.read_to_end(&mut tail)?;
        let end = (0..tail.len().saturating_sub(21))
            .rev()
            .find(|&i| tail[i..].starts_with(b"PK\x05\x06"))
            .context("this is not a complete zip file")?;
        let mut total = int(&tail, end + 12, 4)?;
        let mut start = int(&tail, end + 16, 4)?;
        let locator = end.wrapping_sub(20);
        if end >= 20 && tail[locator..].starts_with(b"PK\x06\x07") {
            let mut b = [0; 56];
            f.seek(SeekFrom::Start(int(&tail, locator + 8, 8)?))?;
            f.read_exact(&mut b)?;
            if !b.starts_with(b"PK\x06\x06") {
                bail!("the zip's file list is damaged");
            }
            (total, start) = (int(&b, 40, 8)?, int(&b, 48, 8)?);
        }
        if start.checked_add(total).is_none_or(|e| e > size) {
            bail!("the zip is cut short; part of it is missing");
        }
        f.seek(SeekFrom::Start(start))?;
        let mut list = vec![0; total as usize];
        f.read_exact(&mut list)?;
        Ok(Self {
            path: path.to_path_buf(),
            file: Mutex::new(f),
            dirs: Self::parse(&list)?,
            recent: Default::default(),
            spare: Default::default(),
        })
    }

    fn parse(b: &[u8]) -> Result<BTreeMap<String, FxHashMap<String, Entry>>> {
        let mut dirs: BTreeMap<String, FxHashMap<String, Entry>> = BTreeMap::new();
        let mut i = 0;
        while b.get(i..i + 4) == Some(b"PK\x01\x02") {
            let (flags, method) = (int(b, i + 8, 2)?, int(b, i + 10, 2)?);
            let (n, x, c) = (
                int(b, i + 28, 2)? as usize,
                int(b, i + 30, 2)? as usize,
                int(b, i + 32, 2)? as usize,
            );
            let (name_at, next) = (i + 46, i + 46 + n + x + c);
            let raw = b
                .get(name_at..name_at + n)
                .context("the zip's file list is damaged")?;
            let name = String::from_utf8_lossy(raw).replace('\\', "/");
            let (dir, file) = name.rsplit_once('/').unwrap_or(("", &name));
            if wanted(dir, file) {
                if flags & 1 != 0 {
                    bail!("the zip is password protected; unpack it first");
                }
                let mut e = Entry {
                    crc: int(b, i + 16, 4)? as u32,
                    packed: int(b, i + 20, 4)?,
                    len: int(b, i + 24, 4)?,
                    at: int(b, i + 42, 4)?,
                    deflated: method == 8,
                };
                // Values too big for 32 bits are kept in an extra field, in this order.
                let (mut k, stop) = (name_at + n, name_at + n + x);
                while k + 4 <= stop {
                    let (id, len) = (int(b, k, 2)?, int(b, k + 2, 2)? as usize);
                    if id == 1 {
                        let mut q = k + 4;
                        for v in [&mut e.len, &mut e.packed, &mut e.at] {
                            if *v == u32::MAX as u64 {
                                *v = int(b, q, 8)?;
                                q += 8;
                            }
                        }
                    }
                    k += 4 + len;
                }
                if method != 8 && method != 0 {
                    bail!("the zip uses a compression Quarry cannot read; unpack it first");
                }
                let dir = dir.trim_start_matches("./").to_string();
                dirs.entry(dir).or_default().insert(file.to_string(), e);
            }
            i = next;
        }
        Ok(dirs)
    }

    fn entry(&self, dir: &str, name: &str) -> Option<Entry> {
        let full = if dir.is_empty() {
            name.to_string()
        } else {
            format!("{dir}/{name}")
        };
        let (d, n) = full.rsplit_once('/').unwrap_or(("", &full));
        self.dirs.get(d)?.get(n).copied()
    }

    fn read(&self, e: Entry) -> Result<Arc<Vec<u8>>> {
        if let Some((_, d)) = self.recent.lock().iter().find(|r| r.0 == e.at) {
            return Ok(d.clone());
        }
        if e.len > LARGEST || e.packed > LARGEST {
            bail!("the file is implausibly large");
        }
        let memory = |len: usize| {
            let mut spare = self.spare.lock();
            // Not one that is far too large: most of it would lie idle.
            let fits = |i: &usize| (len..=len * 2 + (1 << 20)).contains(&spare[*i].capacity());
            let best = (0..spare.len()).filter(fits).min_by_key(|&i| spare[i].capacity());
            best.map_or_else(|| Vec::with_capacity(len), |i| spare.remove(i))
        };
        let recycle = |v: Vec<u8>| {
            let mut spare = self.spare.lock();
            spare.push(v);
            // The ones that were of no use for longest go.
            while spare.iter().map(Vec::capacity).sum::<usize>() > SPARE_BYTES {
                spare.remove(0);
            }
        };
        let mut raw = memory(e.packed as usize);
        raw.resize(e.packed as usize, 0);
        {
            let mut f = self.file.lock();
            let mut head = [0; 30];
            f.seek(SeekFrom::Start(e.at))?;
            f.read_exact(&mut head)?;
            if !head.starts_with(b"PK\x03\x04") {
                bail!("the zip is damaged here");
            }
            f.seek_relative((int(&head, 26, 2)? + int(&head, 28, 2)?) as i64)?;
            f.read_exact(&mut raw)?;
        }
        let data = if e.deflated {
            // The length is known, so it all goes to its place in a single step.
            let mut out = memory(e.len as usize + 1);
            out.clear();
            flate2::Decompress::new(false).decompress_vec(&raw, &mut out, flate2::FlushDecompress::Finish)?;
            recycle(raw);
            out
        } else {
            raw
        };
        if data.len() as u64 != e.len {
            bail!("the zip is damaged here");
        }
        let data = Arc::new(data);
        let mut r = self.recent.lock();
        r.push_back((e.at, data.clone()));
        let mut sum: usize = r.iter().map(|d| d.1.capacity()).sum();
        while sum > RECENT_BYTES && r.len() > 1 {
            let Some((_, old)) = r.pop_front() else { break };
            sum -= old.capacity();
            Arc::try_unwrap(old).into_iter().for_each(recycle);
        }
        Ok(data)
    }

    /// Folders holding a `level.dat`, the one with the most regions first.
    pub fn worlds(self: &Arc<Self>) -> Vec<Store> {
        let mut v: Vec<(usize, String)> = self
            .dirs
            .iter()
            .filter(|(_, f)| f.contains_key("level.dat"))
            .map(|(d, _)| {
                let s = Store::Zip(self.clone(), d.clone());
                let n = s
                    .region_dirs()
                    .iter()
                    .map(|r| s.join(r).files().len())
                    .sum();
                (n, d.clone())
            })
            .collect();
        // Server halves (`world_nether`) belong to the world they are named after.
        let all: Vec<String> = v.iter().map(|w| w.1.clone()).collect();
        v.retain(|(_, d)| {
            !["_nether", "_the_end"].iter().any(|s| {
                d.strip_suffix(s)
                    .is_some_and(|b| all.iter().any(|w| w == b))
            })
        });
        v.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        v.into_iter()
            .map(|(_, d)| Store::Zip(self.clone(), d))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn worlds_inside_a_zip() {
        let p = std::env::temp_dir().join(format!("quarry-store-{}.zip", std::process::id()));
        let mut z = zip::ZipWriter::new(File::create(&p).unwrap());
        let o = zip::write::SimpleFileOptions::default();
        let region = vec![7u8; 9000];
        for (n, d) in [
            ("srv/world/level.dat", &b"main"[..]),
            ("srv/world/region/r.0.-1.mca", &region),
            ("srv/world/dimensions/mod/moon/region/r.0.0.mca", &region),
            ("srv/world_nether/level.dat", b"nether"),
            ("srv/world_nether/DIM-1/region/r.1.0.mca", &region),
            ("srv/plugins/secrets.db", b"ignored"),
        ] {
            z.start_file(n, o).unwrap();
            z.write_all(d).unwrap();
        }
        z.finish().unwrap();
        let Store::Zip(a, _) = Store::open(&p).unwrap() else {
            panic!("not a zip")
        };
        let w = a.worlds();
        assert_eq!(w.len(), 1, "the nether half is not a world of its own");
        assert_eq!(w[0].path(), p.canonicalize().unwrap().join("srv/world"));
        assert_eq!(w[0].read("level.dat").unwrap().unwrap()[..], b"main"[..]);
        assert_eq!(
            *w[0].join("region").read("r.0.-1.mca").unwrap().unwrap(),
            region
        );
        assert!(w[0].join("region").read("r.9.9.mca").unwrap().is_none());
        assert!(
            w[0].sibling("_nether")
                .unwrap()
                .join("DIM-1/region")
                .has("r.1.0.mca")
        );
        assert_eq!(w[0].join("dimensions").region_dirs(), ["mod/moon/region"]);
        assert!(!a.dirs.contains_key("srv/plugins"));
        // The same folder, addressed by path.
        assert!(Store::open(&p.join("srv/world")).unwrap().has("level.dat"));
        std::fs::remove_file(p).unwrap();
    }
}
