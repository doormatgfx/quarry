//! Block states: parsing, default properties, and everything the mesher and the
//! map need to know about one state.

use crate::assets::{Assets, TexId, asset_path};
use crate::biome::Biomes;
use crate::entity_models;
use crate::model::{self, Mask, Plant, Quad, Surface, Tint, Turns, opposite};
use parking_lot::RwLock;
use rustc_hash::FxHashMap;
use serde_json::Value;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};

pub type StateId = u16;
pub const AIR: StateId = 0;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, PartialOrd, Ord)]
pub enum Category {
    Terrain,
    Vegetation,
    Water,
    Lava,
    Glass,
    Lights,
    Builds,
}

impl Category {
    pub fn label(self) -> &'static str {
        match self {
            Category::Terrain => "Terrain",
            Category::Vegetation => "Vegetation",
            Category::Water => "Water",
            Category::Lava => "Lava",
            Category::Glass => "Glass",
            Category::Lights => "Lights",
            Category::Builds => "Builds",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FluidKind {
    Water,
    Lava,
}

#[derive(Clone, Copy, Debug)]
pub struct Fluid {
    pub kind: FluidKind,
    /// Height of the fluid on its own, 0..1.
    pub height: f32,
}

/// A weighted choice between baked models.
pub struct Part {
    pub choices: Vec<(u32, Arc<Vec<Quad>>)>,
}

pub struct Baked {
    pub parts: Vec<Part>,
    /// Boundary area covered by opaque texture, per direction.
    pub occlude: [Mask; 6],
    /// Boundary area covered by anything.
    pub cover: [Mask; 6],
    pub solid_cube: bool,
    pub fluid: Option<Fluid>,
    pub category: Category,
    pub offset: Option<(f32, f32)>,
    pub emit: u8,
    /// Whether the position decides between several models.
    pub varies: bool,
    /// The turns that this choice gives each face, if that is all it does.
    pub turns: Option<[Turns; 6]>,
    /// Nothing could be drawn although the block is not meant to be invisible.
    pub unsupported: bool,
}

pub struct State {
    /// Full name, `minecraft:oak_stairs`.
    pub name: String,
    pub props: Vec<(String, String)>,
    pub air: bool,
    baked: OnceLock<Baked>,
    look: OnceLock<Look>,
}

/// How a state reads from far away: its average colour from one side.
#[derive(Clone, Copy)]
pub struct Shade {
    pub rgb: [f32; 3],
    pub tint: Tint,
    /// Share of the block's square that is filled, 0..1.
    pub cover: f32,
}

pub struct Look {
    pub top: Shade,
    pub side: Shade,
}

impl State {
    pub fn prop(&self, k: &str) -> Option<&str> {
        self.props.iter().find(|p| p.0 == k).map(|p| p.1.as_str())
    }
    /// Name without the `minecraft:` prefix; other namespaces are kept.
    pub fn short(&self) -> &str {
        self.name.strip_prefix("minecraft:").unwrap_or(&self.name)
    }
}

#[derive(Default)]
struct Inner {
    by_key: FxHashMap<Box<str>, StateId>,
    states: Arc<Vec<Arc<State>>>,
}

pub struct Registry {
    /// Sets it apart from the registries of other worlds.
    pub id: u64,
    pub assets: Assets,
    pub biomes: Biomes,
    inner: RwLock<Inner>,
    models: RwLock<FxHashMap<String, Arc<model::RawModel>>>,
}

static DEFAULTS: LazyLock<FxHashMap<&str, &str>> = LazyLock::new(|| {
    let mut m = FxHashMap::default();
    for l in include_str!("data/defaults.txt").lines() {
        let (props, names) = l.split_once(' ').unwrap();
        for n in names.split(' ') {
            m.insert(n, props);
        }
    }
    m
});

type LightRule = (Vec<(&'static str, &'static str)>, u8);
static LIGHT: LazyLock<FxHashMap<&str, Vec<LightRule>>> = LazyLock::new(|| {
    let mut m: FxHashMap<&str, Vec<LightRule>> = FxHashMap::default();
    for l in include_str!("data/light.txt").lines() {
        let (key, lv) = l.rsplit_once(' ').unwrap();
        let (name, conds) = match key.split_once('[') {
            Some((n, c)) => (
                n,
                c.trim_end_matches(']')
                    .split(',')
                    .filter_map(|p| p.split_once('='))
                    .collect(),
            ),
            None => (key, vec![]),
        };
        m.entry(name)
            .or_default()
            .push((conds, lv.parse().unwrap()));
    }
    m
});

static OFFSETS: LazyLock<FxHashMap<&str, (f32, f32)>> = LazyLock::new(|| {
    include_str!("data/offset.txt")
        .lines()
        .map(|l| {
            let f: Vec<&str> = l.split(' ').collect();
            (f[0], (f[1].parse().unwrap(), f[2].parse().unwrap()))
        })
        .collect()
});

impl Registry {
    pub fn new(assets: Assets) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let biomes = Biomes::new(&assets);
        let r = Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            assets,
            biomes,
            inner: Default::default(),
            models: Default::default(),
        };
        assert_eq!(r.intern("minecraft:air", &[]), AIR);
        r
    }

