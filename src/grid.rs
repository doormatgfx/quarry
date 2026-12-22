//! One bit for every block of a box, so that questions about neighbours get
//! their answer for 64 blocks at a time.

use rayon::prelude::*;

/// A box made of whole sections. Rows of blocks run along x, 64 to a word; the
/// rows lie on top of each other, and the walls they make stand along z.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    /// The lowest corner: a multiple of 64 along x, and of 16 along y and z.
    pub min: [i32; 3],
    /// Words in a row, rows in a wall, and walls.
    pub w: usize,
    pub h: usize,
    pub d: usize,
}

impl Frame {
    /// Holds the blocks from `lo` to `hi`, and at least one more on every side.
    pub fn around(lo: [i32; 3], hi: [i32; 3]) -> Self {
        let min = [(lo[0] - 1) & !63, (lo[1] - 1) & !15, (lo[2] - 1) & !15];
        let end = [(hi[0] + 1) | 63, (hi[1] + 1) | 15, (hi[2] + 1) | 15];
        let n = |i: usize| (end[i] - min[i] + 1) as usize;
        Self { min, w: n(0) / 64, h: n(1), d: n(2) }
    }

    /// Words in a wall.
    pub fn wall(&self) -> usize {
        self.w * self.h
    }

    /// Where a block's row begins.
    fn row(&self, y: i32, z: i32) -> Option<usize> {
        let y = usize::try_from(y - self.min[1]).ok().filter(|y| *y < self.h)?;
        let z = usize::try_from(z - self.min[2]).ok().filter(|z| *z < self.d)?;
        Some((z * self.h + y) * self.w)
    }

    /// One word per 64 columns for every wall, with the bits of the columns
    /// that `f` says yes to.
    pub fn columns(&self, f: impl Fn(i32, i32) -> bool + Sync) -> Vec<u64> {
        let word = |i: usize| {
            let (x, z) = (self.min[0] + (i % self.w * 64) as i32, self.min[2] + (i / self.w) as i32);
            (0..64).fold(0, |m, b| m | (f(x + b, z) as u64) << b)
        };
        (0..self.w * self.d).into_par_iter().with_min_len(self.w).map(word).collect()
    }
}

/// 64 bits of a row from any place on, with nothing before and after the row.
pub fn bits_from(row: &[u64], at: i32) -> u64 {
    let word = |i: i32| usize::try_from(i).ok().and_then(|i| row.get(i)).copied().unwrap_or(0);
    let (i, s) = (at >> 6, at & 63);
    match s {
        0 => word(i),
        _ => word(i) >> s | word(i + 1) << (64 - s),
    }
}

/// For each bit in word `i` of a row, the bit before it and the bit after it.
pub fn neighbours(row: &[u64], i: usize) -> [u64; 2] {
    let v = row[i];
    let before = if i > 0 { row[i - 1] >> 63 } else { 0 };
    let after = row.get(i + 1).map_or(0, |n| n << 63);
    [v << 1 | before, v >> 1 | after]
}

pub struct Grid {
    pub frame: Frame,
    pub bits: Vec<u64>,
}

impl Grid {
    pub fn new(frame: Frame) -> Self {
        Self {
            frame,
            bits: vec![0; frame.wall() * frame.d],
        }
    }

    pub fn get(&self, [x, y, z]: [i32; 3]) -> bool {
        self.from(x, y, z) & 1 == 1
    }

    /// The 64 blocks from `x` on; there is nothing beyond the frame.
    pub fn from(&self, x: i32, y: i32, z: i32) -> u64 {
        match self.frame.row(y, z) {
            Some(i) => bits_from(&self.bits[i..i + self.frame.w], x - self.frame.min[0]),
            None => 0,
        }
    }

