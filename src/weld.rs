//! The arrays that make up an object in Blender, with one vertex wherever
//! corners of its faces meet.
//!
//! Faces come in portions, mostly one for each section of 16³ blocks. Every
//! portion first sorts out its own corners. What is left of them is then
//! compared between portions, and all of that happens on all cores, with the
//! same outcome as going through the faces one by one.

use crate::export::to_blender;
use crate::mesh::Face;
use crate::model::V3;
use rayon::prelude::*;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};

/// Place of a corner, rounded enough to find the ones that belong together.
type Spot = [i32; 3];

fn spot(p: V3) -> Spot {
    p.map(|v| {
        // Half a step rounds away from zero.
        let v = v * 2048.0;
        let whole = v as i32;
        let rest = v - whole as f32;
        whole + (rest >= 0.5) as i32 - (rest <= -0.5) as i32
    })
}

/// What `Known` can hold.
trait Key: Copy + PartialEq {
    fn hash(self) -> u64;
}

impl Key for Spot {
    fn hash(self) -> u64 {
        let [x, y, z] = self.map(|v| v as u32 as u64);
        x.wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .wrapping_add(y.wrapping_mul(0xC2B2_AE3D_27D4_EB4F))
            .wrapping_add(z.wrapping_mul(0x1656_67B1_9E37_79F9))
    }
}

/// The corners of a face, from the lowest number to the highest.
type Ring = [u32; 4];

impl Key for Ring {
    fn hash(self) -> u64 {
        let [a, b, c, d] = self;
        [a as i32, b as i32, (c ^ d.rotate_left(16)) as i32].hash()
    }
}

fn ring(corners: &[u32]) -> Ring {
    let mut r: Ring = corners.try_into().unwrap();
    r.sort_unstable();
    r
}

/// How many bits of a hash choose who looks after a corner; see `number`.
const DEAL: u32 = 6;

/// Things, each one once, numbered in the order in which they come up.
struct Known<K> {
    /// Each one, and where in `table` its number stands.
    list: Vec<(K, u32)>,
    /// A number counts only if what it leads to points back here. So nothing
    /// has to be wiped before the next use.
    table: Vec<u32>,
}

impl<K> Default for Known<K> {
    fn default() -> Self {
        Self { list: vec![], table: vec![] }
    }
}

impl<K: Key> Known<K> {
    /// The number of a thing: the next one if it was not there yet.
    fn add(&mut self, s: K) -> u32 {
        if self.list.len() * 2 >= self.table.len() {
            self.table = vec![0; (self.table.len() * 2).max(1 << 12)];
            for (s, _) in std::mem::take(&mut self.list) {
                self.place(s);
            }
        }
        self.place(s)
    }

    fn place(&mut self, s: K) -> u32 {
        let size = self.table.len();
        let mut at = (s.hash() << DEAL >> (64 - size.trailing_zeros())) as usize;
        loop {
            match self.list.get(self.table[at] as usize) {
                Some((other, place)) if *place == at as u32 => {
                    if *other == s {
                        return self.table[at];
                    }
                    at = (at + 1) & (size - 1);
                }
                _ => {
                    let n = self.list.len() as u32;
                    self.table[at] = n;
                    self.list.push((s, at as u32));
                    return n;
                }
            }
        }
    }
}

/// Numbers things in the order in which they come up, for keys that are small
/// numbers themselves. Works like `Known`.
#[derive(Default)]
struct Seen(Vec<u32>);

impl Seen {
    fn add(&mut self, key: u32, list: &mut Vec<u32>) -> u32 {
        let k = key as usize;
        if k >= self.0.len() {
            self.0.resize(k + 1, 0);
        }
        if list.get(self.0[k] as usize) != Some(&key) {
            self.0[k] = list.len() as u32;
            list.push(key);
        }
        self.0[k]
    }
}

