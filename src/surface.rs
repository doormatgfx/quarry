//! The top-down map: one 512×512 raster per region, cached on disk, then shaded
//! into tiles in whichever style is asked for.

use crate::assets::encode_png;
use crate::biome::Biome;
use crate::blocks::{AIR, Category, FluidKind, Registry, State};
use crate::chunk::{Chunk, Structure};
use crate::model::{Quad, V3, sub};
use crate::region::RegionFile;
use crate::store::Store;
use anyhow::Result;
use rayon::prelude::*;
use std::path::Path;
use std::sync::Arc;

pub const SIZE: usize = 512;
const NONE: i16 = i16::MIN;
const FORMAT: u32 = 3;

/// No limit: look straight down from the sky.
pub const SKY: i32 = i32::MAX;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Style {
    Surface,
    Height,
    Biome,
    /// Where players have spent their time.
    Activity,
}

pub struct Surface {
    pub rgb: Vec<[u8; 3]>,
    pub height: Vec<i16>,
    pub biome: Vec<u16>,
    pub biomes: Vec<String>,
    pub structures: Vec<Structure>,
    /// Player seconds per chunk, known only right after rendering; the cache
    /// keeps them in a file of their own.
    pub inhabited: Option<Vec<u32>>,
}

pub struct Column {
    pub rgb: [f32; 3],
    pub height: i32,
    pub block: usize,
}

/// Look down a column and blend what is seen, from `ceil` or the sky.
pub fn look_down(
    reg: &Registry,
    states: &[Arc<State>],
    biomes: &[Biome],
    c: &Chunk,
    x: usize,
    z: usize,
    ceil: i32,
) -> Option<Column> {
    let top = c.sections.iter().rev().find(|s| !s.is_air())?.y * 16 + 15;
    let bottom = c.sections.first()?.y * 16;
    let mut y = top.min(ceil);
    if ceil != SKY {
        // Inside rock: drop into the first open space below.
        while y >= bottom && reg.baked(&states[c.get(x, y, z) as usize]).solid_cube {
            y -= 1;
        }
    }
    let (mut rgb, mut left) = ([0.0f32; 3], 1.0f32);
    let (mut height, mut block, mut depth) = (None, 0usize, 0);
    let mut biome = None;
    while y >= bottom {
        if y & 15 == 15 && c.section(y >> 4).is_none_or(|s| s.is_air()) {
            y -= 16;
            continue;
        }
        let id = c.get(x, y, z);
        if id == AIR {
            y -= 1;
            continue;
        }
        let s = &states[id as usize];
        let b = reg.baked(s);
        let bio = *biome.get_or_insert_with(|| c.biome(x, y, z) as usize);
        if b.fluid.is_some_and(|f| f.kind == FluidKind::Water) {
            if depth == 0 && height.is_none() {
                (height, block) = (Some(y), id as usize);
            }
            depth += 1;
            if depth > 24 {
                break;
            }
            y -= 1;
            continue;
        }
        let (c_rgb, tint, cover) = if b.category == Category::Lava {
            ([212.0, 96.0, 22.0], crate::model::Tint::None, 1.0)
        } else {
            let t = reg.look(s).top;
            (t.rgb, t.tint, t.cover)
        };
        if cover > 0.0 {
            if height.is_none() && cover > 0.4 {
                (height, block) = (Some(y), id as usize);
            }
            let t = biomes.get(bio).map_or([255; 3], |b| b.tint(tint));
            let a = if cover > 0.85 { 1.0 } else { cover };
            for i in 0..3 {
                rgb[i] += left * a * c_rgb[i] * t[i] as f32 / 255.0;
            }
            left *= 1.0 - a;
            if left < 0.06 {
                break;
            }
        }
        y -= 1;
    }
    let height = height?;
    if left < 1.0 {
        rgb = rgb.map(|v| v / (1.0 - left));
    }
    if depth > 0 {
        let w = biome
            .and_then(|b| biomes.get(b))
            .map_or([63, 118, 228], |b| b.water);
        let k = 1.0 - 0.52 * (-(depth as f32) * 0.14).exp();
        let deep = 1.0 - (depth as f32 / 24.0).min(1.0) * 0.35;
        for i in 0..3 {
            rgb[i] = rgb[i] * (1.0 - k) + w[i] as f32 * 0.78 * deep * k;
        }
    }
    Some(Column { rgb, height, block })
}

