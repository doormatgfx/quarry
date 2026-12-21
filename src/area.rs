//! A rectangular patch of loaded chunks with fast block lookups.

use crate::blocks::{AIR, Registry, State, StateId};
use crate::chunk::{Blocks, Chunk};
use crate::region::RegionFile;
use crate::store::Store;
use crate::things::{self, BlockThing, Thing};
use anyhow::Result;
use rayon::prelude::*;
use std::sync::Arc;

struct Loaded {
    min_sy: i32,
    blocks: Vec<Blocks>,
    chunk: Chunk,
}

/// Region files read a moment ago. A large export walks the world tile by
/// tile, and neighbouring tiles need the same files for their edges.
#[derive(Default)]
pub struct Regions(Vec<((i32, i32), Option<Arc<RegionFile>>)>);

impl Regions {
    fn open(&mut self, dir: &Store, rx: i32, rz: i32) -> Result<Option<Arc<RegionFile>>> {
        if let Some(i) = self.0.iter().position(|(k, _)| *k == (rx, rz)) {
            let hit = self.0.remove(i);
            self.0.push(hit);
        } else {
            if self.0.len() >= 16 {
                self.0.remove(0);
            }
            self.0.push(((rx, rz), RegionFile::open(dir, rx, rz)?.map(Arc::new)));
        }
        Ok(self.0.last().unwrap().1.clone())
    }
}

pub struct Area {
    cx0: i32,
    cz0: i32,
    nx: i32,
    nz: i32,
    chunks: Vec<Option<Loaded>>,
    /// Every state known once loading finished; index with a `StateId`.
    pub states: Vec<Arc<State>>,
    pub data_version: i32,
    /// Filled when loading was asked to read them.
    pub things: Vec<Thing>,
    pub block_things: Vec<BlockThing>,
}

impl Area {
    /// Load all chunks touching a block rectangle (inclusive). Only sections
    /// between `y0` and the sky are unpacked. `things` also reads mobs, item
    /// frames and what signs say.
    pub fn load(
        reg: &Registry,
        dir: &Store,
        [x0, z0, x1, z1]: [i32; 4],
        y0: i32,
        want_things: bool,
        progress: &(dyn Fn(f32) + Sync),
    ) -> Result<Self> {
        Self::load_with(reg, dir, [x0, z0, x1, z1], y0, want_things, progress, &mut Regions::default())
    }

    /// As `load`, sharing region files with earlier calls.
    #[allow(clippy::too_many_arguments)]
    pub fn load_with(
        reg: &Registry,
        dir: &Store,
        [x0, z0, x1, z1]: [i32; 4],
        y0: i32,
        want_things: bool,
        progress: &(dyn Fn(f32) + Sync),
        cache: &mut Regions,
    ) -> Result<Self> {
        let (cx0, cz0, cx1, cz1) = (x0 >> 4, z0 >> 4, x1 >> 4, z1 >> 4);
        let (nx, nz) = (cx1 - cx0 + 1, cz1 - cz0 + 1);
        let mut regions = Vec::new();
        for rz in cz0 >> 5..=cz1 >> 5 {
            for rx in cx0 >> 5..=cx1 >> 5 {
                regions.push((rx, rz));
            }
        }
        let mut chunks: Vec<Option<Loaded>> = (0..nx * nz).map(|_| None).collect();
        let (mut found, mut block_things) = (Vec::new(), Vec::new());
        // Since 1.17 entities live in region files of their own, next to the blocks.
        let apart = dir.parent().map(|p| p.join("entities")).filter(|_| want_things);
        let done = std::sync::atomic::AtomicUsize::new(0);
        // One region at a time keeps memory bounded; its chunks load in parallel.
        for (rx, rz) in regions {
            let Some(file) = cache.open(dir, rx, rz)? else {
                continue;
            };
            let list: Vec<(i32, i32)> = (cz0.max(rz * 32)..=cz1.min(rz * 32 + 31))
                .flat_map(|z| (cx0.max(rx * 32)..=cx1.min(rx * 32 + 31)).map(move |x| (x, z)))
                .collect();
            let got: Vec<_> = list
                .par_iter()
                .map(|&(cx, cz)| {
                    let r = load_chunk(reg, &file, cx, cz, y0, want_things);
                    let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if n % 64 == 0 {
                        progress(n as f32 / (nx * nz) as f32);
                    }
                    (cx, cz, r)
                })
                .collect();
            for (cx, cz, r) in got {
                let mut r = r?;
                if let Some(l) = &mut r {
                    found.append(&mut l.chunk.things);
                    block_things.append(&mut l.chunk.block_things);
                }
                chunks[((cz - cz0) * nx + cx - cx0) as usize] = r;
            }
            if let Some(Ok(Some(file))) = apart.as_ref().map(|a| RegionFile::open(a, rx, rz)) {
                let more: Vec<Vec<Thing>> = list
                    .par_iter()
                    .filter_map(|&(cx, cz)| {
                        let raw = file.chunk((cx & 31) as usize, (cz & 31) as usize).ok()??;
                        Some(things::read_entity_chunk(&raw))
                    })
                    .collect();
                found.extend(more.into_iter().flatten());
            }
        }
        let data_version = chunks
            .iter()
            .flatten()
            .map(|c| c.chunk.data_version)
            .max()
            .unwrap_or(0);
        Ok(Self {
            cx0,
            cz0,
            nx,
            nz,
            chunks,
            states: reg.snapshot(),
            data_version,
            things: found,
            block_things,
        })
    }

