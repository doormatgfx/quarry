//! One opened world: its block registry, map cache and exports.

use crate::assets::Assets;
use crate::blocks::Registry;
use crate::chunk::{Chunk, Structure};
use crate::export::{self, ExportOptions, Output};
use crate::creatures::Person;
use crate::mesh::{Extras, MeshOptions, Selection};
use crate::surface::{self, SIZE, SKY, Style, Surface};
use crate::world::{self, Dimension, PackChoice, Player, WorldInfo};
use crate::{area::Area, region};
use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use rustc_hash::{FxHashMap, FxHashSet, FxHasher};
use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

/// Dimension, region x and z, and the height to look down from.
type SurfaceKey = (usize, i32, i32, i32);
type Slot<T> = Arc<OnceLock<Option<Arc<T>>>>;
type Regions = Arc<FxHashSet<(i32, i32)>>;

/// A small map that forgets its oldest entries.
struct Recent<K, T> {
    map: FxHashMap<K, Slot<T>>,
    order: VecDeque<K>,
    cap: usize,
}

impl<K: Eq + Hash + Clone, T> Recent<K, T> {
    fn new(cap: usize) -> Mutex<Self> {
        Mutex::new(Self {
            map: Default::default(),
            order: Default::default(),
            cap,
        })
    }
    fn slot(&mut self, k: K) -> Slot<T> {
        if let Some(s) = self.map.get(&k) {
            return s.clone();
        }
        if self.order.len() >= self.cap
            && let Some(old) = self.order.pop_front()
        {
            self.map.remove(&old);
        }
        self.order.push_back(k.clone());
        self.map.entry(k).or_default().clone()
    }
    fn has(&self, k: &K) -> bool {
        self.map.get(k).is_some_and(|s| s.get().is_some())
    }
}

/// How soon a region can be drawn: from memory, from its cache file, or from its chunks.
#[derive(PartialEq)]
enum Ready {
    Now,
    Soon,
    Later,
}

pub struct Session {
    pub info: WorldInfo,
    pub reg: Registry,
    pub players: Vec<Player>,
    pub packs: Vec<PackChoice>,
    pub active_packs: Vec<PathBuf>,
    pub jar_version: String,
    pub notes: Vec<String>,
    surfaces: Mutex<Recent<SurfaceKey, Surface>>,
    /// Regions at 128 pixels, and at 32 and 16.
    thumbs: Mutex<Recent<(SurfaceKey, Style), Vec<u8>>>,
    tinies: Mutex<Recent<(SurfaceKey, Style), Vec<u8>>>,
    /// The regions of each dimension, and when that was looked up.
    present: Mutex<FxHashMap<usize, (Instant, Regions)>>,
    chunks: Mutex<Recent<(usize, i32, i32), Chunk>>,
    activity: Mutex<Recent<(usize, i32, i32), surface::Activity>>,
    /// Places far from the main area, once a dimension has been read.
    spots: Mutex<FxHashMap<usize, Arc<(Vec<surface::Spot>, [i32; 2])>>>,
    structures: Mutex<FxHashMap<usize, FxHashSet<Structure>>>,
    /// Regions read and regions to read, per dimension, once a scan has begun.
    scans: Mutex<FxHashMap<usize, [usize; 2]>>,
    /// The same for the activity map, which reads far less of each region.
    activity_scans: Mutex<FxHashMap<usize, [usize; 2]>>,
}