    /// Adds everything that can be reached from what is marked, in at most
    /// `steps` steps from block to block, without entering `shut`. It stays in
    /// the rows `from` to `to` of each wall and in the columns of `within`.
    pub fn flood(&mut self, shut: &Grid, within: &[u64], [from, to]: [usize; 2], steps: u32) {
        let (w, wall) = (self.frame.w, self.frame.wall());
        let h = self.frame.h;
        // What the last step added, and which rows of it hold anything at all.
        let mut front = self.bits.clone();
        let mut live: Vec<bool> = front.par_chunks(w).with_min_len(h).map(|r| r.iter().any(|&v| v != 0)).collect();
        let mut next = vec![0u64; front.len()];
        let mut next_live = vec![false; live.len()];
        let nothing = vec![0u64; w];
        for _ in 0..steps {
            let row = |z: usize, y: usize| -> &[u64] {
                let r = z * h + y;
                if live[r] { &front[r * w..][..w] } else { &nothing }
            };
            let walls = self.bits.par_chunks_mut(wall).zip(next.par_chunks_mut(wall)).zip(next_live.par_chunks_mut(h));
            walls.enumerate().for_each(|(z, ((seen, next), next_live))| {
                next_live.fill(false);
                let within = &within[z * w..][..w];
                if z == 0 || z + 1 == self.frame.d || within.iter().all(|&v| v == 0) {
                    return;
                }
                for y in from..=to {
                    let r = z * h + y;
                    if !(live[r] | live[r - 1] | live[r + 1] | live[r - h] | live[r + h]) {
                        continue;
                    }
                    let around = [row(z, y - 1), row(z, y + 1), row(z - 1, y), row(z + 1, y)];
                    let (here, shut) = (row(z, y), &shut.bits[r * w..][..w]);
                    let (seen, next) = (&mut seen[y * w..][..w], &mut next[y * w..][..w]);
                    let mut any = 0;
                    for i in 0..w {
                        let [west, east] = neighbours(here, i);
                        let near = around.iter().fold(west | east, |m, r| m | r[i]);
                        let new = near & within[i] & !shut[i] & !seen[i];
                        next[i] = new;
                        seen[i] |= new;
                        any |= new;
                    }
                    next_live[y] = any != 0;
                }
            });
            std::mem::swap(&mut front, &mut next);
            std::mem::swap(&mut live, &mut next_live);
            if !live.contains(&true) {
                break;
            }
        }
    }

