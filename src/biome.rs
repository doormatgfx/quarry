//! Biome climate and colour data, from the packs where available and from a
//! built-in table for versions that keep biomes in code.

use crate::assets::{Assets, decode_png, full_id};
use crate::model::Tint;
use parking_lot::RwLock;
use rustc_hash::FxHashMap;
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};

const TABLE: &str = include_str!("data/biomes.txt");

#[derive(Clone)]
pub struct Biome {
    pub name: String,
    pub grass: [u8; 3],
    pub foliage: [u8; 3],
    pub dry_foliage: [u8; 3],
    pub water: [u8; 3],
}

struct Colormaps {
    grass: Option<Vec<u8>>,
    foliage: Option<Vec<u8>>,
    dry: Option<Vec<u8>>,
}

pub struct Biomes {
    maps: Colormaps,
    inner: RwLock<(FxHashMap<String, u16>, Arc<Vec<Biome>>)>,
    /// The ids of biomes by the number they had before 1.18, once they have
    /// come up. Chunks ask for a thousand each, too many to wait for a lock.
    old: [AtomicU16; 256],
}

fn rgb(v: u32) -> [u8; 3] {
    [(v >> 16) as u8, (v >> 8) as u8, v as u8]
}

fn color(v: &Value) -> Option<u32> {
    match v {
        Value::String(s) => u32::from_str_radix(s.trim_start_matches('#'), 16).ok(),
        _ => v.as_i64().map(|v| v as u32 & 0xff_ffff),
    }
}

#[derive(Default)]
struct Def {
    temp: f32,
    rain: f32,
    water: Option<u32>,
    grass: Option<u32>,
    foliage: Option<u32>,
    dry: Option<u32>,
    modifier: String,
}

impl Biomes {
    pub fn new(assets: &Assets) -> Self {
        let map = |n: &str| {
            let (w, h, px) =
                decode_png(&assets.read(&format!("assets/minecraft/textures/colormap/{n}.png"))?)
                    .ok()?;
            (w == 256 && h == 256).then_some(px)
        };
        let maps = Colormaps {
            grass: map("grass"),
            foliage: map("foliage"),
            dry: map("dry_foliage"),
        };
        Self {
            maps,
            inner: Default::default(),
            old: [const { AtomicU16::new(u16::MAX) }; 256],
        }
    }

    /// As `id`, for the numbers that stood for biomes before 1.18.
    pub fn old_id(&self, assets: &Assets, number: i32) -> u16 {
        let name = legacy(number);
        // Numbers beyond the table all mean the same.
        let slot = &self.old[usize::try_from(number).map_or(255, |n| n.min(255))];
        match slot.load(Ordering::Relaxed) {
            u16::MAX => {
                let id = self.id(assets, name);
                slot.store(id, Ordering::Relaxed);
                id
            }
            id => id,
        }
    }

    pub fn id(&self, assets: &Assets, name: &str) -> u16 {
        if let Some(&i) = self.inner.read().0.get(name) {
            return i;
        }
        let b = self.build(assets, &full_id(name));
        let mut g = self.inner.write();
        if let Some(&i) = g.0.get(name) {
            return i;
        }
        let i = g.1.len() as u16;
        Arc::make_mut(&mut g.1).push(b);
        g.0.insert(name.to_string(), i);
        i
    }

    pub fn snapshot(&self) -> Arc<Vec<Biome>> {
        self.inner.read().1.clone()
    }