    fn at(&self, x: i32, z: i32) -> Option<&Loaded> {
        let (cx, cz) = ((x >> 4) - self.cx0, (z >> 4) - self.cz0);
        if cx < 0 || cz < 0 || cx >= self.nx || cz >= self.nz {
            return None;
        }
        self.chunks[(cz * self.nx + cx) as usize].as_ref()
    }

    pub fn get(&self, x: i32, y: i32, z: i32) -> StateId {
        let Some(c) = self.at(x, z) else { return AIR };
        let i = (y >> 4) - c.min_sy;
        if i < 0 {
            return AIR;
        }
        match c.blocks.get(i as usize) {
            None => AIR,
            Some(Blocks::Uniform(s)) => *s,
            Some(Blocks::Dense(d)) => d[((y & 15) << 8 | (z & 15) << 4 | x & 15) as usize],
        }
    }

    /// The single state filling a whole section, if there is one.
    pub fn uniform(&self, sx: i32, sy: i32, sz: i32) -> Option<StateId> {
        let Some(c) = self.at(sx * 16, sz * 16) else {
            return Some(AIR);
        };
        match c.blocks.get((sy - c.min_sy).max(0) as usize) {
            _ if sy < c.min_sy => Some(AIR),
            None => Some(AIR),
            Some(Blocks::Uniform(s)) => Some(*s),
            Some(Blocks::Dense(_)) => None,
        }
    }

    pub fn biome(&self, x: i32, y: i32, z: i32) -> Option<u16> {
        Some(
            self.at(x, z)?
                .chunk
                .biome((x & 15) as usize, y, (z & 15) as usize),
        )
    }

    /// Highest block position in a column that has any loaded section above it.
    pub fn top(&self, x: i32, z: i32) -> i32 {
        self.at(x, z).map_or(i32::MIN / 2, |c| {
            (c.min_sy + c.blocks.len() as i32) * 16 - 1
        })
    }

    /// Chunks that should exist inside a block rectangle but do not.
    pub fn missing_in(&self, [x0, z0, x1, z1]: [i32; 4]) -> usize {
        (z0 >> 4..=z1 >> 4)
            .flat_map(|cz| (x0 >> 4..=x1 >> 4).map(move |cx| (cx, cz)))
            .filter(|&(cx, cz)| self.at(cx * 16, cz * 16).is_none())
            .count()
    }

    /// Lowest and highest heights holding blocks anywhere in the area.
    pub fn range(&self) -> Option<(i32, i32)> {
        self.chunks
            .iter()
            .flatten()
            .filter_map(|c| c.chunk.range())
            .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)))
    }
}

fn load_chunk(
    reg: &Registry,
    file: &RegionFile,
    cx: i32,
    cz: i32,
    y0: i32,
    things: bool,
) -> Result<Option<Loaded>> {
    // A single damaged chunk should leave a hole, not stop the export.
    let Ok(Some(raw)) = file.chunk((cx & 31) as usize, (cz & 31) as usize) else {
        return Ok(None);
    };
    let Some(chunk) = Chunk::parse_with(reg, &raw, things)? else {
        return Ok(None);
    };
    let Some(first) = chunk.sections.first() else {
        return Ok(None);
    };
    let min_sy = first.y.max(y0 >> 4);
    let mut max_sy = chunk.sections.last().unwrap().y;
    while max_sy >= min_sy && chunk.section(max_sy).is_none_or(|s| s.is_air()) {
        max_sy -= 1;
    }
    let blocks = (min_sy..=max_sy)
        .map(|y| {
            chunk
                .section(y)
                .map_or(Blocks::Uniform(AIR), |s| s.unpack())
        })
        .collect();
    Ok(Some(Loaded {
        min_sy,
        blocks,
        chunk,
    }))
}
