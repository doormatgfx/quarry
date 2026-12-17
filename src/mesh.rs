//! From blocks to faces: what is selected, what can be seen, and the quads that
//! are left.

use crate::area::Area;
use crate::assets::TexId;
use crate::biome::Biome;
use crate::blocks::{
    AIR, Baked, Category, FluidKind, JavaRandom, Registry, StateId, covered_by, hidden_by,
    plant_offset, position_seed,
};
use crate::model::{DIRS, Mask, Quad, Tint, V3, face_axes, opposite};
use crate::store::Store;
use anyhow::{Result, bail};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Selection {
    /// Inclusive corners.
    pub min: [i32; 3],
    pub max: [i32; 3],
    /// Outline in block coordinates for lasso and circle selections.
    #[serde(default)]
    pub polygon: Option<Vec<[f32; 2]>>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Grouping {
    /// Terrain, Vegetation, Water, Builds, …
    Layers,
    /// One object per kind of block.
    Blocks,
    /// One object per 16×16 chunk.
    Chunks,
    Single,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct MeshOptions {
    /// Drop faces in caves further than `cave_depth` steps from daylight.
    pub hide_caves: bool,
    pub cave_depth: u32,
    /// Close the sides and bottom where the selection cuts through the ground.
    pub cut_faces: bool,
    /// Join coplanar faces of the same block into larger ones.
    pub merge: bool,
    /// Remove treetops whose trunk is outside the selection.
    pub tidy_edges: bool,
    /// Keep the faces between neighbouring leaves.
    pub dense_leaves: bool,
    pub group: Grouping,
    /// Layer names to leave out, such as `terrain`.
    pub skip_layers: Vec<String>,
    /// Block name patterns to leave out; `*` matches anything.
    pub skip_blocks: Vec<String>,
}

impl Default for MeshOptions {
    fn default() -> Self {
        Self {
            hide_caves: true,
            cave_depth: 24,
            cut_faces: true,
            merge: false,
            tidy_edges: true,
            dense_leaves: true,
            group: Grouping::Layers,
            skip_layers: vec![],
            skip_blocks: vec![],
        }
    }
}

/// How much a material reacts to the season control in Blender.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Plant {
    No,
    Grass,
    Leaf,
    Evergreen,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Surface {
    Solid,
    Cutout,
    Translucent,
    Water,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Material {
    pub tex: TexId,
    pub overlay: Option<TexId>,
    pub emit: u8,
    pub surface: Surface,
    pub plant: Plant,
}

#[derive(Clone, Debug)]
pub struct Face {
    /// Relative to the selection's origin, in the game's axes.
    pub p: [V3; 4],
    pub uv: [[f32; 2]; 4],
    pub tint: [u8; 3],
    /// Nothing but air between this block and the sky.
    pub sky: bool,
    pub mat: u32,
    pub group: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct Light {
    pub pos: V3,
    pub color: [f32; 3],
    pub level: u8,
    /// How many light-giving blocks were joined into this one.
    pub count: u32,
}

#[derive(Default)]
pub struct Mesh {
    pub faces: Vec<Face>,
    pub materials: Vec<Material>,
    pub groups: Vec<String>,
    pub lights: Vec<Light>,
    pub origin: [i32; 3],
    pub size: [i32; 3],
    pub stats: Stats,
}

#[derive(Default, Serialize, Clone)]
pub struct Stats {
    pub blocks: u64,
    pub faces: usize,
    pub missing_chunks: usize,
    /// Blocks that could not be drawn, with counts.
    pub unsupported: Vec<(String, u64)>,
}

/// Plain `*` wildcard match.
pub fn glob(pat: &str, s: &str) -> bool {
    match pat.split_once('*') {
        None => pat == s,
        Some((a, rest)) => {
            let Some(s) = s.strip_prefix(a) else {
                return false;
            };
            rest.is_empty() || (0..=s.len()).any(|i| s.is_char_boundary(i) && glob(rest, &s[i..]))
        }
    }
}

fn in_polygon(poly: &[[f32; 2]], x: f32, z: f32) -> bool {
    let mut inside = false;
    let mut j = poly.len() - 1;
    for i in 0..poly.len() {
        let ([xi, zi], [xj, zj]) = (poly[i], poly[j]);
        if (zi > z) != (zj > z) && x < (xj - xi) * (z - zi) / (zj - zi) + xi {
            inside = !inside;
        }
        j = i;
    }
    inside
}

struct Bits(Vec<u64>);

impl Bits {
    fn new(n: usize) -> Self {
        Self(vec![0; n.div_ceil(64)])
    }
    fn get(&self, i: usize) -> bool {
        self.0[i >> 6] >> (i & 63) & 1 == 1
    }
    fn clear(&mut self, i: usize) {
        self.0[i >> 6] &= !(1 << (i & 63));
    }
    fn set(&mut self, i: usize) {
        self.0[i >> 6] |= 1 << (i & 63);
    }
}

struct Scene<'a> {
    reg: &'a Registry,
    area: Area,
    baked: Vec<&'a Baked>,
    /// States removed by the layer and block filters.
    skip: Vec<bool>,
    biomes: Vec<Biome>,
    opt: &'a MeshOptions,
    min: [i32; 3],
    size: [i32; 3],
    /// Columns inside a lasso or circle.
    columns: Option<Bits>,
    visible: Option<Bits>,
    /// Blocks removed by `tidy_edges`.
    loose: Option<Bits>,
    /// Per column: height of the highest block that keeps rain off.
    roof: Vec<i32>,
    modern_random: bool,
}

/// What lies on the other side of a block face.
enum Beyond {
    Block(StateId),
    /// The selection ends here and the cut should be closed.
    Cut,
}

impl Scene<'_> {
    fn inside(&self, [x, y, z]: [i32; 3]) -> bool {
        let r = [x - self.min[0], y - self.min[1], z - self.min[2]];
        (0..3).all(|i| r[i] >= 0 && r[i] < self.size[i])
            && self
                .columns
                .as_ref()
                .is_none_or(|c| c.get((r[2] * self.size[0] + r[0]) as usize))
    }
    fn index(&self, p: [i32; 3]) -> usize {
        let r = [p[0] - self.min[0], p[1] - self.min[1], p[2] - self.min[2]];
        (r[1] as usize * self.size[2] as usize + r[2] as usize) * self.size[0] as usize
            + r[0] as usize
    }
    fn state(&self, [x, y, z]: [i32; 3]) -> StateId {
        let s = self.area.get(x, y, z);
        let loose = self
            .loose
            .as_ref()
            .is_some_and(|l| self.inside([x, y, z]) && l.get(self.index([x, y, z])));
        if self.skip[s as usize] || loose {
            AIR
        } else {
            s
        }
    }
    fn beyond(&self, p: [i32; 3]) -> Beyond {
        if self.inside(p) || !self.opt.cut_faces {
            Beyond::Block(self.state(p))
        } else {
            Beyond::Cut
        }
    }
    fn seen(&self, p: [i32; 3]) -> bool {
        match &self.visible {
            Some(v) if self.inside(p) => v.get(self.index(p)),
            _ => true,
        }
    }

    fn open_sky(&self, [x, y, z]: [i32; 3]) -> bool {
        let i = (z - self.min[2]) * self.size[0] + x - self.min[0];
        y >= self.roof[i as usize]
    }

    /// Trunks and leaves that no longer reach the ground inside the selection.
    fn find_loose(&self) -> Option<Bits> {
        let tree: Vec<bool> = self
            .area
            .states
            .iter()
            .zip(&self.baked)
            .map(|(s, b)| {
                let n = s.name.as_str();
                let part = [
                    "_leaves",
                    "_log",
                    "_wood",
                    "vine",
                    "_stem",
                    "_hyphae",
                    "wart_block",
                    "shroomlight",
                ];
                n.ends_with("creaking_heart")
                    || n.ends_with("bee_nest")
                    || b.category == Category::Vegetation && part.iter().any(|p| n.ends_with(p))
            })
            .collect();
        let is_tree = |p: [i32; 3]| tree[self.state(p) as usize];
        let [sx, sy, sz] = self.size;
        let all: Vec<([i32; 3], bool)> = (0..sz)
            .into_par_iter()
            .flat_map_iter(|z| {
                let mut out = Vec::new();
                for x in 0..sx {
                    for y in 0..sy {
                        let p = [self.min[0] + x, self.min[1] + y, self.min[2] + z];
                        if !self.inside(p) || !is_tree(p) {
                            continue;
                        }
                        let below = self.state([p[0], p[1] - 1, p[2]]);
                        let trunk = !self.area.states[self.state(p) as usize]
                            .name
                            .ends_with("_leaves");
                        out.push((
                            p,
                            trunk
                                && (y == 0
                                    || self.baked[below as usize].solid_cube
                                        && !tree[below as usize]),
                        ));
                    }
                }
                out
            })
            .collect();
        let mut loose = Bits::new(sx as usize * sy as usize * sz as usize);
        all.iter().for_each(|(p, _)| loose.set(self.index(*p)));
        let mut stack: Vec<[i32; 3]> = all.into_iter().filter(|s| s.1).map(|s| s.0).collect();
        stack.iter().for_each(|p| loose.clear(self.index(*p)));
        while let Some(p) = stack.pop() {
            for i in 0..27 {
                let q = [p[0] + i % 3 - 1, p[1] + i / 3 % 3 - 1, p[2] + i / 9 - 1];
                if self.inside(q) && loose.get(self.index(q)) {
                    loose.clear(self.index(q));
                    stack.push(q);
                }
            }
        }
        // Moss below and snow on top of removed leaves go with them.
        let ends = |list: &'static [&'static str]| -> Vec<bool> {
            let hit =
                |s: &std::sync::Arc<crate::blocks::State>| list.iter().any(|e| s.name.ends_with(e));
            self.area.states.iter().map(hit).collect()
        };
        let hangs = ends(&[
            "hanging_moss",
            "weeping_vines",
            "weeping_vines_plant",
            "mangrove_propagule",
        ]);
        let lies = ends(&[":snow", "_carpet", "leaf_litter"]);
        if hangs.iter().chain(&lies).any(|&b| b) {
            for (x, z) in (0..sz).flat_map(|z| (0..sx).map(move |x| (x, z))) {
                let at = |y: i32| [self.min[0] + x, self.min[1] + y, self.min[2] + z];
                for y in (0..sy).rev().filter(|&y| hangs[self.state(at(y)) as usize]) {
                    if self.inside(at(y))
                        && (!self.inside(at(y + 1)) || loose.get(self.index(at(y + 1))))
                    {
                        loose.set(self.index(at(y)));
                    }
                }
                for y in (1..sy).filter(|&y| lies[self.state(at(y)) as usize]) {
                    if self.inside(at(y)) && loose.get(self.index(at(y - 1))) {
                        loose.set(self.index(at(y)));
                    }
                }
            }
        }
        Some(loose)
    }

    /// Flood inwards from daylight (and from the cut sides) through anything
    /// that is not a solid cube, for a limited number of steps.
    fn find_visible(&self) -> Bits {
        let [sx, sy, sz] = self.size;
        let mut seen = Bits::new(sx as usize * sy as usize * sz as usize);
        let open = |p: [i32; 3]| !self.baked[self.state(p) as usize].solid_cube;
        let columns: Vec<(i32, i32)> = (0..sz).flat_map(|z| (0..sx).map(move |x| (x, z))).collect();
        let top = self.min[1] + sy - 1;
        let seeds: Vec<[i32; 3]> = columns
            .par_iter()
            .flat_map_iter(|&(x, z)| {
                let (wx, wz) = (self.min[0] + x, self.min[2] + z);
                let mut out = Vec::new();
                if !self.inside([wx, top, wz]) {
                    return out;
                }
                let sky = (top + 1..=self.area.top(wx, wz)).all(|y| open([wx, y, wz]));
                if sky {
                    let mut y = top;
                    while y >= self.min[1] && open([wx, y, wz]) {
                        out.push([wx, y, wz]);
                        y -= 1;
                    }
                }
                if self.opt.cut_faces {
                    let rim = (2..6).any(|d| !self.inside([wx + DIRS[d][0], top, wz + DIRS[d][2]]));
                    for y in self.min[1]..=top {
                        if (rim || y == self.min[1] || y == top) && open([wx, y, wz]) {
                            out.push([wx, y, wz]);
                        }
                    }
                }
                out
            })
            .collect();
        let mut front = Vec::with_capacity(seeds.len());
        for p in seeds {
            let i = self.index(p);
            if !seen.get(i) {
                seen.set(i);
                front.push(p);
            }
        }
        for _ in 0..self.opt.cave_depth {
            let mut next = Vec::new();
            for p in front {
                for d in DIRS {
                    let q = [p[0] + d[0], p[1] + d[1], p[2] + d[2]];
                    if !self.inside(q) {
                        continue;
                    }
                    let i = self.index(q);
                    if !seen.get(i) && open(q) {
                        seen.set(i);
                        next.push(q);
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            front = next;
        }
        seen
    }

    fn tint(
        &self,
        t: Tint,
        [x, y, z]: [i32; 3],
        cache: &mut FxHashMap<(i32, i32, i32, Tint), [u8; 3]>,
    ) -> [u8; 3] {
        match t {
            Tint::None => return [255; 3],
            Tint::Fixed(c) => return c,
            _ => {}
        }
        *cache.entry((x, y >> 2, z, t)).or_insert_with(|| {
            // The same 5×5 blend the game applies at biome borders.
            let (mut sum, mut n) = ([0u32; 3], 0);
            for dz in -2..=2 {
                for dx in -2..=2 {
                    if let Some(b) = self.area.biome(x + dx, y, z + dz) {
                        let c = self.biomes[b as usize].tint(t);
                        (0..3).for_each(|i| sum[i] += c[i] as u32);
                        n += 1;
                    }
                }
            }
            if n == 0 {
                [255; 3]
            } else {
                sum.map(|s| (s / n) as u8)
            }
        })
    }
}

/// Output of one 16³ section, with section-local material and group tables.
#[derive(Default)]
struct Part {
    faces: Vec<Face>,
    mats: Vec<Material>,
    mat_ix: FxHashMap<Material, u32>,
    groups: Vec<String>,
    group_ix: FxHashMap<String, u32>,
    lights: Vec<([i32; 3], StateId)>,
    blocks: u64,
    unsupported: FxHashMap<StateId, u64>,
    merge: FxHashMap<MergeKey, Mask>,
}

#[derive(PartialEq, Eq, Hash, Clone, Copy)]
struct MergeKey {
    dir: u8,
    /// Plane position in 1/4096 blocks, relative to the section.
    plane: i32,
    mat: u32,
    group: u32,
    tint: [u8; 3],
    sky: bool,
    /// Texture corner for each end of the two in-plane axes.
    turn: [i8; 6],
}

impl Part {
    fn mat(&mut self, m: Material) -> u32 {
        *self.mat_ix.entry(m).or_insert_with(|| {
            self.mats.push(m);
            self.mats.len() as u32 - 1
        })
    }
    fn group(&mut self, name: &str) -> u32 {
        if let Some(&i) = self.group_ix.get(name) {
            return i;
        }
        self.groups.push(name.to_string());
        self.group_ix
            .insert(name.to_string(), self.groups.len() as u32 - 1);
        self.groups.len() as u32 - 1
    }
}

pub fn build(
    reg: &Registry,
    dir: &Store,
    sel: &Selection,
    opt: &MeshOptions,
    progress: &(dyn Fn(&str, f32) + Sync),
) -> Result<Mesh> {
    let min: [i32; 3] = std::array::from_fn(|i| sel.min[i].min(sel.max[i]));
    let max: [i32; 3] = std::array::from_fn(|i| sel.min[i].max(sel.max[i]));
    let size: [i32; 3] = std::array::from_fn(|i| max[i] - min[i] + 1);
    let volume = size.iter().map(|&s| s as u64).product::<u64>();
    if size[0] > 8192 || size[2] > 8192 || volume > 6_000_000_000 {
        bail!(
            "that selection is too large ({} × {} × {} blocks); try a smaller piece",
            size[0],
            size[2],
            size[1]
        );
    }
    progress("Reading chunks", 0.0);
    let area = Area::load(
        reg,
        dir,
        [min[0] - 2, min[2] - 2, max[0] + 2, max[2] + 2],
        min[1] - 1,
        &|f| progress("Reading chunks", f),
    )?;
    if area.range().is_none() {
        bail!("there is nothing generated in that area yet");
    }
    progress("Preparing blocks", 0.0);
    let states = area.states.clone();
    let baked: Vec<&Baked> = states.par_iter().map(|s| reg.baked(s)).collect();
    let skip = states
        .iter()
        .zip(&baked)
        .map(|(s, b)| {
            !s.air
                && (opt
                    .skip_layers
                    .iter()
                    .any(|l| l.eq_ignore_ascii_case(b.category.label()))
                    || opt
                        .skip_blocks
                        .iter()
                        .any(|p| glob(p.trim(), s.short()) || glob(p.trim(), &s.name)))
        })
        .collect();
    let columns = sel.polygon.as_ref().filter(|p| p.len() >= 3).map(|poly| {
        let mut b = Bits::new((size[0] * size[2]) as usize);
        for z in 0..size[2] {
            for x in 0..size[0] {
                if in_polygon(poly, (min[0] + x) as f32 + 0.5, (min[2] + z) as f32 + 0.5) {
                    b.set((z * size[0] + x) as usize);
                }
            }
        }
        b
    });
    let modern_random = area.data_version >= 4325;
    let missing_chunks = area.missing_chunks;
    let mut sc = Scene {
        reg,
        area,
        baked,
        skip,
        biomes: reg.biomes.snapshot(),
        opt,
        min,
        size,
        columns,
        visible: None,
        loose: None,
        roof: vec![],
        modern_random,
    };
    if opt.tidy_edges {
        sc.loose = sc.find_loose();
    }
    sc.roof = (0..size[0] * size[2])
        .into_par_iter()
        .map(|i| {
            let (x, z) = (min[0] + i % size[0], min[2] + i / size[0]);
            let mut y = sc.area.top(x, z);
            while y > min[1] {
                let b = sc.baked[sc.state([x, y, z]) as usize];
                if b.cover[1] == [0xffff; 16] || b.cover[0] == [0xffff; 16] || b.fluid.is_some() {
                    break;
                }
                y -= 1;
            }
            y
        })
        .collect();
    if opt.hide_caves {
        progress("Finding what is visible", 0.0);
        sc.visible = Some(sc.find_visible());
    }

    let mut sections = Vec::new();
    for sy in min[1] >> 4..=max[1] >> 4 {
        for sz in min[2] >> 4..=max[2] >> 4 {
            for sx in min[0] >> 4..=max[0] >> 4 {
                sections.push([sx, sy, sz]);
            }
        }
    }
    let total = sections.len();
    let done = std::sync::atomic::AtomicUsize::new(0);
    let parts: Vec<Part> = sections
        .par_iter()
        .map(|s| {
            let p = mesh_section(&sc, *s);
            let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n % 128 == 0 {
                progress("Building faces", n as f32 / total as f32);
            }
            p
        })
        .collect();

    // Stitch the sections together under shared material and group numbers.
    let mut out = Mesh {
        origin: min,
        size,
        ..Default::default()
    };
    let (mut mat_ix, mut group_ix) = (FxHashMap::default(), FxHashMap::default());
    let mut light_blocks = Vec::new();
    let mut unsupported: FxHashMap<String, u64> = FxHashMap::default();
    out.faces
        .reserve_exact(parts.iter().map(|p| p.faces.len()).sum());
    for p in parts {
        let mats: Vec<u32> = p
            .mats
            .iter()
            .map(|m| {
                *mat_ix.entry(*m).or_insert_with(|| {
                    out.materials.push(*m);
                    out.materials.len() as u32 - 1
                })
            })
            .collect();
        let groups: Vec<u32> = p
            .groups
            .into_iter()
            .map(|g| {
                *group_ix.entry(g.clone()).or_insert_with(|| {
                    out.groups.push(g);
                    out.groups.len() as u32 - 1
                })
            })
            .collect();
        out.faces.extend(p.faces.into_iter().map(|mut f| {
            f.mat = mats[f.mat as usize];
            f.group = groups[f.group as usize];
            f
        }));
        light_blocks.extend(p.lights);
        out.stats.blocks += p.blocks;
        for (s, n) in p.unsupported {
            *unsupported
                .entry(states[s as usize].short().to_string())
                .or_default() += n;
        }
    }
    out.lights = cluster_lights(&sc, light_blocks);
    out.stats.faces = out.faces.len();
    out.stats.missing_chunks = missing_chunks;
    out.stats.unsupported = unsupported.into_iter().collect();
    out.stats
        .unsupported
        .sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    if out.faces.is_empty() {
        bail!("nothing is left to export; check the height range and the hidden layers");
    }
    Ok(out)
}

fn mesh_section(sc: &Scene, [sx, sy, sz]: [i32; 3]) -> Part {
    let mut out = Part::default();
    if let Some(s) = sc.area.uniform(sx, sy, sz)
        && (s == AIR || sc.skip[s as usize])
    {
        return out;
    }
    let base = [sx * 16, sy * 16, sz * 16];
    let lo: [i32; 3] = std::array::from_fn(|i| base[i].max(sc.min[i]));
    let hi: [i32; 3] = std::array::from_fn(|i| (base[i] + 15).min(sc.min[i] + sc.size[i] - 1));
    let mut tints = FxHashMap::default();
    let chunk_name = (sc.opt.group == Grouping::Chunks).then(|| format!("Chunk {sx} {sz}"));
    for y in lo[1]..=hi[1] {
        for z in lo[2]..=hi[2] {
            for x in lo[0]..=hi[0] {
                let pos = [x, y, z];
                let id = sc.state(pos);
                if id == AIR || !sc.inside(pos) {
                    continue;
                }
                let b = sc.baked[id as usize];
                out.blocks += 1;
                if b.unsupported {
                    *out.unsupported.entry(id).or_default() += 1;
                }
                let around: [[i32; 3]; 6] = DIRS.map(|d| [x + d[0], y + d[1], z + d[2]]);
                if b.solid_cube
                    && around.iter().all(|&n| match sc.beyond(n) {
                        Beyond::Block(s) => sc.baked[s as usize].solid_cube || !sc.seen(n),
                        Beyond::Cut => false,
                    })
                {
                    continue;
                }
                let state = &sc.area.states[id as usize];
                let group = match (&chunk_name, sc.opt.group) {
                    (Some(n), _) => out.group(n),
                    (_, Grouping::Layers) => out.group(b.category.label()),
                    (_, Grouping::Blocks) => out.group(state.short()),
                    _ => out.group("World"),
                };
                let first = out.faces.len();
                let merged = out.merge.len();
                block_faces(sc, &mut out, pos, id, &around, group, base, &mut tints);
                if b.fluid.is_some() {
                    let g = match sc.opt.group {
                        Grouping::Layers if b.category != Category::Lava => out.group("Water"),
                        Grouping::Blocks if b.category != Category::Lava => out.group("water"),
                        _ => group,
                    };
                    let hide = sc
                        .opt
                        .skip_layers
                        .iter()
                        .any(|l| l.eq_ignore_ascii_case("water"))
                        && b.fluid.unwrap().kind == FluidKind::Water;
                    if !hide {
                        fluid_faces(sc, &mut out, pos, id, g, &mut tints);
                    }
                }
                if b.emit >= 7
                    && (out.faces.len() > first || out.merge.len() > merged || b.solid_cube)
                {
                    out.lights.push((pos, id));
                }
            }
        }
    }
    flush_merged(sc, &mut out, base);
    out
}

fn surface_of(sc: &Scene, q: &Quad) -> Surface {
    let t = sc.reg.assets.tex(q.tex);
    if t.translucent || q.force_translucent && !t.opaque {
        Surface::Translucent
    } else if t.opaque {
        Surface::Solid
    } else {
        Surface::Cutout
    }
}

fn plant_of(b: &Baked, q: &Quad, surface: Surface) -> Plant {
    let tint = q.overlay.map_or(q.tint, |o| o.1);
    match tint {
        Tint::Foliage | Tint::DryFoliage => Plant::Leaf,
        Tint::Grass if surface == Surface::Solid => Plant::Grass,
        Tint::Grass => Plant::Leaf,
        Tint::Fixed([0x61, 0x99, 0x61]) => Plant::Evergreen,
        Tint::Fixed([0x80, 0xa7, 0x55]) => Plant::Leaf,
        _ if b.category == Category::Vegetation && surface == Surface::Cutout => Plant::Evergreen,
        _ => Plant::No,
    }
}

#[allow(clippy::too_many_arguments)]
fn block_faces(
    sc: &Scene,
    out: &mut Part,
    pos: [i32; 3],
    id: StateId,
    around: &[[i32; 3]; 6],
    group: u32,
    base: [i32; 3],
    tints: &mut FxHashMap<(i32, i32, i32, Tint), [u8; 3]>,
) {
    let b = sc.baked[id as usize];
    let me_seen = sc.seen(pos);
    let state = &sc.area.states[id as usize];
    let sky = sc.open_sky(pos);
    let offset = b
        .offset
        .map_or([0.0; 3], |o| plant_offset(pos[0], pos[2], o));
    let mut seed = position_seed(pos[0], pos[1], pos[2]);
    if b.parts.len() > 1 {
        seed = JavaRandom::new(seed).next_long();
    }
    for part in &b.parts {
        // Merged faces need matching texture directions, so skip the random turns.
        let quads = if sc.opt.merge && b.solid_cube {
            &part.choices[0].1
        } else {
            part.pick(&mut JavaRandom::new(seed), sc.modern_random)
        };
        for q in quads.iter() {
            let d = q.dir as usize;
            if q.boundary {
                let mut other_seen = true;
                if let Beyond::Block(n) = sc.beyond(around[d]) {
                    let nb = sc.baked[n as usize];
                    if n != AIR {
                        if hidden_by(q, nb) {
                            continue;
                        }
                        if b.offset.is_none() && covered_by(&q.mask, &nb.cover[opposite(d)]) {
                            // Two see-through faces touching: keep at most one of them.
                            let same = sc.area.states[n as usize].name == state.name;
                            let leaves = state.name.ends_with("leaves") && sc.opt.dense_leaves;
                            if same && !leaves || d % 2 == 0 {
                                continue;
                            }
                        }
                    }
                    other_seen = sc.seen(around[d]);
                }
                if !other_seen && (b.solid_cube || !me_seen) {
                    continue;
                }
            } else if !me_seen {
                continue;
            }
            let surface = surface_of(sc, q);
            let mat = out.mat(Material {
                tex: q.tex,
                overlay: q.overlay.map(|o| o.0),
                emit: q.emit,
                surface,
                plant: plant_of(b, q, surface),
            });
            // With an overlay, the tint belongs to the overlay alone.
            let tint = sc.tint(q.overlay.map_or(q.tint, |o| o.1), pos, tints);
            if sc.opt.merge && q.full && q.boundary && b.offset.is_none() {
                add_merge(out, q, pos, base, (mat, group, tint, sky));
                continue;
            }
            let p = q
                .p
                .map(|c| std::array::from_fn(|i| c[i] + offset[i] + (pos[i] - sc.min[i]) as f32));
            out.faces.push(Face {
                p,
                uv: q.uv,
                tint,
                sky,
                mat,
                group,
            });
        }
    }
}

fn add_merge(
    out: &mut Part,
    q: &Quad,
    pos: [i32; 3],
    base: [i32; 3],
    (mat, group, tint, sky): (u32, u32, [u8; 3], bool),
) {
    let axis = q.dir as usize / 2;
    let axis = [1, 2, 0][axis];
    let (a, b) = face_axes(axis);
    // Texture coordinates as origin + a·U + b·V over the block face.
    let at = |x: f32, y: f32| {
        let i = (0..4)
            .find(|&i| (q.p[i][a] - x).abs() < 0.01 && (q.p[i][b] - y).abs() < 0.01)
            .unwrap();
        q.uv[i]
    };
    let (o, u, v) = (at(0.0, 0.0), at(1.0, 0.0), at(0.0, 1.0));
    let r = |t: f32| t.round() as i8;
    let local: [i32; 3] = std::array::from_fn(|i| pos[i] - base[i]);
    let key = MergeKey {
        dir: q.dir,
        plane: ((local[axis] as f32 + q.p[0][axis]) * 4096.0).round() as i32,
        mat,
        group,
        tint,
        sky,
        turn: [
            r(o[0]),
            r(o[1]),
            r(u[0] - o[0]),
            r(u[1] - o[1]),
            r(v[0] - o[0]),
            r(v[1] - o[1]),
        ],
    };
    out.merge.entry(key).or_insert([0; 16])[local[b] as usize] |= 1 << local[a];
}

fn flush_merged(sc: &Scene, out: &mut Part, base: [i32; 3]) {
    let mut all: Vec<(MergeKey, Mask)> = std::mem::take(&mut out.merge).into_iter().collect();
    all.sort_unstable_by_key(|(k, _)| (k.mat, k.group, k.dir, k.plane, k.tint, k.sky, k.turn));
    for (k, mut rows) in all {
        let axis = [1, 2, 0][k.dir as usize / 2];
        let (a, b) = face_axes(axis);
        for r in 0..16 {
            while rows[r] != 0 {
                let a0 = rows[r].trailing_zeros();
                let w = (rows[r] >> a0).trailing_ones();
                let strip = (((1u32 << w) - 1) << a0) as u16;
                let mut h = 1;
                while r + h < 16 && rows[r + h] & strip == strip {
                    h += 1;
                }
                rows[r..r + h].iter_mut().for_each(|m| *m &= !strip);
                let corner = |i: u32, j: u32| -> (V3, [f32; 2]) {
                    let mut p = [0.0; 3];
                    p[axis] = k.plane as f32 / 4096.0;
                    p[a] = (a0 + i * w) as f32;
                    p[b] = (r as u32 + j * h as u32) as f32;
                    let (s, t) = ((i * w) as f32, (j * h as u32) as f32);
                    let uv = [0, 1].map(|c| {
                        k.turn[c] as f32 + s * k.turn[2 + c] as f32 + t * k.turn[4 + c] as f32
                    });
                    (
                        std::array::from_fn(|i| p[i] + (base[i] - sc.min[i]) as f32),
                        uv,
                    )
                };
                let mut c = [corner(0, 0), corner(1, 0), corner(1, 1), corner(0, 1)];
                let n = crate::model::normal(&c.map(|c| c.0));
                if crate::model::dot(n, DIRS[k.dir as usize].map(|v| v as f32)) < 0.0 {
                    c.reverse();
                }
                out.faces.push(Face {
                    p: c.map(|c| c.0),
                    uv: c.map(|c| c.1),
                    tint: k.tint,
                    sky: k.sky,
                    mat: k.mat,
                    group: k.group,
                });
            }
        }
    }
}

fn fluid_faces(
    sc: &Scene,
    out: &mut Part,
    pos: [i32; 3],
    id: StateId,
    group: u32,
    tints: &mut FxHashMap<(i32, i32, i32, Tint), [u8; 3]>,
) {
    if !sc.seen(pos) {
        return;
    }
    let me = sc.baked[id as usize].fluid.unwrap();
    let at = |dx: i32, dy: i32, dz: i32| {
        sc.baked[sc.area.get(pos[0] + dx, pos[1] + dy, pos[2] + dz) as usize]
    };
    let same = |b: &Baked| b.fluid.is_some_and(|f| f.kind == me.kind);
    // Height of the surface in a neighbouring column; negative for solid ground.
    let height = |dx: i32, dz: i32| {
        let b = at(dx, 0, dz);
        if same(b) {
            if same(at(dx, 1, dz)) {
                1.0
            } else {
                b.fluid.unwrap().height
            }
        } else if b.solid_cube {
            -1.0
        } else {
            0.0
        }
    };
    let own = height(0, 0);
    let corner = |dx: i32, dz: i32| {
        if own >= 1.0 {
            return 1.0;
        }
        let (a, b) = (height(dx, 0), height(0, dz));
        if a >= 1.0 || b >= 1.0 {
            return 1.0;
        }
        let (mut sum, mut w) = (0.0, 0.0);
        let mut add = |h: f32| {
            if h >= 0.8 {
                sum += h * 10.0;
                w += 10.0;
            } else if h >= 0.0 {
                sum += h;
                w += 1.0;
            }
        };
        if a > 0.0 || b > 0.0 {
            let c = height(dx, dz);
            if c >= 1.0 {
                return 1.0;
            }
            add(c);
        }
        add(own);
        add(a);
        add(b);
        sum / w
    };
    let water = me.kind == FluidKind::Water;
    let (nw, sw, se, ne) = (corner(-1, -1), corner(-1, 1), corner(1, 1), corner(1, -1));
    let tint = if water {
        sc.tint(Tint::Water, pos, tints)
    } else {
        [255; 3]
    };
    let surface = if water {
        Surface::Water
    } else {
        Surface::Solid
    };
    let emit = if water { 0 } else { 15 };
    let sky = sc.open_sky(pos);
    let mut push = |p: [V3; 4], uv: [[f32; 2]; 4], flowing: bool| {
        let mat = out.mat(Material {
            tex: sc.reg.fluid_texture(me.kind, flowing),
            overlay: None,
            emit,
            surface,
            plant: Plant::No,
        });
        let p = p.map(|c| std::array::from_fn(|i| c[i] + (pos[i] - sc.min[i]) as f32));
        out.faces.push(Face {
            p,
            uv,
            tint,
            sky,
            mat,
            group,
        });
    };
    // Whether a face towards `d` can be seen at all.
    let shows = |d: usize| {
        let n = [
            pos[0] + DIRS[d][0],
            pos[1] + DIRS[d][1],
            pos[2] + DIRS[d][2],
        ];
        match sc.beyond(n) {
            Beyond::Cut => true,
            Beyond::Block(s) => {
                let b = sc.baked[s as usize];
                !same(b) && b.occlude[opposite(d)] != [0xffff; 16] && sc.seen(n)
                    // Glass against water shows the glass only.
                    && !(d != 1 && b.cover[opposite(d)] == [0xffff; 16])
            }
        }
    };
    if !same(at(0, 1, 0)) || matches!(sc.beyond([pos[0], pos[1] + 1, pos[2]]), Beyond::Cut) {
        let p = [
            [0.0, nw, 0.0],
            [0.0, sw, 1.0],
            [1.0, se, 1.0],
            [1.0, ne, 0.0],
        ];
        let mut flow = [0.0f32; 2];
        for d in 2..6 {
            let (dx, dz) = (DIRS[d][0], DIRS[d][2]);
            let n = at(dx, 0, dz);
            let drop = match n.fluid {
                Some(f) if f.kind == me.kind => me.height - f.height,
                Some(_) => 0.0,
                None if n.solid_cube => 0.0,
                None => match at(dx, -1, dz).fluid {
                    Some(f) if f.kind == me.kind => me.height - (f.height - 8.0 / 9.0),
                    _ => 0.0,
                },
            };
            flow[0] += dx as f32 * drop;
            flow[1] += dz as f32 * drop;
        }
        if flow[0].abs() + flow[1].abs() < 1e-4 {
            push(p, [[0.0, 0.0], [0.0, 1.0], [1.0, 1.0], [1.0, 0.0]], false);
        } else {
            let a = flow[1].atan2(flow[0]) - std::f32::consts::FRAC_PI_2;
            let (s, c) = (a.sin() * 0.25, a.cos() * 0.25);
            let uv = [
                [-c - s, -c + s],
                [-c + s, c + s],
                [c + s, c - s],
                [c - s, -c - s],
            ];
            push(p, uv.map(|t| t.map(|v| v + 0.5)), true);
        }
    }
    if shows(0) {
        let y = 0.001;
        let p = [[0.0, y, 1.0], [0.0, y, 0.0], [1.0, y, 0.0], [1.0, y, 1.0]];
        push(p, [[0.0, 0.0], [0.0, 1.0], [1.0, 1.0], [1.0, 0.0]], false);
    }
    // Sides: top-left, bottom-left, bottom-right, top-right seen from outside.
    let sides = [
        (2, [1.0, 0.0], ne, [0.0, 0.0], nw),
        (3, [0.0, 1.0], sw, [1.0, 1.0], se),
        (4, [0.0, 0.0], nw, [0.0, 1.0], sw),
        (5, [1.0, 1.0], se, [1.0, 0.0], ne),
    ];
    for (d, l, hl, r, hr) in sides {
        if !shows(d) {
            continue;
        }
        // A hair inside the block, clear of whatever stands next to it.
        let n = DIRS[d];
        let at = |c: [f32; 2], y: f32| [c[0] - n[0] as f32 * 0.001, y, c[1] - n[2] as f32 * 0.001];
        let uv = [
            [0.0, (1.0 - hl) / 2.0],
            [0.0, 0.5],
            [0.5, 0.5],
            [0.5, (1.0 - hr) / 2.0],
        ];
        push([at(l, hl), at(l, 0.001), at(r, 0.001), at(r, hr)], uv, true);
    }
}

/// One lamp per cluster of nearby light blocks of the same kind.
fn cluster_lights(sc: &Scene, blocks: Vec<([i32; 3], StateId)>) -> Vec<Light> {
    let mut cells: FxHashMap<([i32; 3], &str), (Vec<[i32; 3]>, StateId)> = FxHashMap::default();
    for (p, s) in blocks {
        let cell = p.map(|v| v.div_euclid(4));
        let e = cells
            .entry((cell, sc.area.states[s as usize].short()))
            .or_insert((vec![], s));
        e.0.push(p);
    }
    let mut colors: FxHashMap<StateId, [f32; 3]> = FxHashMap::default();
    let mut out: Vec<Light> = cells
        .into_values()
        .map(|(ps, s)| {
            let n = ps.len() as f32;
            let mut pos = [0.0; 3];
            for p in &ps {
                for i in 0..3 {
                    pos[i] += ((p[i] - sc.min[i]) as f32 + if i == 1 { 0.7 } else { 0.5 }) / n;
                }
            }
            let color = *colors.entry(s).or_insert_with(|| glow_color(sc, s));
            Light {
                pos,
                color,
                level: sc.baked[s as usize].emit,
                count: ps.len() as u32,
            }
        })
        .collect();
    out.sort_by(|a, b| {
        (b.level, b.count)
            .cmp(&(a.level, a.count))
            .then(a.pos.partial_cmp(&b.pos).unwrap())
    });
    out
}

/// Average colour of the bright texels of a light-giving block.
fn glow_color(sc: &Scene, s: StateId) -> [f32; 3] {
    let b = sc.baked[s as usize];
    let mut tex: FxHashSet<TexId> = b
        .parts
        .iter()
        .flat_map(|p| p.choices[0].1.iter().map(|q| q.tex))
        .collect();
    if b.category == Category::Lava {
        tex.insert(sc.reg.fluid_texture(FluidKind::Lava, false));
    }
    let (mut sum, mut w) = ([0.0f32; 3], 1e-6f32);
    for t in tex {
        let t = sc.reg.assets.tex(t);
        for p in t.rgba.chunks_exact(4) {
            let g = glow_weight([p[0], p[1], p[2], p[3]]);
            for i in 0..3 {
                sum[i] += (p[i] as f32 / 255.0).powf(2.2) * g;
            }
            w += g;
        }
    }
    let c = sum.map(|v| v / w);
    let m = c.iter().cloned().fold(0.05, f32::max);
    c.map(|v| v / m)
}

/// How strongly one texel of a light block glows. Torches have sticks and lit
/// furnaces have stone around the fire; only the bright, colourful part shines.
pub fn glow_weight([r, g, b, a]: [u8; 4]) -> f32 {
    let (hi, lo) = (
        r.max(g).max(b) as f32 / 255.0,
        r.min(g).min(b) as f32 / 255.0,
    );
    let sat = (hi - lo) / hi.max(0.01);
    let ramp = |v: f32, a: f32, b: f32| {
        let t = ((v - a) / (b - a)).clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    };
    let need = 0.82 - 0.22 * sat;
    ramp(hi, need - 0.12, need + 0.1) * a as f32 / 255.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcards() {
        assert!(glob("*_ore", "deepslate_iron_ore"));
        assert!(glob("oak_*", "oak_planks"));
        assert!(glob("*glass*", "red_stained_glass_pane"));
        assert!(glob("stone", "stone") && !glob("stone", "stone_bricks"));
        assert!(!glob("*_ore", "ore_washer"));
    }

    #[test]
    fn polygon_membership() {
        let tri = [[0.0, 0.0], [10.0, 0.0], [0.0, 10.0]];
        assert!(in_polygon(&tri, 2.0, 2.0));
        assert!(!in_polygon(&tri, 8.0, 8.0));
    }

    #[test]
    fn torch_flames_glow_and_sticks_do_not() {
        assert!(glow_weight([255, 216, 0, 255]) > 0.9);
        assert!(glow_weight([110, 84, 50, 255]) < 0.05);
        assert!(glow_weight([140, 140, 140, 255]) < 0.05);
    }
}
