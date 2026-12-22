//! What a world holds besides blocks: mobs, item frames, paintings and armour
//! stands, and the block data that signs and banners keep on the side.

use crate::nbt::Tag;
use serde_json::{Map, Value};

/// A mob or other free-standing thing.
#[derive(Clone, Debug)]
pub struct Thing {
    /// Without the `minecraft:` prefix.
    pub id: String,
    pub pos: [f64; 3],
    /// Degrees; 0 looks south, 90 west.
    pub yaw: f32,
    /// The fields that decide how it looks.
    pub data: Value,
}

/// The extra data of a block, such as the text of a sign.
#[derive(Clone, Debug)]
pub struct BlockThing {
    pub id: String,
    pub pos: [i32; 3],
    pub data: Value,
}

/// Everything else in an entity (inventories, trades, memories) is left behind.
const KEPT: &[&str] = &[
    "Age", "IsBaby", "Color", "Sheared", "VillagerData", "Profession", "variant", "Variant", "Type",
    "CatType", "Size", "Facing", "facing", "Motive", "Item", "ItemRotation", "ArmorItems",
    "HandItems", "equipment", "Pose", "ShowArms", "Small", "Invisible", "NoBasePlate", "Marker",
    "CustomName", "Saddle", "Tame", "Owner", "CollarColor", "Sitting", "TileX", "TileY", "TileZ",
    "block_pos", "RabbitType", "ChestedHorse", "powered", "PlayerCreated", "Fixed", "Inventory",
    "SelectedItemSlot", "playerGameType", "FallFlying", "SleepingX", "sleeping_pos", "Text1",
    "Text2", "Text3", "Text4", "front_text", "back_text", "GlowingText", "Patterns", "patterns",
    "Base", "BlockState", "block_state", "DisplayState", "Strength", "MainGene", "FromBucket",
    "SkullOwner", "profile", "is_waxed",
];

/// A copy of a tag that owns its data. Arrays become lists of numbers.
pub fn owned(t: &Tag, depth: u32) -> Value {
    if depth > 24 {
        return Value::Null;
    }
    match t {
        Tag::String(s) => Value::String(s.to_string()),
        Tag::Float(_) | Tag::Double(_) => serde_json::json!(t.float()),
        Tag::List(l) => Value::Array(l.iter().take(4096).map(|v| owned(v, depth + 1)).collect()),
        Tag::Compound(c) => Value::Object(
            c.iter()
                .map(|(k, v)| (k.to_string(), owned(v, depth + 1)))
                .collect(),
        ),
        Tag::IntArray(_) | Tag::ByteArray(_) => serde_json::json!(t.ints()),
        Tag::LongArray(_) => Value::Null,
        _ => serde_json::json!(t.int()),
    }
}

fn kept(t: &Tag) -> Value {
    let mut m = Map::new();
    for (k, v) in t.entries() {
        if KEPT.contains(&k.as_ref()) {
            m.insert(k.to_string(), owned(v, 0));
        }
    }
    Value::Object(m)
}

pub fn short_id(id: &str) -> String {
    id.strip_prefix("minecraft:").unwrap_or(id).to_lowercase()
}

/// Reads one entity and whoever rides it.
pub fn read_entity(t: &Tag, out: &mut Vec<Thing>) {
    let floats = |k: &str| -> Vec<f64> {
        t.get(k)
            .map(Tag::list)
            .unwrap_or(&[])
            .iter()
            .filter_map(Tag::float)
            .collect()
    };
    let pos = floats("Pos");
    if let (Some(id), &[x, y, z]) = (t.get("id").and_then(Tag::str), &pos[..]) {
        let rot = floats("Rotation");
        out.push(Thing {
            id: short_id(id),
            pos: [x, y, z],
            yaw: rot.first().copied().unwrap_or(0.0) as f32,
            data: kept(t),
        });
    }
    if out.len() < 200_000 {
        for p in t.get("Passengers").map(Tag::list).unwrap_or(&[]) {
            read_entity(p, out);
        }
    }
}

/// Whether a block's extra data is worth drawing; that of chests and the like is not.
pub fn is_drawn(id: &str) -> bool {
    let id = short_id(id);
    id.contains("sign") || id == "banner" || id == "skull"
}