impl Session {
    /// `packs` are extra resource packs on top of the game and its mods, lowest first.
    pub fn open(info: WorldInfo, jar: Option<PathBuf>, packs: Vec<PathBuf>) -> Result<Self> {
        let mut notes = info.notes.clone();
        let (jar_version, jar) = match jar {
            Some(j) => ("custom".to_string(), j),
            None => {
                let Some((v, p, exact)) = world::jar_for(&info.version) else {
                    bail!(
                        "No Minecraft client jar was found, and block models and textures come from there. \
                         Start Minecraft {} once in any launcher, or pass one with --jar.",
                        info.version
                    );
                };
                // A newer jar knows every block an older world can hold.
                if !exact && !world::newer(&v, &info.version) {
                    notes.push(format!(
                        "Minecraft {} is not installed, so textures come from {v}. Newer blocks will be missing.",
                        info.version
                    ));
                }
                (v, p)
            }
        };
        let mut stack = vec![jar];
        let mods = world::mods(&info.store.path());
        stack.extend(mods);
        stack.extend(packs.iter().cloned());
        let assets = Assets::open(&stack)?;
        Ok(Self {
            players: world::players(&info.store),
            packs: world::packs(&info.path),
            active_packs: packs,
            reg: Registry::new(assets),
            info,
            jar_version,
            notes,
            surfaces: Recent::new(48),
            thumbs: Recent::new(1500),
            tinies: Recent::new(20_000),
            present: Default::default(),
            chunks: Recent::new(600),
            activity: Recent::new(100_000),
            spots: Default::default(),
            structures: Default::default(),
            scans: Default::default(),
            activity_scans: Default::default(),
        })
    }

    pub fn dim(&self, id: &str) -> Result<(usize, &Dimension)> {
        self.info
            .dimensions
            .iter()
            .enumerate()
            .find(|(_, d)| d.id == id)
            .with_context(|| format!("this world has no dimension {id}"))
    }

    pub fn regions(&self, dim: usize) -> Vec<(i32, i32)> {
        let mut v: Vec<_> = self.info.dimensions[dim]
            .dir
            .files()
            .iter()
            .filter(|f| f.len > 8192)
            .filter_map(|f| region::parse_name(&f.name))
            .collect();
        v.sort_unstable();
        v
    }

    pub fn surface(&self, dim: usize, rx: i32, rz: i32, ceil: i32) -> Option<Arc<Surface>> {
        let slot = self.surfaces.lock().slot((dim, rx, rz, ceil));
        slot.get_or_init(|| self.load_surface(dim, rx, rz, ceil).map(Arc::new))
            .clone()
    }

    /// A region's cache file of one kind, and the stamp that says it is current.
    fn cache_file(&self, dim: usize, rx: i32, rz: i32, kind: &str) -> Option<(Option<PathBuf>, u64)> {
        let d = &self.info.dimensions[dim];
        let meta = d.dir.stamp(&region::file_name(rx, rz))?;
        let mut h = FxHasher::default();
        (meta, self.reg.assets.fingerprint).hash(&mut h);
        let name = format!("{}_{kind}_{rx}_{rz}", d.id.replace([':', '/'], "-"));
        let file = dirs::cache_dir().map(|c| c.join("quarry").join(&self.info.id).join(name));
        Some((file, h.finish()))
    }

    fn surface_file(&self, (dim, rx, rz, ceil): SurfaceKey) -> Option<(Option<PathBuf>, u64)> {
        let level = if ceil == SKY {
            "sky".into()
        } else {
            ceil.to_string()
        };
        let (file, stamp) = self.cache_file(dim, rx, rz, &level)?;
        Some((file.map(|f| f.with_extension("srf")), stamp))
    }

    fn load_surface(&self, dim: usize, rx: i32, rz: i32, ceil: i32) -> Option<Surface> {
        let d = &self.info.dimensions[dim];
        let (file, stamp) = self.surface_file((dim, rx, rz, ceil))?;
        let cached = file.as_ref().and_then(|f| Surface::load(f, stamp));
        let s = match cached {
            Some(s) => s,
            None => {
                let mut s = Surface::render(&self.reg, &d.dir, rx, rz, ceil).ok()??;
                if let Some(f) = &file {
                    s.save(f, stamp);
                }
                // The chunks were open anyway, so the activity map comes for free.
                if let Some(act) = s.activity.take() {
                    if let Some((Some(f), stamp)) = self.cache_file(dim, rx, rz, "act") {
                        surface::save_activity(&f.with_extension("act"), stamp, &act);
                    }
                    let slot = self.activity.lock().slot((dim, rx, rz));
                    let _ = slot.set(Some(Arc::new(act)));
                }
                s
            }
        };
        self.structures
            .lock()
            .entry(dim)
            .or_default()
            .extend(s.structures.iter().cloned());
        Some(s)
    }

