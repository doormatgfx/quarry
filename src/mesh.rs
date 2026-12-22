//! From blocks to faces: what is selected, what can be seen, and the quads that
//! are left.

use crate::area::Area;
use crate::assets::TexId;
use crate::biome::Biome;
use crate::blocks::{
    AIR, Baked, Category, FluidKind, JavaRandom, Registry, State, StateId, covered_by, hidden_by,
    plant_offset, position_seed,
};
use crate::chunk::Blocks;
use crate::creatures::{self, CFace, Figure, Maker, Person, SignText};
use crate::grid::{Frame, Grid, bits_from, neighbours};
use crate::model::{DIRS, Mask, Quad, Tint, V3, cross, face_axes, opposite, sub};
pub use crate::model::{Plant, Surface, Turns};
use crate::store::Store;
use anyhow::{Result, bail};
use rayon::prelude::*;
use rustc_hash::{FxBuildHasher, FxHashMap};
use serde::{Deserialize, Serialize};
use std::hash::BuildHasher;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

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
    /// How far around `pos` it glows.
    pub size: f32,
    pub lava: bool,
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

#[derive(Default)]
pub struct Mesh {
    /// In the order in which they were made, in handy portions.
    pub faces: Vec<Vec<Face>>,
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
    fn set(&mut self, i: usize) {
        self.0[i >> 6] |= 1 << (i & 63);
    }
}

/// What gets asked about a state over and over, each a bit of one number.
mod flag {
    /// Left out by the layer and block filters, and so as good as air. States
    /// with this one have none of the others.
    pub const SKIP: u16 = 1;
    pub const SOLID: u16 = 1 << 1;
    /// Keeps rain off.
    pub const LID: u16 = 1 << 2;
    /// Any part of a tree, and the parts that can hold it up.
    pub const TREE: u16 = 1 << 3;
    pub const TRUNK: u16 = 1 << 4;
    /// Goes when the block above it does, or the one below.
    pub const HANGS: u16 = 1 << 5;
    pub const LIES: u16 = 1 << 6;
    pub const LEAVES: u16 = 1 << 7;
    /// Nothing of it can be seen, as with the air in caves.
    pub const EMPTY: u16 = 1 << 8;
    /// Anything but plain air.
    pub const BLOCK: u16 = 1 << 9;
}

fn flags_of(id: usize, s: &State, b: &Baked, skip: bool) -> u16 {
    if skip {
        return flag::SKIP;
    }
    let ends = |list: &[&str]| list.iter().any(|e| s.name.ends_with(e));
    let covers = |d: usize| b.cover[d] == [0xffff; 16];
    let tree = ends(&["creaking_heart", "bee_nest"])
        || b.category == Category::Vegetation
            && ends(&["_leaves", "_log", "_wood", "vine", "_stem", "_hyphae", "wart_block", "shroomlight"]);
    [
        (b.solid_cube, flag::SOLID),
        (covers(0) || covers(1) || b.fluid.is_some(), flag::LID),
        (tree, flag::TREE),
        (tree && !ends(&["_leaves"]), flag::TRUNK),
        (ends(&["hanging_moss", "weeping_vines", "weeping_vines_plant", "mangrove_propagule"]), flag::HANGS),
        (ends(&[":snow", "_carpet", "leaf_litter"]), flag::LIES),
        (ends(&["leaves"]), flag::LEAVES),
        (b.parts.is_empty() && b.fluid.is_none() && !b.unsupported, flag::EMPTY),
        (id != AIR as usize, flag::BLOCK),
    ]
    .into_iter()
    .fold(0, |m, (yes, bit)| if yes { m | bit } else { m })
}

struct Scene<'a> {
    reg: &'a Registry,
    area: Area,
    baked: Vec<&'a Baked>,
    /// See `flag`; one for each state.
    flags: Vec<u16>,
    /// Whether any state is left out.
    filtered: bool,
    biomes: Arc<Vec<Biome>>,
    opt: &'a MeshOptions,
    /// The whole selection.
    min: [i32; 3],
    size: [i32; 3],
    /// The part of it being worked on: one tile and what its edges depend on.
    wmin: [i32; 3],
    wsize: [i32; 3],
    /// The columns this tile makes faces for: x0, z0, x1, z1.
    core: [i32; 4],
    /// Columns inside a lasso or circle.
    columns: Option<&'a Bits>,
    /// Highest layer of the window that is not certain to be open air.
    top: i32,
    /// The window up to there, in whole sections.
    frame: Frame,
    /// The frame's columns that are in the selection, and in the window.
    selected: Vec<u64>,
    window: Vec<u64>,
    /// Blocks that hide whatever is behind them.
    solid: Grid,
    /// Blocks that cannot be seen from outside, solid ones among them.
    dark: Option<Grid>,
    /// Blocks removed by `tidy_edges`.
    loose: Option<Grid>,
    /// Per column of the window: height of the highest block that keeps rain off.
    roof: Vec<i32>,
    /// Water and lava, each still and flowing.
    fluids: [TexId; 4],
    modern_random: bool,
    /// Blocks that wear another texture than their kind does: banners with patterns.
    swap: FxHashMap<[i32; 3], (TexId, TexId)>,
}