    /// Get the id for a state. Props may be in any order, and may be missing
    /// when the state is the block's default (26.3 and later save it that way).
    pub fn intern(&self, name: &str, props: &[(&str, &str)]) -> StateId {
        let mut sorted: Vec<(&str, &str)> = props.to_vec();
        sorted.sort_unstable();
        let mut key = String::with_capacity(64);
        key.push_str(name);
        for (k, v) in &sorted {
            key.push(',');
            key.push_str(k);
            key.push('=');
            key.push_str(v);
        }
        if let Some(&id) = self.inner.read().by_key.get(key.as_str()) {
            return id;
        }
        let name = crate::assets::full_id(name);
        let mut props: Vec<(String, String)> = sorted
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        if props.is_empty() {
            if let Some(d) = name
                .strip_prefix("minecraft:")
                .and_then(|n| DEFAULTS.get(n))
            {
                props = d
                    .split(',')
                    .filter_map(|p| p.split_once('='))
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect();
            } else if !name.starts_with("minecraft:") {
                props = self.guess_defaults(&name);
            }
        }
        let air = matches!(
            name.as_str(),
            "minecraft:air"
                | "minecraft:cave_air"
                | "minecraft:void_air"
                | "minecraft:structure_void"
        );
        let state = Arc::new(State {
            name,
            props,
            air,
            baked: OnceLock::new(),
            look: OnceLock::new(),
        });
        let mut g = self.inner.write();
        if let Some(&id) = g.by_key.get(key.as_str()) {
            return id;
        }
        if g.states.len() >= u16::MAX as usize {
            return AIR;
        }
        let id = g.states.len() as StateId;
        Arc::make_mut(&mut g.states).push(state);
        g.by_key.insert(key.into(), id);
        id
    }

    pub fn state(&self, id: StateId) -> Arc<State> {
        self.inner.read().states[id as usize].clone()
    }

    /// Every state met so far, by its id. Costs next to nothing.
    pub fn snapshot(&self) -> Arc<Vec<Arc<State>>> {
        self.inner.read().states.clone()
    }