impl Surface {
    pub fn render(
        reg: &Registry,
        dir: &Store,
        rx: i32,
        rz: i32,
        ceil: i32,
    ) -> Result<Option<Self>> {
        let Some(file) = RegionFile::open(dir, rx, rz)? else {
            return Ok(None);
        };
        let chunks: Vec<(usize, Chunk)> = (0..1024usize)
            .into_par_iter()
            .filter_map(|i| {
                let raw = file.chunk(i % 32, i / 32).ok()??;
                Some((i, Chunk::parse(reg, &raw).ok()??))
            })
            .collect();
        drop(file);
        if chunks.is_empty() {
            return Ok(None);
        }
        let states = reg.snapshot();
        let biomes = reg.biomes.snapshot();
        let mut inhabited = vec![0u32; 1024];
        for (i, c) in &chunks {
            inhabited[*i] = c.inhabited;
        }
        let cols: Vec<(usize, Vec<([u8; 3], i16, u16)>)> = chunks
            .par_iter()
            .map(|(i, c)| {
                let mut out = Vec::with_capacity(256);
                for z in 0..16 {
                    for x in 0..16 {
                        out.push(match look_down(reg, &states, &biomes, c, x, z, ceil) {
                            Some(col) => (
                                col.rgb.map(|v| v.clamp(0.0, 255.0) as u8),
                                col.height as i16,
                                c.biome(x, col.height, z),
                            ),
                            None => ([0; 3], NONE, 0),
                        });
                    }
                }
                (*i, out)
            })
            .collect();
        let mut s = Surface {
            rgb: vec![[0; 3]; SIZE * SIZE],
            height: vec![NONE; SIZE * SIZE],
            biome: vec![0; SIZE * SIZE],
            biomes: biomes.into_iter().map(|b| b.name).collect(),
            structures: chunks.into_iter().flat_map(|(_, c)| c.structures).collect(),
            inhabited: Some(inhabited),
        };
        for (i, col) in cols {
            let (cx, cz) = (i % 32 * 16, i / 32 * 16);
            for (j, (rgb, h, b)) in col.into_iter().enumerate() {
                let k = (cz + j / 16) * SIZE + cx + j % 16;
                (s.rgb[k], s.height[k], s.biome[k]) = (rgb, h, b);
            }
        }
        Ok(Some(s))
    }

