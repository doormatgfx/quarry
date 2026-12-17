//! A rectangular patch of loaded chunks with fast block lookups.

use crate::blocks::{AIR, Registry, State, StateId};
use crate::chunk::{Blocks, Chunk};
use crate::region::RegionFile;
use crate::store::Store;
use anyhow::Result;
use rayon::prelude::*;
use std::sync::Arc;

struct Loaded {
    min_sy: i32,
    blocks: Vec<Blocks>,
    chunk: Chunk,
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
    pub missing_chunks: usize,
}

impl Area {
    /// Load all chunks touching a block rectangle (inclusive). Only sections
    /// between `y0` and the sky are unpacked.
    pub fn load(
        reg: &Registry,
        dir: &Store,
        [x0, z0, x1, z1]: [i32; 4],
        y0: i32,
        progress: &(dyn Fn(f32) + Sync),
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
        let done = std::sync::atomic::AtomicUsize::new(0);
        // One region at a time keeps memory bounded; its chunks load in parallel.
        for (rx, rz) in regions {
            let Some(file) = RegionFile::open(dir, rx, rz)? else {
                continue;
            };
            let list: Vec<(i32, i32)> = (cz0.max(rz * 32)..=cz1.min(rz * 32 + 31))
                .flat_map(|z| (cx0.max(rx * 32)..=cx1.min(rx * 32 + 31)).map(move |x| (x, z)))
                .collect();
            let got: Vec<_> = list
                .par_iter()
                .map(|&(cx, cz)| {
                    let r = load_chunk(reg, &file, cx, cz, y0);
                    let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if n % 64 == 0 {
                        progress(n as f32 / (nx * nz) as f32);
                    }
                    (cx, cz, r)
                })
                .collect();
            for (cx, cz, r) in got {
                chunks[((cz - cz0) * nx + cx - cx0) as usize] = r?;
            }
        }
        let data_version = chunks
            .iter()
            .flatten()
            .map(|c| c.chunk.data_version)
            .max()
            .unwrap_or(0);
        let missing_chunks = chunks.iter().filter(|c| c.is_none()).count();
        Ok(Self {
            cx0,
            cz0,
            nx,
            nz,
            chunks,
            states: reg.snapshot(),
            data_version,
            missing_chunks,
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
) -> Result<Option<Loaded>> {
    // A single damaged chunk should leave a hole, not stop the export.
    let Ok(Some(raw)) = file.chunk((cx & 31) as usize, (cz & 31) as usize) else {
        return Ok(None);
    };
    let Some(chunk) = Chunk::parse(reg, &raw)? else {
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