impl Scene<'_> {
    fn inside(&self, [x, y, z]: [i32; 3]) -> bool {
        let r = [x - self.min[0], y - self.min[1], z - self.min[2]];
        (0..3).all(|i| r[i] >= 0 && r[i] < self.size[i])
            && self
                .columns
                .as_ref()
                .is_none_or(|c| c.get(r[2] as usize * self.size[0] as usize + r[0] as usize))
    }
    fn in_window(&self, x: i32, z: i32) -> bool {
        let r = [x - self.wmin[0], z - self.wmin[2]];
        r[0] >= 0 && r[1] >= 0 && r[0] < self.wsize[0] && r[1] < self.wsize[2]
    }
    fn in_core(&self, [x, _, z]: [i32; 3]) -> bool {
        x >= self.core[0] && z >= self.core[1] && x <= self.core[2] && z <= self.core[3]
    }
    fn seen(&self, p: [i32; 3]) -> bool {
        !self.dark.as_ref().is_some_and(|d| d.get(p))
    }
    fn open_sky(&self, [x, y, z]: [i32; 3]) -> bool {
        let i = (z - self.wmin[2]) as usize * self.wsize[0] as usize + (x - self.wmin[0]) as usize;
        y >= self.roof[i]
    }

    /// First and last row of the frame's walls that belong to the selection.
    fn rows(&self) -> [usize; 2] {
        [self.min[1], self.top].map(|y| (y - self.frame.min[1]) as usize)
    }

    fn has(&self, s: StateId, test: u16) -> bool {
        self.flags[s as usize] & test != 0
    }

    fn any(&self, blocks: &Blocks, test: u16) -> bool {
        blocks.palette().iter().any(|&s| self.has(s, test))
    }

    /// Those blocks of a section that have one of the flags in `test`, if any.
    fn sift<'b>(&'b self, blocks: &'b Blocks, test: u16) -> Option<Sieve<'b>> {
        if !self.any(blocks, test) {
            return None;
        }
        Some(match blocks {
            Blocks::Uniform(_) => Sieve::All,
            Blocks::Few(ids, palette) => {
                let mut hits = [0; 256];
                palette.iter().zip(&mut hits).for_each(|(&s, hit)| *hit = self.has(s, test) as u8);
                Sieve::Few(ids, hits)
            }
            Blocks::Many(ids, _) => Sieve::Many(ids, &self.flags, test),
        })
    }

    /// The same for the 16 columns of a chunk that a wall at `z` cuts, at one height.
    fn slice_mask(&self, cx: i32, y: i32, z: i32, test: u16) -> u16 {
        let Some(blocks) = self.area.section(cx, y >> 4, z >> 4).filter(|b| self.any(b, test)) else {
            return 0;
        };
        let row = row_at(y, z);
        (0..16).fold(0, |m, x| m | (self.has(blocks.at(row | x), test) as u16) << x)
    }

    /// Marks every block of the frame that has one of the flags in `test`.
    fn mark(&self, f: Frame, test: u16) -> Grid {
        let mut g = Grid::new(f);
        let first = f.min.map(|v| v >> 4);
        g.bits.par_chunks_mut(f.wall() * 16).enumerate().for_each(|(cz, walls)| {
            for (cx, sy) in (0..f.w * 4).flat_map(|x| (0..f.h / 16).map(move |y| (x, y))) {
                let at = [cx, sy, cz].map(|v| v as i32);
                let blocks = self.area.section(first[0] + at[0], first[1] + at[1], first[2] + at[2]);
                let Some(sieve) = blocks.and_then(|b| self.sift(b, test)) else {
                    continue;
                };
                for (z, y) in (0..16).flat_map(|z| (0..16).map(move |y| (z, y))) {
                    let m = sieve.row(y << 8 | z << 4) as u64;
                    walls[(z * f.h + sy * 16 + y) * f.w + cx / 4] |= m << (cx % 4 * 16);
                }
            }
        });
        g
    }

    /// Columns of the window within `reach` of a column outside the selection.
    fn edge_band(&self, reach: i32) -> Option<Vec<u64>> {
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
        let columns: Vec<Vec<bool>> = (0..w)
            .into_par_iter()
            .map(|x| {
                let mut pre = vec![0u32; ed + 1];
                for j in 0..ed {
                    pre[j + 1] = pre[j] + rows[j][x] as u32;
                }
                (0..d).map(|z| pre[z + 2 * r + 1] > pre[z]).collect()
            })
            .collect();
        let near = |x: i32, z: i32| {
            self.in_window(x, z) && columns[(x - self.wmin[0]) as usize][(z - self.wmin[2]) as usize]
        };
        let band = self.frame.columns(near);
        band.iter().any(|&v| v != 0).then_some(band)
    }

    /// Trunks and leaves at the edge of the selection that no longer reach the
    /// ground inside it. Further in than a tree is wide, every tree is whole.
    fn find_loose(&self) -> Option<Grid> {
        let f = self.frame;
        let [low, high] = self.rows();
        let mut loose = Grid::new(f);
        if let Some(band) = self.edge_band(EDGE) {
            let (tree, trunk) = (self.mark(f, flag::TREE), self.mark(f, flag::TRUNK));
            // Trees further in, which stand.
            let far = |i: usize| match i / f.w % f.h {
                y if y < low || y > high => 0,
                _ => {
                    let c = i / f.wall() * f.w + i % f.w;
                    tree.bits[i] & self.selected[c] & !(self.window[c] & band[c])
                }
            };
            let held: Vec<(usize, u64)> = loose
                .bits
                .par_chunks_mut(f.wall())
                .enumerate()
                .flat_map_iter(|(z, wall)| {
                    let mut held = vec![];
                    for i in 0..f.w {
                        let near = band[z * f.w + i] & self.window[z * f.w + i];
                        if near == 0 {
                            continue;
                        }
                        for y in low..=high {
                            let at = (z * f.h + y) * f.w + i;
                            let mine = tree.bits[at] & near;
                            if mine == 0 {
                                continue;
                            }
                            let ground = match y == low {
                                true => !0,
                                false => self.solid.bits[at - f.w] & !tree.bits[at - f.w],
                            };
                            // Or it hangs on to one of the trees further in.
                            let mut hold = trunk.bits[at] & ground;
                            for row in [at - f.wall(), at, at + f.wall()].into_iter().flat_map(|r| [r - f.w, r, r + f.w]) {
                                let v = far(row);
                                hold |= v | v << 1 | v >> 1;
                                if i > 0 {
                                    hold |= far(row - 1) >> 63;
                                }
                                if i + 1 < f.w {
                                    hold |= far(row + 1) << 63;
                                }
                            }
                            wall[y * f.w + i] = mine & !hold;
                            if mine & hold != 0 {
                                held.push((at, mine & hold));
                            }
                        }
                    }
                    held
                })
                .collect();
            loose.unravel(held);
        }
        // Moss below and snow on top of removed leaves go with them.
        if self.flags.iter().any(|v| v & (flag::HANGS | flag::LIES) != 0) {
            let last = self.top == self.min[1] + self.size[1] - 1;
            loose.bits.par_chunks_mut(f.wall()).enumerate().for_each(|(z, wall)| {
                let window = &self.window[z * f.w..][..f.w];
                let add = |wall: &mut [u64], y: usize, from: Option<usize>, test: u16| {
                    for i in 0..f.w {
                        let gone = from.map_or(!0, |r| wall[r * f.w + i]) & window[i];
                        for part in (0..4).filter(|p| gone >> (p * 16) & 0xffff != 0) {
                            let cx = (f.min[0] >> 4) + (i * 4 + part) as i32;
                            let m = self.slice_mask(cx, f.min[1] + y as i32, f.min[2] + z as i32, test);
                            wall[y * f.w + i] |= gone & (m as u64) << (part * 16);
                        }
                    }
                };
                for y in (low..=high).rev() {
                    if y < high || last {
                        add(wall, y, (y < high).then_some(y + 1), flag::HANGS);
                    }
                }
                for y in low + 1..=high {
                    add(wall, y, Some(y - 1), flag::LIES);
                }
            });
        }
        loose.bits.par_iter().any(|&v| v != 0).then_some(loose)
    }

    /// Columns of a wall that have something solid above the selection.
    fn covered(&self, z: i32) -> Vec<u64> {
        let mut out = vec![0; self.frame.w];
        for cx in 0..self.frame.w * 4 {
            let chunk = (self.frame.min[0] >> 4) + cx as i32;
            let mut m = 0;
            let mut y = self.top + 1;
            let end = self.area.top(chunk * 16, z);
            while y <= end && m != 0xffff {
                match self.area.section(chunk, y >> 4, z >> 4) {
                    Some(blocks) if self.any(blocks, flag::SOLID) => {
                        m |= self.slice_mask(chunk, y, z, flag::SOLID);
                        y += 1;
                    }
                    _ => y = (y | 15) + 1,
                }
            }
            out[cx / 4] |= (m as u64) << (cx % 4 * 16);
        }
        out
    }

    /// Follows daylight inwards (and what comes in at the cut sides) through
    /// anything that is not a solid cube, for a limited number of steps. What
    /// it does not reach is dark.
    fn find_dark(&self) -> Grid {
        let f = self.frame;
        let [low, high] = self.rows();
        let mut seen = Grid::new(f);
        seen.bits.par_chunks_mut(f.wall()).enumerate().for_each(|(z, wall)| {
            let window = &self.window[z * f.w..][..f.w];
            if window.iter().all(|&v| v == 0) {
                return;
            }
            let solid = |y: usize, i: usize| self.solid.bits[(z * f.h + y) * f.w + i];
            // Straight down from the sky.
            let covered = self.covered(f.min[2] + z as i32);
            let mut day: Vec<u64> = window.iter().zip(&covered).map(|(w, c)| w & !c).collect();
            for y in (low..=high).rev() {
                for (i, day) in day.iter_mut().enumerate() {
                    *day &= !solid(y, i);
                    wall[y * f.w + i] = *day;
                }
            }
            if self.opt.cut_faces {
                let selected = |z: usize| &self.selected[z * f.w..][..f.w];
                for i in 0..f.w {
                    let [west, east] = neighbours(selected(z), i);
                    let rim = !(west & east & selected(z - 1)[i] & selected(z + 1)[i]);
                    for y in low..=high {
                        let from = if y == low || y == high { !0 } else { rim };
                        wall[y * f.w + i] |= window[i] & from & !solid(y, i);
                    }
                }
            }
        });
        seen.flood(&self.solid, &self.window, [low, high], self.opt.cave_depth);
        seen.bits.par_chunks_mut(f.wall()).enumerate().for_each(|(z, wall)| {
            for (y, row) in wall.chunks_mut(f.w).enumerate() {
                let rows = if (low..=high).contains(&y) { !0 } else { 0 };
                row.iter_mut().zip(&self.window[z * f.w..]).for_each(|(v, w)| *v = !*v & w & rows);
            }
        });
        seen
    }

    fn find_roof(&self) -> Vec<i32> {
        let ([x0, _, z0], [w, _, d]) = (self.wmin, self.wsize);
        let mut roof = vec![0; w as usize * d as usize];
        roof.par_chunks_mut(w as usize).enumerate().for_each(|(j, row)| {
            let z = z0 + j as i32;
            for cx in x0 >> 4..=(x0 + w - 1) >> 4 {
                let at = |x: i32| usize::try_from(cx * 16 + x - x0).ok().filter(|i| *i < w as usize);
                let mut left = (0..16).filter(|x| at(*x).is_some()).fold(0u16, |m, x| m | 1 << x);
                let mut y = self.area.top(cx * 16, z);
                let mut found = |m: u16, y: i32| {
                    (0..16).filter(|x| m >> x & 1 == 1).for_each(|x| row[at(x).unwrap()] = y);
                };
                while left != 0 && y > self.min[1] {
                    match self.area.section(cx, y >> 4, z >> 4) {
                        Some(blocks) if self.any(blocks, flag::LID) => {
                            let mut m = self.slice_mask(cx, y, z, flag::LID) & left;
                            if m != 0 && let Some(l) = &self.loose {
                                m &= !l.from(cx * 16, y, z) as u16;
                            }
                            found(m, y);
                            left &= !m;
                            y -= 1;
                        }
                        _ => y = ((y & !15) - 1).max(self.min[1]),
                    }
                }
                found(left, y);
            }
        });
        roof
    }

    /// What a tint comes down to in the 16 × 16 columns of a section, for
    /// four layers of blocks at a time.
    fn blend(&self, [x0, _, z0]: [i32; 3], y: i32, t: Tint) -> Shades {
        // The same 5×5 blend the game applies at biome borders.
        let near: [[Option<u16>; 20]; 20] = std::array::from_fn(|z| {
            std::array::from_fn(|x| self.area.biome(x0 - 2 + x as i32, y, z0 - 2 + z as i32))
        });
        let color = |b: u16| self.biomes[b as usize].tint(t);
        let mut kinds = near.iter().flatten().flatten();
        match kinds.next() {
            Some(&b) if kinds.all(|&k| k == b) => return Shades::Same(color(b)),
            _ => {}
        }
        let colors = near.map(|row| row.map(|b| b.map(color)));
        let rows: [[[u32; 4]; 16]; 20] = std::array::from_fn(|z| {
            std::array::from_fn(|x| {
                colors[z][x..x + 5].iter().flatten().fold([0; 4], |s, c| {
                    [s[0] + c[0] as u32, s[1] + c[1] as u32, s[2] + c[2] as u32, s[3] + 1]
                })
            })
        });
        Shades::Each(Box::new(std::array::from_fn(|i| {
            let (x, z) = (i % 16, i / 16);
            let s = rows[z..z + 5].iter().fold([0; 4], |s, r| std::array::from_fn(|k| s[k] + r[x][k]));
            match s[3] {
                0 => [255; 3],
                n => [0, 1, 2].map(|k| (s[k] / n) as u8),
            }
        })))
    }
}