    /// Finds out about a region's structures. Its chunks are only read the first time.
    fn learn(&self, dim: usize, rx: i32, rz: i32) {
        if let Some((Some(f), stamp)) = self.surface_file((dim, rx, rz, SKY))
            && let Some(list) = surface::load_structures(&f, stamp)
        {
            self.structures.lock().entry(dim).or_default().extend(list);
            return;
        }
        self.load_surface(dim, rx, rz, SKY);
    }

    pub fn activity(&self, dim: usize, rx: i32, rz: i32) -> Option<Arc<surface::Activity>> {
        let slot = self.activity.lock().slot((dim, rx, rz));
        slot.get_or_init(|| {
            let (file, stamp) = self.cache_file(dim, rx, rz, "act")?;
            let file = file.map(|f| f.with_extension("act"));
            if let Some(a) = file.as_ref().and_then(|f| surface::load_activity(f, stamp)) {
                return Some(Arc::new(a));
            }
            let a = surface::read_activity(&self.info.dimensions[dim].dir, rx, rz)?;
            if let Some(f) = &file {
                surface::save_activity(f, stamp, &a);
            }
            Some(Arc::new(a))
        })
        .clone()
    }

    /// A region as a picture in one of the map styles.
    fn shaded(&self, (dim, rx, rz, ceil): SurfaceKey, style: Style) -> Option<Vec<u8>> {
        let s = self.surface(dim, rx, rz, ceil)?;
        let act = (style == Style::Activity)
            .then(|| self.activity(dim, rx, rz))
            .flatten();
        Some(s.shade(style, act.as_ref().map(|a| a.secs.as_slice())))
    }

    /// Player seconds and players' chests of every chunk read so far that has any.
    #[allow(clippy::type_complexity)]
    fn activity_so_far(&self, dim: usize) -> [FxHashMap<(i32, i32), u32>; 2] {
        let (mut secs, mut chests) = (FxHashMap::default(), FxHashMap::default());
        let slots: Vec<_> = {
            let a = self.activity.lock();
            a.map
                .iter()
                .filter(|(k, _)| k.0 == dim)
                .map(|(k, s)| (*k, s.clone()))
                .collect()
        };
        for ((_, rx, rz), slot) in slots {
            let Some(Some(a)) = slot.get() else { continue };
            for (from, to) in [(&a.secs, &mut secs), (&a.chests, &mut chests)] {
                for (i, &v) in from.iter().enumerate().filter(|(_, v)| **v > 0) {
                    to.insert((rx * 32 + (i % 32) as i32, rz * 32 + (i / 32) as i32), v);
                }
            }
        }
        [secs, chests]
    }

    fn activity_scanned(&self, dim: usize) -> [usize; 2] {
        self.activity_scans.lock().get(&dim).copied().unwrap_or_default()
    }

    /// The busiest spots among the regions read so far, with how many regions
    /// have been read of how many.
    pub fn places(&self, dim: usize) -> (Vec<surface::Place>, [usize; 2]) {
        let scan = self.activity_scanned(dim);
        let [secs, _] = self.activity_so_far(dim);
        (surface::places(&secs, 1800, 60), scan)
    }

    /// Places far from the main area and the middle of that area. They can only
    /// be told apart once everything has been read, so there are none before.
    #[allow(clippy::type_complexity)]
    pub fn spots(&self, dim: usize) -> (Option<Arc<(Vec<surface::Spot>, [i32; 2])>>, [usize; 2]) {
        let scan = self.activity_scanned(dim);
        if scan[1] == 0 || scan[0] < scan[1] {
            return (None, scan);
        }
        let mut done = self.spots.lock();
        let found = done.entry(dim).or_insert_with(|| {
            let [secs, chests] = self.activity_so_far(dim);
            Arc::new(surface::spots(&secs, &chests))
        });
        (Some(found.clone()), scan)
    }