    /// Mod blocks saved without properties: pick the plainest listed variant.
    fn guess_defaults(&self, name: &str) -> Vec<(String, String)> {
        let Some(v) = self.assets.json(&asset_path(name, "blockstates", "json")) else {
            return vec![];
        };
        let Some(vars) = v.get("variants").and_then(Value::as_object) else {
            return vec![];
        };
        let score = |k: &str| {
            k.split(',')
                .filter(|p| {
                    let v = p.split_once('=').map_or("", |p| p.1);
                    matches!(
                        v,
                        "false"
                            | "0"
                            | "none"
                            | "north"
                            | "bottom"
                            | "lower"
                            | "y"
                            | "straight"
                            | "single"
                    )
                })
                .count()
        };
        vars.keys()
            .max_by_key(|k| score(k))
            .map(|k| {
                k.split(',')
                    .filter_map(|p| p.split_once('='))
                    .map(|(a, b)| (a.to_string(), b.to_string()))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn baked<'s>(&self, s: &'s State) -> &'s Baked {
        s.baked.get_or_init(|| self.bake(s))
    }

    pub fn look<'s>(&self, s: &'s State) -> &'s Look {
        s.look.get_or_init(|| {
            let b = self.baked(s);
            Look {
                top: self.shade(b, 1),
                side: self.shade(b, 3),
            }
        })
    }

    fn shade(&self, b: &Baked, dir: u8) -> Shade {
        let quads = || b.parts.iter().flat_map(|p| p.choices[0].1.iter());
        let mix = |facing: bool| {
            let (mut sum, mut w, mut tint, mut best) = ([0.0; 3], 0.0f32, Tint::None, 0.0);
            for q in quads().filter(|q| !facing || q.dir == dir) {
                let c = model::cross(model::sub(q.p[2], q.p[0]), model::sub(q.p[3], q.p[1]));
                let t = self.assets.tex(q.tex);
                let a = model::dot(c, c).sqrt() / 2.0 * t.avg[3];
                for i in 0..3 {
                    sum[i] += t.avg[i] * a;
                }
                w += a;
                if a > best {
                    best = a;
                    tint = q.tint;
                }
            }
            (sum.map(|v| v / w.max(1e-6)), w, tint)
        };
        let (rgb, w, tint) = mix(true);
        if w > 0.02 {
            return Shade {
                rgb,
                tint,
                cover: w.min(1.0),
            };
        }
        // Plants and other upright sheets: show a hint of their colour.
        let (rgb, w, tint) = mix(false);
        Shade {
            rgb,
            tint,
            cover: (w * 0.35).min(0.6),
        }
    }

    fn raw_model(&self, id: &str) -> Arc<model::RawModel> {
        if let Some(m) = self.models.read().get(id) {
            return m.clone();
        }
        let m = Arc::new(model::load(&self.assets, id));
        self.models.write().insert(id.to_string(), m.clone());
        m
    }

    fn bake(&self, s: &State) -> Baked {
        let mut b = Baked {
            parts: vec![],
            occlude: [[0; 16]; 6],
            cover: [[0; 16]; 6],
            solid_cube: false,
            fluid: None,
            category: categorize(s),
            offset: None,
            emit: 0,
            varies: false,
            turns: None,
            unsupported: false,
        };
        if s.air {
            return b;
        }
        let short = s.short();
        b.fluid = fluid_of(s);
        b.emit = light_of(s);
        b.offset = OFFSETS
            .get(if short == "grass" {
                "short_grass"
            } else {
                short
            })
            .copied();
        if matches!(short, "water" | "lava" | "bubble_column") {
            return b;
        }
        let defs = self
            .assets
            .json(&asset_path(&s.name, "blockstates", "json"));
        if let Some(defs) = &defs {
            for sel in select(defs, s) {
                let choices: Vec<(u32, Arc<Vec<Quad>>)> = sel
                    .iter()
                    .filter_map(|v| {
                        let id = v.get("model")?.as_str()?;
                        let f = |k: &str| v.get(k).and_then(Value::as_f64).unwrap_or(0.0) as f32;
                        let uvlock = v.get("uvlock").and_then(Value::as_bool).unwrap_or(false);
                        let raw = self.raw_model(id);
                        let q = model::bake(&self.assets, &raw, [f("x"), f("y"), f("z")], uvlock);
                        Some((
                            v.get("weight").and_then(Value::as_u64).unwrap_or(1) as u32,
                            Arc::new(q),
                        ))
                    })
                    .collect();
                if !choices.is_empty() {
                    b.parts.push(Part { choices });
                }
            }
        }
        let empty = |b: &Baked| {
            b.parts
                .iter()
                .all(|p| p.choices.iter().all(|c| c.1.is_empty()))
        };
        // Blocks the game draws with code instead of model files.
        if let Some(extra) = entity_models::build(&self.assets, s, empty(&b)) {
            b.parts.push(Part {
                choices: vec![(1, Arc::new(extra))],
            });
        }
        if empty(&b) {
            b.unsupported = !matches!(
                short,
                "barrier"
                    | "light"
                    | "moving_piston"
                    | "structure_void"
                    | "end_gateway"
                    | "test_instance_block"
            );
            b.parts.clear();
            return b;
        }
        for part in &mut b.parts {
            for (_, quads) in &mut part.choices {
                let quads = Arc::get_mut(quads).unwrap();
                for q in quads.iter_mut() {
                    if q.tint == Tint::None {
                        q.tint = tint_of(s, q.tint_index);
                    }
                    if q.emit == 0 {
                        q.emit = b.emit;
                    }
                }
                model::untangle(quads, &self.assets);
                for q in quads.iter_mut() {
                    q.surface = surface_of(&self.assets, q);
                    q.plant = plant_of(b.category, q);
                    if q.full && q.boundary {
                        match model::turn_of(q) {
                            Some(t) => q.turn = t,
                            None => q.full = false,
                        }
                    }
                }
            }
        }
        if b.offset.is_none() {
            for part in &b.parts {
                for q in part.choices[0].1.iter().filter(|q| q.boundary) {
                    let d = q.dir as usize;
                    let opaque = self.assets.tex(q.tex).opaque;
                    for r in 0..16 {
                        b.cover[d][r] |= q.mask[r];
                        if opaque {
                            b.occlude[d][r] |= q.mask[r];
                        }
                    }
                }
            }
        }
        b.solid_cube = b.occlude.iter().all(|m| *m == [0xffff; 16]);
        b.varies = b.parts.iter().any(|p| p.choices.len() > 1);
        b.turns = turns_of(&b);
        b
    }

    /// The texture a fluid uses, still or flowing.
    pub fn fluid_texture(&self, k: FluidKind, flowing: bool) -> TexId {
        self.assets.texture(match (k, flowing) {
            (FluidKind::Water, false) => "minecraft:block/water_still",
            (FluidKind::Water, true) => "minecraft:block/water_flow",
            (FluidKind::Lava, false) => "minecraft:block/lava_still",
            (FluidKind::Lava, true) => "minecraft:block/lava_flow",
        })
    }
}