/// Tells which blocks of a section pass a test.
enum Sieve<'a> {
    All,
    /// With what the test says of each state in the palette.
    Few(&'a [u8; 4096], [u8; 256]),
    /// With the flags of all states, and the ones that count.
    Many(&'a [StateId; 4096], &'a [u16], u16),
}

impl Sieve<'_> {
    /// One bit for each of the 16 blocks from place `i` on.
    fn row(&self, i: usize) -> u16 {
        let mask = |hits: [u16; 16]| hits.iter().rev().fold(0, |m, hit| m << 1 | hit);
        let row = i..i + 16;
        match self {
            Sieve::All => 0xffff,
            Sieve::Few(ids, hits) => {
                let ids: &[u8; 16] = ids[row].try_into().unwrap();
                mask(ids.map(|id| hits[id as usize] as u16))
            }
            Sieve::Many(ids, flags, test) => {
                let ids: &[StateId; 16] = ids[row].try_into().unwrap();
                mask(ids.map(|s| (flags[s as usize] & test != 0) as u16))
            }
        }
    }
}

/// Place of a row of 16 blocks in its section.
fn row_at(y: i32, z: i32) -> usize {
    ((y & 15) << 8 | (z & 15) << 4) as usize
}

enum Shades {
    Same([u8; 3]),
    /// By z, then x.
    Each(Box<[[u8; 3]; 256]>),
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

/// Takes the faces of one tile, as portions of any size. The mesh holds
/// everything else found so far; the pair is the tile's place in the grid, when
/// there is more than one.
pub type Sink<'a> = dyn FnMut(&Mesh, Vec<Vec<Face>>, Option<[i32; 2]>) -> Result<()> + 'a;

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
    let mut all: Vec<Vec<Face>> = Vec::new();
    let mut out = build_tiles(reg, dir, sel, opt, extras, progress, &mut |_, faces, _| {
        all.extend(faces);
        Ok(())
    })?;
    out.faces = all;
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
    let fluid = |(kind, flowing)| reg.fluid_texture(kind, flowing);
    let fluids = [FluidKind::Water, FluidKind::Lava].map(|k| [fluid((k, false)), fluid((k, true))]);
    let fluids = [fluids[0][0], fluids[0][1], fluids[1][0], fluids[1][1]];
    let (mut found, mut total) = (false, 0usize);
    let wants = |layer: &str| !opt.skip_layers.iter().any(|l| l.eq_ignore_ascii_case(layer));
    let count = cores.len();
    // One bar for the whole job when it comes in pieces.
    let say = |t: usize, stage: &str, f: f32, of: [f32; 2]| {
        if split {
            let piece = format!("Piece {} of {count}", t + 1);
            progress(&piece, (t as f32 + of[0] + f * (of[1] - of[0])) / count as f32)
        } else {
            progress(stage, f)
        }
    };
    // The columns that a tile looks at.
    let window = |core: &[i32; 4]| {
        if !split {
            return *core;
        }
        [
            min[0].max(core[0] - margin),
            min[2].max(core[1] - margin),
            max[0].min(core[2] + margin),
            max[2].min(core[3] + margin),
        ]
    };
    // While one tile is being built and written, the next is already read.
    let waiting = AtomicUsize::new(0);
    let (hand_over, next) = std::sync::mpsc::sync_channel(0);
    let read = || {
        // Gone when this ends, also when it ends badly.
        let hand_over = hand_over;
        let mut regions = crate::area::Regions::default();
        for (t, (_, core)) in cores.iter().enumerate() {
            let [x0, z0, x1, z1] = window(core);
            let tell = |f: f32| {
                if waiting.load(Relaxed) == t {
                    say(t, "Reading chunks", f, [0.0, 0.45]);
                }
            };
            let around = [x0 - 2, z0 - 2, x1 + 2, z1 + 2];
            let area = Area::load_with(reg, dir, around, min[1] - 1, true, &tell, &mut regions);
            if hand_over.send(area).is_err() {
                break;
            }
        }
    };
    std::thread::scope(|scope| -> Result<()> {
        // Taken along, so that the reader notices when this side gives up.
        let next = next;
        scope.spawn(read);
        for (t, (place, core)) in cores.iter().enumerate() {
            let say = |stage: &str, f: f32, of: [f32; 2]| say(t, stage, f, of);
            let [wx0, wz0, wx1, wz1] = window(core);
            waiting.store(t, Relaxed);
            say("Reading chunks", 0.0, [0.0, 0.45]);
            // Only a panic over there ends it early, and that one gets passed on.
            let Ok(area) = next.recv() else { break };
            let area = area?;
            if area.range().is_none() {
                continue;
            }
            found = true;
            say("Preparing blocks", 0.0, [0.45, 0.5]);
            let states = area.states.clone();
            let baked: Vec<&Baked> = states.par_iter().map(|s| reg.baked(s)).collect();
            let flags: Vec<u16> = states
                .par_iter()
                .zip(&baked)
                .enumerate()
                .map(|(id, (s, b))| {
                    let skip = !s.air
                        && (opt
                            .skip_layers
                            .iter()
                            .any(|l| l.eq_ignore_ascii_case(b.category.label()))
                            || opt
                                .skip_blocks
                                .iter()
                                .any(|p| glob(p.trim(), s.short()) || glob(p.trim(), &s.name)));
                    flags_of(id, s, b, skip)
                })
                .collect();
            let modern_random = area.data_version >= 4325;
            out.stats.missing_chunks += area.missing_in(*core);
            let wmin = [wx0, min[1], wz0];
            let wsize = [wx1 - wx0 + 1, size[1], wz1 - wz0 + 1];
            // There is nothing but open air above the highest block.
            let top = max[1].min(area.ceiling() + 1).max(min[1]);
            let frame = Frame::around(wmin, [wx1, top, wz1]);
            let mut sc = Scene {
                reg,
                area,
                baked,
                filtered: flags.iter().any(|f| f & flag::SKIP != 0),
                flags,
                biomes: reg.biomes.snapshot(),
                opt,
                min,
                size,
                wmin,
                wsize,
                core: *core,
                columns: columns.as_ref(),
                top,
                frame,
                selected: vec![],
                window: vec![],
                solid: Grid::new(frame),
                dark: None,
                loose: None,
                roof: vec![],
                fluids,
                modern_random,
                swap: Default::default(),
            };
            sc.selected = frame.columns(|x, z| sc.inside([x, min[1], z]));
            sc.window = frame.columns(|x, z| sc.in_window(x, z) && sc.inside([x, min[1], z]));
            sc.solid = sc.mark(frame, flag::SOLID);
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
            if let Some(loose) = &sc.loose {
                sc.solid.bits.par_iter_mut().zip(&loose.bits).for_each(|(s, l)| *s &= !l);
            }
            sc.roof = sc.find_roof();
            if opt.hide_caves {
                say("Finding what is visible", 0.0, [0.5, 0.6]);
                sc.dark = Some(sc.find_dark());
            }

            let mut sections = Vec::new();
            for sy in min[1] >> 4..=top >> 4 {
                for sz in core[1] >> 4..=core[3] >> 4 {
                    for sx in core[0] >> 4..=core[2] >> 4 {
                        sections.push([sx, sy, sz]);
                    }
                }
            }
            let all = sections.len();
            let done = AtomicUsize::new(0);
            let mut parts: Vec<Part> = sections
                .par_iter()
                .map_init(Desk::new, |desk, s| {
                    let p = mesh_section(&sc, desk, *s);
                    let n = done.fetch_add(1, Relaxed);
                    if n % 128 == 0 {
                        say("Building faces", n as f32 / all as f32, [0.6, 1.0]);
                    }
                    p
                })
                .collect();

            // Stitch the sections together under shared material and group numbers.
            let mut light_blocks = Vec::new();
            let mut numbers: Vec<[Vec<u32>; 2]> = Vec::with_capacity(parts.len());
            for p in &mut parts {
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
                let groups: Vec<u32> = std::mem::take(&mut p.groups)
                    .into_iter()
                    .map(|g| {
                        *group_ix.entry(g.clone()).or_insert_with(|| {
                            out.groups.push(g);
                            out.groups.len() as u32 - 1
                        })
                    })
                    .collect();
                numbers.push([mats, groups]);
                light_blocks.append(&mut p.lights);
                out.stats.blocks += p.blocks;
                for (s, n) in p.unsupported.drain() {
                    *unsupported
                        .entry(states[s as usize].short().to_string())
                        .or_default() += n;
                }
            }
            parts.par_iter_mut().zip(&numbers).for_each(|(p, [mats, groups])| {
                for f in &mut p.faces {
                    f.mat = mats[f.mat as usize];
                    f.group = groups[f.group as usize];
                }
            });
            out.faces.extend(parts.into_iter().map(|p| p.faces).filter(|f| !f.is_empty()));
            out.lights.extend(lamps(&sc, light_blocks));
            add_figures(&sc, &maker, extras, &wants, &mut out, &mut mat_ix, &mut group_ix, &mut tally);
            drop(sc);
            let faces = std::mem::take(&mut out.faces);
            total += faces.iter().map(Vec::len).sum::<usize>();
            if !faces.is_empty() {
                sink(&out, faces, split.then_some(*place))?;
            }
        }
        Ok(())
    })?;
    if !found {
        bail!("there is nothing generated in that area yet");
    }
    // Lava is everywhere underground. On a count of its own it cannot take the
    // place of a torch or lantern that somebody put up.
    let (lava, placed): (Vec<_>, Vec<_>) = std::mem::take(&mut out.lights).into_iter().partition(|l| l.lava);
    out.lights = fewer_lights(placed, 2000);
    out.lights.extend(fewer_lights(lava, 200));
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
    let mut faces = Vec::new();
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
            faces.push(Face {
                p,
                uv,
                tint,
                sky: false,
                mat,
                group,
            });
        }
    }
    if !faces.is_empty() {
        out.faces.push(faces);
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
            let t = Thing { id: id.to_string(), pos, yaw: 0.0, data: data.clone() };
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
        let mut feed = |sink: &mut Sink| {
            let faces = std::mem::take(&mut mesh.faces);
            sink(&mesh, faces, None)?;
            Ok(std::mem::take(&mut mesh))
        };
        let out = crate::export::run(&s.reg, &eo, json!({}), &|_, _| {}, &mut feed).unwrap();
        println!("{:?} {:?}", out.files, out.notes);
    }
}

