//! The resource stack: the client jar, mod jars and resource packs, searched
//! top to bottom, plus decoded textures.

use anyhow::{Context, Result, bail};
use parking_lot::{Mutex, RwLock};
use rustc_hash::{FxHashMap, FxHasher};
use serde_json::Value;
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub type TexId = u32;
pub const MISSING: TexId = 0;

enum Source {
    Zip(Mutex<zip::ZipArchive<std::fs::File>>),
    Dir(PathBuf),
}

pub struct Texture {
    /// `namespace:path`, without the `textures/` prefix or extension.
    pub id: String,
    pub w: u32,
    /// Height of a single frame.
    pub h: u32,
    /// All frames in playback order, stacked top to bottom, RGBA.
    pub rgba: Vec<u8>,
    pub frames: u32,
    /// Game ticks (1/20 s) each frame stays up.
    pub frame_ticks: f32,
    pub opaque: bool,
    /// Has partially transparent pixels, as opposed to plain cutouts.
    pub translucent: bool,
    /// Alpha-weighted mean colour, and mean alpha.
    pub avg: [f32; 4],
}

impl Texture {
    pub fn frame(&self, n: u32) -> &[u8] {
        let sz = (self.w * self.h * 4) as usize;
        &self.rgba[n as usize * sz..][..sz]
    }
    pub fn sample(&self, u: f32, v: f32) -> [u8; 4] {
        let wrap = |t: f32, n: u32| ((t - t.floor()) * n as f32).min(n as f32 - 1.0) as usize;
        let i = (wrap(v, self.h) * self.w as usize + wrap(u, self.w)) * 4;
        self.rgba[i..i + 4].try_into().unwrap()
    }
}

#[derive(Default)]
struct TexStore {
    by_id: FxHashMap<String, TexId>,
    list: Vec<Arc<Texture>>,
}

pub struct Assets {
    sources: Vec<Source>,
    index: FxHashMap<String, (u16, u32)>,
    tex: RwLock<TexStore>,
    pub paths: Vec<PathBuf>,
    /// Changes whenever any pack in the stack changes; part of the tile cache key.
    pub fingerprint: u64,
}

/// `"stone"` → `"minecraft:stone"`.
pub fn full_id(id: &str) -> String {
    if id.contains(':') {
        id.to_string()
    } else {
        format!("minecraft:{id}")
    }
}

pub fn asset_path(id: &str, kind: &str, ext: &str) -> String {
    let (ns, p) = id.split_once(':').unwrap_or(("minecraft", id));
    format!("assets/{ns}/{kind}/{p}.{ext}")
}

fn wanted(name: &str) -> bool {
    let mut it = name.split('/');
    match (it.next(), it.next(), it.next()) {
        (Some("assets"), _, Some("blockstates" | "models" | "textures")) => {
            name.ends_with(".json") || name.ends_with(".png") || name.ends_with(".mcmeta")
        }
        (Some("data"), _, Some("worldgen")) => {
            it.next() == Some("biome") && name.ends_with(".json")
        }
        _ => false,
    }
}