/// What one portion adds to one object.
#[derive(Default)]
struct Piece {
    /// Which of the portion's faces.
    faces: Vec<u32>,
    /// Their corners, each one once, in the order in which they come up.
    spots: Vec<(Spot, u32)>,
    at: Vec<V3>,
    /// Which of those each corner of each face is.
    corners: Vec<u32>,
    /// The materials in the order in which they come up, and each face's.
    mats: Vec<u32>,
    slots: Vec<u16>,
    /// Some faces use a corner twice.
    odd: bool,
}

impl Piece {
    fn drop_faces(&mut self, gone: &[bool]) {
        let mut stay = gone.iter().map(|g| !g);
        self.faces.retain(|_| stay.next().unwrap());
        let mut stay = gone.iter().map(|g| !g);
        self.slots.retain(|_| stay.next().unwrap());
        let mut stay = gone.iter().flat_map(|g| [!g; 4]);
        self.corners.retain(|_| stay.next().unwrap());
    }
}

#[derive(Default)]
struct Desk {
    corners: Known<Spot>,
    rings: Known<Ring>,
    groups: Seen,
    mats: Seen,
}

/// Sort a portion's faces by object, and find the corners they share. Where
/// two faces have the same four corners, such as the two sides of a flower,
/// only the first can stay: Blender does not allow for more.
fn pieces(faces: &[Face], weld: bool, desk: &mut Desk) -> Vec<(u32, Piece)> {
    let (mut groups, mut out) = (vec![], Vec::<Piece>::new());
    for (i, f) in faces.iter().enumerate() {
        let g = desk.groups.add(f.group, &mut groups) as usize;
        if g == out.len() {
            out.push(Piece::default());
        }
        out[g].faces.push(i as u32);
    }
    for p in &mut out {
        p.corners.reserve_exact(p.faces.len() * 4);
        p.slots.reserve_exact(p.faces.len());
        for &i in &p.faces {
            let f = &faces[i as usize];
            for c in f.p {
                let next = p.at.len() as u32;
                let n = if weld { desk.corners.add(spot(c)) } else { next };
                if n == next {
                    p.at.push(c);
                }
                p.corners.push(n);
            }
            p.slots.push(desk.mats.add(f.mat, &mut p.mats) as u16);
        }
        p.spots = desk.corners.list.to_vec();
        desk.corners.list.clear();
        if weld {
            let mut known = 0;
            let gone = p.corners.chunks_exact(4).map(|c| {
                let r = ring(c);
                p.odd |= r[0] == r[1] || r[1] == r[2] || r[2] == r[3];
                let new = desk.rings.add(r) == known;
                known += new as u32;
                !new
            });
            let gone: Vec<bool> = gone.collect();
            desk.rings.list.clear();
            if gone.contains(&true) {
                p.drop_faces(&gone);
            }
        }
    }
    groups.into_iter().zip(out).collect()
}

/// Running totals: where each one starts, and then the sum of all.
pub fn starts(sizes: impl Iterator<Item = usize>) -> Vec<usize> {
    let mut all = vec![0];
    all.extend(sizes.scan(0, |sum, n| {
        *sum += n;
        Some(*sum)
    }));
    all
}

/// Cut into parts that end where `starts` says.
pub fn shares<'a, T>(mut all: &'a mut [T], starts: &[usize], each: usize) -> Vec<&'a mut [T]> {
    let sizes = starts.windows(2).map(|w| (w[1] - w[0]) * each);
    sizes
        .map(|n| {
            let (part, rest) = std::mem::take(&mut all).split_at_mut(n);
            all = rest;
            part
        })
        .collect()
}