fn surface_of(assets: &Assets, q: &Quad) -> Surface {
    let t = assets.tex(q.tex);
    if t.translucent || q.force_translucent && !t.opaque {
        Surface::Translucent
    } else if t.opaque {
        Surface::Solid
    } else {
        Surface::Cutout
    }
}

fn plant_of(category: Category, q: &Quad) -> Plant {
    let tint = q.overlay.map_or(q.tint, |o| o.1);
    match tint {
        Tint::Foliage | Tint::DryFoliage => Plant::Leaf,
        Tint::Grass if q.surface == Surface::Solid => Plant::Grass,
        Tint::Grass => Plant::Leaf,
        Tint::Fixed([0x61, 0x99, 0x61]) => Plant::Evergreen,
        Tint::Fixed([0x80, 0xa7, 0x55]) => Plant::Leaf,
        _ if category == Category::Vegetation && q.surface == Surface::Cutout => Plant::Evergreen,
        _ => Plant::No,
    }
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
            let (m, n) = (q.turn, f.turn);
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

fn as_choices(v: &Value) -> Vec<&Value> {
    match v {
        Value::Array(a) => a.iter().collect(),
        v => vec![v],
    }
}

/// Model choices that apply to a state, one list per part.
fn select<'v>(defs: &'v Value, s: &State) -> Vec<Vec<&'v Value>> {
    if let Some(vars) = defs.get("variants").and_then(Value::as_object) {
        let hit = vars.iter().find(|(k, _)| {
            k.split(',').all(|p| match p.split_once('=') {
                Some((a, b)) => s.prop(a).is_some_and(|v| v == b),
                None => true,
            })
        });
        // A pack from another version may not know every property; anything
        // recognisable beats a hole in the world.
        return hit
            .or_else(|| vars.iter().next())
            .map(|(_, v)| vec![as_choices(v)])
            .unwrap_or_default();
    }
    let parts = defs.get("multipart").and_then(Value::as_array);
    parts
        .into_iter()
        .flatten()
        .filter(|p| p.get("when").is_none_or(|w| matches(w, s)))
        .filter_map(|p| p.get("apply").map(as_choices))
        .collect()
}

fn matches(w: &Value, s: &State) -> bool {
    let Some(o) = w.as_object() else { return true };
    o.iter().all(|(k, v)| match k.as_str() {
        "OR" => v
            .as_array()
            .is_some_and(|a| a.iter().any(|w| matches(w, s))),
        "AND" => v
            .as_array()
            .is_some_and(|a| a.iter().all(|w| matches(w, s))),
        _ => {
            let want = match v {
                Value::String(s) => s.clone(),
                v => v.to_string(),
            };
            let have = s.prop(k).unwrap_or("");
            match want.strip_prefix('!') {
                Some(not) => !not.split('|').any(|t| t == have),
                None => want.split('|').any(|t| t == have),
            }
        }
    })
}