    /// Shade into RGBA, 1 pixel per block. `activity` holds player seconds per
    /// chunk and is only looked at by that style.
    pub fn shade(&self, style: Style, activity: Option<&[u32]>) -> Vec<u8> {
        let mut px = vec![0u8; SIZE * SIZE * 4];
        for z in 0..SIZE {
            for x in 0..SIZE {
                let i = z * SIZE + x;
                let h = self.height[i];
                if h == NONE {
                    continue;
                }
                let near = |dx: usize, dz: usize| {
                    let j = z.saturating_sub(dz) * SIZE + x.saturating_sub(dx);
                    if self.height[j] == NONE {
                        0.0
                    } else {
                        (h - self.height[j]) as f32
                    }
                };
                let slope = near(0, 1) + near(1, 0) * 0.6;
                let light = 1.0 + (slope * 0.075).clamp(-0.32, 0.26);
                let c = match style {
                    Style::Surface => self.rgb[i].map(|v| v as f32 * light),
                    Style::Height => {
                        let line = [(0, 1), (1, 0)].iter().any(|&(dx, dz)| {
                            let j = z.saturating_sub(dz) * SIZE + x.saturating_sub(dx);
                            self.height[j] != NONE
                                && self.height[j].div_euclid(16) != h.div_euclid(16)
                        });
                        relief(h).map(|v| v * (0.7 + 0.3 * light) * if line { 0.72 } else { 1.0 })
                    }
                    Style::Biome => {
                        let c = biome_color(&self.biomes[self.biome[i] as usize]);
                        let edge = [(0, 1), (1, 0)].iter().any(|&(dx, dz)| {
                            self.biome[z.saturating_sub(dz) * SIZE + x.saturating_sub(dx)]
                                != self.biome[i]
                        });
                        c.map(|v| v * light * if edge { 0.7 } else { 1.0 })
                    }
                    Style::Activity => {
                        // The land in grey, so that only the time spent has colour.
                        let [r, g, b] = self.rgb[i].map(|v| v as f32);
                        let grey = (0.3 * r + 0.55 * g + 0.15 * b) * light * 0.42 + 14.0;
                        let secs = activity.map_or(0, |a| a[(z >> 4) * 32 + (x >> 4)]);
                        match heat(secs) {
                            Some((c, a)) => c.map(|v| grey * (1.0 - a) + v * a * (0.82 + 0.18 * light)),
                            None => [grey; 3],
                        }
                    }
                };
                for k in 0..3 {
                    px[i * 4 + k] = c[k].clamp(0.0, 255.0) as u8;
                }
                px[i * 4 + 3] = 255;
            }
        }
        px
    }

    pub fn save(&self, path: &Path, stamp: u64) {
        use std::io::Write;
        let meta = serde_json::to_vec(&(&self.biomes, &self.structures)).unwrap();
        let mut raw = Vec::with_capacity(SIZE * SIZE * 7 + meta.len() + 64);
        raw.extend((meta.len() as u32).to_le_bytes());
        raw.extend(&meta);
        raw.extend(self.rgb.iter().flatten());
        raw.extend(self.height.iter().flat_map(|h| h.to_le_bytes()));
        raw.extend(self.biome.iter().flat_map(|h| h.to_le_bytes()));
        let mut out = Vec::new();
        out.extend(FORMAT.to_le_bytes());
        out.extend(stamp.to_le_bytes());
        let mut z = flate2::write::ZlibEncoder::new(out, flate2::Compression::fast());
        let Ok(out) = z.write_all(&raw).and_then(|_| z.finish()) else {
            return;
        };
        if let Some(d) = path.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        // Write aside and rename, so a crash never leaves half a file behind.
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        if std::fs::write(&tmp, out).is_ok() {
            let _ = std::fs::rename(tmp, path);
        }
    }

    pub fn load(path: &Path, stamp: u64) -> Option<Self> {
        use std::io::Read;
        let f = std::fs::read(path).ok()?;
        if f.get(..4)? != FORMAT.to_le_bytes() || f.get(4..12)? != stamp.to_le_bytes() {
            return None;
        }
        let mut raw = Vec::new();
        flate2::read::ZlibDecoder::new(&f[12..])
            .read_to_end(&mut raw)
            .ok()?;
        let n = u32::from_le_bytes(raw.get(..4)?.try_into().ok()?) as usize;
        let (biomes, structures): (Vec<String>, Vec<Structure>) =
            serde_json::from_slice(raw.get(4..4 + n)?).ok()?;
        let body = raw.get(4 + n..)?;
        const N: usize = SIZE * SIZE;
        if body.len() != N * 7 {
            return None;
        }
        let u16s = |b: &[u8]| {
            b.chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect::<Vec<_>>()
        };
        let biome = u16s(&body[N * 5..]);
        if biome.iter().any(|&b| b as usize >= biomes.len()) {
            return None;
        }
        Some(Self {
            rgb: body[..N * 3]
                .chunks_exact(3)
                .map(|c| [c[0], c[1], c[2]])
                .collect(),
            height: u16s(&body[N * 3..N * 5])
                .into_iter()
                .map(|v| v as i16)
                .collect(),
            biome,
            biomes,
            structures,
            inhabited: None,
        })
    }
}

