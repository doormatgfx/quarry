//! Chunk decoding for every version since 1.13.

use crate::biome;
use crate::blocks::{AIR, Registry, StateId};
use crate::nbt::{self, Tag};
use crate::things::{self, BlockThing, Thing};
use anyhow::{Result, bail};

/// Palette-compressed values, unpacked on demand.
struct Packed {
    longs: Vec<u64>,
    bits: u32,
    /// Before 1.16 values could straddle two longs.
    straddle: bool,
}

impl Packed {
    fn get(&self, i: usize) -> usize {
        let b = self.bits as usize;
        let mask = (1u64 << b) - 1;
        if self.straddle {
            let bit = i * b;
            let (w, o) = (bit / 64, bit % 64);
            let mut v = self.longs.get(w).copied().unwrap_or(0) >> o;
            if o + b > 64 {
                v |= self.longs.get(w + 1).copied().unwrap_or(0) << (64 - o);
            }
            (v & mask) as usize
        } else {
            let per = 64 / b;
            (self.longs.get(i / per).copied().unwrap_or(0) >> (i % per * b) & mask) as usize
        }
    }
}

fn bits_for(n: usize, min: u32) -> u32 {
    (usize::BITS - (n.max(2) - 1).leading_zeros()).max(min)
}

pub struct Section {
    pub y: i32,
    palette: Vec<StateId>,
    data: Option<Packed>,
    biomes: Vec<u16>,
    biome_data: Option<Packed>,
}

pub enum Blocks {
    Uniform(StateId),
    Dense(Box<[StateId; 4096]>),
}

impl Section {
    pub fn get(&self, x: usize, y: usize, z: usize) -> StateId {
        match &self.data {
            None => self.palette.first().copied().unwrap_or(AIR),
            Some(d) => self
                .palette
                .get(d.get(y << 8 | z << 4 | x))
                .copied()
                .unwrap_or(AIR),
        }
    }
    pub fn is_air(&self) -> bool {
        self.palette.iter().all(|&s| s == AIR)
    }
    pub fn unpack(&self) -> Blocks {
        let Some(d) = &self.data else {
            return Blocks::Uniform(self.palette.first().copied().unwrap_or(AIR));
        };
        let mut out = Box::new([AIR; 4096]);
        for (i, o) in out.iter_mut().enumerate() {
            *o = self.palette.get(d.get(i)).copied().unwrap_or(AIR);
        }
        Blocks::Dense(out)
    }
    /// Biome at quarter resolution, coordinates 0..4.
    fn biome(&self, x: usize, y: usize, z: usize) -> Option<u16> {
        match &self.biome_data {
            None => self.biomes.first().copied(),
            Some(d) => self.biomes.get(d.get(y << 4 | z << 2 | x)).copied(),
        }
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize, Debug, PartialEq, Eq, Hash)]
pub struct Structure {
    pub id: String,
    /// min x, y, z, max x, y, z; inclusive.
    pub bounds: [i32; 6],
}

pub struct Chunk {
    /// Sorted by height, lowest first.
    pub sections: Vec<Section>,
    pub structures: Vec<Structure>,
    pub data_version: i32,
    /// Seconds that players have spent near this chunk.
    pub inhabited: u32,
    /// Mobs and the like, in worlds that keep them inside the chunk; and the
    /// extra data of signs and banners. Only read when asked for.
    pub things: Vec<Thing>,
    pub block_things: Vec<BlockThing>,
    /// Pre-1.18 biome array: 256 columns or 4×4×4 cells.
    old_biomes: Vec<u16>,
}

/// Chunks beyond this generation step have their terrain in place.
fn generated(status: &str) -> bool {
    let s = status.strip_prefix("minecraft:").unwrap_or(status);
    matches!(
        s,
        "full"
            | "spawn"
            | "light"
            | "initialize_light"
            | "features"
            | "postprocessed"
            | "fullchunk"
            | "heightmaps"
            | "mobs_spawned"
            | "decorated"
            | "finalized"
    )
}

impl Chunk {
    /// `None` when the chunk is not generated far enough to show.
    pub fn parse(reg: &Registry, data: &[u8]) -> Result<Option<Self>> {
        Self::parse_with(reg, data, false)
    }