impl Assets {
    /// `paths` goes from lowest to highest priority.
    pub fn open(paths: &[PathBuf]) -> Result<Self> {
        let mut index = FxHashMap::default();
        let mut sources = Vec::new();
        let mut used = Vec::new();
        let mut h = FxHasher::default();
        for p in paths {
            let si = sources.len() as u16;
            let src = if p.is_dir() {
                let mut stack = vec![p.join("assets"), p.join("data")];
                while let Some(d) = stack.pop() {
                    for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                        let path = e.path();
                        if path.is_dir() {
                            stack.push(path);
                        } else if let Ok(rel) = path.strip_prefix(p) {
                            let rel = rel.to_string_lossy().replace('\\', "/");
                            if wanted(&rel) {
                                index.insert(rel, (si, 0));
                            }
                        }
                    }
                }
                Source::Dir(p.clone())
            } else {
                let file =
                    std::fs::File::open(p).with_context(|| format!("opening {}", p.display()))?;
                let z = match zip::ZipArchive::new(file) {
                    Ok(z) => z,
                    Err(e) if si == 0 => bail!("{} is not a readable jar: {e}", p.display()),
                    Err(_) => continue, // a broken mod jar should not stop everything else
                };
                for i in 0..z.len() {
                    if let Some(n) = z.name_for_index(i)
                        && wanted(n)
                    {
                        index.insert(n.to_string(), (si, i as u32));
                    }
                }
                Source::Zip(Mutex::new(z))
            };
            if let Ok(m) = std::fs::metadata(p) {
                (p, m.len(), m.modified().ok()).hash(&mut h);
            }
            sources.push(src);
            used.push(p.clone());
        }
        let mut tex = TexStore::default();
        tex.list.push(Arc::new(missing_texture()));
        Ok(Self {
            sources,
            index,
            tex: RwLock::new(tex),
            paths: used,
            fingerprint: h.finish(),
        })
    }

    pub fn read(&self, path: &str) -> Option<Vec<u8>> {
        let &(s, i) = self.index.get(path)?;
        match &self.sources[s as usize] {
            Source::Dir(d) => std::fs::read(d.join(path)).ok(),
            Source::Zip(z) => {
                let mut z = z.lock();
                let mut f = z.by_index(i as usize).ok()?;
                let mut v = Vec::with_capacity(f.size().min(1 << 24) as usize);
                f.read_to_end(&mut v).ok()?;
                Some(v)
            }
        }
    }

    pub fn json(&self, path: &str) -> Option<Value> {
        serde_json::from_slice(&self.read(path)?).ok()
    }

    pub fn has(&self, path: &str) -> bool {
        self.index.contains_key(path)
    }

    pub fn tex(&self, id: TexId) -> Arc<Texture> {
        self.tex.read().list[id as usize].clone()
    }

    pub fn has_texture(&self, id: &str) -> bool {
        self.has(&asset_path(id, "textures", "png"))
    }

    /// Look a texture up by id, loading it the first time.
    pub fn texture(&self, id: &str) -> TexId {
        let id = full_id(id);
        if let Some(&t) = self.tex.read().by_id.get(&id) {
            return t;
        }
        let loaded = self.load_texture(&id);
        let mut st = self.tex.write();
        if let Some(&t) = st.by_id.get(&id) {
            return t;
        }
        let t = match loaded {
            Some(tex) => {
                st.list.push(Arc::new(tex));
                st.list.len() as TexId - 1
            }
            None => MISSING,
        };
        st.by_id.insert(id, t);
        t
    }

    /// A texture put together by Quarry itself (a player's skin, a banner with
    /// its patterns), made the first time its id is asked for.
    pub fn made(&self, id: &str, make: impl FnOnce() -> Option<(u32, u32, Vec<u8>)>) -> TexId {
        if let Some(&t) = self.tex.read().by_id.get(id) {
            return t;
        }
        let built = make().filter(|(w, h, px)| *w > 0 && px.len() == (*w * *h * 4) as usize);
        let mut st = self.tex.write();
        if let Some(&t) = st.by_id.get(id) {
            return t;
        }
        let t = match built {
            Some((w, h, px)) => {
                st.list.push(Arc::new(Texture::new(id, w, h, px, 1, 1.0)));
                st.list.len() as TexId - 1
            }
            None => MISSING,
        };
        st.by_id.insert(id.to_string(), t);
        t
    }

    /// The first of these textures that exists.
    pub fn first(&self, ids: &[&str]) -> Option<TexId> {
        ids.iter().find(|n| self.has_texture(n)).map(|n| self.texture(n))
    }

    fn load_texture(&self, id: &str) -> Option<Texture> {
        let path = asset_path(id, "textures", "png");
        let (w, full_h, rgba) = decode_png(&self.read(&path)?).ok()?;
        let anim = self
            .json(&format!("{path}.mcmeta"))
            .and_then(|m| m.get("animation").cloned());
        let Some(anim) = anim else {
            return Some(Texture::new(id, w, full_h, rgba, 1, 1.0));
        };
        let int = |k: &str| anim.get(k).and_then(Value::as_u64).map(|v| v as u32);
        let (fw, h) = match (int("width"), int("height")) {
            (None, None) => (w.min(full_h), w.min(full_h)),
            (fw, fh) => (fw.unwrap_or(w), fh.unwrap_or(full_h)),
        };
        if fw != w || h == 0 || full_h < h {
            return Some(Texture::new(id, w, full_h, rgba, 1, 1.0));
        }
        let avail = full_h / h;
        let base = int("frametime").unwrap_or(1).max(1);
        let mut seq: Vec<(u32, u32)> = match anim.get("frames").and_then(Value::as_array) {
            Some(fr) => fr
                .iter()
                .filter_map(|f| match f.as_u64() {
                    Some(i) => Some((i as u32, base)),
                    None => Some((
                        f.get("index")?.as_u64()? as u32,
                        f.get("time")
                            .and_then(Value::as_u64)
                            .map_or(base, |t| t as u32)
                            .max(1),
                    )),
                })
                .filter(|f| f.0 < avail)
                .collect(),
            None => (0..avail).map(|i| (i, base)).collect(),
        };
        if seq.is_empty() {
            seq.push((0, base));
        }
        // Uneven frame times become repeated frames of the shared unit.
        let unit = seq.iter().fold(0, |a, f| gcd(a, f.1)).max(1);
        let total: u32 = seq.iter().map(|f| f.1 / unit).sum();
        let even = total > 128;
        let sz = (w * h * 4) as usize;
        let mut out = Vec::new();
        let mut n = 0;
        for (i, t) in seq {
            for _ in 0..if even { 1 } else { t / unit } {
                out.extend_from_slice(&rgba[i as usize * sz..][..sz]);
                n += 1;
            }
        }
        Some(Texture::new(
            id,
            w,
            h,
            out,
            n,
            if even { base } else { unit } as f32,
        ))
    }
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