fn fluid_of(s: &State) -> Option<Fluid> {
    let short = s.short();
    let kind = match short {
        "lava" => FluidKind::Lava,
        "water" => FluidKind::Water,
        "bubble_column" | "kelp" | "kelp_plant" | "seagrass" | "tall_seagrass" => {
            return Some(Fluid {
                kind: FluidKind::Water,
                height: 8.0 / 9.0,
            });
        }
        _ if s.prop("waterlogged") == Some("true") => {
            return Some(Fluid {
                kind: FluidKind::Water,
                height: 8.0 / 9.0,
            });
        }
        _ => return None,
    };
    let level: u32 = s.prop("level").and_then(|l| l.parse().ok()).unwrap_or(0);
    let amount = if level == 0 || level >= 8 {
        8
    } else {
        8 - level
    };
    Some(Fluid {
        kind,
        height: amount as f32 / 9.0,
    })
}

fn light_of(s: &State) -> u8 {
    let rules = match LIGHT.get(s.short()) {
        Some(r) => r,
        // Mods rarely tell us their light level; a lit flag or a telling name will do.
        None if !s.name.starts_with("minecraft:") => {
            let n = s.short();
            let lit = s.prop("lit") == Some("true");
            let named = ["lantern", "torch", "glowstone", "_lamp"]
                .iter()
                .any(|k| n.contains(k));
            return if lit || (named && s.prop("lit").is_none()) {
                13
            } else {
                0
            };
        }
        None => return 0,
    };
    rules
        .iter()
        .find(|(c, _)| c.iter().all(|(k, v)| s.prop(k) == Some(*v)))
        .map_or(0, |r| r.1)
}

const fn hex(v: u32) -> Tint {
    Tint::Fixed([(v >> 16) as u8, (v >> 8) as u8, v as u8])
}

fn tint_of(s: &State, index: i32) -> Tint {
    if index < 0 {
        return Tint::None;
    }
    let n = s.short();
    match n {
        "grass_block" | "short_grass" | "grass" | "tall_grass" | "fern" | "large_fern"
        | "potted_fern" | "sugar_cane" | "bush" => Tint::Grass,
        "pink_petals" | "wildflowers" => {
            if index == 0 {
                Tint::None
            } else {
                Tint::Grass
            }
        }
        "birch_leaves" => hex(0x80a755),
        "spruce_leaves" => hex(0x619961),
        "leaf_litter" => Tint::DryFoliage,
        "water_cauldron" | "bubble_column" | "cauldron" => Tint::Water,
        "lily_pad" => hex(0x208030),
        "attached_melon_stem" | "attached_pumpkin_stem" => hex(0xe0c71c),
        "melon_stem" | "pumpkin_stem" => {
            let a: u32 = s.prop("age").and_then(|a| a.parse().ok()).unwrap_or(0);
            Tint::Fixed([
                (a * 32).min(255) as u8,
                255u32.saturating_sub(a * 8) as u8,
                (a * 4) as u8,
            ])
        }
        "redstone_wire" => {
            let p = s
                .prop("power")
                .and_then(|a| a.parse::<f32>().ok())
                .unwrap_or(0.0)
                / 15.0;
            let r = p * 0.6 + if p > 0.0 { 0.4 } else { 0.3 };
            let g = (p * p * 0.7 - 0.5).clamp(0.0, 1.0);
            let b = (p * p * 0.6 - 0.7).clamp(0.0, 1.0);
            Tint::Fixed([r, g, b].map(|v| (v * 255.0) as u8))
        }
        _ if n.contains("leaves") || n.contains("vine") => Tint::Foliage,
        _ if n.contains("grass") || n.contains("fern") || n.contains("clover") => Tint::Grass,
        _ => Tint::None,
    }
}

