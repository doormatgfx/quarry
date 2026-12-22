//! The top-down map: one 512×512 raster per region, cached on disk, then shaded
//! into tiles in whichever style is asked for.

use crate::assets::encode_png;
use crate::biome::Biome;
use crate::blocks::{AIR, Category, FluidKind, Registry, Shade, State, StateId};
use crate::chunk::{Chunk, Structure};
use crate::model::{Quad, Tint, V3, sub};
use crate::region::RegionFile;
use crate::store::Store;
use anyhow::Result;
use rayon::prelude::*;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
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
    /// Known only right after rendering; the cache keeps it in a file of its own.
    pub activity: Option<Activity>,
}

/// What players left behind in the 1024 chunks of a region.
#[derive(Clone, Debug, PartialEq)]
pub struct Activity {
    /// Seconds they spent near each chunk.
    pub secs: Vec<u32>,
    /// Chests, barrels and shulker boxes of theirs.
    pub chests: Vec<u32>,
}

pub struct Column {
    pub rgb: [f32; 3],
    pub height: i32,
    pub block: usize,
}

/// A look straight down: what was seen so far, and how much still shows through.
struct View {
    rgb: [f32; 3],
    left: f32,
    height: Option<i32>,
    block: usize,
    /// Blocks of water passed.
    depth: i32,
    biome: Option<usize>,
}

impl View {
    fn new() -> Self {
        Self { rgb: [0.0; 3], left: 1.0, height: None, block: 0, depth: 0, biome: None }
    }

    /// Passes a block on the way down. `false` once nothing below it can be seen.
    fn pass(&mut self, reg: &Registry, s: &State, (y, id): (i32, StateId), biomes: &[Biome], biome: impl Fn() -> u16) -> bool {
        let b = reg.baked(s);
        let bio = *self.biome.get_or_insert_with(|| biome() as usize);
        if b.fluid.is_some_and(|f| f.kind == FluidKind::Water) {
            if self.depth == 0 && self.height.is_none() {
                (self.height, self.block) = (Some(y), id as usize);
            }
            self.depth += 1;
            return self.depth <= 24;
        }
        let Shade { rgb, tint, cover } = match b.category {
            Category::Lava => Shade { rgb: [212.0, 96.0, 22.0], tint: Tint::None, cover: 1.0 },
            _ => reg.look(s).top,
        };
        if cover > 0.0 {
            if self.height.is_none() && cover > 0.4 {
                (self.height, self.block) = (Some(y), id as usize);
            }
            let t = biomes.get(bio).map_or([255; 3], |b| b.tint(tint));
            let a = if cover > 0.85 { 1.0 } else { cover };
            for i in 0..3 {
                self.rgb[i] += self.left * a * rgb[i] * t[i] as f32 / 255.0;
            }
            self.left *= 1.0 - a;
        }
        self.left >= 0.06
    }

    fn done(self, biomes: &[Biome]) -> Option<Column> {
        let (height, mut rgb) = (self.height?, self.rgb);
        if self.left < 1.0 {
            rgb = rgb.map(|v| v / (1.0 - self.left));
        }
        if self.depth > 0 {
            let w = self
                .biome
                .and_then(|b| biomes.get(b))
                .map_or([63, 118, 228], |b| b.water);
            let k = 1.0 - 0.52 * (-(self.depth as f32) * 0.14).exp();
            let deep = 1.0 - (self.depth as f32 / 24.0).min(1.0) * 0.35;
            for i in 0..3 {
                rgb[i] = rgb[i] * (1.0 - k) + w[i] as f32 * 0.78 * deep * k;
            }
        }
        Some(Column { rgb, height, block: self.block })
    }
}