/// Seconds at which the activity colours begin and end.
pub const HEAT_RANGE: [f32; 2] = [120.0, 360_000.0];

/// Colour and strength for a number of player seconds: purple for minutes,
/// through red and orange to pale yellow for a hundred hours.
pub fn heat(secs: u32) -> Option<([f32; 3], f32)> {
    const STOPS: [(f32, [f32; 3]); 5] = [
        (0.0, [58.0, 28.0, 120.0]),
        (0.3, [158.0, 38.0, 128.0]),
        (0.6, [236.0, 88.0, 52.0]),
        (0.85, [252.0, 184.0, 52.0]),
        (1.0, [255.0, 250.0, 206.0]),
    ];
    let secs = secs as f32;
    if secs < HEAT_RANGE[0] {
        return None;
    }
    let t = ((secs / HEAT_RANGE[0]).ln() / (HEAT_RANGE[1] / HEAT_RANGE[0]).ln()).min(1.0);
    let w = STOPS.windows(2).find(|w| t <= w[1].0).unwrap_or(&STOPS[3..]);
    let k = (t - w[0].0) / (w[1].0 - w[0].0);
    Some((
        std::array::from_fn(|i| w[0].1[i] + (w[1].1[i] - w[0].1[i]) * k),
        0.42 + 0.5 * t,
    ))
}

/// Player seconds for the 1024 chunks of a region, read without decoding blocks.
pub fn read_activity(dir: &Store, rx: i32, rz: i32) -> Option<Vec<u32>> {
    let file = RegionFile::open(dir, rx, rz).ok()??;
    Some(
        (0..1024usize)
            .into_par_iter()
            .map(|i| {
                let raw = file.chunk(i % 32, i / 32).ok().flatten();
                raw.and_then(|r| crate::chunk::inhabited_only(&r)).unwrap_or(0)
            })
            .collect(),
    )
}

pub fn save_activity(path: &Path, stamp: u64, secs: &[u32]) {
    let mut out = Vec::with_capacity(8 + secs.len() * 4);
    out.extend(stamp.to_le_bytes());
    out.extend(secs.iter().flat_map(|v| v.to_le_bytes()));
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    if std::fs::write(&tmp, out).is_ok() {
        let _ = std::fs::rename(tmp, path);
    }
}

pub fn load_activity(path: &Path, stamp: u64) -> Option<Vec<u32>> {
    let f = std::fs::read(path).ok()?;
    if f.len() != 8 + 4096 || f[..8] != stamp.to_le_bytes() {
        return None;
    }
    Some(
        f[8..]
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect(),
    )
}

/// One spot where players stayed: a group of chunks around a peak.
#[derive(serde::Serialize, Clone, Debug, PartialEq)]
pub struct Place {
    /// min x, min z, max x, max z in blocks; inclusive.
    pub bounds: [i32; 4],
    /// Player hours at the busiest chunk.
    pub hours: f32,
}