    /// Reads the activity of a whole dimension in the background.
    pub fn scan_activity(self: &Arc<Self>, dim: usize) {
        {
            let mut scans = self.activity_scans.lock();
            if scans.contains_key(&dim) {
                return;
            }
            scans.insert(dim, [0, 0]);
        }
        let mut regions = self.regions(dim);
        let dir = &self.info.dimensions[dim].dir;
        regions.sort_by_cached_key(|r| dir.place(&region::file_name(r.0, r.1)));
        self.activity_scans.lock().insert(dim, [0, regions.len()]);
        let work = Arc::new((AtomicUsize::new(0), regions));
        for _ in 0..3 {
            let (me, work) = (Arc::downgrade(self), work.clone());
            std::thread::spawn(move || {
                while let Some(&(rx, rz)) = work.1.get(work.0.fetch_add(1, Ordering::Relaxed)) {
                    let Some(s) = me.upgrade() else { return };
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        s.activity(dim, rx, rz)
                    }));
                    if let Some(p) = s.activity_scans.lock().get_mut(&dim) {
                        p[0] += 1;
                    }
                }
            });
        }
    }

    /// Every structure found so far, with how many regions have been read of how many.
    pub fn structures(&self, dim: usize) -> (Vec<Structure>, [usize; 2]) {
        let scan = self.scans.lock().get(&dim).copied().unwrap_or_default();
        (
            self.structures
                .lock()
                .get(&dim)
                .into_iter()
                .flatten()
                .cloned()
                .collect(),
            scan,
        )
    }

    /// Reads a whole dimension in the background, so every structure can be searched
    /// and the map is warm. Stops when the world is closed.
    pub fn scan(self: &Arc<Self>, dim: usize) {
        {
            let mut scans = self.scans.lock();
            if scans.contains_key(&dim) {
                return;
            }
            scans.insert(dim, [0, 0]);
        }
        let mut regions = self.regions(dim);
        let [x, _, z] = self.info.spawn;
        regions.sort_by_key(|r| (r.0 - (x >> 9)).pow(2) + (r.1 - (z >> 9)).pow(2));
        // Nearby first, then whatever order reads quickest.
        if let Some(rest) = regions.get_mut(150..) {
            let dir = &self.info.dimensions[dim].dir;
            rest.sort_by_cached_key(|r| dir.place(&region::file_name(r.0, r.1)));
        }
        let total = regions.len();
        self.scans.lock().insert(dim, [0, total]);
        let work = Arc::new((AtomicUsize::new(0), regions));
        // A few at once, so that the disk and the processor keep each other busy.
        for _ in 0..3 {
            let (me, work) = (Arc::downgrade(self), work.clone());
            std::thread::spawn(move || {
                while let Some(&(rx, rz)) = work.1.get(work.0.fetch_add(1, Ordering::Relaxed)) {
                    let Some(s) = me.upgrade() else { return };
                    // One unreadable region must not end the scan.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        s.learn(dim, rx, rz)
                    }));
                    if let Some(p) = s.scans.lock().get_mut(&dim) {
                        p[0] += 1;
                    }
                }
            });
        }
    }

    /// The regions there are. A world being played grows, so this does not last.
    fn present(&self, dim: usize) -> Regions {
        let mut all = self.present.lock();
        if let Some((at, regions)) = all.get(&dim)
            && at.elapsed().as_secs() < 5
        {
            return regions.clone();
        }
        let regions = Arc::new(self.regions(dim).into_iter().collect());
        all.insert(dim, (Instant::now(), Arc::clone(&regions)));
        regions
    }

    /// 128-pixel version of a region, for zoomed-out tiles.
    fn thumb(&self, key: SurfaceKey, style: Style) -> Option<Arc<Vec<u8>>> {
        let slot = self.thumbs.lock().slot((key, style));
        slot.get_or_init(|| Some(Arc::new(surface::shrink(&self.shaded(key, style)?, SIZE, 4))))
            .clone()
    }

    /// 32 and 16-pixel versions of a region, for tiles zoomed further out.
    fn tiny(&self, key: SurfaceKey, style: Style) -> Option<Arc<Vec<u8>>> {
        let slot = self.tinies.lock().slot((key, style));
        slot.get_or_init(|| {
            let file = match style {
                Style::Surface => self.surface_file(key).and_then(|(f, stamp)| Some((f?, stamp))),
                _ => None,
            };
            if let Some(t) = file.as_ref().and_then(|(f, stamp)| surface::load_tiny(f, *stamp)) {
                return Some(Arc::new(t));
            }
            let t = surface::tiny(&self.shaded(key, style)?);
            if let Some((f, stamp)) = file
                && surface::load_tiny(&f, stamp).is_none()
            {
                surface::add_tiny(&f, stamp, &t);
            }
            Some(Arc::new(t))
        })
        .clone()
    }

    /// A region as a square of `side` pixels, from 256 down to 16.
    fn small(&self, key: SurfaceKey, style: Style, side: usize) -> Option<Vec<u8>> {
        Some(match side {
            256 => surface::shrink(&self.shaded(key, style)?, SIZE, 2),
            64 | 128 => surface::shrink(&self.thumb(key, style)?, 128, 128 / side),
            32 => self.tiny(key, style)?[..32 * 32 * 4].to_vec(),
            _ => self.tiny(key, style)?[32 * 32 * 4..].to_vec(),
        })
    }

    fn ready(&self, key: SurfaceKey, style: Style, side: usize) -> Ready {
        let drawn = match side {
            256 => false,
            64 | 128 => self.thumbs.lock().has(&(key, style)),
            _ => self.tinies.lock().has(&(key, style)),
        };
        let cached = || matches!(self.surface_file(key), Some((Some(f), stamp)) if surface::is_cached(&f, stamp));
        if drawn {
            Ready::Now
        } else if self.surfaces.lock().has(&key) || cached() {
            Ready::Soon
        } else {
            Ready::Later
        }
    }

    /// A 512-pixel tile covering `2^lod` regions per side. Far-out tiles can cover a
    /// thousand regions, so they come back unfinished (`true`) after a moment; asking
    /// again carries on from there.
    pub fn tile(
        &self,
        dim: usize,
        lod: u32,
        tx: i32,
        tz: i32,
        ceil: i32,
        style: Style,
    ) -> (Option<Vec<u8>>, bool) {
        let png = |px: &[u8]| crate::assets::encode_png(SIZE as u32, SIZE as u32, px);
        let n = 1i32 << lod;
        if lod == 0 {
            return (self.shaded((dim, tx, tz, ceil), style).map(|p| png(&p)), false);
        }
        let (began, side, present) = (Instant::now(), SIZE / n as usize, self.present(dim));
        let late = || lod > 1 && began.elapsed().as_millis() > 500;
        let key = |k: i32| (dim, tx * n + k % n, tz * n + k / n, ceil);
        let there: Vec<i32> = (0..n * n)
            .filter(|&k| present.contains(&(key(k).1, key(k).2)))
            .collect();
        // On threads of their own: Rayon's could end up waiting for each other.
        let several = |threads: usize, list: &[i32], f: &(dyn Fn(i32) + Sync)| {
            let next = AtomicUsize::new(0);
            std::thread::scope(|s| {
                for _ in 0..list.len().min(threads) {
                    s.spawn(|| {
                        while let Some(&k) = list.get(next.fetch_add(1, Ordering::Relaxed)) {
                            f(k);
                        }
                    });
                }
            });
        };
        let (parts, slow, partial) = (Mutex::new(vec![]), Mutex::new(vec![]), AtomicBool::new(false));
        let draw = |k: i32| {
            let part = self.small(key(k), style, side);
            parts.lock().push((k, part));
        };
        // Everything that was seen before comes first; that takes only a moment.
        several(8, &there, &|k| match self.ready(key(k), style, side) {
            Ready::Later => slow.lock().push(k),
            Ready::Soon if late() => partial.store(true, Ordering::Relaxed),
            _ => draw(k),
        });
        let mut slow = slow.into_inner();
        slow.sort_unstable();
        several(4, &slow, &|k| match late() {
            true => partial.store(true, Ordering::Relaxed),
            false => draw(k),
        });
        let mut px = vec![0u8; SIZE * SIZE * 4];
        let mut any = false;
        for (k, part) in parts.into_inner() {
            let Some(part) = part else { continue };
            any = true;
            let (i, j) = ((k % n) as usize, (k / n) as usize);
            for (y, row) in part.chunks_exact(side * 4).enumerate() {
                let at = ((j * side + y) * SIZE + i * side) * 4;
                px[at..at + side * 4].copy_from_slice(row);
            }
        }
        (any.then(|| png(&px)), partial.into_inner())
    }

    pub fn chunk(&self, dim: usize, cx: i32, cz: i32) -> Option<Arc<Chunk>> {
        let slot = self.chunks.lock().slot((dim, cx, cz));
        slot.get_or_init(|| {
            let dir = &self.info.dimensions[dim].dir;
            let read = region::read_chunk(dir, cx, cz, |raw| Chunk::parse(&self.reg, raw).ok()?);
            Some(Arc::new(read.ok()???))
        })
        .clone()
    }

    pub fn detail(&self, dim: usize, tx: i32, tz: i32, ceil: i32) -> Vec<u8> {
        surface::detail_tile(&self.reg, tx, tz, ceil, &|x, z| self.chunk(dim, x, z))
    }

    /// What is on top at one position: height, block and biome.
    pub fn probe(&self, dim: usize, x: i32, z: i32, ceil: i32) -> Option<(i32, String, String)> {
        let c = self.chunk(dim, x >> 4, z >> 4)?;
        let (lx, lz) = ((x & 15) as usize, (z & 15) as usize);
        let states = self.reg.snapshot();
        let biomes = self.reg.biomes.snapshot();
        let col = surface::look_down(&self.reg, &states, &biomes, &c, ceil).swap_remove(lz << 4 | lx)?;
        let biome = biomes
            .get(c.biome(lx, col.height, lz) as usize)
            .map_or(String::new(), |b| b.name.clone());
        Some((col.height, states[col.block].name.clone(), biome))
    }

    /// Side view of a selection as seen from the south, one pixel per block.
    /// The suggested heights belong to what the map shows below `ceil`, and
    /// reach the players' chests as well if asked to.
    pub fn profile(
        &self,
        dim: usize,
        [x0, z0, x1, z1]: [i32; 4],
        ceil: i32,
        chests: bool,
    ) -> Result<Profile> {
        let (x0, x1, z0, z1) = (x0.min(x1), x0.max(x1), z0.min(z1), z0.max(z1));
        if x1 - x0 > 4096 || z1 - z0 > 4096 {
            bail!("selection too large for a side view");
        }
        // Long views skip columns; the picture is only a few hundred pixels wide.
        let step = ((x1 - x0 + 1) / 512 + 1).max(1);
        let area = Area::load(
            &self.reg,
            &self.info.dimensions[dim].dir,
            [x0, z0, x1, z1],
            i32::MIN / 2,
            false,
            &|_| {},
        )?;
        let Some((lo, hi)) = area.range() else {
            bail!("nothing generated here yet")
        };
        let hi = hi + 1;
        let biomes = self.reg.biomes.snapshot();
        let (w, h) = (((x1 - x0) / step + 1) as usize, (hi - lo + 1) as usize);
        let mut px = vec![0u8; w * h * 4];
        let depth = (z1 - z0 + 1) as f32;
        use rayon::prelude::*;
        px.par_chunks_exact_mut(w * 4)
            .enumerate()
            .for_each(|(row, line)| {
                let y = hi - row as i32;
                for (i, out) in line.chunks_exact_mut(4).enumerate() {
                    let x = x0 + i as i32 * step;
                    for z in (z0..=z1).rev() {
                        let id = area.get(x, y, z);
                        if id == 0 {
                            continue;
                        }
                        let s = &area.states[id as usize];
                        let b = self.reg.baked(s);
                        let bio = &biomes[area.biome(x, y, z).unwrap_or(0) as usize];
                        let c: [f32; 3] = if let Some(f) = b.fluid {
                            if f.kind == crate::blocks::FluidKind::Lava {
                                [224.0, 104.0, 26.0]
                            } else {
                                bio.water.map(|v| v as f32 * 0.8)
                            }
                        } else {
                            let k = self.reg.look(s).side;
                            if k.cover < 0.1 {
                                continue;
                            }
                            let t = bio.tint(k.tint);
                            std::array::from_fn(|i| k.rgb[i] * t[i] as f32 / 255.0)
                        };
                        // Things further back fade, so the cut itself stands out.
                        let far = (z1 - z) as f32 / depth;
                        let f = if z == z1 { 1.0 } else { 0.82 - 0.42 * far };
                        for k in 0..3 {
                            out[k] = (c[k] * f) as u8;
                        }
                        out[3] = 255;
                        break;
                    }
                }
            });
        // Suggest a range: a little ground below the lowest visible surface, up to the tallest thing.
        let (mut ground, mut top) = (Vec::new(), i32::MIN);
        let stride = (((x1 - x0) / 96).max((z1 - z0) / 96) + 1) as usize;
        for z in (z0..=z1).step_by(stride) {
            for x in (x0..=x1).step_by(stride) {
                let mut y = area.top(x, z).min(ceil);
                if ceil != surface::SKY {
                    // Like the map: from inside rock, drop into the open space below.
                    while y > lo && self.reg.baked(&area.states[area.get(x, y, z) as usize]).solid_cube {
                        y -= 1;
                    }
                }
                while y > lo {
                    let b = self.reg.baked(&area.states[area.get(x, y, z) as usize]);
                    if area.get(x, y, z) != 0 {
                        top = top.max(y);
                    }
                    if b.solid_cube && b.category != crate::blocks::Category::Vegetation {
                        ground.push(y);
                        break;
                    }
                    y -= 1;
                }
            }
        }
        ground.sort_unstable();
        let low = ground.get(ground.len() / 50).copied().unwrap_or(lo);
        let mut fit = [(low - 5).max(lo), top.saturating_add(1).clamp(lo, hi)];
        let mut buried = 0;
        if chests {
            for (cx, cz) in (x0 >> 4..=x1 >> 4).flat_map(|x| (z0 >> 4..=z1 >> 4).map(move |z| (x, z))) {
                let Some(c) = self.chunk(dim, cx, cz) else { continue };
                for &[x, y, z] in &c.chests {
                    if (x0..=x1).contains(&x) && (z0..=z1).contains(&z) {
                        buried += (y < low - 5) as u32;
                        fit = [fit[0].min(y - 3).max(lo), fit[1].max(y + 4).min(hi)];
                    }
                }
            }
        }
        Ok(Profile {
            png: crate::assets::encode_png(w as u32, h as u32, &px),
            lo,
            hi,
            fit,
            buried,
        })
    }

    /// The players last seen in a dimension and inside a selection, dressed as
    /// they were. `online` allows looking their skins up at Mojang.
    pub fn people(&self, dim: &str, sel: &Selection, online: bool) -> Vec<Person> {
        let inside = |p: &[f64; 3]| (0..3).all(|i| p[i] >= sel.min[i].min(sel.max[i]) as f64 - 1.0 && p[i] <= sel.min[i].max(sel.max[i]) as f64 + 2.0);
        let here: Vec<_> = self.players.iter().filter(|p| p.dim == dim && inside(&p.pos)).take(200).collect();
        use rayon::prelude::*;
        here.par_iter()
            .map(|p| {
                let skin = p.uuid.as_deref().and_then(|u| crate::skins::get(u, online));
                let name = p.name.clone().or(skin.as_ref().and_then(|s| s.name.clone()));
                let skin = skin.and_then(|s| {
                    let id = format!("quarry:skin/{}", p.uuid.as_deref().unwrap_or_default());
                    let t = self.reg.assets.made(&id, || Some((64, 64, s.rgba)));
                    (t != crate::assets::MISSING).then_some((t, s.slim))
                });
                Person {
                    name,
                    pos: p.pos,
                    yaw: p.yaw,
                    pitch: p.pitch,
                    skin,
                    armor: p.armor.clone(),
                    armor_tint: p.armor_tint,
                }
            })
            .collect()
    }

    /// The pixels of a filled map, as colour numbers.
    pub fn map_colors(&self, n: i64) -> Option<Vec<u8>> {
        let raw = world::read_gz(&self.info.store.join("data"), &format!("map_{n}.dat")).ok()?;
        let t = crate::nbt::parse(&raw).ok()?;
        match t.path(&["data", "colors"])? {
            crate::nbt::Tag::ByteArray(b) => Some(b.to_vec()),
            _ => None,
        }
    }

    /// A mesh of a selection with everything this world knows about it.
    pub fn mesh(
        &self,
        dim: usize,
        sel: &Selection,
        mo: &MeshOptions,
        progress: &(dyn Fn(&str, f32) + Sync),
    ) -> Result<crate::mesh::Mesh> {
        let d = &self.info.dimensions[dim];
        let people = if mo.skip_layers.iter().any(|l| l.eq_ignore_ascii_case("players")) {
            vec![]
        } else {
            self.people(&d.id, sel, mo.player_skins)
        };
        let extras = Extras {
            people: &people,
            map: &|n| self.map_colors(n),
        };
        crate::mesh::build(&self.reg, &d.dir, sel, mo, &extras, progress)
    }

    /// As `mesh`, but the faces are handed to `sink` tile by tile, so a
    /// selection of any size fits in memory.
    pub fn mesh_tiles(
        &self,
        dim: usize,
        sel: &Selection,
        mo: &MeshOptions,
        progress: &(dyn Fn(&str, f32) + Sync),
        sink: &mut crate::mesh::Sink,
    ) -> Result<crate::mesh::Mesh> {
        let d = &self.info.dimensions[dim];
        let people = if mo.skip_layers.iter().any(|l| l.eq_ignore_ascii_case("players")) {
            vec![]
        } else {
            self.people(&d.id, sel, mo.player_skins)
        };
        let extras = Extras {
            people: &people,
            map: &|n| self.map_colors(n),
        };
        crate::mesh::build_tiles(&self.reg, &d.dir, sel, mo, &extras, progress, sink)
    }

    pub fn export(
        &self,
        dim: &str,
        sel: &Selection,
        mo: &MeshOptions,
        eo: &ExportOptions,
        progress: &(dyn Fn(&str, f32) + Sync),
    ) -> Result<Output> {
        let (i, d) = self.dim(dim)?;
        let source = serde_json::json!({
            "world": self.info.name,
            "version": self.info.version,
            "dimension": d.id,
            "min": sel.min,
            "max": sel.max,
        });
        let mut mo = mo.clone();
        mo.merge |= !eo.glb && crate::mesh::in_pieces(sel);
        export::run(&self.reg, eo, source, progress, &mut |sink| {
            self.mesh_tiles(i, sel, &mo, progress, sink)
        })
    }

    /// Write just the scene folder, for the live link.
    pub fn send(
        &self,
        dim: usize,
        sel: &Selection,
        mo: &MeshOptions,
        eo: &ExportOptions,
        dir: &std::path::Path,
        progress: &(dyn Fn(&str, f32) + Sync),
    ) -> Result<crate::mesh::Stats> {
        let source = serde_json::json!({
            "world": self.info.name,
            "version": self.info.version,
            "dimension": self.info.dimensions[dim].id,
            "min": sel.min,
            "max": sel.max,
        });
        let mut mo = mo.clone();
        mo.merge |= crate::mesh::in_pieces(sel);
        export::scene_only(&self.reg, eo, dir, source, &mut |sink| {
            self.mesh_tiles(dim, sel, &mo, progress, sink)
        })
    }
}

pub struct Profile {
    pub png: Vec<u8>,
    pub lo: i32,
    pub hi: i32,
    pub fit: [i32; 2],
    /// Chests below the ground that can be seen.
    pub buried: u32,
}
