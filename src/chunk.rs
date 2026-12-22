//! Chunk decoding for every version since 1.13.

use crate::blocks::{AIR, Registry, StateId};
use crate::nbt::{self, Tag, Walk};
use crate::things::{self, BlockThing, Thing};
use anyhow::{Result, bail};
use rustc_hash::FxHashMap;
use std::cell::RefCell;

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

    /// All 4096 values at once, each as what `f` makes of it.
    fn unpack<T: Copy + Default>(&self, f: impl Fn(usize) -> T) -> Box<[T; 4096]> {
        let mut out = Box::new([T::default(); 4096]);
        if self.straddle || self.bits > 12 {
            for (i, o) in out.iter_mut().enumerate() {
                *o = f(self.get(i));
            }
            return out;
        }
        fn run<const B: usize, T>(longs: &[u64], out: &mut [T; 4096], f: impl Fn(usize) -> T) {
            let mask = (1u64 << B) - 1;
            let mut longs = longs.iter();
            for group in out.chunks_mut(64 / B) {
                let mut v = longs.next().copied().unwrap_or(0);
                for o in group {
                    *o = f((v & mask) as usize);
                    v >>= B;
                }
            }
        }
        let (longs, to) = (&self.longs[..], &mut *out);
        match self.bits {
            4 => run::<4, T>(longs, to, f),
            5 => run::<5, T>(longs, to, f),
            6 => run::<6, T>(longs, to, f),
            7 => run::<7, T>(longs, to, f),
            8 => run::<8, T>(longs, to, f),
            9 => run::<9, T>(longs, to, f),
            10 => run::<10, T>(longs, to, f),
            11 => run::<11, T>(longs, to, f),
            _ => run::<12, T>(longs, to, f),
        }
        out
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

/// The blocks of a section, by y, then z, then x. Whole maps full of these are
/// held at once, so they are kept as small as they can be.
pub enum Blocks {
    Uniform(StateId),
    /// Places in the palette that comes with it.
    Few(Box<[u8; 4096]>, Vec<StateId>),
    Many(Box<[StateId; 4096]>, Vec<StateId>),
}

impl Blocks {
    /// Every state that may be in here; some of them need not be.
    pub fn palette(&self) -> &[StateId] {
        match self {
            Blocks::Uniform(s) => std::slice::from_ref(s),
            Blocks::Few(_, palette) | Blocks::Many(_, palette) => palette,
        }
    }

    pub fn at(&self, i: usize) -> StateId {
        match self {
            Blocks::Uniform(s) => *s,
            Blocks::Few(ids, palette) => palette[ids[i] as usize],
            Blocks::Many(ids, _) => ids[i],
        }
    }

    /// The heights at which each of the 256 columns holds a block, a bit for each.
    pub fn filled(&self) -> [u16; 256] {
        fn mark<T: Copy>(ids: &[T; 4096], block: impl Fn(T) -> bool) -> [u16; 256] {
            let mut out = [0; 256];
            for (y, level) in ids.chunks_exact(256).enumerate() {
                out.iter_mut().zip(level).for_each(|(o, &id)| *o |= (block(id) as u16) << y);
            }
            out
        }
        match self {
            Blocks::Uniform(s) => [if *s == AIR { 0 } else { u16::MAX }; 256],
            Blocks::Few(ids, palette) => {
                let block: [bool; 256] = std::array::from_fn(|v| palette.get(v).is_some_and(|&s| s != AIR));
                mark(ids, |id| block[id as usize])
            }
            Blocks::Many(ids, _) => mark(ids, |id| id != AIR),
        }
    }

    /// Copies as many blocks as fit in `to`, from place `i` on.
    pub fn copy(&self, i: usize, to: &mut [StateId]) {
        match self {
            Blocks::Uniform(s) => to.fill(*s),
            Blocks::Few(ids, palette) => {
                to.iter_mut().zip(&ids[i..]).for_each(|(to, &id)| *to = palette[id as usize])
            }
            Blocks::Many(ids, _) => to.copy_from_slice(&ids[i..][..to.len()]),
        }
    }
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
        let known = |v: usize| self.palette.get(v).copied().unwrap_or(AIR);
        if d.bits > 8 {
            return Blocks::Many(d.unpack(known), [&self.palette[..], &[AIR]].concat());
        }
        // As long as the values can reach, so that all of them lead somewhere.
        Blocks::Few(d.unpack(|v| v as u8), (0..1 << d.bits).map(known).collect())
    }
    /// Lets go of the packed blocks. Only the biomes can be asked for from then on.
    pub fn drop_blocks(&mut self) {
        self.data = None;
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
    /// Chests and the like that players put down or opened.
    pub chests: Vec<[i32; 3]>,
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
        let mut f = Fields::default();
        KNOWN.with_borrow_mut(|k| {
            if k.registry != reg.id {
                *k = Known { registry: reg.id, ..Default::default() };
            }
            f.read(&mut Walk::root(data)?, Some((reg, k)), things)
        })?;
        if f.data_version < 1451 {
            bail!(
                "chunks from before Minecraft 1.13 are not supported; open the world in a newer version first"
            );
        }
        if !f.generated {
            return Ok(None);
        }
        let straddle = f.data_version < 2529;
        let packed = |longs: Option<Tag>, palette: usize, min: u32, straddle: bool| {
            let longs = longs.as_ref().and_then(Tag::longs).filter(|l| !l.is_empty() && palette > 1)?;
            Some(Packed { longs, bits: bits_for(palette, min), straddle })
        };
        let mut sections: Vec<Section> = f
            .sections
            .into_iter()
            .map(|s| Section {
                y: s.y,
                data: packed(s.data, s.palette.len(), 4, straddle),
                palette: s.palette,
                biome_data: packed(s.biome_data, s.biomes.len(), 1, false),
                biomes: s.biomes,
            })
            .collect();
        sections.sort_by_key(|s| s.y);
        let old = |b: &i32| reg.biomes.old_id(&reg.assets, *b);
        Ok(Some(Self {
            sections,
            structures: f.structures,
            data_version: f.data_version,
            inhabited: f.inhabited,
            chests: f.chests,
            things: f.things,
            block_things: f.block_things,
            old_biomes: f.old_biomes.iter().map(old).collect(),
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

/// Palette entries a thread has met before, by the bytes they are saved as.
/// The same few hundred turn up in every chunk, and asking the registry means
/// waiting for all the other threads that do the same.
#[derive(Default)]
struct Known {
    registry: u64,
    /// Saved as plain names, and as names with properties.
    states: [FxHashMap<Box<[u8]>, StateId>; 2],
    biomes: FxHashMap<Box<[u8]>, Option<u16>>,
}

thread_local!(static KNOWN: RefCell<Known> = RefCell::default());

/// A section as it is saved, but for the names in its palettes.
struct Saved<'a> {
    y: i32,
    palette: Vec<StateId>,
    data: Option<Tag<'a>>,
    biomes: Vec<u16>,
    biome_data: Option<Tag<'a>>,
}

/// What matters in a chunk's data, collected in one pass over it. The game
/// writes the fields in any order, so nothing is made of them until the end.
#[derive(Default)]
struct Fields<'a> {
    /// Whether "Level" has come up. There is no second one, least of all inside the first.
    level: bool,
    data_version: i32,
    generated: bool,
    sections: Vec<Saved<'a>>,
    old_biomes: Vec<i32>,
    structures: Vec<Structure>,
    /// The game counts ticks; this is in seconds.
    inhabited: u32,
    chests: Vec<[i32; 3]>,
    things: Vec<Thing>,
    block_things: Vec<BlockThing>,
}

impl<'a> Fields<'a> {
    /// Reads the compound at `w`. Without a registry the blocks are stepped over.
    fn read(&mut self, w: &mut Walk<'a>, mut blocks: Option<(&Registry, &mut Known)>, things: bool) -> Result<()> {
        w.fields(|w, key, ty| {
            match key {
                b"DataVersion" => self.data_version = w.value(ty)?.int().unwrap_or(0) as i32,
                // Up to 1.17 everything but the version sits one level further in.
                b"Level" if ty == 10 && !self.level => {
                    self.level = true;
                    self.read(w, blocks.as_mut().map(|(r, k)| (*r, &mut **k)), things)?
                }
                b"Status" => self.generated = w.value(ty)?.str().is_some_and(generated),
                b"InhabitedTime" => {
                    let ticks = w.value(ty)?.int().unwrap_or(0);
                    self.inhabited = (ticks.max(0) / 20).min(u32::MAX as i64) as u32;
                }
                b"sections" | b"Sections" => match &mut blocks {
                    Some((reg, known)) => w.items(ty, |w, ty| {
                        self.sections.extend(read_section(w, ty, reg, known)?);
                        Ok(())
                    })?,
                    None => w.skip(ty)?,
                },
                b"Biomes" if blocks.is_some() => self.old_biomes = w.value(ty)?.ints().unwrap_or_default(),
                b"structures" | b"Structures" if ty == 10 && blocks.is_some() => w.fields(|w, key, ty| match key {
                    b"starts" | b"Starts" if ty == 10 => w.fields(|w, _, ty| {
                        self.structures.extend(read_structure(&w.value(ty)?));
                        Ok(())
                    }),
                    _ => w.skip(ty),
                })?,
                b"Entities" if things => w.items(ty, |w, ty| {
                    things::read_entity(&w.value(ty)?, &mut self.things);
                    Ok(())
                })?,
                b"block_entities" | b"TileEntities" => w.items(ty, |w, ty| self.block(w, ty, things))?,
                _ => w.skip(ty)?,
            }
            Ok(())
        })
    }

    /// The extra data of one block. Counts chests, barrels and shulker boxes,
    /// leaving out those that came with a structure and were never opened:
    /// they still carry the name of their loot.
    fn block(&mut self, w: &mut Walk<'a>, ty: u8, things: bool) -> Result<()> {
        if ty != 10 {
            return w.skip(ty);
        }
        let start = w.clone();
        let (mut ours, mut drawn, mut at) = (false, false, [None; 3]);
        let mut looted = false;
        w.fields(|w, key, ty| {
            match key {
                b"id" => {
                    let id = w.value(ty)?;
                    let id = id.str().unwrap_or("");
                    drawn = things && things::is_drawn(id);
                    let id = id.strip_prefix("minecraft:").unwrap_or(id);
                    ours = matches!(id, "chest" | "trapped_chest" | "barrel") || id.ends_with("shulker_box");
                }
                b"x" => at[0] = w.value(ty)?.int(),
                b"y" => at[1] = w.value(ty)?.int(),
                b"z" => at[2] = w.value(ty)?.int(),
                b"LootTable" => {
                    looted = true;
                    w.skip(ty)?;
                }
                _ => w.skip(ty)?,
            }
            Ok(())
        })?;
        if let (true, false, [Some(x), Some(y), Some(z)]) = (ours, looted, at) {
            self.chests.push([x, y, z].map(|v| v as i32));
        }
        if drawn {
            self.block_things.extend(things::read_block(&start.clone().value(10)?));
        }
        Ok(())
    }
}

/// Player seconds and players' chests of a chunk, without decoding any blocks.
pub fn activity_only(data: &[u8]) -> Option<(u32, u32)> {
    let mut f = Fields::default();
    f.read(&mut Walk::root(data).ok()?, None, false).ok()?;
    Some((f.inhabited, f.chests.len() as u32))
}

/// `None` for a section that holds only light.
fn read_section<'a>(
    w: &mut Walk<'a>,
    ty: u8,
    reg: &Registry,
    known: &mut Known,
) -> Result<Option<Saved<'a>>> {
    if ty != 10 {
        return w.skip(ty).map(|_| None);
    }
    let (mut y, mut palette, mut data) = (None, None, None);
    let (mut biomes, mut biome_data) = (Vec::new(), None);
    let mut states = |w: &mut Walk<'a>, ty: u8| -> Result<Vec<StateId>> {
        let mut out = Vec::new();
        w.items(ty, |w, ty| {
            let bytes = w.bytes(ty)?;
            let known = &mut known.states[(ty == 10) as usize];
            out.push(match known.get(bytes) {
                Some(&id) => id,
                None => {
                    let id = read_state(reg, &nbt::value_of(bytes, ty)?);
                    known.insert(bytes.into(), id);
                    id
                }
            });
            Ok(())
        })?;
        Ok(out)
    };
    let known_biomes = &mut known.biomes;
    w.fields(|w, key, ty| {
        match key {
            b"Y" => y = w.value(ty)?.int(),
            b"Palette" => palette = Some(states(w, ty)?),
            b"BlockStates" => data = Some(w.value(ty)?),
            b"block_states" if ty == 10 => w.fields(|w, key, ty| {
                match key {
                    b"palette" => palette = Some(states(w, ty)?),
                    b"data" => data = Some(w.value(ty)?),
                    _ => w.skip(ty)?,
                }
                Ok(())
            })?,
            b"biomes" if ty == 10 => w.fields(|w, key, ty| {
                match key {
                    b"palette" => w.items(ty, |w, ty| {
                        let bytes = w.bytes(ty)?;
                        biomes.extend(match known_biomes.get(bytes) {
                            Some(&id) => id,
                            None => {
                                let id = nbt::value_of(bytes, ty)?.str().map(|n| reg.biomes.id(&reg.assets, n));
                                known_biomes.insert(bytes.into(), id);
                                id
                            }
                        });
                        Ok(())
                    })?,
                    b"data" => biome_data = Some(w.value(ty)?),
                    _ => w.skip(ty)?,
                }
                Ok(())
            })?,
            _ => w.skip(ty)?,
        }
        Ok(())
    })?;
    let (Some(y), Some(palette)) = (y, palette) else {
        return Ok(None);
    };
    Ok(Some(Saved { y: y as i32, palette, data, biomes, biome_data }))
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
    fn endless_nesting_is_turned_down() {
        let mut data = vec![10, 0, 0];
        data.extend(b"\x0a\x00\x05Level".repeat(200_000));
        assert_eq!(activity_only(&data), None);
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

    #[test]
    fn whole_sections_unpack_like_single_blocks() {
        let mut seed = 7u64;
        for bits in 4..=13 {
            // One entry short of what the width could hold, and a few longs missing.
            // Air is in there twice, as it is where caves are.
            let palette: Vec<StateId> = (0..(1 << bits) - 1).map(|i| if i % 9 < 2 { AIR } else { i as StateId * 3 }).collect();
            for straddle in [false, true] {
                let longs = (0..4096 * bits as usize / 64 - 3)
                    .map(|_| {
                        seed = seed.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(1);
                        seed ^ seed >> 29
                    })
                    .collect();
                let data = Some(Packed { longs, bits, straddle });
                let s = Section { y: 0, palette: palette.clone(), data, biomes: vec![], biome_data: None };
                let all = s.unpack();
                let mut row = [AIR; 16];
                for i in 0..4096 {
                    let block = s.get(i & 15, i >> 8, i >> 4 & 15);
                    all.copy(i & !15, &mut row);
                    assert_eq!([all.at(i), row[i & 15]], [block; 2], "{bits} bits, block {i}");
                    assert!(all.palette().contains(&block));
                    assert_eq!(all.filled()[i & 255] >> (i >> 8) & 1 == 1, block != AIR);
                }
            }
        }
    }
}