    /// As `parse`; `things` also reads what is in the chunk besides blocks.
    pub fn parse_with(reg: &Registry, data: &[u8], things: bool) -> Result<Option<Self>> {
        let root = nbt::parse(data)?;
        let data_version = root.get("DataVersion").and_then(Tag::int).unwrap_or(0) as i32;
        if data_version < 1451 {
            bail!(
                "chunks from before Minecraft 1.13 are not supported; open the world in a newer version first"
            );
        }
        let lv = root.get("Level").unwrap_or(&root);
        if !lv.get("Status").and_then(Tag::str).is_some_and(generated) {
            return Ok(None);
        }
        let straddle = data_version < 2529;
        let mut sections = Vec::new();
        for s in lv
            .get("sections")
            .or(lv.get("Sections"))
            .map(Tag::list)
            .unwrap_or(&[])
        {
            let Some(y) = s.get("Y").and_then(Tag::int) else {
                continue;
            };
            let bs = s.get("block_states");
            let (pal, data) = match bs {
                Some(b) => (b.get("palette"), b.get("data")),
                None => (s.get("Palette"), s.get("BlockStates")),
            };
            let Some(pal) = pal else { continue };
            let palette: Vec<StateId> = pal.list().iter().map(|e| read_state(reg, e)).collect();
            let data = data
                .and_then(Tag::longs)
                .filter(|l| !l.is_empty() && palette.len() > 1);
            let data = data.map(|longs| Packed {
                longs,
                bits: bits_for(palette.len(), 4),
                straddle,
            });
            let bio = s.get("biomes");
            let biomes: Vec<u16> = bio
                .and_then(|b| b.get("palette"))
                .map(Tag::list)
                .unwrap_or(&[])
                .iter()
                .filter_map(Tag::str)
                .map(|n| reg.biomes.id(&reg.assets, n))
                .collect();
            let biome_data = bio
                .and_then(|b| b.get("data"))
                .and_then(Tag::longs)
                .filter(|l| !l.is_empty() && biomes.len() > 1)
                .map(|longs| Packed {
                    longs,
                    bits: bits_for(biomes.len(), 1),
                    straddle: false,
                });
            sections.push(Section {
                y: y as i32,
                palette,
                data,
                biomes,
                biome_data,
            });
        }
        sections.sort_by_key(|s| s.y);
        let old_biomes = lv
            .get("Biomes")
            .and_then(Tag::ints)
            .unwrap_or_default()
            .iter()
            .map(|&b| reg.biomes.id(&reg.assets, biome::legacy(b)))
            .collect();
        let mut structures = Vec::new();
        let st = lv.get("structures").or(lv.get("Structures"));
        if let Some(starts) = st.and_then(|s| s.get("starts").or(s.get("Starts"))) {
            for (_, v) in starts.entries() {
                structures.extend(read_structure(v));
            }
        }
        let (mut found, mut block_things) = (Vec::new(), Vec::new());
        if things {
            for e in lv.get("Entities").map(Tag::list).unwrap_or(&[]) {
                things::read_entity(e, &mut found);
            }
            let blocks = lv.get("block_entities").or(lv.get("TileEntities"));
            block_things.extend(blocks.map(Tag::list).unwrap_or(&[]).iter().filter_map(things::read_block));
        }
        Ok(Some(Self {
            sections,
            structures,
            data_version,
            inhabited: inhabited(lv),
            things: found,
            block_things,
            old_biomes,
        }))
    }

    pub fn section(&self, sy: i32) -> Option<&Section> {
        let i = self.sections.binary_search_by_key(&sy, |s| s.y).ok()?;
        Some(&self.sections[i])
    }

    pub fn get(&self, x: usize, y: i32, z: usize) -> StateId {
        self.section(y >> 4)
            .map_or(AIR, |s| s.get(x, (y & 15) as usize, z))
    }