/// For every corner of every piece, one after another, the number it has in
/// the object. Also gives where each piece's new corners start, and drops the
/// faces that another piece has as well.
fn number(pieces: &mut [(usize, Piece)], own: &[usize]) -> (Vec<u32>, Vec<usize>) {
    let total = *own.last().unwrap();
    // Whether other pieces have it too.
    let shared: Vec<AtomicBool> = (0..total).map(|_| AtomicBool::new(false)).collect();
    // Which corner was the first in the same place. As yet, all of them.
    let first: Vec<AtomicU32> = (0..total as u32).into_par_iter().map(AtomicU32::new).collect();
    if pieces.len() > 1 {
        // Corners in the same place are dealt to the same one of a few helpers,
        // who then never have to look at each other's work.
        let helpers = if total < 1 << 14 { 1 } else { 1 << DEAL };
        let batch = pieces.len().div_ceil(64);
        let dealt: Vec<Vec<Vec<(Spot, u32)>>> = pieces
            .par_chunks(batch)
            .zip(own.par_chunks(batch))
            .map(|(pieces, own)| {
                let mut hands = vec![Vec::new(); helpers];
                for ((_, p), &start) in pieces.iter().zip(own) {
                    for (i, &(s, _)) in p.spots.iter().enumerate() {
                        let to = (s.hash() >> (64 - DEAL)) as usize & (helpers - 1);
                        hands[to].push((s, (start + i) as u32));
                    }
                }
                hands
            })
            .collect();
        (0..helpers).into_par_iter().for_each(|h| {
            let (mut corners, mut ids) = (Known::default(), Vec::new());
            for &(s, id) in dealt.iter().flat_map(|hands| &hands[h]) {
                match ids.get(corners.add(s) as usize) {
                    Some(&f) => {
                        first[id as usize].store(f, Relaxed);
                        shared[f as usize].store(true, Relaxed);
                        shared[id as usize].store(true, Relaxed);
                    }
                    None => ids.push(id),
                }
            }
        });
    }
    let is_new = |i: &usize| first[*i].load(Relaxed) as usize == *i;
    let count = |w: &[usize]| (w[0]..w[1]).filter(is_new).count();
    let fresh: Vec<usize> = own.par_windows(2).map(count).collect();
    let fresh = starts(fresh.into_iter());
    let mut numbers = vec![0; total];
    let jobs: Vec<_> = shares(&mut numbers, own, 1).into_iter().zip(own.iter().zip(&fresh)).collect();
    jobs.into_par_iter().for_each(|(to, (&start, &next))| {
        for (n, i) in (start..start + to.len()).filter(is_new).enumerate() {
            to[i - start] = (next + n) as u32;
        }
    });
    let numbers: Vec<u32> = first.par_iter().map(|f| numbers[f.load(Relaxed) as usize]).collect();

    // Two pieces can only have a face in common if they share all its corners.
    let rings = |(n, (_, p)): (usize, &(usize, Piece))| -> Vec<(u32, Ring)> {
        let id = |c: &u32| own[n] + *c as usize;
        let all = p.corners.chunks_exact(4).enumerate();
        all.filter(|(_, c)| c.iter().all(|c| shared[id(c)].load(Relaxed)))
            .map(|(i, c)| (i as u32, ring(&[0, 1, 2, 3].map(|k| numbers[id(&c[k])]))))
            .collect()
    };
    let rings: Vec<_> = pieces.par_iter().enumerate().map(rings).collect();
    let (mut faces, mut known) = (Known::default(), 0);
    for ((_, p), rings) in pieces.iter_mut().zip(rings) {
        let mut gone = vec![];
        for (i, r) in rings {
            if faces.add(r) == known {
                known += 1;
            } else {
                gone.resize(p.faces.len(), false);
                gone[i as usize] = true;
            }
        }
        if !gone.is_empty() {
            p.drop_faces(&gone);
        }
    }
    (numbers, fresh)
}

pub struct Object {
    pub group: u32,
    pub verts: usize,
    pub faces: usize,
    /// Material slots, in the order in which the faces first ask for them.
    pub materials: Vec<u32>,
    /// Blender will find nothing wrong with it.
    pub clean: bool,
    /// Vertex positions, the vertex of each corner, the UVs of each corner,
    /// then for each face its tint with its share of sky, and its slot.
    pub data: Vec<u8>,
}

pub fn put<const N: usize>(to: &mut [u8], values: impl Iterator<Item = [u8; N]>) {
    for (t, v) in to.chunks_exact_mut(N).zip(values) {
        t.copy_from_slice(&v);
    }
}