    fn build(&self, assets: &Assets, id: &str) -> Biome {
        let (ns, p) = id.split_once(':').unwrap();
        let d = assets
            .json(&format!("data/{ns}/worldgen/biome/{p}.json"))
            .map(|v| {
                let e = v.get("effects").cloned().unwrap_or_default();
                let c = |k: &str| e.get(k).and_then(color);
                let f = |k: &str, d: f64| v.get(k).and_then(Value::as_f64).unwrap_or(d) as f32;
                Def {
                    temp: f("temperature", 0.8),
                    rain: f("downfall", 0.4),
                    water: c("water_color"),
                    grass: c("grass_color"),
                    foliage: c("foliage_color"),
                    dry: c("dry_foliage_color"),
                    modifier: e
                        .get("grass_color_modifier")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                }
            })
            .or_else(|| builtin(p))
            .unwrap_or(Def {
                temp: 0.8,
                rain: 0.4,
                ..Default::default()
            });
        let t = d.temp.clamp(0.0, 1.0);
        let r = d.rain.clamp(0.0, 1.0) * t;
        let i = (((1.0 - r) * 255.0) as usize * 256 + ((1.0 - t) * 255.0) as usize) * 4;
        let look =
            |m: &Option<Vec<u8>>, d: u32| m.as_ref().map_or(rgb(d), |m| [m[i], m[i + 1], m[i + 2]]);
        let mut grass = d
            .grass
            .map_or_else(|| look(&self.maps.grass, 0x7cbd6b), rgb);
        match d.modifier.as_str() {
            "dark_forest" => {
                let v = u32::from_be_bytes([0, grass[0], grass[1], grass[2]]);
                grass = rgb(((v & 0xfe_fefe) + 0x28_340a) >> 1);
            }
            "swamp" => grass = rgb(0x6a7039),
            _ => {}
        }
        Biome {
            name: id.to_string(),
            grass,
            foliage: d
                .foliage
                .map_or_else(|| look(&self.maps.foliage, 0x59ae30), rgb),
            dry_foliage: d.dry.map_or_else(|| look(&self.maps.dry, 0xa07849), rgb),
            water: rgb(d.water.unwrap_or(0x3f76e4)),
        }
    }
}

fn builtin(name: &str) -> Option<Def> {
    let line = TABLE.lines().find(|l| l.split(' ').next() == Some(name))?;
    let f: Vec<&str> = line.split(' ').collect();
    let c = |i: usize| u32::from_str_radix(f[i].trim_start_matches('#'), 16).ok();
    Some(Def {
        temp: f[1].parse().ok()?,
        rain: f[2].parse().ok()?,
        water: c(3),
        grass: c(4),
        foliage: c(5),
        dry: c(6),
        modifier: f[7].to_string(),
    })
}

impl Biome {
    pub fn tint(&self, t: Tint) -> [u8; 3] {
        match t {
            Tint::None => [255; 3],
            Tint::Fixed(c) => c,
            Tint::Grass => self.grass,
            Tint::Foliage => self.foliage,
            Tint::DryFoliage => self.dry_foliage,
            Tint::Water => self.water,
        }
    }
}

/// Numeric biome ids used before 1.18, mapped to the closest current name.
pub fn legacy(id: i32) -> &'static str {
    match id {
        0 => "ocean",
        1 => "plains",
        2 | 17 | 130 => "desert",
        3 | 20 | 34 | 131 | 162 => "windswept_hills",
        4 | 18 => "forest",
        5 | 19 | 133 => "taiga",
        6 | 134 => "swamp",
        7 => "river",
        8 => "nether_wastes",
        9 | 40..=43 => "the_end",
        10 => "frozen_ocean",
        11 => "frozen_river",
        12 | 13 => "snowy_plains",
        14 | 15 => "mushroom_fields",
        16 => "beach",
        21 | 22 | 149 => "jungle",
        23 | 151 => "sparse_jungle",
        24 => "deep_ocean",
        25 => "stony_shore",
        26 => "snowy_beach",
        27 | 28 => "birch_forest",
        29 | 157 => "dark_forest",
        30 | 31 | 158 => "snowy_taiga",
        32 | 33 => "old_growth_pine_taiga",
        35 => "savanna",
        36 => "savanna_plateau",
        37 | 39 | 167 => "badlands",
        38 | 166 => "wooded_badlands",
        44 | 47 => "warm_ocean",
        45 => "lukewarm_ocean",
        46 => "cold_ocean",
        48 => "deep_lukewarm_ocean",
        49 => "deep_cold_ocean",
        50 => "deep_frozen_ocean",
        129 => "sunflower_plains",
        132 => "flower_forest",
        140 => "ice_spikes",
        155 | 156 => "old_growth_birch_forest",
        160 | 161 => "old_growth_spruce_taiga",
        163 | 164 => "windswept_savanna",
        165 => "eroded_badlands",
        168 | 169 => "bamboo_jungle",
        170 => "soul_sand_valley",
        171 => "crimson_forest",
        172 => "warped_forest",
        173 => "basalt_deltas",
        _ => "plains",
    }
}
