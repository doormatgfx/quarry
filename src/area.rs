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
    /// The files of a few regions, in the order they are asked for.
    fn open(&mut self, dir: &Store, wanted: &[(i32, i32)]) -> Result<Vec<Option<Arc<RegionFile>>>> {
        let new: Vec<_> = wanted.iter().filter(|w| !self.0.iter().any(|(k, _)| k == *w)).collect();
        let read = |&&(rx, rz): &&(i32, i32)| Ok(((rx, rz), RegionFile::open(dir, rx, rz)?.map(Arc::new)));
        let new: Vec<_> = new.par_iter().map(read).collect::<Result<_>>()?;
        let files = |k: &(i32, i32)| {
            self.0.iter().chain(&new).find(|r| r.0 == *k).and_then(|r| r.1.clone())
        };
        let found = wanted.iter().map(files).collect();
        // The ones used last stay.
        self.0.sort_by_key(|(k, _)| wanted.contains(k));
        self.0.extend(new);
        let n = self.0.len();
        self.0.drain(..n.saturating_sub(16));
        Ok(found)
    }
}

pub struct Area {
    cx0: i32,
    cz0: i32,
    nx: i32,
    nz: i32,
    chunks: Vec<Option<Loaded>>,
    /// Every state known once loading finished; index with a `StateId`.
    pub states: Arc<Vec<Arc<State>>>,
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
        // A few regions at a time keep memory bounded; all their chunks load in parallel.
        for batch in regions.chunks(9) {
            let files = cache.open(dir, batch)?;
            let more = |&(rx, rz): &(i32, i32)| RegionFile::open(apart.as_ref()?, rx, rz).ok()?;
            let entities: Vec<Option<RegionFile>> = batch.par_iter().map(more).collect();
            let own = |i: usize| {
                let (rx, rz) = batch[i];
                (cz0.max(rz * 32)..=cz1.min(rz * 32 + 31))
                    .flat_map(move |z| (cx0.max(rx * 32)..=cx1.min(rx * 32 + 31)).map(move |x| (i, x, z)))
            };
            let list: Vec<_> = (0..batch.len()).filter(|&i| files[i].is_some()).flat_map(own).collect();
            let mut got = list
                .par_iter()
                .map(|&(i, cx, cz)| {
                    let r = load_chunk(reg, files[i].as_ref().unwrap(), cx, cz, y0, want_things);
                    let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if n % 64 == 0 {
                        progress(n as f32 / (nx * nz) as f32);
                    }
                    r
                })
                .collect::<Vec<_>>()
                .into_iter();
            for part in list.chunk_by(|a, b| a.0 == b.0) {
                for (&(_, cx, cz), r) in part.iter().zip(&mut got) {
                    let mut r = r?;
                    if let Some(l) = &mut r {
                        found.append(&mut l.chunk.things);
                        block_things.append(&mut l.chunk.block_things);
                    }
                    chunks[((cz - cz0) * nx + cx - cx0) as usize] = r;
                }
                if let Some(file) = &entities[part[0].0] {
                    let read = |&(_, cx, cz): &(usize, i32, i32)| {
                        file.with_chunk((cx & 31) as usize, (cz & 31) as usize, things::read_entity_chunk).ok()?
                    };
                    let more: Vec<Vec<Thing>> = part.par_iter().filter_map(read).collect();
                    found.extend(more.into_iter().flatten());
                }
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
        let at = ((y & 15) << 8 | (z & 15) << 4 | x & 15) as usize;
        c.blocks.get(i as usize).map_or(AIR, |b| b.at(at))
    }

    /// The blocks of a whole section. `None` where there is only air.
    pub fn section(&self, sx: i32, sy: i32, sz: i32) -> Option<&Blocks> {
        let c = self.at(sx * 16, sz * 16)?;
        let blocks = c.blocks.get(usize::try_from(sy - c.min_sy).ok()?)?;
        (!matches!(blocks, Blocks::Uniform(AIR))).then_some(blocks)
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

    /// Height of the highest section that holds anything, up to its last block.
    pub fn ceiling(&self) -> i32 {
        let top = |c: &Loaded| (c.min_sy + c.blocks.len() as i32) * 16 - 1;
        self.chunks.iter().flatten().map(top).max().unwrap_or(i32::MIN / 2)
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
    let read = |raw: &[u8]| Chunk::parse_with(reg, raw, things);
    let Ok(Some(chunk)) = file.with_chunk((cx & 31) as usize, (cz & 31) as usize, read) else {
        return Ok(None);
    };
    let Some(mut chunk) = chunk? else {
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
    chunk.sections.iter_mut().for_each(|s| s.drop_blocks());
    Ok(Some(Loaded {
        min_sy,
        blocks,
        chunk,
    }))
}