/// Blocks along each side of `Near`.
const SIDE: usize = 18;
const ROWS: usize = SIDE * SIDE;
/// From a block to its neighbours in `Near`: by index, by row, and by bit within a row.
const STEP: [isize; 6] = [-(ROWS as isize), ROWS as isize, -(SIDE as isize), SIDE as isize, -1, 1];
const ROW_STEP: [isize; 6] = [-(SIDE as isize), SIDE as isize, -1, 1, 0, 0];
const BIT_STEP: [i32; 6] = [0, 0, 0, 0, -1, 1];

/// One section and a layer of blocks around it, copied together so that its
/// neighbours are as quick to look at as the section itself. Rows run along x,
/// then come z and y.
struct Near {
    /// The blocks as they are in the world, and what the filters leave of them.
    raw: Vec<StateId>,
    ids: Vec<StateId>,
    // One bit per block of a row.
    solid: [u32; ROWS],
    dark: [u32; ROWS],
    selected: [u32; ROWS],
    /// Neighbours that count as a cut through the ground.
    cut: [u32; ROWS],
}

impl Near {
    fn new() -> Self {
        Self {
            raw: vec![AIR; ROWS * SIDE],
            ids: vec![AIR; ROWS * SIDE],
            solid: [0; ROWS],
            dark: [0; ROWS],
            selected: [0; ROWS],
            cut: [0; ROWS],
        }
    }

    /// Everything but the blocks, for the section at `base`.
    fn mask(&mut self, sc: &Scene, base: [i32; 3]) {
        let [x, y0, z0] = base.map(|v| v - 1);
        let whole = |v: u64| v as u32 & ((1 << SIDE) - 1);
        let columns: [u32; SIDE] = std::array::from_fn(|j| {
            let row = usize::try_from(z0 + j as i32 - sc.frame.min[2]).ok();
            let row = row.and_then(|r| sc.selected.get(r * sc.frame.w..(r + 1) * sc.frame.w));
            whole(row.map_or(0, |r| bits_from(r, x - sc.frame.min[0])))
        });
        for r in 0..ROWS {
            let (y, z) = (y0 + (r / SIDE) as i32, z0 + (r % SIDE) as i32);
            self.solid[r] = whole(sc.solid.from(x, y, z));
            self.dark[r] = sc.dark.as_ref().map_or(0, |d| whole(d.from(x, y, z)));
            let within = y >= sc.min[1] && y < sc.min[1] + sc.size[1];
            self.selected[r] = if within { columns[r % SIDE] } else { 0 };
            self.cut[r] = if sc.opt.cut_faces { whole(!self.selected[r] as u64) } else { 0 };
        }
    }