/// Looks down all 256 columns of a chunk, from `ceil` or the sky, and blends
/// what is seen. By z, then x; `None` where there is nothing.
pub fn look_down(
    reg: &Registry,
    states: &[Arc<State>],
    biomes: &[Biome],
    c: &Chunk,
    ceil: i32,
) -> Vec<Option<Column>> {
    let mut views: Vec<View> = (0..256).map(|_| View::new()).collect();
    let (bottom, top) = c.range().unwrap_or((0, -1));
    let top = top.min(ceil);
    // From inside rock, the view drops into the first open space below.
    let mut inside = [ceil != SKY; 256];
    let mut looking: Vec<usize> = (0..256).collect();
    for sy in (bottom >> 4..=top >> 4).rev() {
        let Some(s) = c.section(sy).filter(|s| !s.is_air()) else {
            inside = [false; 256];
            continue;
        };
        let blocks = s.unpack();
        let filled = blocks.filled();
        looking.retain(|&i| {
            let at = |y: i32| blocks.at((y as usize) << 8 | i);
            // Heights within the section from here on.
            let mut y = (top - sy * 16).min(15);
            while inside[i] && y >= 0 {
                inside[i] = reg.baked(&states[at(y) as usize]).solid_cube;
                y -= inside[i] as i32;
            }
            let mut rest = filled[i] & ((1u32 << (y + 1)) - 1) as u16;
            while let Some(y) = rest.checked_ilog2() {
                rest ^= 1 << y;
                let (id, y) = (at(y as i32), sy * 16 + y as i32);
                if !views[i].pass(reg, &states[id as usize], (y, id), biomes, || c.biome(i & 15, y, i >> 4)) {
                    return false;
                }
            }
            true
        });
        if looking.is_empty() {
            break;
        }
    }
    views.into_iter().map(|v| v.done(biomes)).collect()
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
        // Each chunk is let go as soon as it has been looked at: a region full of
        // them takes a lot of memory, and the map asks for several at once.
        let chunks: Vec<_> = (0..1024usize)
            .into_par_iter()
            .filter_map(|i| {
                let chunk = file.with_chunk(i % 32, i / 32, |raw| Chunk::parse(reg, raw).ok()?);
                let c = chunk.ok()???;
                let seen = look_down(reg, &reg.snapshot(), &reg.biomes.snapshot(), &c, ceil);
                let pixel = |(j, col): (usize, Option<Column>)| {
                    let col = col?;
                    let rgb = col.rgb.map(|v| v.clamp(0.0, 255.0) as u8);
                    Some((rgb, col.height as i16, c.biome(j & 15, col.height, j >> 4)))
                };
                let pixels: Vec<_> = seen.into_iter().enumerate().map(pixel).collect();
                Some((i, pixels, c.structures, c.inhabited, c.chests.len()))
            })
            .collect();
        if chunks.is_empty() {
            return Ok(None);
        }
        let mut s = Surface {
            rgb: vec![[0; 3]; SIZE * SIZE],
            height: vec![NONE; SIZE * SIZE],
            biome: vec![0; SIZE * SIZE],
            biomes: reg.biomes.snapshot().iter().map(|b| b.name.clone()).collect(),
            structures: vec![],
            activity: None,
        };
        let mut activity = Activity { secs: vec![0; 1024], chests: vec![0; 1024] };
        for (i, pixels, structures, inhabited, chests) in chunks {
            for (j, p) in pixels.into_iter().enumerate() {
                let Some(p) = p else { continue };
                let k = (i / 32 * 16 + j / 16) * SIZE + i % 32 * 16 + j % 16;
                (s.rgb[k], s.height[k], s.biome[k]) = p;
            }
            s.structures.extend(structures);
            (activity.secs[i], activity.chests[i]) = (inhabited, chests as u32);
        }
        s.activity = Some(activity);
        Ok(Some(s))
    }

    /// Shade into RGBA, 1 pixel per block. `activity` holds player seconds per
    /// chunk and is only looked at by that style.
    pub fn shade(&self, style: Style, activity: Option<&[u32]>) -> Vec<u8> {
        let mut px = vec![0u8; SIZE * SIZE * 4];
        let biomes: Vec<_> = match style {
            Style::Biome => self.biomes.iter().map(|b| biome_color(b)).collect(),
            _ => vec![],
        };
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
                        let c = biomes[self.biome[i] as usize];
                        let edge = [(0, 1), (1, 0)].iter().any(|&(dx, dz)| {
                            let j = z.saturating_sub(dz) * SIZE + x.saturating_sub(dx);
                            self.height[j] != NONE && self.biome[j] != self.biome[i]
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
        let meta = serde_json::to_vec(&(&self.biomes, &self.structures)).unwrap();
        let mut raw = Vec::with_capacity(SIZE * SIZE * 7 + meta.len() + 64);
        raw.extend((meta.len() as u32).to_le_bytes());
        raw.extend(&meta);
        raw.extend(self.rgb.iter().flatten());
        raw.extend(self.height.iter().flat_map(|h| h.to_le_bytes()));
        raw.extend(self.biome.iter().flat_map(|h| h.to_le_bytes()));
        let mut z = flate2::write::ZlibEncoder::new(head(stamp).to_vec(), flate2::Compression::fast());
        let Ok(mut out) = z.write_all(&raw).and_then(|_| z.finish()) else {
            return;
        };
        out.extend(tiny(&self.shade(Style::Surface, None)));
        out.extend(TINY_END);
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
        let f = std::fs::read(path).ok()?;
        if f.get(..12)? != head(stamp) {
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
            activity: None,
        })
    }
}