impl Texture {
    pub fn new(id: &str, w: u32, h: u32, rgba: Vec<u8>, frames: u32, frame_ticks: f32) -> Self {
        let mut sum = [0f64; 4];
        let (mut opaque, mut partial) = (true, 0usize);
        let n = rgba.len() / 4;
        for p in rgba.chunks_exact(4) {
            let a = p[3] as f64 / 255.0;
            for c in 0..3 {
                sum[c] += p[c] as f64 * a;
            }
            sum[3] += a;
            opaque &= p[3] == 255;
            partial += (p[3] > 12 && p[3] < 243) as usize;
        }
        let a = sum[3].max(1e-6);
        let avg = [
            (sum[0] / a) as f32,
            (sum[1] / a) as f32,
            (sum[2] / a) as f32,
            (sum[3] / n.max(1) as f64) as f32,
        ];
        Self {
            id: id.to_string(),
            w,
            h,
            rgba,
            frames,
            frame_ticks,
            opaque,
            translucent: partial * 50 > n,
            avg,
        }
    }
}

fn missing_texture() -> Texture {
    let mut px = Vec::with_capacity(1024);
    for y in 0..16 {
        for x in 0..16 {
            px.extend(if (x < 8) ^ (y < 8) {
                [214, 0, 214, 255]
            } else {
                [20, 20, 20, 255]
            });
        }
    }
    Texture::new("quarry:missing", 16, 16, px, 1, 1.0)
}

pub fn decode_png(data: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    let mut d = png::Decoder::new(data);
    d.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut r = d.read_info()?;
    let (w, h) = r.info().size();
    if w == 0 || h == 0 || w as u64 * h as u64 > 1 << 28 {
        bail!("unreasonable image size {w}x{h}");
    }
    let mut buf = vec![0; r.output_buffer_size()];
    let info = r.next_frame(&mut buf)?;
    let buf = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf.to_vec(),
        png::ColorType::Rgb => buf
            .chunks_exact(3)
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        png::ColorType::Grayscale => buf.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::GrayscaleAlpha => buf
            .chunks_exact(2)
            .flat_map(|p| [p[0], p[0], p[0], p[1]])
            .collect(),
        png::ColorType::Indexed => bail!("unexpanded palette"),
    };
    Ok((w, h, rgba))
}

pub fn encode_png(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut e = png::Encoder::new(&mut out, w, h);
    e.set_color(png::ColorType::Rgba);
    e.set_depth(png::BitDepth::Eight);
    e.set_compression(png::Compression::Fast);
    e.write_header()
        .and_then(|mut w| w.write_image_data(rgba))
        .expect("encoding to memory");
    out
}

/// Whether a path looks like something that can be put on the resource stack.
pub fn is_pack(p: &Path) -> bool {
    p.is_dir() && p.join("pack.mcmeta").exists()
        || p.extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("zip") || e.eq_ignore_ascii_case("jar"))
}