fn object(group: u32, portions: &[Vec<Face>], mut pieces: Vec<(usize, Piece)>, origin: V3) -> Object {
    let own = starts(pieces.iter().map(|(_, p)| p.at.len()));
    let (numbers, fresh) = number(&mut pieces, &own);
    let list = starts(pieces.iter().map(|(_, p)| p.faces.len()));
    let (verts, faces) = (*fresh.last().unwrap(), *list.last().unwrap());
    let (mut materials, mut seen) = (vec![], Seen::default());
    let slots: Vec<Vec<u16>> = pieces
        .iter()
        .map(|(_, p)| p.mats.iter().map(|&m| seen.add(m, &mut materials) as u16).collect())
        .collect();
    let mut data = vec![0; (verts * 12 + faces * 54).next_multiple_of(4)];
    let mut rest = &mut data[..];
    let mut array = |starts: &[usize], each: usize| {
        let (now, later) = std::mem::take(&mut rest).split_at_mut(starts.last().unwrap() * each);
        rest = later;
        shares(now, starts, each)
    };
    let arrays = (array(&fresh, 12), array(&list, 16), array(&list, 32), array(&list, 4), array(&list, 2));
    let jobs = arrays.into_par_iter().zip(&pieces).enumerate();
    jobs.for_each(|(n, ((at, corners, uvs, tints, mats), (portion, p)))| {
        let numbers = &numbers[own[n]..own[n + 1]];
        let new = p.at.iter().zip(numbers).filter(|(_, v)| **v as usize >= fresh[n]);
        put(at, new.flat_map(|(at, _)| to_blender(*at, origin)).map(f32::to_le_bytes));
        put(corners, p.corners.iter().map(|&c| numbers[c as usize].to_le_bytes()));
        let faces = || p.faces.iter().map(|&i| &portions[*portion][i as usize]);
        put(uvs, faces().flat_map(|f| f.uv).flat_map(|[u, v]| [u, 1.0 - v]).map(f32::to_le_bytes));
        put(tints, faces().map(|f| [f.tint[0], f.tint[1], f.tint[2], if f.sky { 255 } else { 0 }]));
        put(mats, p.slots.iter().map(|&s| slots[n][s as usize].to_le_bytes()));
    });
    let clean = !pieces.iter().any(|(_, p)| p.odd);
    Object { group, verts, faces, materials, clean, data }
}

