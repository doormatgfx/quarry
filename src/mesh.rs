//! From blocks to faces: what is selected, what can be seen, and the quads that
//! are left.

use crate::area::Area;
use crate::assets::TexId;
use crate::biome::Biome;
use crate::creatures::{self, CFace, Figure, Maker, Person, SignText};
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
    /// Join neighbouring faces that are exactly alike. The picture stays the same.
    pub join: bool,
    /// Also drop the random texture turns, so whole flat areas join.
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
    /// Look players' own skins up at Mojang. Off, they all look like Steve.
    pub player_skins: bool,
}

impl Default for MeshOptions {
    fn default() -> Self {
        Self {
            hide_caves: true,
            cave_depth: 24,
            cut_faces: true,
            join: true,
            merge: false,
            tidy_edges: true,
            dense_leaves: true,
            group: Grouping::Layers,
            skip_layers: vec![],
            skip_blocks: vec![],
            player_skins: false,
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

/// Random texture turns that the material makes, block by block, so that the
/// faces themselves can be joined.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Turns {
    #[default]
    No,
    /// Any of the four quarter turns.
    Quarter,
    /// Mirrored along either side, or both.
    Flips,
    MirrorU,
    MirrorV,
    /// Upright or upside down.
    Half,
    /// All eight ways a square fits on itself.
    Any,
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
    pub turns: Turns,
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

/// Where a mob, player or decoration stands, for the object made from it.
#[derive(Clone, Debug)]
pub struct Stand {
    pub group: u32,
    /// Relative to the selection's origin, in the game's axes.
    pub origin: V3,
    /// `Players`, `Creatures` or `Details`.
    pub kind: &'static str,
}

/// A name floating over someone's head.
#[derive(Clone, Debug)]
pub struct Label {
    pub text: String,
    pub pos: V3,
}

/// What a world holds besides its chunks, handed to the mesher by whoever knows.
pub struct Extras<'a> {
    pub people: &'a [Person],
    /// The colours of a filled map, by its number.
    pub map: &'a (dyn Fn(i64) -> Option<Vec<u8>> + Sync),
}

impl Extras<'static> {
    pub fn none() -> Self {
        Self {
            people: &[],
            map: &|_| None,
        }
    }
}

#[derive(Default)]
pub struct Mesh {
    pub faces: Vec<Face>,
    pub materials: Vec<Material>,
    pub groups: Vec<String>,
    pub stands: Vec<Stand>,
    pub labels: Vec<Label>,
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
    pub players: usize,
    pub creatures: usize,
    pub details: usize,
    /// Mobs Quarry has no shape for, with counts.
    pub undrawn: Vec<(String, u64)>,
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
    /// With `merge`: the turns each state's model choices give its six faces.
    turns: Vec<Option<[Turns; 6]>>,
    /// States removed by the layer and block filters.
    skip: Vec<bool>,
    biomes: Vec<Biome>,
    opt: &'a MeshOptions,
    /// The whole selection.
    min: [i32; 3],
    size: [i32; 3],
    /// The part of it being worked on: one tile and what its edges depend on.
    /// `visible`, `loose` and `roof` cover just this.
    wmin: [i32; 3],
    wsize: [i32; 3],
    /// The columns this tile makes faces for: x0, z0, x1, z1.
    core: [i32; 4],
    /// Columns inside a lasso or circle.
    columns: Option<&'a Bits>,
    visible: Option<Bits>,
    /// Blocks removed by `tidy_edges`.
    loose: Option<Bits>,
    /// Per column: height of the highest block that keeps rain off.
    roof: Vec<i32>,
    modern_random: bool,
    /// Blocks that wear another texture than their kind does: banners with patterns.
    swap: FxHashMap<[i32; 3], (TexId, TexId)>,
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
    fn in_window(&self, p: [i32; 3]) -> bool {
        (0..3).all(|i| p[i] >= self.wmin[i] && p[i] < self.wmin[i] + self.wsize[i])
    }
    fn in_core(&self, [x, _, z]: [i32; 3]) -> bool {
        x >= self.core[0] && z >= self.core[1] && x <= self.core[2] && z <= self.core[3]
    }
    /// Place of a block of the window in `visible` and `loose`.
    fn index(&self, p: [i32; 3]) -> usize {
        let r = [p[0] - self.wmin[0], p[1] - self.wmin[1], p[2] - self.wmin[2]];
        (r[1] as usize * self.wsize[2] as usize + r[2] as usize) * self.wsize[0] as usize
            + r[0] as usize
    }
    fn state(&self, [x, y, z]: [i32; 3]) -> StateId {
        let s = self.area.get(x, y, z);
        let loose = self
            .loose
            .as_ref()
            .is_some_and(|l| {
                self.in_window([x, y, z]) && self.inside([x, y, z]) && l.get(self.index([x, y, z]))
            });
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
            Some(v) if self.in_window(p) && self.inside(p) => v.get(self.index(p)),
            _ => true,
        }
    }

    fn open_sky(&self, [x, y, z]: [i32; 3]) -> bool {
        let (rx, rz) = (x - self.wmin[0], z - self.wmin[2]);
        if rx < 0 || rz < 0 || rx >= self.wsize[0] || rz >= self.wsize[2] {
            return true;
        }
        y >= self.roof[(rz * self.wsize[0] + rx) as usize]
    }

    /// Columns of the window within `reach` of a column outside the selection.
    fn edge_band(&self, reach: i32) -> Option<Bits> {
        let (w, d) = (self.wsize[0] as usize, self.wsize[2] as usize);
        let r = reach as usize;
        let (x0, z0) = (self.wmin[0] - reach, self.wmin[2] - reach);
        let (ew, ed) = (w + 2 * r, d + 2 * r);
        let end = [self.min[0] + self.size[0], self.min[2] + self.size[2]];
        if self.columns.is_none()
            && x0 >= self.min[0]
            && z0 >= self.min[2]
            && x0 + ew as i32 <= end[0]
            && z0 + ed as i32 <= end[1]
        {
            return None;
        }
        // Along x first, then along z.
        let rows: Vec<Vec<bool>> = (0..ed)
            .into_par_iter()
            .map(|j| {
                let z = z0 + j as i32;
                let mut pre = vec![0u32; ew + 1];
                for i in 0..ew {
                    pre[i + 1] = pre[i] + !self.inside([x0 + i as i32, self.min[1], z]) as u32;
                }
                (0..w).map(|x| pre[x + 2 * r + 1] > pre[x]).collect()
            })
            .collect();
        let mut out = Bits::new(w * d);
        let mut any = false;
        let mut pre = vec![0u32; ed + 1];
        for x in 0..w {
            for j in 0..ed {
                pre[j + 1] = pre[j] + rows[j][x] as u32;
            }
            for z in 0..d {
                if pre[z + 2 * r + 1] > pre[z] {
                    out.set(z * w + x);
                    any = true;
                }
            }
        }
        any.then_some(out)
    }