/// Sort blocks into the layers they become in Blender. Natural ground and plants
/// are recognised by name; whatever is left was most likely placed by someone.
fn categorize(s: &State) -> Category {
    let n = s.name.split_once(':').map_or(s.name.as_str(), |p| p.1);
    let any = |l: &[&str]| l.contains(&n);
    let ends = |l: &[&str]| l.iter().any(|e| n.ends_with(e));
    if any(&["water", "bubble_column"]) {
        return Category::Water;
    }
    if n == "lava" {
        return Category::Lava;
    }
    if n.contains("glass") {
        return Category::Glass;
    }
    if any(&[
        "kelp",
        "kelp_plant",
        "seagrass",
        "tall_seagrass",
        "short_grass",
        "grass",
        "tall_grass",
        "fern",
        "large_fern",
        "dead_bush",
        "bush",
        "firefly_bush",
        "short_dry_grass",
        "tall_dry_grass",
        "vine",
        "glow_lichen",
        "lily_pad",
        "sugar_cane",
        "cactus",
        "cactus_flower",
        "bamboo",
        "bamboo_sapling",
        "dandelion",
        "golden_dandelion",
        "torchflower",
        "poppy",
        "blue_orchid",
        "allium",
        "azure_bluet",
        "oxeye_daisy",
        "cornflower",
        "wither_rose",
        "lily_of_the_valley",
        "sunflower",
        "lilac",
        "rose_bush",
        "peony",
        "pitcher_plant",
        "pink_petals",
        "wildflowers",
        "leaf_litter",
        "spore_blossom",
        "azalea",
        "flowering_azalea",
        "big_dripleaf",
        "big_dripleaf_stem",
        "small_dripleaf",
        "hanging_roots",
        "mangrove_roots",
        "muddy_mangrove_roots",
        "cave_vines",
        "cave_vines_plant",
        "weeping_vines",
        "weeping_vines_plant",
        "twisting_vines",
        "twisting_vines_plant",
        "crimson_roots",
        "warped_roots",
        "nether_sprouts",
        "crimson_fungus",
        "warped_fungus",
        "brown_mushroom",
        "red_mushroom",
        "brown_mushroom_block",
        "red_mushroom_block",
        "mushroom_stem",
        "shroomlight",
        "crimson_stem",
        "warped_stem",
        "crimson_hyphae",
        "warped_hyphae",
        "nether_wart_block",
        "warped_wart_block",
        "sweet_berry_bush",
        "chorus_plant",
        "chorus_flower",
        "pale_hanging_moss",
        "pale_moss_carpet",
        "moss_carpet",
        "open_eyeblossom",
        "closed_eyeblossom",
        "resin_clump",
        "bee_nest",
        "cocoa",
        "shelf_mushroom",
        "sea_pickle",
        "melon",
        "pumpkin",
    ]) || (ends(&[
        "_leaves",
        "_log",
        "_wood",
        "_sapling",
        "_tulip",
        "_propagule",
        "_coral",
        "_coral_fan",
        "_coral_wall_fan",
        "_coral_block",
    ]) && !n.starts_with("stripped_"))
    {
        return Category::Vegetation;
    }
    if light_of(s) >= 7
        && !any(&[
            "magma_block",
            "redstone_ore",
            "deepslate_redstone_ore",
            "crying_obsidian",
        ])
    {
        return Category::Lights;
    }
    if any(&[
        "stone",
        "granite",
        "diorite",
        "andesite",
        "deepslate",
        "tuff",
        "calcite",
        "dripstone_block",
        "pointed_dripstone",
        "dirt",
        "coarse_dirt",
        "rooted_dirt",
        "grass_block",
        "podzol",
        "mycelium",
        "mud",
        "clay",
        "gravel",
        "sand",
        "red_sand",
        "suspicious_sand",
        "suspicious_gravel",
        "sandstone",
        "red_sandstone",
        "snow",
        "snow_block",
        "powder_snow",
        "ice",
        "packed_ice",
        "blue_ice",
        "frosted_ice",
        "bedrock",
        "obsidian",
        "netherrack",
        "soul_sand",
        "soul_soil",
        "basalt",
        "smooth_basalt",
        "blackstone",
        "magma_block",
        "end_stone",
        "terracotta",
        "white_terracotta",
        "orange_terracotta",
        "yellow_terracotta",
        "brown_terracotta",
        "red_terracotta",
        "light_gray_terracotta",
        "crimson_nylium",
        "warped_nylium",
        "moss_block",
        "pale_moss_block",
        "sculk",
        "sculk_vein",
        "sculk_catalyst",
        "sculk_shrieker",
        "sculk_sensor",
        "amethyst_block",
        "budding_amethyst",
        "amethyst_cluster",
        "large_amethyst_bud",
        "medium_amethyst_bud",
        "small_amethyst_bud",
        "raw_iron_block",
        "raw_copper_block",
        "dirt_path",
        "ancient_debris",
        "sulfur",
        "potent_sulfur",
        "sulfur_spike",
        "cinnabar",
    ]) || ends(&["_ore"])
        || n.starts_with("infested_")
    {
        return Category::Terrain;
    }
    Category::Builds
}