/// What a cache file begins with if this version wrote it for the region as it is now.
fn head(stamp: u64) -> [u8; 12] {
    let mut h = [0; 12];
    h[..4].copy_from_slice(&FORMAT.to_le_bytes());
    h[4..].copy_from_slice(&stamp.to_le_bytes());
    h
}

fn open_cached(path: &Path, stamp: u64, how: &OpenOptions) -> Option<File> {
    let (mut f, mut h) = (how.open(path).ok()?, [0; 12]);
    f.read_exact(&mut h).ok()?;
    (h == head(stamp)).then_some(f)
}

pub fn is_cached(path: &Path, stamp: u64) -> bool {
    open_cached(path, stamp, File::options().read(true)).is_some()
}

/// The structures in a cache file, without unpacking the map that follows them.
pub fn load_structures(path: &Path, stamp: u64) -> Option<Vec<Structure>> {
    let mut z = flate2::read::ZlibDecoder::new(open_cached(path, stamp, File::options().read(true))?);
    let mut n = [0; 4];
    z.read_exact(&mut n).ok()?;
    let mut meta = vec![0; (u32::from_le_bytes(n) as usize).min(1 << 26)];
    z.read_exact(&mut meta).ok()?;
    let (_, structures): (Vec<String>, _) = serde_json::from_slice(&meta).ok()?;
    Some(structures)
}

/// A shaded region at 32 and then at 16 pixels wide, for maps zoomed far out.
/// Cache files carry it for the surface style, behind everything else.
pub fn tiny(px: &[u8]) -> Vec<u8> {
    let small = shrink(px, SIZE, 4);
    [shrink(&small, 128, 4), shrink(&small, 128, 8)].concat()
}

const TINY: usize = (32 * 32 + 16 * 16) * 4;
const TINY_END: &[u8; 8] = b"tiny map";

pub fn load_tiny(path: &Path, stamp: u64) -> Option<Vec<u8>> {
    let mut f = open_cached(path, stamp, File::options().read(true))?;
    let mut end = vec![0; TINY + TINY_END.len()];
    f.seek(SeekFrom::End(-(end.len() as i64))).ok()?;
    f.read_exact(&mut end).ok()?;
    let whole = end.ends_with(TINY_END);
    end.truncate(TINY);
    whole.then_some(end)
}