/// Reads the block data worth drawing.
pub fn read_block(t: &Tag) -> Option<BlockThing> {
    let id = t.get("id").and_then(Tag::str).filter(|id| is_drawn(id))?;
    let id = short_id(id);
    let at = |k: &str| t.get(k).and_then(Tag::int).map(|v| v as i32);
    Some(BlockThing {
        id,
        pos: [at("x")?, at("y")?, at("z")?],
        data: kept(t),
    })
}

/// Entities stored on their own since 1.17: a chunk of an `entities` region file.
pub fn read_entity_chunk(data: &[u8]) -> Vec<Thing> {
    let mut out = Vec::new();
    if let Ok(root) = crate::nbt::parse(data) {
        for e in root.get("Entities").map(Tag::list).unwrap_or(&[]) {
            read_entity(e, &mut out);
        }
    }
    out
}

// ------------------------------------------------------------- loose values

pub fn int(v: &Value, k: &str) -> Option<i64> {
    let v = v.get(k)?;
    v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))
}

pub fn text<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k)?.as_str()
}

pub fn flag(v: &Value, k: &str) -> bool {
    int(v, k).is_some_and(|n| n != 0)
}

/// The words of a chat component, whichever way the version at hand wrote it:
/// plain, as JSON in a string, or as data.
pub fn plain_text(v: &Value) -> String {
    fn walk(v: &Value, out: &mut String) {
        match v {
            Value::String(s) => out.push_str(s),
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            Value::Object(o) => {
                if let Some(t) = o.get("text").or(o.get("")) {
                    walk(t, out);
                }
                if let Some(e) = o.get("extra") {
                    walk(e, out);
                }
            }
            _ => {}
        }
    }
    let mut out = String::new();
    match v {
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(j) if !j.is_number() && !j.is_boolean() && !j.is_null() => walk(&j, &mut out),
            _ => out.push_str(s),
        },
        other => walk(other, &mut out),
    }
    // Old worlds carry colour codes inside the text.
    let mut clean = String::with_capacity(out.len());
    let mut it = out.chars();
    while let Some(c) = it.next() {
        if c == '§' {
            it.next();
        } else {
            clean.push(c);
        }
    }
    clean
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sign_text_in_every_spelling() {
        assert_eq!(plain_text(&json!("{\"text\":\"Shop\"}")), "Shop");
        assert_eq!(plain_text(&json!("\"Shop\"")), "Shop");
        assert_eq!(plain_text(&json!("Shop")), "Shop");
        assert_eq!(plain_text(&json!("{\"text\":\"\",\"extra\":[{\"text\":\"Go \"},\"left\"]}")), "Go left");
        assert_eq!(plain_text(&json!({"text": "Hi", "extra": [{"text": " there"}]})), "Hi there");
        assert_eq!(plain_text(&json!("§4Keep §lout")), "Keep out");
        assert_eq!(plain_text(&json!("42")), "42");
        assert_eq!(plain_text(&json!("")), "");
    }
}

#[cfg(test)]
mod census {
    /// `QUARRY_WORLD=/path cargo test --release census -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn count_what_a_world_holds() {
        let Ok(path) = std::env::var("QUARRY_WORLD") else { return };
        let info = crate::world::open(std::path::Path::new(&path)).unwrap();
        let s = crate::session::Session::open(info, None, vec![]).unwrap();
        let rect: Vec<i32> = std::env::var("QUARRY_RECT")
            .unwrap_or("-600,-600,600,600".into())
            .split(',')
            .map(|v| v.parse().unwrap())
            .collect();
        let a = crate::area::Area::load(&s.reg, &s.info.dimensions[0].dir, [rect[0], rect[1], rect[2], rect[3]], 0, true, &|_| {}).unwrap();
        let mut n: std::collections::BTreeMap<String, usize> = Default::default();
        for t in &a.things {
            *n.entry(t.id.clone()).or_default() += 1;
        }
        for t in &a.block_things {
            *n.entry(format!("[block] {}", t.id)).or_default() += 1;
        }
        let mut v: Vec<_> = n.into_iter().collect();
        v.sort_by_key(|e| std::cmp::Reverse(e.1));
        for (k, c) in v {
            println!("{c:6} {k}");
        }
        for t in a.things.iter().filter(|t| ["item_frame", "painting", "armor_stand", "villager", "horse", "cat"].contains(&t.id.as_str())).take(14) {
            println!("{} {:?} yaw {} {}", t.id, t.pos, t.yaw, t.data);
        }
        for t in a.block_things.iter().take(8) {
            println!("{} {:?} {}", t.id, t.pos, t.data);
        }
    }
}