/// Position hash the game uses to pick model variants and plant offsets.
pub fn position_seed(x: i32, y: i32, z: i32) -> i64 {
    let l = (x.wrapping_mul(3129871)) as i64 ^ (z as i64).wrapping_mul(116129781) ^ y as i64;
    let l = l
        .wrapping_mul(l)
        .wrapping_mul(42317861)
        .wrapping_add(l.wrapping_mul(11));
    l >> 16
}

/// The bits of `java.util.Random` that matter here.
pub struct JavaRandom(i64);

impl JavaRandom {
    pub fn new(seed: i64) -> Self {
        Self((seed ^ 0x5DEECE66D) & ((1 << 48) - 1))
    }
    fn next(&mut self, bits: u32) -> i32 {
        self.0 = self.0.wrapping_mul(0x5DEECE66D).wrapping_add(0xB) & ((1 << 48) - 1);
        (self.0 >> (48 - bits)) as i32
    }
    pub fn next_int(&mut self, bound: i32) -> i32 {
        let r = self.next(31);
        if bound & (bound - 1) == 0 {
            return ((bound as i64 * r as i64) >> 31) as i32;
        }
        let mut u = r;
        loop {
            let v = u % bound;
            if u.wrapping_sub(v).wrapping_add(bound - 1) >= 0 {
                return v;
            }
            u = self.next(31);
        }
    }
    pub fn next_long(&mut self) -> i64 {
        ((self.next(32) as i64) << 32).wrapping_add(self.next(32) as i64)
    }
}

/// Plant offset for a column, exactly as the game scatters them.
pub fn plant_offset(x: i32, z: i32, (h, v): (f32, f32)) -> [f32; 3] {
    let l = position_seed(x, 0, z);
    let f = |s: u32| (l >> s & 15) as f32 / 15.0;
    let side = |t: f32| ((t - 0.5) * 0.5).clamp(-h, h);
    [
        side(f(0)),
        if v > 0.0 { (f(4) - 1.0) * v } else { 0.0 },
        side(f(8)),
    ]
}

impl Part {
    pub fn pick(&self, rng: &mut JavaRandom, modern: bool) -> &Arc<Vec<Quad>> {
        if self.choices.len() == 1 {
            return &self.choices[0].1;
        }
        let total: u32 = self.choices.iter().map(|c| c.0).sum();
        let mut r = if modern {
            rng.next_int(total as i32)
        } else {
            (rng.next_long() as i32).wrapping_abs() % total as i32
        };
        for (w, q) in &self.choices {
            r -= *w as i32;
            if r < 0 {
                return q;
            }
        }
        &self.choices[0].1
    }
}

pub fn covered_by(mask: &Mask, by: &Mask) -> bool {
    mask.iter().zip(by).all(|(a, b)| a & !b == 0)
}

/// Whether a boundary quad is fully hidden by the block on the other side.
pub fn hidden_by(q: &Quad, n: &Baked) -> bool {
    covered_by(&q.mask, &n.occlude[opposite(q.dir as usize)])
}

#[cfg(test)]
mod tests {
    use super::*;

    // Reference values printed by the 26.3 client itself.
    #[test]
    fn seed_matches_the_game() {
        assert_eq!(position_seed(10, 64, -20), -62212282568415);
        assert_eq!(JavaRandom::new(-62212282568415).next_int(4), 0);
    }

    #[test]
    fn offsets_match_the_game() {
        let near = |a: [f32; 3], b: [f32; 3]| (0..3).all(|i| (a[i] - b[i]).abs() < 1e-5);
        assert!(near(
            plant_offset(10, -20, (0.25, 0.2)),
            [0.216_666_67, -0.12, -0.116_666_66]
        ));
        assert!(near(
            plant_offset(123, 456, (0.25, 0.0)),
            [-0.15, 0.0, -0.15]
        ));
    }

    #[test]
    fn light_rules() {
        let st = |n: &str, p: &[(&str, &str)]| State {
            name: format!("minecraft:{n}"),
            props: p
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
            air: false,
            baked: OnceLock::new(),
            look: OnceLock::new(),
        };
        assert_eq!(light_of(&st("torch", &[])), 14);
        assert_eq!(
            light_of(&st("furnace", &[("lit", "false"), ("facing", "north")])),
            0
        );
        assert_eq!(
            light_of(&st("furnace", &[("lit", "true"), ("facing", "north")])),
            13
        );
    }
}