/// Finds the busiest spots in a map of player seconds per chunk. Time is
/// counted for every chunk near a player, so each stay is a wide hill; a place
/// is the top of one.
pub fn places(secs: &rustc_hash::FxHashMap<(i32, i32), u32>, most: usize) -> Vec<Place> {
    const LEAST: u32 = 1800;
    let mut order: Vec<(&(i32, i32), &u32)> = secs.iter().filter(|c| *c.1 >= LEAST).collect();
    order.sort_unstable_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    let mut taken: rustc_hash::FxHashSet<(i32, i32)> = Default::default();
    let mut out = Vec::new();
    for (&peak, &top) in order {
        if out.len() >= most {
            break;
        }
        if taken.contains(&peak) {
            continue;
        }
        // Everything joined to the peak that is at least two thirds as busy.
        let floor = (top as f32 * 0.66) as u32;
        let (mut stack, mut core) = (vec![peak], vec![peak]);
        let mut seen: rustc_hash::FxHashSet<(i32, i32)> = [peak].into_iter().collect();
        while let Some((x, z)) = stack.pop() {
            for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                let q = (x + dx, z + dz);
                if core.len() < 600
                    && secs.get(&q).is_some_and(|&v| v >= floor)
                    && seen.insert(q)
                {
                    stack.push(q);
                    core.push(q);
                }
            }
        }
        if core.iter().any(|c| taken.contains(c)) {
            // The shoulder of a busier place that is already listed.
            taken.extend(core);
            continue;
        }
        let (x0, x1) = (core.iter().map(|c| c.0).min().unwrap(), core.iter().map(|c| c.0).max().unwrap());
        let (z0, z1) = (core.iter().map(|c| c.1).min().unwrap(), core.iter().map(|c| c.1).max().unwrap());
        // Nothing else within the reach of one player counts as a place of its own.
        for z in z0 - 6..=z1 + 6 {
            for x in x0 - 6..=x1 + 6 {
                taken.insert((x, z));
            }
        }
        out.push(Place {
            bounds: [x0 * 16, z0 * 16, x1 * 16 + 15, z1 * 16 + 15],
            hours: top as f32 / 3600.0,
        });
    }
    out
}

/// Elevation tints in the manner of a printed relief map.
fn relief(h: i16) -> [f32; 3] {
    const STOPS: [(f32, [f32; 3]); 9] = [
        (-64.0, [28.0, 34.0, 58.0]),
        (20.0, [46.0, 78.0, 122.0]),
        (61.0, [122.0, 168.0, 190.0]),
        (63.0, [112.0, 148.0, 104.0]),
        (80.0, [158.0, 178.0, 116.0]),
        (105.0, [206.0, 194.0, 138.0]),
        (140.0, [184.0, 142.0, 98.0]),
        (190.0, [142.0, 112.0, 98.0]),
        (256.0, [240.0, 240.0, 242.0]),
    ];
    let h = h as f32;
    for w in STOPS.windows(2) {
        if h <= w[1].0 {
            let t = ((h - w[0].0) / (w[1].0 - w[0].0)).clamp(0.0, 1.0);
            return std::array::from_fn(|i| w[0].1[i] + (w[1].1[i] - w[0].1[i]) * t);
        }
    }
    STOPS[8].1
}

pub fn biome_color(name: &str) -> [f32; 3] {
    let n = name.rsplit(':').next().unwrap_or(name);
    let known: &[(&str, [u8; 3])] = &[
        ("deep", [38, 58, 104]),
        ("frozen_ocean", [134, 158, 196]),
        ("frozen_river", [150, 176, 206]),
        ("warm_ocean", [58, 136, 168]),
        ("ocean", [52, 84, 138]),
        ("river", [74, 116, 170]),
        ("beach", [222, 206, 152]),
        ("shore", [156, 154, 148]),
        ("desert", [214, 188, 118]),
        ("badlands", [196, 112, 62]),
        ("savanna", [178, 170, 88]),
        ("cherry", [226, 168, 190]),
        ("mangrove", [84, 112, 70]),
        ("swamp", [92, 104, 70]),
        ("bamboo", [124, 158, 62]),
        ("jungle", [66, 132, 46]),
        ("dark_forest", [58, 82, 46]),
        ("pale", [150, 156, 146]),
        ("birch", [140, 170, 104]),
        ("snowy", [226, 232, 236]),
        ("ice", [184, 208, 230]),
        ("frozen", [204, 218, 232]),
        ("taiga", [76, 112, 92]),
        ("flower", [172, 178, 92]),
        ("forest", [86, 132, 66]),
        ("meadow", [128, 182, 110]),
        ("grove", [168, 190, 186]),
        ("sunflower", [188, 190, 84]),
        ("plains", [146, 182, 96]),
        ("mushroom", [140, 112, 130]),
        ("peaks", [196, 196, 200]),
        ("windswept", [136, 144, 128]),
        ("lush", [112, 150, 62]),
        ("dripstone", [134, 106, 88]),
        ("sulfur", [196, 186, 84]),
        ("crimson", [148, 40, 44]),
        ("warped", [40, 128, 120]),
        ("basalt", [86, 84, 92]),
        ("soul", [96, 78, 64]),
        ("nether", [130, 56, 50]),
        ("end", [206, 204, 150]),
    ];
    if let Some((_, c)) = known.iter().find(|(k, _)| n.contains(k)) {
        return c.map(|v| v as f32);
    }
    let h = n
        .bytes()
        .fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
    [
        90.0 + (h & 127) as f32,
        90.0 + (h >> 7 & 127) as f32,
        90.0 + (h >> 14 & 127) as f32,
    ]
}