    /// The blocks themselves.
    fn fill(&mut self, sc: &Scene, base: [i32; 3]) {
        let [sx, sy, sz] = base.map(|v| v >> 4);
        // Block 0 lies in the section before, 17 in the one after.
        let spans = [(15usize, 0usize, 1usize), (0, 1, 16), (0, 17, 1)];
        for (dy, &(fy, ty, ny)) in spans.iter().enumerate() {
            for (dz, &(fz, tz, nz)) in spans.iter().enumerate() {
                for (dx, &(fx, tx, nx)) in spans.iter().enumerate() {
                    let at = [sx + dx as i32 - 1, sy + dy as i32 - 1, sz + dz as i32 - 1];
                    let blocks = sc.area.section(at[0], at[1], at[2]).unwrap_or(&Blocks::Uniform(AIR));
                    for (y, z) in (0..ny).flat_map(|y| (0..nz).map(move |z| (y, z))) {
                        let to = &mut self.raw[(ty + y) * ROWS + (tz + z) * SIDE + tx..][..nx];
                        blocks.copy((fy + y) << 8 | (fz + z) << 4 | fx, to);
                    }
                }
            }
        }
        self.ids.copy_from_slice(&self.raw);
        if sc.filtered {
            for s in &mut self.ids {
                *s = if sc.flags[*s as usize] & flag::SKIP != 0 { AIR } else { *s };
            }
        }
        if let Some(loose) = &sc.loose {
            for (r, row) in self.ids.chunks_mut(SIDE).enumerate() {
                let (y, z) = (base[1] - 1 + (r / SIDE) as i32, base[2] - 1 + (r % SIDE) as i32);
                let gone = loose.from(base[0] - 1, y, z);
                for (_, s) in row.iter_mut().enumerate().filter(|(x, _)| gone >> x & 1 == 1) {
                    *s = AIR;
                }
            }
        }
    }
}

/// A block being turned into faces: where it is, and its place in `Near`.
#[derive(Clone, Copy)]
struct Spot {
    pos: [i32; 3],
    local: [i32; 3],
    /// Index, row and bit.
    i: usize,
    row: usize,
    bit: i32,
}

impl Spot {
    fn index(&self, d: usize) -> usize {
        self.i.wrapping_add_signed(STEP[d])
    }
    /// The bit of one of the six neighbours in one of the masks.
    fn beside(&self, mask: &[u32; ROWS], d: usize) -> bool {
        mask[self.row.wrapping_add_signed(ROW_STEP[d])] >> (self.bit + BIT_STEP[d]) & 1 == 1
    }
    fn on(&self, mask: &[u32; ROWS]) -> bool {
        mask[self.row] >> self.bit & 1 == 1
    }
}

/// What a thread keeps from one section to the next, mostly for its memory.
struct Desk {
    near: Near,
    /// By tint, then by layers of four blocks.
    shades: [Option<Shades>; 16],
    /// Whole faces waiting to be joined, by all that they must have in common.
    flat: FxHashMap<u128, u32>,
    flats: Vec<(u128, Mask)>,
    /// The last one used in each direction: the next is often the same.
    last: [(u128, u32); 6],
    /// Material numbers by the address of the quad that asks for them.
    mats: [(usize, u32); 64],
    stacks: Vec<(u64, i32, u32)>,
}

impl Desk {
    fn new() -> Self {
        Self {
            near: Near::new(),
            shades: Default::default(),
            flat: Default::default(),
            flats: vec![],
            last: [(u128::MAX, 0); 6],
            mats: [(0, 0); 64],
            stacks: vec![],
        }
    }

    fn clear(&mut self) {
        self.shades.fill_with(|| None);
        self.flat.clear();
        self.flats.clear();
        self.last = [(u128::MAX, 0); 6];
        self.mats = [(0, 0); 64];
    }

    fn tint(&mut self, sc: &Scene, base: [i32; 3], at: &Spot, t: Tint) -> [u8; 3] {
        let kind = match t {
            Tint::None => return [255; 3],
            Tint::Fixed(c) => return c,
            Tint::Grass => 0,
            Tint::Foliage => 1,
            Tint::DryFoliage => 2,
            Tint::Water => 3,
        };
        let [x, y, z] = at.local;
        let s = &mut self.shades[kind * 4 + (y >> 2) as usize];
        match s.get_or_insert_with(|| sc.blend(base, at.pos[1], t)) {
            Shades::Same(c) => *c,
            Shades::Each(all) => all[(z << 4 | x) as usize],
        }
    }

    /// Marks one whole block face, `rest` along the face's axis from the block's corner.
    fn add_flat(&mut self, dir: u8, local: [i32; 3], rest: f32, turn: [i8; 6], look: Look) {
        let axis = [1, 2, 0][dir as usize / 2];
        let (a, b) = face_axes(axis);
        let key = pack(dir, local[axis], rest, turn, look);
        let last = &mut self.last[dir as usize];
        if last.0 != key {
            let i = *self.flat.entry(key).or_insert_with(|| {
                self.flats.push((key, [0; 16]));
                self.flats.len() as u32 - 1
            });
            *last = (key, i);
        }
        self.flats[last.1 as usize].1[local[b] as usize] |= 1 << local[a];
    }
}

/// What faces must have in common to be joined, besides where they are.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Look {
    mat: u32,
    group: u32,
    tint: [u8; 3],
    sky: bool,
}

/// All that whole faces must have in common, in one number. Sorted by it, they
/// come by material, group, direction, plane, tint, sky and turn.
fn pack(dir: u8, plane: i32, rest: f32, turn: [i8; 6], l: Look) -> u128 {
    let parts = [
        (l.mat, 20),
        (l.group, 20),
        (dir as u32, 3),
        (plane as u32, 4),
        (rest.to_bits(), 32),
        (u32::from_be_bytes([0, l.tint[0], l.tint[1], l.tint[2]]), 24),
        (l.sky as u32, 1),
    ];
    let all = parts.into_iter().chain(turn.map(|t| ((t + 1) as u32, 2)));
    all.fold(0, |key, (v, bits)| key << bits | v as u128)
}

fn unpack(mut key: u128) -> (u8, i32, f32, [i8; 6], Look) {
    let mut take = |bits: u32| {
        let v = (key & ((1 << bits) - 1)) as u32;
        key >>= bits;
        v
    };
    let mut turn = [0; 6];
    turn.iter_mut().rev().for_each(|t| *t = take(2) as i8 - 1);
    let sky = take(1) == 1;
    let [_, r, g, b] = take(24).to_be_bytes();
    let rest = f32::from_bits(take(32));
    let (plane, dir) = (take(4) as i32, take(3) as u8);
    let (group, mat) = (take(20), take(20));
    (dir, plane, rest, turn, Look { mat, group, tint: [r, g, b], sky })
}

/// Group numbers of one section, so that names are looked up once each.
struct Groups {
    by: Grouping,
    chunk: String,
    layers: [Option<u32>; 7],
    blocks: FxHashMap<StateId, u32>,
}

impl Groups {
    fn of(&mut self, out: &mut Part, sc: &Scene, id: StateId) -> u32 {
        let layer = match self.by {
            Grouping::Layers => sc.baked[id as usize].category,
            Grouping::Blocks => {
                return *self.blocks.entry(id).or_insert_with(|| out.group(sc.area.states[id as usize].short()));
            }
            _ => Category::Terrain,
        };
        *self.layers[layer as usize].get_or_insert_with(|| match self.by {
            Grouping::Layers => out.group(layer.label()),
            Grouping::Chunks => out.group(&self.chunk),
            _ => out.group("World"),
        })
    }
}