    /// Unmarks everything that touches one of the `found` blocks, corners
    /// included, or touches something unmarked that way. `found` holds words
    /// by their place in `bits`.
    pub fn unravel(&mut self, mut found: Vec<(usize, u64)>) {
        let (w, wall) = (self.frame.w as isize, self.frame.wall() as isize);
        while let Some((at, new)) = found.pop() {
            let mut take = |i: isize, near: u64| {
                let Some(v) = usize::try_from(i).ok().and_then(|i| self.bits.get_mut(i)) else {
                    return;
                };
                let hit = *v & near;
                if hit != 0 {
                    *v &= !hit;
                    found.push((i as usize, hit));
                }
            };
            let x = at as isize % w;
            for row in [-wall, 0, wall].into_iter().flat_map(|z| [z - w, z, z + w]) {
                let i = at as isize + row;
                take(i, new | new << 1 | new >> 1);
                if new & 1 == 1 && x > 0 {
                    take(i - 1, 1 << 63);
                }
                if new >> 63 == 1 && x + 1 < w {
                    take(i + 1, 1);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame of 128 × 32 × 32 blocks with about one block in `n` marked, but
    /// none in its outermost rows.
    fn speckled(n: u64, mut seed: u64) -> Grid {
        let mut g = Grid::new(Frame::around([1, 1, 1], [126, 30, 30]));
        for p in all(g.frame).into_iter().filter(|p| p[1] % 31 != 0 && p[2] % 31 != 0) {
            seed = seed.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(0x1405);
            let i = g.frame.row(p[1], p[2]).unwrap() + p[0] as usize / 64;
            g.bits[i] |= ((((seed >> 33) % n) == 0) as u64) << (p[0] % 64);
        }
        g
    }

    fn all(f: Frame) -> Vec<[i32; 3]> {
        let mut out = vec![];
        for z in 0..f.d as i32 {
            for y in 0..f.h as i32 {
                out.extend((0..f.w as i32 * 64).map(|x| [f.min[0] + x, f.min[1] + y, f.min[2] + z]));
            }
        }
        out
    }

    #[test]
    fn frames_have_room_to_spare() {
        let f = Frame::around([0, 0, 0], [63, 15, 15]);
        assert_eq!((f.min, f.w, f.h, f.d), ([-64, -16, -16], 3, 48, 48));
        let f = Frame::around([1, 1, 1], [62, 14, 14]);
        assert_eq!((f.min, f.w, f.h, f.d), ([0, 0, 0], 1, 16, 16));
    }

    #[test]
    fn rows_can_be_read_from_anywhere() {
        let row = [1u64 << 63 | 1, 0b101];
        assert_eq!(bits_from(&row, 0), row[0]);
        assert_eq!(bits_from(&row, 63), 0b1011);
        assert_eq!(bits_from(&row, -1), 0b10);
        assert_eq!(bits_from(&row, 128), 0);
        assert_eq!(neighbours(&row, 1), [0b1011, 0b10]);
        assert_eq!(neighbours(&row, 0)[1], 1 << 63 | 1 << 62);
    }

    #[test]
    fn floods_go_step_by_step() {
        let shut = speckled(3, 5);
        let f = shut.frame;
        let within = f.columns(|x, z| (1..=126).contains(&x) && (1..=30).contains(&z) && x + z < 140);
        let room = |p: [i32; 3]| (1..=126).contains(&p[0]) && (1..=30).contains(&p[2]) && p[0] + p[2] < 140 && (2..=29).contains(&p[1]);
        let start: Vec<[i32; 3]> = [[4, 5, 6], [63, 20, 9], [64, 8, 20], [120, 29, 3]].into_iter().filter(|p| !shut.get(*p)).collect();
        assert!(start.len() > 1);
        let mut g = Grid::new(f);
        for p in &start {
            let i = f.row(p[1], p[2]).unwrap() + p[0] as usize / 64;
            g.bits[i] |= 1 << (p[0] % 64);
        }
        g.flood(&shut, &within, [2, 29], 9);
        // The same, one block after another.
        let mut far: rustc_hash::FxHashMap<[i32; 3], u32> = start.iter().map(|p| (*p, 0)).collect();
        let mut list = start;
        let mut i = 0;
        while i < list.len() {
            let (p, n) = (list[i], far[&list[i]]);
            i += 1;
            for d in crate::model::DIRS {
                let q = [p[0] + d[0], p[1] + d[1], p[2] + d[2]];
                if n < 9 && room(q) && !shut.get(q) && !far.contains_key(&q) {
                    far.insert(q, n + 1);
                    list.push(q);
                }
            }
        }
        assert!(list.len() > 500);
        for p in all(f) {
            assert_eq!(g.get(p), far.contains_key(&p), "{p:?}");
        }
    }

    #[test]
    fn unravelling_takes_all_that_hangs_together() {
        let mut g = speckled(9, 11);
        let f = g.frame;
        let marked: rustc_hash::FxHashSet<[i32; 3]> = all(f).into_iter().filter(|p| g.get(*p)).collect();
        let first = [63, 14, 15];
        let i = f.row(first[1], first[2]).unwrap();
        g.unravel(vec![(i, 1 << 63)]);
        let (mut left, mut stack) = (marked, vec![first]);
        while let Some(p) = stack.pop() {
            for i in 0..27 {
                let q = [p[0] + i % 3 - 1, p[1] + i / 3 % 3 - 1, p[2] + i / 9 - 1];
                if left.remove(&q) {
                    stack.push(q);
                }
            }
        }
        for p in all(f) {
            assert_eq!(g.get(p), left.contains(&p), "{p:?}");
        }
    }
}