/// Shrink an RGBA square by an integer factor, ignoring empty pixels.
pub fn shrink(px: &[u8], size: usize, f: usize) -> Vec<u8> {
    let n = size / f;
    let mut out = vec![0u8; n * n * 4];
    for y in 0..n {
        for x in 0..n {
            let (mut s, mut c) = ([0u32; 3], 0u32);
            for j in 0..f {
                for i in 0..f {
                    let k = ((y * f + j) * size + x * f + i) * 4;
                    if px[k + 3] > 0 {
                        (0..3).for_each(|t| s[t] += px[k + t] as u32);
                        c += 1;
                    }
                }
            }
            if c > 0 {
                let k = (y * n + x) * 4;
                (0..3).for_each(|t| out[k + t] = (s[t] / c) as u8);
                out[k + 3] = (c * 255 / (f * f) as u32) as u8;
            }
        }
    }
    out
}

// ------------------------------------------------------------- close-up tiles

pub const DETAIL_BLOCKS: i32 = 32;
const PX: usize = 16;

struct Flat {
    o: V3,
    /// Maps block (x, z) to barycentric-like coordinates along the quad's edges.
    inv: [f32; 4],
    uv: [[f32; 2]; 4],
}

fn flatten(q: &Quad) -> Option<Flat> {
    let (e, f) = (sub(q.p[3], q.p[0]), sub(q.p[1], q.p[0]));
    let det = e[0] * f[2] - e[2] * f[0];
    (det.abs() > 1e-6).then(|| Flat {
        o: q.p[0],
        inv: [f[2] / det, -f[0] / det, -e[2] / det, e[0] / det],
        uv: q.uv,
    })
}