fn mesh_section(sc: &Scene, desk: &mut Desk, [sx, sy, sz]: [i32; 3]) -> Part {
    let mut out = Part::default();
    let Some(blocks) = sc.area.section(sx, sy, sz) else {
        return out;
    };
    let Some(there) = sc.sift(blocks, flag::BLOCK) else {
        return out;
    };
    let base = [sx * 16, sy * 16, sz * 16];
    let lo: [i32; 3] = std::array::from_fn(|i| base[i].max(sc.min[i]) - base[i]);
    let hi: [i32; 3] = std::array::from_fn(|i| 15.min(sc.min[i] + sc.size[i] - 1 - base[i]));
    let hi = [hi[0], hi[1].min(sc.top - base[1]), hi[2]];
    let across = ((1u32 << (hi[0] + 1)) - (1 << lo[0])) as u16;
    desk.near.mask(sc, base);

    // The blocks with something to do, and those of them that can show faces.
    let near = &desk.near;
    let (mut todo, mut awake) = ([[0u16; 16]; 16], [[0u16; 16]; 16]);
    let (mut any, mut any_awake) = (false, false);
    for y in lo[1]..=hi[1] {
        for z in lo[2]..=hi[2] {
            let mut there = there.row(row_at(y, z));
            if there != 0 && let Some(l) = &sc.loose {
                there &= !l.from(base[0], base[1] + y, base[2] + z) as u16;
            }
            let r = (y as usize + 1) * SIDE + z as usize + 1;
            there &= (near.selected[r] >> 1) as u16 & across;
            out.blocks += there.count_ones() as u64;
            if there == 0 {
                continue;
            }
            // A neighbour hides a face if it is solid or cannot be seen itself.
            let shut = |r: usize| (near.solid[r] | near.dark[r]) & !near.cut[r];
            let still = |r: usize| near.dark[r];
            let all = |f: &dyn Fn(usize) -> u32| {
                let mid = f(r);
                (f(r - SIDE) >> 1 & f(r + SIDE) >> 1 & f(r - 1) >> 1 & f(r + 1) >> 1 & mid & mid >> 2) as u16
            };
            let hidden = (near.solid[r] >> 1) as u16 & all(&shut);
            let asleep = (near.dark[r] >> 1) as u16 & all(&still);
            let (row, up) = (there & !hidden, there & !hidden & !asleep);
            todo[y as usize][z as usize] = row;
            awake[y as usize][z as usize] = up;
            (any, any_awake) = (any | (row != 0), any_awake | (up != 0));
        }
    }
    if !any {
        return out;
    }
    if any_awake {
        desk.near.fill(sc, base);
    }
    desk.clear();
    let mut groups = Groups {
        by: sc.opt.group,
        chunk: format!("Chunk {sx} {sz}"),
        layers: [None; 7],
        blocks: Default::default(),
    };
    let no_water = sc.opt.skip_layers.iter().any(|l| l.eq_ignore_ascii_case("water"));
    for (y, z) in (0..16).flat_map(|y| (0..16).map(move |z| (y, z))) {
        let (mut row, up) = (todo[y as usize][z as usize], awake[y as usize][z as usize]);
        while row != 0 {
            let x = row.trailing_zeros() as i32;
            row &= row - 1;
            let id = blocks.at(row_at(y, z) | x as usize);
            let b = sc.baked[id as usize];
            if b.unsupported {
                *out.unsupported.entry(id).or_default() += 1;
            }
            let group = groups.of(&mut out, sc, id);
            if sc.flags[id as usize] & flag::EMPTY != 0 {
                continue;
            }
            let water = b.fluid.map(|_| match sc.opt.group {
                Grouping::Layers if b.category != Category::Lava => {
                    *groups.layers[Category::Water as usize].get_or_insert_with(|| out.group("Water"))
                }
                Grouping::Blocks if b.category != Category::Lava => out.group("water"),
                _ => group,
            });
            if up >> x & 1 == 0 {
                continue;
            }
            let row = (y as usize + 1) * SIDE + z as usize + 1;
            let at = Spot {
                pos: [base[0] + x, base[1] + y, base[2] + z],
                local: [x, y, z],
                i: row * SIDE + x as usize + 1,
                row,
                bit: x + 1,
            };
            let before = out.faces.len();
            let mut drawn = block_faces(sc, desk, &mut out, &at, id, group, base);
            if let (Some(f), Some(g)) = (b.fluid, water)
                && !(no_water && f.kind == FluidKind::Water)
            {
                drawn |= fluid_faces(sc, desk, &mut out, &at, id, g, base);
            }
            if b.emit >= 7 && (out.faces.len() > before || drawn || b.solid_cube) {
                out.lights.push((at.pos, id));
            }
        }
    }
    if sc.opt.join || sc.opt.merge {
        stack(&mut out.faces, &mut desk.stacks);
    }
    flush_flats(sc, desk, &mut out, base);
    out
}