    /// Trunks and leaves at the edge of the selection that no longer reach the
    /// ground inside it. Further in than a tree is wide, every tree is whole.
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
        let floats = hangs.iter().chain(&lies).any(|&b| b);
        let band = self.edge_band(EDGE);
        if band.is_none() && !floats {
            return None;
        }
        let is_tree = |p: [i32; 3]| tree[self.state(p) as usize];
        let [sx, sy, sz] = self.wsize;
        let mut loose = Bits::new(sx as usize * sy as usize * sz as usize);
        if let Some(band) = &band {
            let near = |q: [i32; 3]| {
                self.in_window(q)
                    && band.get(((q[2] - self.wmin[2]) * sx + q[0] - self.wmin[0]) as usize)
            };
            let all: Vec<([i32; 3], bool)> = (0..sz)
                .into_par_iter()
                .flat_map_iter(|z| {
                    let mut out = Vec::new();
                    for x in (0..sx).filter(|x| band.get((z * sx + x) as usize)) {
                        for y in 0..sy {
                            let p = [self.wmin[0] + x, self.wmin[1] + y, self.wmin[2] + z];
                            if !self.inside(p) || !is_tree(p) {
                                continue;
                            }
                            let below = self.state([p[0], p[1] - 1, p[2]]);
                            let trunk = !self.area.states[self.state(p) as usize]
                                .name
                                .ends_with("_leaves");
                            let rooted = trunk
                                && (y == 0
                                    || self.baked[below as usize].solid_cube
                                        && !tree[below as usize]);
                            // Or it hangs on to a tree further in, which stands.
                            let held = || {
                                (0..27).any(|i| {
                                    let q = [p[0] + i % 3 - 1, p[1] + i / 3 % 3 - 1, p[2] + i / 9 - 1];
                                    self.inside(q) && !near(q) && is_tree(q)
                                })
                            };
                            out.push((p, rooted || held()));
                        }
                    }
                    out
                })
                .collect();
            all.iter().for_each(|(p, _)| loose.set(self.index(*p)));
            let mut stack: Vec<[i32; 3]> = all.into_iter().filter(|s| s.1).map(|s| s.0).collect();
            stack.iter().for_each(|p| loose.clear(self.index(*p)));
            while let Some(p) = stack.pop() {
                for i in 0..27 {
                    let q = [p[0] + i % 3 - 1, p[1] + i / 3 % 3 - 1, p[2] + i / 9 - 1];
                    if self.in_window(q) && self.inside(q) && loose.get(self.index(q)) {
                        loose.clear(self.index(q));
                        stack.push(q);
                    }
                }
            }
        }
        // Moss below and snow on top of removed leaves go with them.
        if floats {
            for (x, z) in (0..sz).flat_map(|z| (0..sx).map(move |x| (x, z))) {
                let at = |y: i32| [self.wmin[0] + x, self.wmin[1] + y, self.wmin[2] + z];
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
        let [sx, sy, sz] = self.wsize;
        let mut seen = Bits::new(sx as usize * sy as usize * sz as usize);
        let open = |p: [i32; 3]| !self.baked[self.state(p) as usize].solid_cube;
        let top = self.min[1] + sy - 1;
        let column = |i: usize| (self.wmin[0] + i as i32 % sx, self.wmin[2] + i as i32 / sx);
        // Per column, the lowest block that daylight falls straight into.
        let low: Vec<i32> = (0..(sx * sz) as usize)
            .into_par_iter()
            .map(|i| {
                let (wx, wz) = column(i);
                if !self.inside([wx, top, wz])
                    || !(top + 1..=self.area.top(wx, wz)).all(|y| open([wx, y, wz]))
                {
                    return top + 1;
                }
                let mut y = top;
                while y >= self.min[1] && open([wx, y, wz]) {
                    y -= 1;
                }
                y + 1
            })
            .collect();
        let at = |x: i32, z: i32| {
            if x < 0 || z < 0 || x >= sx || z >= sz {
                i32::MIN
            } else {
                low[(z * sx + x) as usize]
            }
        };
        let mut front: Vec<u32> = Vec::new();
        for i in 0..low.len() {
            let (x, z) = (i as i32 % sx, i as i32 / sx);
            let (wx, wz) = column(i);
            // All of the open air is seen, but only the blocks of it beside
            // lower ground can lead anywhere new.
            let beside = at(x - 1, z).max(at(x + 1, z)).max(at(x, z - 1)).max(at(x, z + 1));
            for y in low[i]..=top {
                let j = self.index([wx, y, wz]);
                seen.set(j);
                if y < beside {
                    front.push(j as u32);
                }
            }
        }
        if self.opt.cut_faces {
            for i in 0..low.len() {
                let (wx, wz) = column(i);
                if !self.inside([wx, top, wz]) {
                    continue;
                }
                let rim = (2..6).any(|d| !self.inside([wx + DIRS[d][0], top, wz + DIRS[d][2]]));
                let mut seed = |y: i32| {
                    let j = self.index([wx, y, wz]);
                    if !seen.get(j) && open([wx, y, wz]) {
                        seen.set(j);
                        front.push(j as u32);
                    }
                };
                if rim {
                    (self.min[1]..=top).for_each(&mut seed);
                } else {
                    seed(self.min[1]);
                    seed(top);
                }
            }
        }
        let place = |j: u32| {
            let (x, r) = (j as usize % sx as usize, j as usize / sx as usize);
            [
                self.wmin[0] + x as i32,
                self.wmin[1] + (r / sz as usize) as i32,
                self.wmin[2] + (r % sz as usize) as i32,
            ]
        };
        for _ in 0..self.opt.cave_depth {
            let mut next = Vec::new();
            for j in front {
                let p = place(j);
                for d in DIRS {
                    let q = [p[0] + d[0], p[1] + d[1], p[2] + d[2]];
                    if !self.in_window(q) || !self.inside(q) {
                        continue;
                    }
                    let i = self.index(q);
                    if !seen.get(i) && open(q) {
                        seen.set(i);
                        next.push(i as u32);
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
    /// Faces waiting in `merge`.
    waiting: u32,
}

#[derive(PartialEq, Eq, Hash, Clone, Copy)]
struct MergeKey {
    dir: u8,
    /// Plane position: whole blocks from the section's corner, and the rest as float bits.
    plane: (i32, u32),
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

/// Columns along one side of a tile: one region file.
const TILE: i32 = 512;
/// Selections no wider than this are done in one piece.
const WHOLE: i32 = 768;
/// How far in from the edge of the selection a tree can have lost its trunk.
const EDGE: i32 = 24;

/// Tile size and the largest undivided selection. `QUARRY_TILE` forces small
/// tiles, to check that they give the same result as one piece.
fn tiling() -> (i32, i32) {
    match std::env::var("QUARRY_TILE").ok().and_then(|v| v.parse::<i32>().ok()) {
        Some(n) if n >= 16 => (n / 16 * 16, 0),
        _ => (TILE, WHOLE),
    }
}

/// Whether a selection is worked on in pieces. Such a one bound for Blender
/// gets `merge` by itself: the materials there make up for the joined faces.
pub fn in_pieces(sel: &Selection) -> bool {
    let whole = tiling().1;
    (0..3).step_by(2).any(|i| sel.max[i] - sel.min[i] + 1 > whole)
}

/// Takes the faces of one tile. The mesh holds everything else found so far;
/// the pair is the tile's place in the grid, when there is more than one.
pub type Sink<'a> = dyn FnMut(&Mesh, Vec<Face>, Option<[i32; 2]>) -> Result<()> + 'a;

/// Names given and mobs skipped so far, across tiles.
#[derive(Default)]
struct Tally {
    names: FxHashMap<String, u32>,
    undrawn: FxHashMap<String, u64>,
}

/// The whole selection as one mesh in memory.
pub fn build(
    reg: &Registry,
    dir: &Store,
    sel: &Selection,
    opt: &MeshOptions,
    extras: &Extras,
    progress: &(dyn Fn(&str, f32) + Sync),
) -> Result<Mesh> {
    let mut parts: Vec<Vec<Face>> = Vec::new();
    let mut out = build_tiles(reg, dir, sel, opt, extras, progress, &mut |_, faces, _| {
        parts.push(faces);
        Ok(())
    })?;
    out.faces = if parts.len() == 1 {
        parts.pop().unwrap()
    } else {
        let mut all = Vec::with_capacity(parts.iter().map(Vec::len).sum());
        parts.into_iter().for_each(|p| all.extend(p));
        all
    };
    Ok(out)
}

/// Mesh a selection of any size, handing the faces over tile by tile so that
/// memory stays bounded. The returned mesh has everything but the faces.
pub fn build_tiles(
    reg: &Registry,
    dir: &Store,
    sel: &Selection,
    opt: &MeshOptions,
    extras: &Extras,
    progress: &(dyn Fn(&str, f32) + Sync),
    sink: &mut Sink,
) -> Result<Mesh> {
    let min: [i32; 3] = std::array::from_fn(|i| sel.min[i].min(sel.max[i]));
    let max: [i32; 3] = std::array::from_fn(|i| sel.min[i].max(sel.max[i]));
    let size: [i32; 3] = std::array::from_fn(|i| max[i] - min[i] + 1);
    if size[0] > 16384 || size[2] > 16384 {
        bail!(
            "that selection is too large ({} × {} × {} blocks); 16384 blocks a side is the most",
            size[0],
            size[2],
            size[1]
        );
    }
    let columns = sel.polygon.as_ref().filter(|p| p.len() >= 3).map(|poly| {
        let mut b = Bits::new(size[0] as usize * size[2] as usize);
        for z in 0..size[2] {
            let row: Vec<bool> = (0..size[0])
                .into_par_iter()
                .map(|x| in_polygon(poly, (min[0] + x) as f32 + 0.5, (min[2] + z) as f32 + 0.5))
                .collect();
            for (x, _) in row.iter().enumerate().filter(|(_, hit)| **hit) {
                b.set(z as usize * size[0] as usize + x);
            }
        }
        b
    });
    let (tile, whole) = tiling();
    let split = size[0] > whole || size[2] > whole;
    let cores: Vec<([i32; 2], [i32; 4])> = if split {
        let (tx0, tz0) = (min[0].div_euclid(tile), min[2].div_euclid(tile));
        (tz0..=max[2].div_euclid(tile))
            .flat_map(|tz| (tx0..=max[0].div_euclid(tile)).map(move |tx| (tx, tz)))
            .map(|(tx, tz)| {
                let core = [
                    min[0].max(tx * tile),
                    min[2].max(tz * tile),
                    max[0].min(tx * tile + tile - 1),
                    max[2].min(tz * tile + tile - 1),
                ];
                ([tx - tx0, tz - tz0], core)
            })
            .filter(|(_, c)| {
                // A lasso leaves the corners of its rectangle empty.
                columns.as_ref().is_none_or(|b| {
                    (c[1]..=c[3]).any(|z| {
                        (c[0]..=c[2]).any(|x| {
                            b.get((z - min[2]) as usize * size[0] as usize + (x - min[0]) as usize)
                        })
                    })
                })
            })
            .collect()
    } else {
        vec![([0, 0], [min[0], min[2], max[0], max[2]])]
    };
    // What a tile's own columns depend on beyond them: how far daylight is
    // followed into caves, and how far a tree at the edge can reach.
    let margin = [
        2,
        if opt.hide_caves { opt.cave_depth as i32 } else { 0 },
        if opt.tidy_edges { EDGE * 2 } else { 0 },
    ]
    .into_iter()
    .max()
    .unwrap();

    let mut out = Mesh {
        origin: min,
        size,
        ..Default::default()
    };
    let (mut mat_ix, mut group_ix) = (FxHashMap::default(), FxHashMap::default());
    let mut unsupported: FxHashMap<String, u64> = FxHashMap::default();
    let mut tally = Tally::default();
    let mut regions = crate::area::Regions::default();
    let (mut found, mut total) = (false, 0usize);
    let wants = |layer: &str| !opt.skip_layers.iter().any(|l| l.eq_ignore_ascii_case(layer));
    let count = cores.len();
    for (t, (place, core)) in cores.iter().enumerate() {
        let piece = format!("Piece {} of {count}", t + 1);
        // One bar for the whole job when it comes in pieces.
        let say = |stage: &str, f: f32, of: [f32; 2]| {
            if split {
                progress(&piece, (t as f32 + of[0] + f * (of[1] - of[0])) / count as f32)
            } else {
                progress(stage, f)
            }
        };
        let (wlo, whi) = if split {
            (
                [min[0].max(core[0] - margin), min[2].max(core[1] - margin)],
                [max[0].min(core[2] + margin), max[2].min(core[3] + margin)],
            )
        } else {
            ([min[0], min[2]], [max[0], max[2]])
        };
        say("Reading chunks", 0.0, [0.0, 0.45]);
        let area = Area::load_with(
            reg,
            dir,
            [wlo[0] - 2, wlo[1] - 2, whi[0] + 2, whi[1] + 2],
            min[1] - 1,
            true,
            &|f| say("Reading chunks", f, [0.0, 0.45]),
            &mut regions,
        )?;
        if area.range().is_none() {
            continue;
        }
        found = true;
        say("Preparing blocks", 0.0, [0.45, 0.5]);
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
        let modern_random = area.data_version >= 4325;
        out.stats.missing_chunks += area.missing_in(*core);
        let wmin = [wlo[0], min[1], wlo[1]];
        let wsize = [whi[0] - wlo[0] + 1, size[1], whi[1] - wlo[1] + 1];
        let turns = match opt.merge {
            true => baked.iter().map(|b| turns_of(b)).collect(),
            false => vec![],
        };
        let mut sc = Scene {
            reg,
            area,
            baked,
            turns,
            skip,
            biomes: reg.biomes.snapshot(),
            opt,
            min,
            size,
            wmin,
            wsize,
            core: *core,
            columns: columns.as_ref(),
            visible: None,
            loose: None,
            roof: vec![],
            modern_random,
            swap: Default::default(),
        };
        let maker = Maker {
            reg,
            origin: min,
            map: extras.map,
        };
        if wants("details") {
            sc.swap = banner_swaps(&sc, &maker);
        }
        if opt.tidy_edges {
            sc.loose = sc.find_loose();
        }
        sc.roof = (0..wsize[0] * wsize[2])
            .into_par_iter()
            .map(|i| {
                let (x, z) = (wmin[0] + i % wsize[0], wmin[2] + i / wsize[0]);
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
            say("Finding what is visible", 0.0, [0.5, 0.6]);
            sc.visible = Some(sc.find_visible());
        }

        let mut sections = Vec::new();
        for sy in min[1] >> 4..=max[1] >> 4 {
            for sz in core[1] >> 4..=core[3] >> 4 {
                for sx in core[0] >> 4..=core[2] >> 4 {
                    sections.push([sx, sy, sz]);
                }
            }
        }
        let all = sections.len();
        let done = std::sync::atomic::AtomicUsize::new(0);
        let parts: Vec<Part> = sections
            .par_iter()
            .map(|s| {
                let p = mesh_section(&sc, *s);
                let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if n % 128 == 0 {
                    say("Building faces", n as f32 / all as f32, [0.6, 1.0]);
                }
                p
            })
            .collect();

        // Stitch the sections together under shared material and group numbers.
        let mut light_blocks = Vec::new();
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
        out.lights.extend(cluster_lights(&sc, light_blocks));
        add_figures(&sc, &maker, extras, &wants, &mut out, &mut mat_ix, &mut group_ix, &mut tally);
        drop(sc);
        let faces = std::mem::take(&mut out.faces);
        total += faces.len();
        if !faces.is_empty() {
            sink(&out, faces, split.then_some(*place))?;
        }
    }
    if !found {
        bail!("there is nothing generated in that area yet");
    }
    out.lights.sort_by(|a, b| {
        (b.level, b.count)
            .cmp(&(a.level, a.count))
            .then(a.pos.partial_cmp(&b.pos).unwrap())
    });
    out.stats.faces = total;
    out.stats.unsupported = unsupported.into_iter().collect();
    out.stats
        .unsupported
        .sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    out.stats.undrawn = tally.undrawn.into_iter().collect();
    out.stats.undrawn.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    if total == 0 {
        bail!("nothing is left to export; check the height range and the hidden layers");
    }
    Ok(out)
}

/// Cloth textures for the banners that carry patterns.
fn banner_swaps(sc: &Scene, maker: &Maker) -> FxHashMap<[i32; 3], (TexId, TexId)> {
    let mut out = FxHashMap::default();
    let Some(cloth) = sc.reg.assets.first(&["entity/banner/base", "entity/banner_base"]) else {
        return out;
    };
    for b in sc.area.block_things.iter().filter(|b| b.id == "banner") {
        let patterns = creatures::banner_patterns(&b.data);
        let state = &sc.area.states[sc.area.get(b.pos[0], b.pos[1], b.pos[2]) as usize];
        let color = state.short().trim_end_matches("_banner").trim_end_matches("_wall");
        if patterns.is_empty() || !sc.inside(b.pos) {
            continue;
        }
        if let Some(t) = crate::entity_models::dye(color).and_then(|c| maker.banner(c, &patterns)) {
            out.insert(b.pos, (cloth, t));
        }
    }
    out
}

/// What the signs in the selection say, front and back.
fn sign_texts(sc: &Scene) -> Vec<SignText> {
    use crate::things::{flag, plain_text, text};
    let mut out = Vec::new();
    for b in sc.area.block_things.iter().filter(|b| b.id.contains("sign")) {
        let state = &sc.area.states[sc.area.get(b.pos[0], b.pos[1], b.pos[2]) as usize];
        let name = state.short();
        if !name.ends_with("_sign") || name.ends_with("hanging_sign") || !sc.inside(b.pos) || !sc.in_core(b.pos) || !sc.seen(b.pos) {
            continue;
        }
        let wall = name.ends_with("_wall_sign");
        let angle = if wall {
            crate::entity_models::yaw_of(state.prop("facing").unwrap_or("north"))
        } else {
            state.prop("rotation").and_then(|r| r.parse::<f32>().ok()).unwrap_or(0.0) * 22.5
        };
        let mut side = |lines: [String; 4], color: Option<&str>, glow: bool, back: bool| {
            out.push(SignText {
                pos: b.pos,
                wall,
                angle,
                back,
                lines,
                color: creatures::sign_ink(color, glow),
                glow,
            });
        };
        let d = &b.data;
        if d.get("Text1").is_some() {
            let lines = ["Text1", "Text2", "Text3", "Text4"].map(|k| d.get(k).map(plain_text).unwrap_or_default());
            side(lines, text(d, "Color"), flag(d, "GlowingText"), false);
        }
        for (key, back) in [("front_text", false), ("back_text", true)] {
            let Some(t) = d.get(key) else { continue };
            let m = t.get("messages").and_then(|m| m.as_array());
            let lines = std::array::from_fn(|i| m.and_then(|m| m.get(i)).map(plain_text).unwrap_or_default());
            side(lines, text(t, "color"), flag(t, "has_glowing_text"), back);
        }
    }
    out
}

/// Players, mobs and decorations, each as a group of faces of its own.
fn add_figures(
    sc: &Scene,
    maker: &Maker,
    extras: &Extras,
    wants: &dyn Fn(&str) -> bool,
    out: &mut Mesh,
    mat_ix: &mut FxHashMap<Material, u32>,
    group_ix: &mut FxHashMap<String, u32>,
    tally: &mut Tally,
) {
    let here = |p: [f64; 3]| {
        let cell = [p[0].floor() as i32, (p[1] + 0.3).floor() as i32, p[2].floor() as i32];
        sc.inside(cell) && sc.in_core(cell) && sc.seen(cell)
    };
    let mut figures: Vec<Figure> = Vec::new();
    if wants("players") {
        figures.extend(extras.people.iter().filter(|p| here(p.pos)).map(|p| maker.person(p)));
    }
    let made: Vec<Result<Figure, &str>> = sc
        .area
        .things
        .par_iter()
        .filter(|t| here(t.pos))
        .map(|t| maker.thing(t).ok_or(t.id.as_str()))
        .collect();
    for m in made {
        match m {
            Ok(f) if wants(f.kind) => figures.push(f),
            Ok(_) => {}
            // Dropped items, arrows and the like are not what anyone misses.
            Err(id) if matches!(id, "item" | "experience_orb" | "arrow" | "falling_block" | "area_effect_cloud" | "marker" | "text_display" | "item_display" | "block_display" | "interaction") => {}
            Err(id) => *tally.undrawn.entry(id.to_string()).or_default() += 1,
        }
    }
    if wants("details") {
        figures.extend(maker.sign_text(&sign_texts(sc)));
    }
    stand_figures(sc.reg, figures, out, mat_ix, group_ix, &mut tally.names);
}

/// Give every figure its own group of faces and a place to stand.
fn stand_figures(
    reg: &Registry,
    figures: Vec<Figure>,
    out: &mut Mesh,
    mat_ix: &mut FxHashMap<Material, u32>,
    group_ix: &mut FxHashMap<String, u32>,
    names: &mut FxHashMap<String, u32>,
) {
    // Past a few hundred, one object each would only clutter the file.
    let crowd = figures.len() > 600;
    for fig in figures {
        match fig.kind {
            "Players" => out.stats.players += 1,
            "Creatures" => out.stats.creatures += 1,
            _ => out.stats.details += 1,
        }
        if let Some(text) = fig.label {
            out.labels.push(Label {
                text,
                pos: [fig.origin[0], fig.origin[1] + fig.height + 0.3, fig.origin[2]],
            });
        }
        let merged = crowd && fig.kind != "Players";
        let name = if merged {
            fig.name.clone()
        } else {
            let n = names.entry(fig.name.clone()).or_default();
            *n += 1;
            if *n > 1 { format!("{} {n}", fig.name) } else { fig.name.clone() }
        };
        let fresh = !group_ix.contains_key(&name);
        let group = *group_ix.entry(name.clone()).or_insert_with(|| {
            out.groups.push(name);
            out.groups.len() as u32 - 1
        });
        if fresh {
            out.stands.push(Stand {
                group,
                origin: if merged { [0.0; 3] } else { fig.origin },
                kind: fig.kind,
            });
        }
        for CFace { p, uv, tex, tint, surface, emit } in fig.faces {
            let t = reg.assets.tex(tex);
            let surface = surface.unwrap_or(if t.translucent {
                Surface::Translucent
            } else if t.opaque {
                Surface::Solid
            } else {
                Surface::Cutout
            });
            let m = Material {
                tex,
                overlay: None,
                emit,
                surface,
                plant: Plant::No,
                turns: Turns::No,
            };
            let mat = *mat_ix.entry(m).or_insert_with(|| {
                out.materials.push(m);
                out.materials.len() as u32 - 1
            });
            out.faces.push(Face {
                p,
                uv,
                tint,
                sky: false,
                mat,
                group,
            });
        }
    }
}

/// One of everything in a row, to look the models over:
/// `QUARRY_WORLD=<world> QUARRY_OUT=<folder> cargo test --release zoo -- --ignored --nocapture`
#[cfg(test)]
mod zoo {
    use super::*;
    use crate::things::Thing;
    use serde_json::json;

    #[test]
    #[ignore]
    fn line_everything_up() {
        let world = std::env::var("QUARRY_WORLD").expect("QUARRY_WORLD");
        let out_dir = std::env::var("QUARRY_OUT").expect("QUARRY_OUT");
        let info = crate::world::open(std::path::Path::new(&world)).unwrap();
        let jar = std::env::var("QUARRY_JAR").ok().map(Into::into);
        let s = crate::session::Session::open(info, jar, vec![]).unwrap();
        let leather = |slot: &str, c: i64| json!({"id": format!("minecraft:leather_{slot}"), "tag": {"display": {"color": c}}});
        let iron = |slot: &str| json!({"id": format!("minecraft:iron_{slot}")});
        let all: Vec<(&str, serde_json::Value)> = vec![
            ("zombie", json!({})),
            ("zombie", json!({"IsBaby": 1})),
            ("zombie", json!({"ArmorItems": [iron("boots"), iron("leggings"), iron("chestplate"), iron("helmet")]})),
            ("husk", json!({})),
            ("drowned", json!({})),
            ("skeleton", json!({"ArmorItems": [{}, {}, leather("chestplate", 0xcc3333), leather("helmet", 0x3333cc)]})),
            ("stray", json!({})),
            ("wither_skeleton", json!({})),
            ("creeper", json!({})),
            ("pig", json!({})),
            ("pig", json!({"Age": -100})),
            ("cow", json!({})),
            ("cow", json!({"Age": -100})),
            ("mooshroom", json!({})),
            ("sheep", json!({"Color": 0})),
            ("sheep", json!({"Color": 14, "Sheared": 0})),
            ("sheep", json!({"Color": 3, "Sheared": 1})),
            ("sheep", json!({"Color": 5, "Age": -100})),
            ("chicken", json!({})),
            ("chicken", json!({"Age": -100})),
            ("villager", json!({"VillagerData": {"type": "minecraft:plains", "profession": "minecraft:farmer"}})),
            ("villager", json!({"VillagerData": {"type": "minecraft:desert", "profession": "minecraft:librarian"}, "Age": -100})),
            ("wandering_trader", json!({})),
            ("zombie_villager", json!({"VillagerData": {"type": "minecraft:snow", "profession": "minecraft:none"}})),
            ("witch", json!({})),
            ("iron_golem", json!({})),
            ("spider", json!({})),
            ("cave_spider", json!({})),
            ("enderman", json!({})),
            ("wolf", json!({})),
            ("wolf", json!({"Owner": [1, 2, 3, 4]})),
            ("cat", json!({"CatType": 3})),
            ("cat", json!({"CatType": 0, "Age": -100})),
            ("ocelot", json!({})),
            ("rabbit", json!({"RabbitType": 1})),
            ("squid", json!({})),
            ("horse", json!({"Variant": 513})),
            ("horse", json!({"Variant": 4, "Age": -100})),
            ("donkey", json!({})),
            ("mule", json!({})),
            ("skeleton_horse", json!({})),
            ("llama", json!({"Variant": 2})),
            ("trader_llama", json!({"Variant": 0})),
            ("slime", json!({"Size": 0})),
            ("slime", json!({"Size": 1})),
            ("magma_cube", json!({"Size": 1})),
            ("piglin", json!({})),
            ("zombified_piglin", json!({})),
            ("armor_stand", json!({})),
            ("armor_stand", json!({"ShowArms": 1, "ArmorItems": [leather("boots", 0x33aa33), iron("leggings"), {"id": "minecraft:diamond_chestplate"}, {"id": "minecraft:golden_helmet"}]})),
            ("armor_stand", json!({"Small": 1, "ShowArms": 1, "Pose": {"RightArm": [-90.0, 0.0, 0.0], "Head": [0.0, 45.0, 0.0]}})),
            ("boat", json!({"Type": "spruce"})),
            ("minecart", json!({})),
            ("chest_minecart", json!({})),
            ("furnace_minecart", json!({})),
            ("tnt_minecart", json!({})),
            ("hopper_minecart", json!({})),
            ("item_frame", json!({"Facing": 2, "Item": {"id": "minecraft:iron_boots"}, "ItemRotation": 0})),
            ("item_frame", json!({"Facing": 3, "Item": {"id": "minecraft:diamond_sword"}, "ItemRotation": 1})),
            ("item_frame", json!({"Facing": 4, "Item": {"id": "minecraft:cobblestone"}, "ItemRotation": 0})),
            ("item_frame", json!({"Facing": 5, "Item": {"id": "minecraft:oak_stairs"}, "ItemRotation": 2})),
            ("item_frame", json!({"Facing": 1, "Item": {"id": "minecraft:clock"}})),
            ("item_frame", json!({"Facing": 0})),
            ("item_frame", json!({"Facing": 3, "Item": {"id": "minecraft:filled_map", "tag": {"map": 0}}})),
            ("painting", json!({"Facing": 0, "Motive": "minecraft:wanderer"})),
            ("painting", json!({"Facing": 1, "Motive": "minecraft:pool"})),
            ("painting", json!({"Facing": 2, "Motive": "minecraft:skeleton"})),
            ("painting", json!({"Facing": 3, "Motive": "minecraft:kebab"})),
        ];
        let map = |n: i64| (n == 0).then(|| (0..128 * 128).map(|i| ((i / 128 / 8 + i % 128 / 8) % 50 * 4 + 6) as u8).collect());
        let maker = Maker { reg: &s.reg, origin: [0; 3], map: &map };
        let mut figures = Vec::new();
        let mut seen: FxHashMap<&str, u32> = FxHashMap::default();
        for (i, (id, data)) in all.iter().enumerate() {
            let pos = [(i % 10) as f64 * 4.0 + 0.5, 0.0, (i / 10) as f64 * 5.0 + 0.5];
            let pos = if matches!(*id, "item_frame" | "painting") { [pos[0], 1.5, pos[2]] } else { pos };
            let t = Thing { id: id.to_string(), pos, yaw: 0.0, pitch: 0.0, data: data.clone() };
            match maker.thing(&t) {
                Some(mut f) => {
                    let n = seen.entry(id).or_default();
                    *n += 1;
                    f.name = format!("{:02} {id} {n}", i);
                    figures.push(f);
                }
                None => println!("NOT DRAWN: {id} {data}"),
            }
        }
        let steve = Person { name: Some("Steve".into()), pos: [0.5, 0.0, 40.5], ..Default::default() };
        let mut knight = Person { name: Some("Knight".into()), pos: [4.5, 0.0, 40.5], yaw: 45.0, pitch: 20.0, ..Default::default() };
        knight.armor = [Some("minecraft:diamond_boots".into()), Some("minecraft:diamond_leggings".into()), Some("minecraft:netherite_chestplate".into()), Some("minecraft:leather_helmet".into())];
        knight.armor_tint[3] = Some([200, 60, 200]);
        let mut people = vec![steve, knight];
        // Shown only once the online skin test has put it in the cache.
        if let Some(sk) = crate::skins::get("069a79f4-44e9-4726-a5be-fca90e38aaf5", false) {
            let slim = sk.slim;
            let t = s.reg.assets.made("quarry:skin/test", || Some((64, 64, sk.rgba)));
            people.push(Person { name: sk.name, pos: [8.5, 0.0, 40.5], skin: Some((t, slim)), ..Default::default() });
        }
        for (i, p) in people.iter().enumerate() {
            let mut f = maker.person(p);
            f.name = format!("9{i} player");
            figures.push(f);
        }
        let mut mesh = Mesh { size: [40, 4, 45], ..Default::default() };
        stand_figures(&s.reg, figures, &mut mesh, &mut FxHashMap::default(), &mut FxHashMap::default(), &mut FxHashMap::default());
        let eo = crate::export::ExportOptions { name: "zoo".into(), out_dir: Some(out_dir.into()), raw: true, ..Default::default() };
        let out = crate::export::run(&s.reg, mesh, &eo, json!({}), &|_, _| {}).unwrap();
        println!("{:?} {:?}", out.files, out.notes);
    }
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
                let merged = out.waiting;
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
                        fluid_faces(sc, &mut out, pos, id, g, base, &mut tints);
                    }
                }
                if b.emit >= 7
                    && (out.faces.len() > first || out.waiting > merged || b.solid_cube)
                {
                    out.lights.push((pos, id));
                }
            }
        }
    }
    if sc.opt.join || sc.opt.merge {
        stack(&mut out.faces);
    }
    flush_merged(sc, &mut out, base);
    out
}

/// Joins faces that stand right on top of each other and carry on each other's
/// texture: the blocks of a kelp stalk, a wall of glass panes, a tall fence of bars.
fn stack(faces: &mut Vec<Face>) {
    type Key = (u32, u32, [u8; 3], bool, [[u32; 3]; 4], u8, bool);
    let mut runs: FxHashMap<Key, Vec<(i32, u32)>> = FxHashMap::default();
    for (i, f) in faces.iter().enumerate() {
        let lo = f.p.iter().map(|c| c[1]).fold(f32::MAX, f32::min);
        if lo.fract() != 0.0 {
            continue;
        }
        let top = |k: usize| f.p[k][1] == lo + 1.0;
        let mask = (0..4).fold(0u8, |m, k| m | (top(k) as u8) << k);
        // Two corners down, two up, each of the upper ones straight above a lower one.
        let fits = mask.count_ones() == 2
            && (0..4).all(|k| {
                let v = f.uv[k][1];
                let other = (0..4).find(|&j| {
                    top(j) != top(k)
                        && f.p[j][0] == f.p[k][0]
                        && f.p[j][2] == f.p[k][2]
                        && f.uv[j][0] == f.uv[k][0]
                });
                (top(k) || f.p[k][1] == lo)
                    && (v == 0.0 || v == 1.0)
                    && other.is_some_and(|j| f.uv[j][1] == 1.0 - v)
            });
        if !fits {
            continue;
        }
        let low = (0..4).find(|&k| !top(k)).unwrap();
        let corners = f.p.map(|c| [c[0].to_bits(), c[2].to_bits(), 0]);
        let corners = std::array::from_fn(|k| [corners[k][0], corners[k][1], f.uv[k][0].to_bits()]);
        let key = (f.mat, f.group, f.tint, f.sky, corners, mask, f.uv[low][1] == 0.0);
        runs.entry(key).or_default().push((lo as i32, i as u32));
    }
    let mut gone = vec![false; faces.len()];
    for (key, mut list) in runs {
        if list.len() < 2 {
            continue;
        }
        list.sort_unstable();
        let (mask, step) = (key.5, if key.6 { 1.0 } else { -1.0 });
        let mut at = 0;
        while at < list.len() {
            let mut n = 1;
            while at + n < list.len() && list[at + n].0 == list[at].0 + n as i32 {
                n += 1;
            }
            if n > 1 {
                let f = &mut faces[list[at].1 as usize];
                for k in (0..4).filter(|k| mask >> k & 1 == 1) {
                    f.p[k][1] += (n - 1) as f32;
                    f.uv[k][1] += step * (n - 1) as f32;
                }
                list[at + 1..at + n].iter().for_each(|&(_, i)| gone[i as usize] = true);
            }
            at += n;
        }
    }
    let mut i = 0;
    faces.retain(|_| {
        i += 1;
        !gone[i - 1]
    });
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
    // With `merge` the material turns the texture, and every face starts out the same.
    let turns = sc.turns.get(id as usize).copied().flatten();
    for part in &b.parts {
        let quads = if turns.is_some() {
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
            let painted = sc.swap.get(&pos).filter(|s| s.0 == q.tex).map(|s| s.1);
            let mat = out.mat(Material {
                tex: painted.unwrap_or(q.tex),
                overlay: q.overlay.map(|o| o.0),
                emit: q.emit,
                surface,
                plant: plant_of(b, q, surface),
                turns: match (turns, painted) {
                    (Some(t), None) => t[d],
                    _ => Turns::No,
                },
            });
            // With an overlay, the tint belongs to the overlay alone.
            let tint = match painted {
                Some(_) => [255; 3],
                None => sc.tint(q.overlay.map_or(q.tint, |o| o.1), pos, tints),
            };
            if (sc.opt.join || sc.opt.merge) && q.full && q.boundary && b.offset.is_none() {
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
    let axis = [1, 2, 0][q.dir as usize / 2];
    let turn = turn_of(q);
    let local: [i32; 3] = std::array::from_fn(|i| pos[i] - base[i]);
    add_flat(out, q.dir, local, q.p[0][axis], turn, (mat, group, tint, sky));
}

/// How a whole block face wears its texture: the texture corner at the face's
/// origin, then the steps along its two axes.
fn turn_of(q: &Quad) -> [i8; 6] {
    let (a, b) = face_axes([1, 2, 0][q.dir as usize / 2]);
    let at = |x: f32, y: f32| {
        let i = (0..4)
            .find(|&i| (q.p[i][a] - x).abs() < 0.01 && (q.p[i][b] - y).abs() < 0.01)
            .unwrap();
        q.uv[i]
    };
    let (o, u, v) = (at(0.0, 0.0), at(1.0, 0.0), at(0.0, 1.0));
    let r = |t: f32| t.round() as i8;
    [
        r(o[0]),
        r(o[1]),
        r(u[0] - o[0]),
        r(u[1] - o[1]),
        r(v[0] - o[0]),
        r(v[1] - o[1]),
    ]
}

/// For a plain cube whose model choices only turn or mirror its textures: the
/// kind of turn on each face. Nothing for any other block.
fn turns_of(b: &Baked) -> Option<[Turns; 6]> {
    if !b.solid_cube || b.parts.len() != 1 {
        return None;
    }
    let choices = &b.parts[0].choices;
    let mut out = [Turns::No; 6];
    if choices.len() < 2 {
        return None;
    }
    for (d, turns) in out.iter_mut().enumerate() {
        let mut first: Option<&Quad> = None;
        let mut ways: Vec<[i8; 4]> = vec![];
        for (_, quads) in choices {
            if quads.len() != 6 {
                return None;
            }
            let q = quads.iter().find(|q| q.dir as usize == d)?;
            if !q.full || !q.boundary {
                return None;
            }
            let f = *first.get_or_insert(q);
            if (q.tex, q.tint, q.overlay, q.emit) != (f.tex, f.tint, f.overlay, f.emit) {
                return None;
            }
            // This choice's texture as a turn of the first one's.
            let (m, n) = (turn_of(q), turn_of(f));
            let cell = |r: usize, c: usize| m[2 + r] * n[2 + c] + m[4 + r] * n[4 + c];
            let way = [cell(0, 0), cell(0, 1), cell(1, 0), cell(1, 1)];
            if !ways.contains(&way) {
                ways.push(way);
            }
        }
        ways.sort_unstable();
        const SAME: [i8; 4] = [1, 0, 0, 1];
        const HALF: [i8; 4] = [-1, 0, 0, -1];
        const FLIP_U: [i8; 4] = [-1, 0, 0, 1];
        const FLIP_V: [i8; 4] = [1, 0, 0, -1];
        const LEFT: [i8; 4] = [0, -1, 1, 0];
        const RIGHT: [i8; 4] = [0, 1, -1, 0];
        let is = |set: &[[i8; 4]]| {
            let mut set = set.to_vec();
            set.sort_unstable();
            set == ways
        };
        *turns = if is(&[SAME]) {
            Turns::No
        } else if is(&[SAME, LEFT, HALF, RIGHT]) {
            Turns::Quarter
        } else if is(&[SAME, FLIP_U, FLIP_V, HALF]) {
            Turns::Flips
        } else if is(&[SAME, FLIP_U]) {
            Turns::MirrorU
        } else if is(&[SAME, FLIP_V]) {
            Turns::MirrorV
        } else if is(&[SAME, HALF]) {
            Turns::Half
        } else if ways.len() == 8 {
            Turns::Any
        } else {
            return None;
        };
    }
    Some(out)
}

/// Marks one whole block face at `local` in its section, `rest` along the face's axis.
fn add_flat(
    out: &mut Part,
    dir: u8,
    local: [i32; 3],
    rest: f32,
    turn: [i8; 6],
    (mat, group, tint, sky): (u32, u32, [u8; 3], bool),
) {
    let axis = [1, 2, 0][dir as usize / 2];
    let (a, b) = face_axes(axis);
    let key = MergeKey {
        dir,
        plane: (local[axis], rest.to_bits()),
        mat,
        group,
        tint,
        sky,
        turn,
    };
    out.merge.entry(key).or_insert([0; 16])[local[b] as usize] |= 1 << local[a];
    out.waiting += 1;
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
                    // The same sums as for a single face, so both land on the same spot.
                    let from = |i: usize, n: i32| (n + base[i] - sc.min[i]) as f32;
                    let mut p = [0.0; 3];
                    p[axis] = f32::from_bits(k.plane.1) + from(axis, k.plane.0);
                    p[a] = from(a, (a0 + i * w) as i32);
                    p[b] = from(b, r as i32 + (j * h as u32) as i32);
                    let (s, t) = ((i * w) as f32, (j * h as u32) as f32);
                    let uv = [0, 1].map(|c| {
                        k.turn[c] as f32 + s * k.turn[2 + c] as f32 + t * k.turn[4 + c] as f32
                    });
                    (p, uv)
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
    base: [i32; 3],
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
    let local: [i32; 3] = std::array::from_fn(|i| pos[i] - base[i]);
    let join = sc.opt.join || sc.opt.merge;
    let mut push = |p: [V3; 4], uv: [[f32; 2]; 4], flowing: bool| {
        let mat = out.mat(Material {
            tex: sc.reg.fluid_texture(me.kind, flowing),
            overlay: None,
            emit,
            surface,
            plant: Plant::No,
            turns: Turns::No,
        });
        // Still, level surfaces and undersides join like block faces do.
        let level = p[0][1] == p[1][1] && p[0][1] == p[2][1] && p[0][1] == p[3][1];
        if join && !flowing && level {
            let (dir, turn) = if p[0][2] == 0.0 {
                (1, [0, 0, 1, 0, 0, 1])
            } else {
                (0, [0, 1, 1, 0, 0, -1])
            };
            add_flat(out, dir, local, p[0][1], turn, (mat, group, tint, sky));
            return;
        }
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

    /// One side of a plant's cross, standing on block `y`.
    fn stalk(y: f32, mat: u32) -> Face {
        Face {
            p: [[0.2, y, 0.2], [0.8, y, 0.8], [0.8, y + 1.0, 0.8], [0.2, y + 1.0, 0.2]],
            uv: [[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]],
            tint: [255; 3],
            sky: false,
            mat,
            group: 0,
        }
    }

    #[test]
    fn stacked_faces_become_one() {
        let mut faces = vec![stalk(3.0, 0), stalk(5.0, 0), stalk(4.0, 0), stalk(8.0, 0), stalk(6.0, 1)];
        stack(&mut faces);
        assert_eq!(faces.len(), 3);
        let tall = &faces[0];
        // Three blocks high, with the texture repeated three times up its length.
        assert_eq!(tall.p.map(|c| c[1]), [3.0, 3.0, 6.0, 6.0]);
        assert_eq!(tall.uv.map(|c| c[1]), [1.0, 1.0, -2.0, -2.0]);
        assert_eq!(tall.uv.map(|c| c[0]), [0.0, 1.0, 1.0, 0.0]);
        // A gap or another material ends a stack.
        assert_eq!(faces[1].p[0][1], 8.0);
        assert_eq!(faces[2].mat, 1);
    }

    #[test]
    fn leaning_faces_stay_apart() {
        let mut lean = stalk(1.0, 0);
        lean.p[2][0] = 0.9;
        let mut faces = vec![stalk(0.0, 0), lean];
        stack(&mut faces);
        assert_eq!(faces.len(), 2);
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