    pub fn biome(&self, x: usize, y: i32, z: usize) -> u16 {
        match self.old_biomes.len() {
            0 => {}
            256 => return self.old_biomes[z << 4 | x],
            n => {
                let qy = (y.max(0) as usize >> 2).min(n / 16 - 1);
                return self.old_biomes[qy << 4 | (z >> 2) << 2 | x >> 2];
            }
        }
        let sy = match (self.sections.first(), self.sections.last()) {
            (Some(a), Some(b)) => (y >> 4).clamp(a.y, b.y),
            _ => return 0,
        };
        let qy = if sy == y >> 4 {
            (y & 15) as usize >> 2
        } else {
            0
        };
        self.section(sy)
            .and_then(|s| s.biome(x >> 2, qy, z >> 2))
            .unwrap_or(0)
    }

    /// Vertical range that contains any blocks.
    pub fn range(&self) -> Option<(i32, i32)> {
        let lo = self.sections.iter().find(|s| !s.is_air())?;
        let hi = self.sections.iter().rev().find(|s| !s.is_air())?;
        Some((lo.y * 16, hi.y * 16 + 15))
    }
}

/// The game counts ticks; twenty to a second.
fn inhabited(level: &Tag) -> u32 {
    let ticks = level.get("InhabitedTime").and_then(Tag::int).unwrap_or(0);
    (ticks.max(0) / 20).min(u32::MAX as i64) as u32
}

/// Player seconds for every chunk of a region, without decoding any blocks.
pub fn inhabited_only(data: &[u8]) -> Option<u32> {
    let root = nbt::parse(data).ok()?;
    Some(inhabited(root.get("Level").unwrap_or(&root)))
}

/// A palette entry. Up to 26.2 this is `{Name, Properties}`; 26.3 writes
/// `{id, properties}`, or just the name when the state is the default one.
fn read_state(reg: &Registry, e: &Tag) -> StateId {
    if let Some(n) = e.str() {
        return reg.intern(n, &[]);
    }
    let Some(name) = e.get("Name").or(e.get("id")).and_then(Tag::str) else {
        return AIR;
    };
    let props: Vec<(&str, &str)> = e
        .get("Properties")
        .or(e.get("properties"))
        .map(Tag::entries)
        .unwrap_or(&[])
        .iter()
        .filter_map(|(k, v)| Some((k.as_ref(), v.str()?)))
        .collect();
    reg.intern(name, &props)
}

fn read_structure(v: &Tag) -> Option<Structure> {
    let id = v.get("id").and_then(Tag::str)?;
    if id == "INVALID" {
        return None;
    }
    let mut b = [i32::MAX, i32::MAX, i32::MAX, i32::MIN, i32::MIN, i32::MIN];
    for c in v.get("Children").map(Tag::list).unwrap_or(&[]) {
        let Some(bb) = c.get("BB").and_then(Tag::ints).filter(|b| b.len() == 6) else {
            continue;
        };
        for i in 0..3 {
            b[i] = b[i].min(bb[i]);
            b[i + 3] = b[i + 3].max(bb[i + 3]);
        }
    }
    let id = id.strip_prefix("minecraft:").unwrap_or(id).to_lowercase();
    (b[0] <= b[3]).then_some(Structure { id, bounds: b })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_widths() {
        assert_eq!(bits_for(1, 4), 4);
        assert_eq!(bits_for(16, 4), 4);
        assert_eq!(bits_for(17, 4), 5);
        assert_eq!(bits_for(2, 1), 1);
        assert_eq!(bits_for(5, 1), 3);
    }

    #[test]
    fn straddling_and_padded_layouts() {
        // Value i at 5 bits each, packed both ways.
        let vals: Vec<u64> = (0..64).map(|i| i % 32).collect();
        let mut tight = vec![0u64; 5];
        let mut padded = vec![0u64; 6];
        for (i, v) in vals.iter().enumerate() {
            let bit = i * 5;
            tight[bit / 64] |= v << (bit % 64);
            if bit % 64 > 59 {
                tight[bit / 64 + 1] |= v >> (64 - bit % 64);
            }
            padded[i / 12] |= v << (i % 12 * 5);
        }
        let a = Packed {
            longs: tight,
            bits: 5,
            straddle: true,
        };
        let b = Packed {
            longs: padded,
            bits: 5,
            straddle: false,
        };
        for (i, v) in vals.iter().enumerate() {
            assert_eq!(a.get(i) as u64, *v);
            assert_eq!(b.get(i) as u64, *v);
        }
    }
}