/// Blocks drawn with their real textures, seen from straight above.
pub fn detail_tile(
    reg: &Registry,
    tx: i32,
    tz: i32,
    ceil: i32,
    chunk: &dyn Fn(i32, i32) -> Option<Arc<Chunk>>,
) -> Vec<u8> {
    let n = DETAIL_BLOCKS as usize;
    let w = n * PX;
    let (x0, z0) = (tx * DETAIL_BLOCKS, tz * DETAIL_BLOCKS);
    let mut chunks: Vec<((i32, i32), Arc<Chunk>)> = Vec::new();
    for cz in (z0 - 1) >> 4..=(z0 + DETAIL_BLOCKS - 1) >> 4 {
        for cx in (x0 - 1) >> 4..=(x0 + DETAIL_BLOCKS - 1) >> 4 {
            chunks.extend(chunk(cx, cz).map(|c| ((cx, cz), c)));
        }
    }
    let states = reg.snapshot();
    let biomes = reg.biomes.snapshot();
    let find = |x: i32, z: i32| {
        chunks
            .iter()
            .find(|c| c.0 == (x >> 4, z >> 4))
            .map(|c| &c.1)
    };
    let col = |x: i32, z: i32| {
        look_down(
            reg,
            &states,
            &biomes,
            find(x, z)?,
            (x & 15) as usize,
            (z & 15) as usize,
            ceil,
        )
    };
    let mut heights = vec![None; (n + 1) * (n + 1)];
    for (i, h) in heights.iter_mut().enumerate() {
        let (x, z) = (x0 - 1 + (i % (n + 1)) as i32, z0 - 1 + (i / (n + 1)) as i32);
        *h = col(x, z).map(|c| c.height);
    }
    let mut px = vec![0u8; w * w * 4];
    for bz in 0..n {
        for bx in 0..n {
            let (x, z) = (x0 + bx as i32, z0 + bz as i32);
            let Some(h) = heights[(bz + 1) * (n + 1) + bx + 1] else {
                continue;
            };
            let c = find(x, z).unwrap();
            let (lx, lz) = ((x & 15) as usize, (z & 15) as usize);
            // Collect the visible stack, topmost first, then paint bottom-up.
            let mut stack = Vec::new();
            let mut y = h + 3;
            let mut water = 0;
            while y > h - 24 {
                let id = c.get(lx, y, lz);
                let b = reg.baked(&states[id as usize]);
                if id != AIR && y <= ceil {
                    if b.fluid.is_some_and(|f| f.kind == FluidKind::Water) {
                        water += 1;
                    }
                    stack.push((y, id));
                    if b.solid_cube || b.category == Category::Lava {
                        break;
                    }
                }
                y -= 1;
            }
            let near = |dx: usize, dz: usize| {
                heights[(bz + 1 - dz) * (n + 1) + bx + 1 - dx].map_or(0.0, |o| (h - o) as f32)
            };
            let light = 1.0 + ((near(0, 1) + near(1, 0) * 0.6) * 0.075).clamp(-0.32, 0.26);
            let bio = &biomes[c.biome(lx, h, lz) as usize];
            let mut cell = [[0.0f32; 4]; PX * PX];
            let mut water_left = water;
            for &(_, id) in stack.iter().rev() {
                let b = reg.baked(&states[id as usize]);
                let mut quads: Vec<&Quad> =
                    b.parts.iter().flat_map(|p| p.choices[0].1.iter()).collect();
                let ups = quads.iter().any(|q| q.dir == 1 && flatten(q).is_some());
                quads.retain(|q| !ups || q.dir == 1);
                quads.sort_by(|a, b| a.p[0][1].total_cmp(&b.p[0][1]));
                if !ups {
                    quads.truncate(1); // plants: their texture laid flat reads best
                }
                for q in quads {
                    let t = reg.assets.tex(q.tex);
                    let flat = if ups { flatten(q) } else { None };
                    let over = q.overlay.map(|o| (reg.assets.tex(o.0), bio.tint(o.1)));
                    let tint = bio.tint(q.tint);
                    for (i, out) in cell.iter_mut().enumerate() {
                        let (fx, fz) = (
                            ((i % PX) as f32 + 0.5) / 16.0,
                            ((i / PX) as f32 + 0.5) / 16.0,
                        );
                        let [u, v] = match &flat {
                            Some(f) => {
                                let (dx, dz) = (fx - f.o[0], fz - f.o[2]);
                                let s = dx * f.inv[0] + dz * f.inv[1];
                                let r = dx * f.inv[2] + dz * f.inv[3];
                                if !(0.0..=1.0).contains(&s) || !(0.0..=1.0).contains(&r) {
                                    continue;
                                }
                                std::array::from_fn(|k| {
                                    f.uv[0][k]
                                        + (f.uv[3][k] - f.uv[0][k]) * s
                                        + (f.uv[1][k] - f.uv[0][k]) * r
                                })
                            }
                            None if ups => continue,
                            None => [fx, fz],
                        };
                        let mut put = |p: [u8; 4], tint: [u8; 3]| {
                            let a = p[3] as f32 / 255.0;
                            for k in 0..3 {
                                let c = p[k] as f32 * tint[k] as f32 / 255.0;
                                out[k] = out[k] * (1.0 - a) + c * a;
                            }
                            out[3] = out[3].max(a);
                        };
                        put(t.sample(u, v), tint);
                        if let Some((o, tint)) = &over {
                            put(o.sample(u, v), *tint);
                        }
                    }
                }
                if let Some(f) = b.fluid {
                    water_left -= (f.kind == FluidKind::Water) as i32;
                    let t = reg.assets.tex(reg.fluid_texture(f.kind, false));
                    let top = f.kind == FluidKind::Lava || water_left == 0;
                    let tint = if f.kind == FluidKind::Water {
                        bio.water
                    } else {
                        [255; 3]
                    };
                    for (i, out) in cell.iter_mut().enumerate() {
                        let p = t.sample(
                            ((i % PX) as f32 + 0.5) / 16.0,
                            ((i / PX) as f32 + 0.5) / 16.0,
                        );
                        let a = if f.kind == FluidKind::Lava {
                            1.0
                        } else if top {
                            0.55
                        } else {
                            0.12
                        };
                        for k in 0..3 {
                            let c = if top { p[k] as f32 } else { 150.0 } * tint[k] as f32 / 255.0;
                            out[k] = out[k] * (1.0 - a) + c * a;
                        }
                        out[3] = 1.0;
                    }
                }
            }
            for (i, p) in cell.iter().enumerate() {
                let k = ((bz * PX + i / PX) * w + bx * PX + i % PX) * 4;
                for c in 0..3 {
                    px[k + c] = (p[c] * light).clamp(0.0, 255.0) as u8;
                }
                px[k + 3] = (p[3] * 255.0) as u8;
            }
        }
    }
    encode_png(w as u32, w as u32, &px)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surfaces_survive_the_cache() {
        let n = SIZE * SIZE;
        let mut s = Surface {
            rgb: vec![[1, 2, 3]; n],
            height: vec![-60; n],
            biome: vec![0; n],
            biomes: vec!["minecraft:plains".into()],
            structures: vec![Structure {
                id: "village".into(),
                bounds: [1, 2, 3, 4, 5, 6],
            }],
            inhabited: None,
        };
        s.height[7] = NONE;
        let p = std::env::temp_dir().join(format!("quarry-test-{}.srf", std::process::id()));
        s.save(&p, 42);
        assert!(
            Surface::load(&p, 41).is_none(),
            "a changed region must not reuse the cache"
        );
        let r = Surface::load(&p, 42).unwrap();
        std::fs::remove_file(&p).unwrap();
        assert_eq!((r.rgb[5], r.height[0], r.height[7]), ([1, 2, 3], -60, NONE));
        assert_eq!(r.structures, s.structures);
    }

    #[test]
    fn busy_spots_become_places() {
        let mut secs = rustc_hash::FxHashMap::default();
        // Two stays far apart, each a hill of chunks around its middle.
        for (cx, cz, top) in [(0, 0, 90_000u32), (100, -40, 20_000)] {
            for dz in -8i32..=8 {
                for dx in -8i32..=8 {
                    let far = (dx * dx + dz * dz) as f32;
                    if far <= 64.0 {
                        secs.insert((cx + dx, cz + dz), (top as f32 * (1.0 - far / 90.0)) as u32);
                    }
                }
            }
        }
        secs.insert((300, 300), 600); // someone passing through
        let found = places(&secs, 10);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].hours, 25.0);
        let b = found[0].bounds;
        assert!(b[0] < 0 && b[2] > 15 && b[2] - b[0] < 16 * 12, "{b:?}");
        assert!(found[1].bounds[0] > 1400);
    }

    #[test]
    fn heat_starts_after_two_minutes() {
        assert!(heat(60).is_none());
        let (cold, a) = heat(130).unwrap();
        let (hot, b) = heat(400_000).unwrap();
        assert!(cold[2] > cold[0] && hot[0] > 250.0 && b > a);
    }
}