/// Joins faces that stand right on top of each other and carry on each other's
/// texture: the blocks of a kelp stalk, a wall of glass panes, a tall fence of bars.
fn stack(faces: &mut Vec<Face>, runs: &mut Vec<(u64, i32, u32)>) {
    /// Everything but the height that two such faces must agree on.
    type Key = (u32, u32, [u8; 3], bool, [[u32; 3]; 4], u8, bool);
    let key = |f: &Face| -> Option<(Key, i32)> {
        let lo = f.p.iter().map(|c| c[1]).fold(f32::MAX, f32::min);
        if lo.fract() != 0.0 {
            return None;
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
        let low = (0..4).find(|&k| !top(k)).filter(|_| fits)?;
        let corners = std::array::from_fn(|k| [f.p[k][0], f.p[k][2], f.uv[k][0]].map(f32::to_bits));
        Some(((f.mat, f.group, f.tint, f.sky, corners, mask, f.uv[low][1] == 0.0), lo as i32))
    };
    runs.clear();
    for (i, f) in faces.iter().enumerate() {
        if let Some((k, lo)) = key(f) {
            runs.push((FxBuildHasher.hash_one(k), lo, i as u32));
        }
    }
    runs.sort_unstable();
    let mut gone: Vec<u32> = vec![];
    let mut at = 0;
    while at < runs.len() {
        let (hash, lo, first) = runs[at];
        let mut n = 1;
        while runs.get(at + n).is_some_and(|r| (r.0, r.1) == (hash, lo + n as i32)) {
            n += 1;
        }
        let run = &runs[at + 1..at + n];
        at += n;
        let Some((k, _)) = key(&faces[first as usize]).filter(|_| n > 1) else {
            continue;
        };
        // Two different faces with one hash are not something anyone will see, but still.
        if run.iter().any(|r| key(&faces[r.2 as usize]).is_none_or(|o| o.0 != k)) {
            continue;
        }
        let (mask, step) = (k.5, if k.6 { 1.0 } else { -1.0 });
        let f = &mut faces[first as usize];
        for c in (0..4).filter(|c| mask >> c & 1 == 1) {
            f.p[c][1] += (n - 1) as f32;
            f.uv[c][1] += step * (n - 1) as f32;
        }
        gone.extend(run.iter().map(|r| r.2));
    }
    if gone.is_empty() {
        return;
    }
    gone.sort_unstable();
    let (mut i, mut next) = (0, gone.iter().peekable());
    faces.retain(|_| {
        i += 1;
        next.next_if_eq(&&(i - 1)).is_none()
    });
}

/// The faces of a block's model. Says whether any were left waiting to be joined.
fn block_faces(
    sc: &Scene,
    desk: &mut Desk,
    out: &mut Part,
    at: &Spot,
    id: StateId,
    group: u32,
    base: [i32; 3],
) -> bool {
    let b = sc.baked[id as usize];
    let flags = sc.flags[id as usize];
    let pos = at.pos;
    let join = (sc.opt.join || sc.opt.merge) && b.offset.is_none();
    let sky = sc.open_sky(pos);
    let me_seen = !at.on(&desk.near.dark);
    let offset = b
        .offset
        .map_or([0.0; 3], |o| plant_offset(pos[0], pos[2], o));
    // With `merge` the material turns the texture, and every face starts out the same.
    let turns = b.turns.filter(|_| sc.opt.merge);
    let mut seed = 0;
    if b.varies && turns.is_none() {
        seed = position_seed(pos[0], pos[1], pos[2]);
        if b.parts.len() > 1 {
            seed = JavaRandom::new(seed).next_long();
        }
    }
    let swap = match sc.swap.is_empty() {
        true => None,
        false => sc.swap.get(&pos),
    };
    let mut joined = false;
    for part in &b.parts {
        let quads = if turns.is_some() {
            &part.choices[0].1
        } else {
            part.pick(&mut JavaRandom::new(seed), sc.modern_random)
        };
        for q in quads.iter() {
            let d = q.dir as usize;
            if q.boundary {
                let near = &desk.near;
                let mut other_seen = true;
                if !at.beside(&near.cut, d) {
                    let n = near.ids[at.index(d)];
                    if n != AIR {
                        let nb = sc.baked[n as usize];
                        if nb.solid_cube || hidden_by(q, nb) {
                            continue;
                        }
                        if b.offset.is_none() && covered_by(&q.mask, &nb.cover[opposite(d)]) {
                            // Two see-through faces touching: keep at most one of them.
                            let same = n == id || sc.area.states[n as usize].name == sc.area.states[id as usize].name;
                            let leaves = flags & flag::LEAVES != 0 && sc.opt.dense_leaves;
                            if same && !leaves || d % 2 == 0 {
                                continue;
                            }
                        }
                    }
                    other_seen = !at.beside(&near.dark, d);
                }
                if !other_seen && (b.solid_cube || !me_seen) {
                    continue;
                }
            } else if !me_seen {
                continue;
            }
            let painted = swap.filter(|s| s.0 == q.tex).map(|s| s.1);
            let address = std::ptr::from_ref(q) as usize;
            let memo = desk.mats[address / size_of::<Quad>() % 64];
            let mat = if memo.0 == address && painted.is_none() {
                memo.1
            } else {
                let mat = out.mat(Material {
                    tex: painted.unwrap_or(q.tex),
                    overlay: q.overlay.map(|o| o.0),
                    emit: q.emit,
                    surface: q.surface,
                    plant: q.plant,
                    turns: match (turns, painted) {
                        (Some(t), None) => t[d],
                        _ => Turns::No,
                    },
                });
                if painted.is_none() {
                    desk.mats[address / size_of::<Quad>() % 64] = (address, mat);
                }
                mat
            };
            // With an overlay, the tint belongs to the overlay alone.
            let tint = match painted {
                Some(_) => [255; 3],
                None => desk.tint(sc, base, at, q.overlay.map_or(q.tint, |o| o.1)),
            };
            if join && q.full && q.boundary {
                let axis = [1, 2, 0][d / 2];
                desk.add_flat(q.dir, at.local, q.p[0][axis], q.turn, Look { mat, group, tint, sky });
                joined = true;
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
    joined
}

/// Joins the whole faces that lie next to each other and look the same.
fn flush_flats(sc: &Scene, desk: &mut Desk, out: &mut Part, base: [i32; 3]) {
    desk.flats.sort_unstable_by_key(|f| f.0);
    for &(key, mut rows) in &desk.flats {
        let (dir, plane, rest, turn, look) = unpack(key);
        let axis = [1, 2, 0][dir as usize / 2];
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
                    p[axis] = rest + from(axis, plane);
                    p[a] = from(a, (a0 + i * w) as i32);
                    p[b] = from(b, r as i32 + (j * h as u32) as i32);
                    let (s, t) = ((i * w) as f32, (j * h as u32) as f32);
                    let uv = [0, 1].map(|c| {
                        turn[c] as f32 + s * turn[2 + c] as f32 + t * turn[4 + c] as f32
                    });
                    (p, uv)
                };
                let mut c = [corner(0, 0), corner(1, 0), corner(1, 1), corner(0, 1)];
                if faces_away(dir) {
                    c.reverse();
                }
                out.faces.push(Face {
                    p: c.map(|c| c.0),
                    uv: c.map(|c| c.1),
                    tint: look.tint,
                    sky: look.sky,
                    mat: look.mat,
                    group: look.group,
                });
            }
        }
    }
}

/// Whether going from the first in-plane axis to the second turns the wrong
/// way round for a face towards `dir`.
fn faces_away(dir: u8) -> bool {
    matches!(dir, 1 | 2 | 5)
}

/// The surfaces of the water or lava in a block. Says whether any were left
/// waiting to be joined.
fn fluid_faces(
    sc: &Scene,
    desk: &mut Desk,
    out: &mut Part,
    spot: &Spot,
    id: StateId,
    group: u32,
    base: [i32; 3],
) -> bool {
    if spot.on(&desk.near.dark) {
        return false;
    }
    let pos = spot.pos;
    let me = sc.baked[id as usize].fluid.unwrap();
    let near = &desk.near;
    let at = |dx: i32, dy: i32, dz: i32| {
        let step = dy * ROWS as i32 + dz * SIDE as i32 + dx;
        sc.baked[near.raw[spot.i.wrapping_add_signed(step as isize)] as usize]
    };
    let same = |b: &Baked| b.fluid.is_some_and(|f| f.kind == me.kind);
    // Whether a face towards `d` can be seen at all.
    let shows = |d: usize| {
        if spot.beside(&near.cut, d) {
            return true;
        }
        let b = sc.baked[near.ids[spot.index(d)] as usize];
        !same(b) && b.occlude[opposite(d)] != [0xffff; 16] && !spot.beside(&near.dark, d)
            // Glass against water shows the glass only.
            && !(d != 1 && b.cover[opposite(d)] == [0xffff; 16])
    };
    let surface_shows = !same(at(0, 1, 0)) || spot.beside(&near.cut, 1);
    let sides = std::array::from_fn::<bool, 6, _>(|d| d != 1 && shows(d));
    if !surface_shows && !sides.contains(&true) {
        return false;
    }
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
    let mut flow = [0.0f32; 2];
    if surface_shows {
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
    }
    let tint = if water {
        desk.tint(sc, base, spot, Tint::Water)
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
    let join = sc.opt.join || sc.opt.merge;
    let mut joined = false;
    let mut push = |p: [V3; 4], uv: [[f32; 2]; 4], flowing: bool| {
        let mat = out.mat(Material {
            tex: sc.fluids[me.kind as usize * 2 + flowing as usize],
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
            desk.add_flat(dir, spot.local, p[0][1], turn, Look { mat, group, tint, sky });
            joined = true;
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
    if surface_shows {
        let p = [
            [0.0, nw, 0.0],
            [0.0, sw, 1.0],
            [1.0, se, 1.0],
            [1.0, ne, 0.0],
        ];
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
    if sides[0] {
        let y = 0.001;
        let p = [[0.0, y, 1.0], [0.0, y, 0.0], [1.0, y, 0.0], [1.0, y, 1.0]];
        push(p, [[0.0, 0.0], [0.0, 1.0], [1.0, 1.0], [1.0, 0.0]], false);
    }
    // Sides: top-left, bottom-left, bottom-right, top-right seen from outside.
    let edges = [
        (2, [1.0, 0.0], ne, [0.0, 0.0], nw),
        (3, [0.0, 1.0], sw, [1.0, 1.0], se),
        (4, [0.0, 0.0], nw, [0.0, 1.0], sw),
        (5, [1.0, 1.0], se, [1.0, 0.0], ne),
    ];
    for (d, l, hl, r, hr) in edges {
        if !sides[d] {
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
    joined
}

/// A lamp for every light. Only blocks that touch and light up as a whole, like
/// a ceiling of glowstone, share one, and lava has one for every 16 blocks.
fn lamps(sc: &Scene, blocks: Vec<([i32; 3], StateId)>) -> Vec<Light> {
    let mut shines: FxHashMap<StateId, Shine> = FxHashMap::default();
    let mut cells: FxHashMap<([i32; 3], &str), Vec<([i32; 3], StateId)>> = FxHashMap::default();
    let mut out = vec![];
    let mut add = |ps: &[([i32; 3], StateId)], count: usize| {
        let mid: [f32; 3] = std::array::from_fn(|i| ps.iter().map(|(p, _)| p[i] as f32).sum::<f32>() / ps.len() as f32);
        // At one of the blocks, as halfway between two there may be a wall.
        let away = |p: &[i32; 3]| (0..3).map(|i| (p[i] as f32 - mid[i]).powi(2)).sum::<f32>();
        let &(p, s) = ps.iter().min_by(|a, b| away(&a.0).total_cmp(&away(&b.0)).then(a.0.cmp(&b.0))).unwrap();
        let shine = shines.entry(s).or_insert_with(|| shine(sc, s));
        let lava = sc.baked[s as usize].category == Category::Lava;
        let grown = (count as f32).cbrt();
        out.push(Light {
            // Above lava, or its banks would stay dark.
            pos: std::array::from_fn(|i| (p[i] - sc.min[i]) as f32 + if lava { [0.5, 1.4, 0.5][i] } else { shine.at[i] }),
            color: shine.color,
            level: sc.baked[s as usize].emit,
            count: count as u32,
            size: (shine.size * grown).min(1.0),
            lava,
        });
    };
    for (p, s) in blocks {
        let b = sc.baked[s as usize];
        let name = sc.area.states[s as usize].short();
        let cell = if b.category == Category::Lava {
            16
        } else if b.solid_cube || name.ends_with("fire") || name.ends_with("portal") {
            4
        } else {
            add(&[(p, s)], 1);
            continue;
        };
        cells.entry((p.map(|v| v.div_euclid(cell)), name)).or_default().push((p, s));
    }
    for (_, mut left) in cells {
        if sc.baked[left[0].1 as usize].category == Category::Lava {
            // Those with more lava on top are no place for a lamp.
            let all: rustc_hash::FxHashSet<[i32; 3]> = left.iter().map(|l| l.0).collect();
            left.retain(|(p, _)| !all.contains(&[p[0], p[1] + 1, p[2]]));
            add(&left, all.len());
            continue;
        }
        left.sort_unstable();
        while let Some(first) = left.pop() {
            let (mut group, mut i) = (vec![first], 0);
            while i < group.len() {
                let q = group[i].0;
                let (near, far) = left.into_iter().partition(|(p, _)| (0..3).all(|k| (p[k] - q[k]).abs() <= 1));
                let near: Vec<_> = near;
                group.extend(near);
                left = far;
                i += 1;
            }
            add(&group, group.len());
        }
    }
    out
}

/// Joins lamps of the same kind until no more than `most` are left: the ones
/// closest together first, and where most of them stand.
fn fewer_lights(mut lights: Vec<Light>, most: usize) -> Vec<Light> {
    let key = |l: &Light| (l.pos.map(f32::to_bits), l.color.map(f32::to_bits), l.level);
    lights.sort_by_key(key);
    let mut cell = 4.0;
    while lights.len() > most && cell < 1e5 {
        let mut cells: FxHashMap<_, Vec<Light>> = FxHashMap::default();
        for l in lights.drain(..) {
            let at = l.pos.map(|v| (v / cell).floor() as i32);
            cells.entry((at, l.color.map(f32::to_bits), l.level)).or_default().push(l);
        }
        let mut cells: Vec<_> = cells.into_iter().collect();
        cells.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(a.0.cmp(&b.0)));
        let mut total: usize = cells.iter().map(|c| c.1.len()).sum();
        for (_, ls) in cells {
            if total <= most || ls.len() == 1 {
                lights.extend(ls);
                continue;
            }
            total -= ls.len() - 1;
            let count: u32 = ls.iter().map(|l| l.count).sum();
            let mid: V3 = std::array::from_fn(|i| ls.iter().map(|l| l.pos[i] * l.count as f32).sum::<f32>() / count as f32);
            let away = |l: &Light| (0..3).map(|i| (l.pos[i] - mid[i]).powi(2)).sum::<f32>();
            let best = ls.into_iter().min_by(|a, b| away(a).total_cmp(&away(b))).unwrap();
            lights.push(Light { count, ..best });
        }
        lights.sort_by_key(key);
        cell *= 2.0;
    }
    lights
}

/// What the light of a block looks like.
struct Shine {
    color: [f32; 3],
    /// The middle of what glows, such as the flame of a torch.
    at: V3,
    size: f32,
}

fn shine(sc: &Scene, s: StateId) -> Shine {
    let b = sc.baked[s as usize];
    // Always in the same order, so that the sums come out the same every time.
    let mut tex: Vec<TexId> = vec![];
    let quads = || b.parts.iter().flat_map(|p| p.choices[0].1.iter());
    for t in quads().map(|q| q.tex).chain((b.category == Category::Lava).then_some(sc.fluids[2])) {
        if !tex.contains(&t) {
            tex.push(t);
        }
    }
    let (mut sum, mut w) = ([0.0f32; 3], 1e-6f32);
    for &t in &tex {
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
    // Look at 8 × 8 points of every face to see where it glows.
    let mut spots: Vec<(V3, f32)> = vec![];
    for q in quads() {
        let t = sc.reg.assets.tex(q.tex);
        let area = {
            let n = cross(sub(q.p[1], q.p[0]), sub(q.p[3], q.p[0]));
            (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt()
        };
        for k in 0..64 {
            let (u, v) = ((k % 8) as f32 / 8.0 + 0.0625, (k / 8) as f32 / 8.0 + 0.0625);
            let part = [(1.0 - u) * (1.0 - v), u * (1.0 - v), u * v, (1.0 - u) * v];
            let uv: [f32; 2] = std::array::from_fn(|i| (0..4).map(|c| q.uv[c][i] * part[c]).sum());
            let [x, y] = [(uv[0], t.w), (uv[1], t.h)].map(|(f, n)| ((f.rem_euclid(1.0) * n as f32) as u32).min(n - 1));
            let i = (y * t.w + x) as usize * 4;
            let g = t.rgba.get(i..i + 4).map_or(0.0, |p| glow_weight([p[0], p[1], p[2], p[3]]));
            if g > 0.0 {
                spots.push((std::array::from_fn(|i| (0..4).map(|c| q.p[c][i] * part[c]).sum()), g * area));
            }
        }
    }
    let all: f32 = spots.iter().map(|s| s.1).sum();
    let (mut at, mut size) = ([0.5; 3], 0.4);
    if all > 1e-6 && !b.solid_cube {
        at = std::array::from_fn(|i| spots.iter().map(|(p, g)| p[i] * g).sum::<f32>() / all);
        let far: f32 = spots.iter().map(|(p, g)| (0..3).map(|i| (p[i] - at[i]).powi(2)).sum::<f32>() * g).sum();
        size = (far / all).sqrt().clamp(0.06, 0.4);
    }
    Shine { color: c.map(|v| v / m), at, size }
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
    fn fewer_lights_keep_all_the_light() {
        let lamp = |x: f32, level: u8| Light { pos: [x, 0.5, 0.5], color: [1.0; 3], level, count: 1, size: 0.1, lava: false };
        // Twenty torches on a row, a lonely one far off, and a lamp of another kind among them.
        let row: Vec<Light> = (0..20).map(|i| lamp(i as f32 + 0.5, 14)).chain([lamp(900.5, 14), lamp(3.5, 7)]).collect();
        assert_eq!(fewer_lights(row.clone(), 100).len(), 22);
        let few = fewer_lights(row.clone(), 8);
        assert!(few.len() <= 8);
        assert_eq!(few.iter().map(|l| l.count).sum::<u32>(), 22);
        assert!(few.iter().all(|l| row.iter().any(|r| r.pos == l.pos && r.level == l.level)));
        assert!(few.iter().any(|l| l.pos[0] == 900.5 && l.count == 1));
        // Whatever order they are found in.
        let back = fewer_lights(row.into_iter().rev().collect(), 8);
        assert!(few.iter().zip(&back).all(|(a, b)| a.pos == b.pos && a.count == b.count));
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
    fn whole_faces_keep_all_they_have_in_common() {
        let look = Look { mat: 70_000, group: 3, tint: [1, 200, 30], sky: true };
        let key = |dir, plane, rest, turn| pack(dir, plane, rest, turn, look);
        let k = key(5, 15, 0.8888889, [1, 0, -1, 0, 0, 1]);
        assert_eq!(unpack(k), (5, 15, 0.8888889, [1, 0, -1, 0, 0, 1], look));
        // In the order the faces are written in.
        assert!(k > key(4, 15, 1.0, [1; 6]) && k > key(5, 14, 1.0, [1; 6]));
        assert!(k < pack(0, 0, 0.0, [-1; 6], Look { mat: 70_001, group: 0, tint: [0; 3], sky: false }));
    }

    #[test]
    fn joined_faces_point_outwards() {
        for (dir, d) in DIRS.iter().enumerate() {
            let axis = [1, 2, 0][dir / 2];
            let (a, b) = face_axes(axis);
            let mut c = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]].map(|[s, t]| {
                let mut p = [0.0; 3];
                (p[a], p[b]) = (s, t);
                p
            });
            if faces_away(dir as u8) {
                c.reverse();
            }
            assert!(crate::model::dot(crate::model::normal(&c), d.map(|v| v as f32)) > 0.0);
        }
    }

    #[test]
    fn stacked_faces_become_one() {
        let mut faces = vec![stalk(3.0, 0), stalk(5.0, 0), stalk(4.0, 0), stalk(8.0, 0), stalk(6.0, 1)];
        stack(&mut faces, &mut vec![]);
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
        stack(&mut faces, &mut vec![]);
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