/// Adds the tiny version to a cache file from before there was one.
pub fn add_tiny(path: &Path, stamp: u64, tiny: &[u8]) {
    if let Some(mut f) = open_cached(path, stamp, File::options().read(true).append(true)) {
        let _ = f.write_all(&[tiny, TINY_END].concat());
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

/// Reads a region's activity without decoding blocks.
pub fn read_activity(dir: &Store, rx: i32, rz: i32) -> Option<Activity> {
    let file = RegionFile::open(dir, rx, rz).ok()??;
    let (secs, chests) = (0..1024usize)
        .into_par_iter()
        .map(|i| {
            let read = file.with_chunk(i % 32, i / 32, crate::chunk::activity_only);
            read.ok().flatten().flatten().unwrap_or((0, 0))
        })
        .unzip();
    Some(Activity { secs, chests })
}

pub fn save_activity(path: &Path, stamp: u64, a: &Activity) {
    let mut out = Vec::with_capacity(8 + 8192);
    out.extend(stamp.to_le_bytes());
    out.extend(a.secs.iter().chain(&a.chests).flat_map(|v| v.to_le_bytes()));
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    if std::fs::write(&tmp, out).is_ok() {
        let _ = std::fs::rename(tmp, path);
    }
}

pub fn load_activity(path: &Path, stamp: u64) -> Option<Activity> {
    let f = std::fs::read(path).ok()?;
    if f.len() != 8 + 8192 || f[..8] != stamp.to_le_bytes() {
        return None;
    }
    let mut secs: Vec<u32> = f[8..]
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    let chests = secs.split_off(1024);
    Some(Activity { secs, chests })
}

type Chunks<T> = rustc_hash::FxHashMap<(i32, i32), T>;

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
pub fn places(secs: &Chunks<u32>, least: u32, most: usize) -> Vec<Place> {
    let mut order: Vec<(&(i32, i32), &u32)> = secs.iter().filter(|c| *c.1 >= least).collect();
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

/// A place away from where most of the playing happened.
#[derive(serde::Serialize, Clone, Debug, PartialEq)]
pub struct Spot {
    /// min x, min z, max x, max z in blocks; inclusive.
    pub bounds: [i32; 4],
    /// The heart of it: the chunk with the most chests, or else the busiest one.
    pub at: [i32; 2],
    pub hours: f32,
    pub chests: u32,
    /// Nobody walked here: untouched land lies all around it.
    pub apart: bool,
}

/// Looks for places far from the main area, whose middle is returned as well.
///
/// Whoever walks or flies leaves a trail of visited chunks. Visited land with
/// nothing visited around it was reached in another way, such as a teleport.
pub fn spots(secs: &Chunks<u32>, chests: &Chunks<u32>) -> (Vec<Spot>, [i32; 2]) {
    /// Cells of 8 chunks a side belong together up to this many cells apart.
    const REACH: i32 = 4;
    /// How far from the middle of the main area a place in it has to be.
    const FAR: i64 = 4000;
    let mut cells: Chunks<Vec<(i32, i32)>> = Default::default();
    for (&c, &v) in secs {
        // A few seconds are enough: some of these were only ever peeked at.
        if v >= 5 {
            cells.entry((c.0 >> 3, c.1 >> 3)).or_default().push(c);
        }
    }
    let mut keys: Vec<_> = cells.keys().copied().collect();
    keys.sort_unstable();
    let mut seen: rustc_hash::FxHashSet<(i32, i32)> = Default::default();
    let mut lands: Vec<Vec<(i32, i32)>> = vec![];
    for k in keys {
        if !seen.insert(k) {
            continue;
        }
        let (mut stack, mut land) = (vec![k], vec![]);
        while let Some((x, z)) = stack.pop() {
            land.extend(&cells[&(x, z)]);
            for dz in -REACH..=REACH {
                for dx in -REACH..=REACH {
                    let q = (x + dx, z + dz);
                    if cells.contains_key(&q) && seen.insert(q) {
                        stack.push(q);
                    }
                }
            }
        }
        lands.push(land);
    }
    lands.sort_by_key(|l| std::cmp::Reverse(l.len()));
    let mut home = [0, 0];
    let mut out: Vec<Spot> = vec![];
    for (i, land) in lands.iter().enumerate() {
        let apart = i > 0;
        let busiest = *land.iter().max_by_key(|c| (secs[c], **c)).unwrap();
        if !apart {
            home = [busiest.0 * 16 + 8, busiest.1 * 16 + 8];
        }
        let mine: Chunks<u32> = land.iter().map(|c| (*c, secs[c])).collect();
        // Short stays count too where nobody comes by chance.
        let mut found = match apart {
            true => places(&mine, secs[&busiest].min(60), 8),
            false => places(&mine, 1800, 300),
        };
        let near = |b: &[i32; 4], c: (i32, i32), reach: i32| {
            (b[0] >> 4) - reach <= c.0
                && c.0 <= (b[2] >> 4) + reach
                && (b[1] >> 4) - reach <= c.1
                && c.1 <= (b[3] >> 4) + reach
        };
        // Chests give away a base that was built in little time.
        let mut stocked: Vec<_> = land.iter().filter_map(|c| Some((*chests.get(c)?, *c))).collect();
        stocked.sort_unstable_by(|a, b| b.cmp(a));
        for &(n, c) in stocked.iter().filter(|s| s.0 >= 3) {
            if n > 0 && !found.iter().any(|p| near(&p.bounds, c, 8)) {
                found.push(Place {
                    bounds: [(c.0 - 3) * 16, (c.1 - 3) * 16, (c.0 + 3) * 16 + 15, (c.1 + 3) * 16 + 15],
                    hours: secs[&c] as f32 / 3600.0,
                });
            }
        }
        for p in found {
            let b = p.bounds;
            let here = || stocked.iter().filter(|s| near(&b, s.1, 4));
            let heart = match here().next() {
                Some(s) => [s.1.0 * 16 + 8, s.1.1 * 16 + 8],
                None => [(b[0] + b[2] + 1) / 2, (b[1] + b[3] + 1) / 2],
            };
            let away = (0..2).map(|i| (heart[i] as i64 - home[i] as i64).abs()).max().unwrap();
            if apart || away >= FAR {
                out.push(Spot { bounds: b, at: heart, hours: p.hours, chests: here().map(|s| s.0).sum(), apart });
            }
        }
    }
    (out, home)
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
    let mut chunks = Vec::new();
    for cz in (z0 - 1) >> 4..=(z0 + DETAIL_BLOCKS - 1) >> 4 {
        for cx in (x0 - 1) >> 4..=(x0 + DETAIL_BLOCKS - 1) >> 4 {
            if let Some(c) = chunk(cx, cz) {
                let seen = look_down(reg, &reg.snapshot(), &reg.biomes.snapshot(), &c, ceil);
                chunks.push(((cx, cz), c, seen));
            }
        }
    }
    let states = reg.snapshot();
    let biomes = reg.biomes.snapshot();
    let find = |x: i32, z: i32| chunks.iter().find(|c| c.0 == (x >> 4, z >> 4));
    let mut heights = vec![None; (n + 1) * (n + 1)];
    for (i, h) in heights.iter_mut().enumerate() {
        let (x, z) = (x0 - 1 + (i % (n + 1)) as i32, z0 - 1 + (i / (n + 1)) as i32);
        *h = find(x, z).and_then(|c| Some(c.2[((z & 15) << 4 | x & 15) as usize].as_ref()?.height));
    }
    let mut px = vec![0u8; w * w * 4];
    for bz in 0..n {
        for bx in 0..n {
            let (x, z) = (x0 + bx as i32, z0 + bz as i32);
            let Some(h) = heights[(bz + 1) * (n + 1) + bx + 1] else {
                continue;
            };
            let c = &find(x, z).unwrap().1;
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
            activity: None,
        };
        s.height[7] = NONE;
        let p = std::env::temp_dir().join(format!("quarry-test-{}.srf", std::process::id()));
        s.save(&p, 42);
        assert!(
            Surface::load(&p, 41).is_none(),
            "a changed region must not reuse the cache"
        );
        assert!(!is_cached(&p, 41) && load_tiny(&p, 41).is_none() && load_structures(&p, 41).is_none());
        let small = tiny(&s.shade(Style::Surface, None));
        assert_eq!(load_tiny(&p, 42), Some(small.clone()));
        assert_eq!(load_structures(&p, 42), Some(s.structures.clone()));
        // A file from before there was a tiny version gets it added.
        let whole = std::fs::read(&p).unwrap();
        std::fs::write(&p, &whole[..whole.len() - TINY - TINY_END.len()]).unwrap();
        assert!(is_cached(&p, 42) && load_tiny(&p, 42).is_none());
        add_tiny(&p, 41, &small);
        assert!(load_tiny(&p, 42).is_none(), "not for a region that has changed since");
        add_tiny(&p, 42, &small);
        assert_eq!(std::fs::read(&p).unwrap(), whole);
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
        let found = places(&secs, 1800, 10);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].hours, 25.0);
        let b = found[0].bounds;
        assert!(b[0] < 0 && b[2] > 15 && b[2] - b[0] < 16 * 12, "{b:?}");
        assert!(found[1].bounds[0] > 1400);
    }

    #[test]
    fn teleported_spots_stand_apart() {
        let (mut secs, mut chests) = (Chunks::default(), Chunks::default());
        let mut stay = |cx: i32, cz: i32, r: i32, top: u32| {
            for (dx, dz) in (-r..=r).flat_map(|z| (-r..=r).map(move |x| (x, z))) {
                secs.insert((cx + dx, cz + dz), top - (dx.abs() + dz.abs()) as u32);
            }
        };
        stay(0, 0, 40, 90_000);
        // A trail to a base that somebody walked to, and one with no way leading there.
        (0..100).for_each(|i| stay(40 + i * 5, 0, 1, 30));
        stay(545, 0, 6, 20_000);
        stay(60_000, -60_000, 5, 400);
        // Hardly a stop, but with chests a little way off from where they stood.
        stay(-9000, 0, 14, 45);
        chests.insert((-9000, 13), 6);
        chests.insert((3, 3), 50);
        let (found, home) = spots(&secs, &chests);
        assert_eq!(home, [8, 8]);
        let walked: Vec<_> = found.iter().filter(|s| !s.apart).collect();
        assert_eq!(walked.len(), 1, "{found:?}");
        assert!((walked[0].at[0] - 545 * 16).abs() < 40);
        let far = found.iter().find(|s| s.at[0] > 900_000).unwrap();
        assert!(far.apart && far.chests == 0);
        let base = found.iter().find(|s| s.chests == 6).unwrap();
        assert!(base.apart && base.at == [-9000 * 16 + 8, 13 * 16 + 8]);
    }

    #[test]
    fn activity_survives_the_cache() {
        let a = Activity { secs: (0..1024).collect(), chests: vec![7; 1024] };
        let p = std::env::temp_dir().join(format!("quarry-test-{}.act", std::process::id()));
        save_activity(&p, 9, &a);
        assert!(load_activity(&p, 8).is_none());
        let back = load_activity(&p, 9);
        std::fs::remove_file(&p).unwrap();
        assert_eq!(back, Some(a));
    }

    #[test]
    fn heat_starts_after_two_minutes() {
        assert!(heat(60).is_none());
        let (cold, a) = heat(130).unwrap();
        let (hot, b) = heat(400_000).unwrap();
        assert!(cold[2] > cold[0] && hot[0] > 250.0 && b > a);
    }
}