/// The objects that these faces make up, sorted by group. Positions are
/// relative to what `origin` says for a group.
pub fn objects(portions: &[Vec<Face>], weld: bool, origin: &(dyn Fn(u32) -> V3 + Sync)) -> Vec<Object> {
    let found: Vec<Vec<(u32, Piece)>> = portions
        .par_iter()
        .map_init(Desk::default, |desk, faces| pieces(faces, weld, desk))
        .collect();
    let mut groups: Vec<Vec<(usize, Piece)>> = vec![];
    for (i, list) in found.into_iter().enumerate() {
        for (g, piece) in list {
            let g = g as usize;
            groups.resize_with(groups.len().max(g + 1), Vec::new);
            groups[g].push((i, piece));
        }
    }
    let groups = groups.into_par_iter().enumerate().filter(|g| !g.1.is_empty());
    groups.map(|(g, pieces)| object(g as u32, portions, pieces, origin(g as u32))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustc_hash::{FxHashMap, FxHashSet};

    /// The same arrays, one face after another.
    fn simply(portions: &[Vec<Face>], group: u32, weld: bool, origin: V3) -> (Vec<u8>, Vec<u32>) {
        let (mut verts, mut corners, mut uvs, mut tints, mut slots) = (vec![], vec![], vec![], vec![], vec![]);
        let (mut index, mut materials, mut rings) = (FxHashMap::default(), vec![], FxHashSet::default());
        for f in portions.iter().flatten().filter(|f| f.group == group) {
            if !materials.contains(&f.mat) {
                materials.push(f.mat);
            }
            let mut ring = f.p.map(|p| p.map(|v| (v * 2048.0).round() as i32));
            ring.sort();
            if weld && !rings.insert(ring) {
                continue;
            }
            for (p, [u, v]) in f.p.into_iter().zip(f.uv) {
                let next = verts.len() as u32 / 12;
                let n = match weld {
                    true => *index.entry(p.map(|v| (v * 2048.0).round() as i32)).or_insert(next),
                    false => next,
                };
                if n == next {
                    verts.extend(to_blender(p, origin).into_iter().flat_map(f32::to_le_bytes));
                }
                corners.extend(n.to_le_bytes());
                uvs.extend([u, 1.0 - v].into_iter().flat_map(f32::to_le_bytes));
            }
            tints.extend([f.tint[0], f.tint[1], f.tint[2], f.sky as u8 * 255]);
            slots.extend((materials.iter().position(|m| *m == f.mat).unwrap() as u16).to_le_bytes());
        }
        let mut data = [verts, corners, uvs, tints, slots].concat();
        data.resize(data.len().next_multiple_of(4), 0);
        (data, materials)
    }

    #[test]
    fn corners_are_numbered_as_if_one_by_one() {
        let mut seed = 7u64;
        let mut dice = |n: u64| {
            seed = seed.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(0x1405);
            (seed >> 33) % n
        };
        // Enough for every way through `number`: on the whole grid, a hair
        // beside it, in the middle of a block, and all over the place.
        let mut portions: Vec<Vec<Face>> = vec![];
        for size in [900, 0, 1, 6000, 40, 9000, 700] {
            let mut place = |_| match dice(4) {
                0 => dice(40) as f32 - 12.0 + 0.0001,
                1 => dice(80) as f32 / 2.0 - 12.0,
                _ => dice(40) as f32 - 12.0,
            };
            let faces = (0..size).map(|i| Face {
                p: std::array::from_fn(|_| std::array::from_fn(&mut place)),
                uv: [[i as f32 / 7.0, 0.25], [1.0, 0.0], [0.5, i as f32], [0.0, 1.0]],
                tint: [i as u8, 3, 255],
                sky: i % 3 == 0,
                mat: (i * i % 11) as u32,
                group: [4, 0, 4, 4, 2][i % 5],
            });
            portions.push(faces.collect());
        }
        // The same faces again, turned over: some at home, some elsewhere.
        for (from, to) in [(0, 0), (3, 5), (5, 6), (6, 4), (3, 0)] {
            for i in (0..portions[from].len()).step_by(9) {
                let mut f = portions[from][i].clone();
                f.p.reverse();
                f.mat += 20;
                let at = i * 7 % (portions[to].len() + 1);
                portions[to].insert(at, f);
            }
        }
        for weld in [true, false] {
            let origin = |g: u32| [g as f32, 0.5, -3.0];
            let got = objects(&portions, weld, &origin);
            assert_eq!(got.iter().map(|o| o.group).collect::<Vec<_>>(), [0, 2, 4]);
            for o in got {
                let (data, materials) = simply(&portions, o.group, weld, origin(o.group));
                assert!(o.data == data && o.materials == materials);
                assert_eq!(o.data.len(), (o.verts * 12 + o.faces * 54).next_multiple_of(4));
                let corners = &o.data[o.verts * 12..][..o.faces * 16];
                let twice = |f: &[u8]| {
                    let c: Vec<_> = f.chunks_exact(4).collect();
                    (1..4).any(|i| c[..i].contains(&c[i]))
                };
                assert_eq!(o.clean, !corners.chunks_exact(16).any(twice));
            }
        }
    }

    #[test]
    fn rounding_is_that_of_the_language() {
        let mut v = -40.0f32;
        while v < 40.0 {
            assert_eq!(spot([v, v * 97.0, -v]), [v, v * 97.0, -v].map(|v| (v * 2048.0).round() as i32));
            v += 0.000_061;
        }
    }
}
