//! Finding worlds, their dimensions, and the jars that go with them.

use crate::nbt::{self, Tag};
use crate::store::Store;
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

#[derive(Clone, Serialize)]
pub struct Dimension {
    /// `minecraft:overworld`
    pub id: String,
    pub label: String,
    pub regions: usize,
    #[serde(skip)]
    pub dir: Store,
}

#[derive(Clone, Serialize)]
pub struct Player {
    pub pos: [f64; 3],
    pub dim: String,
    /// Known only for servers that write it down.
    pub name: Option<String>,
    /// From the name of their file.
    #[serde(skip)]
    pub uuid: Option<String>,
    #[serde(skip)]
    pub yaw: f32,
    #[serde(skip)]
    pub pitch: f32,
    /// Armour worn when they left: feet, legs, chest, head; with leather dyes.
    #[serde(skip)]
    pub armor: [Option<String>; 4],
    #[serde(skip)]
    pub armor_tint: [Option<[u8; 3]>; 4],
}

#[derive(Clone, Serialize)]
pub struct WorldInfo {
    pub id: String,
    pub name: String,
    pub path: PathBuf,
    pub version: String,
    pub data_version: i32,
    /// Milliseconds since the epoch.
    pub last_played: i64,
    pub icon: bool,
    /// Which launcher instance it belongs to.
    pub source: String,
    pub spawn: [i32; 3],
    pub dimensions: Vec<Dimension>,
    #[serde(skip)]
    pub store: Store,
    /// Things worth telling whoever opened it.
    #[serde(skip)]
    pub notes: Vec<String>,
}

#[derive(Clone, Serialize)]
pub struct PackChoice {
    pub path: PathBuf,
    pub name: String,
    pub enabled: bool,
}

fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_default()
}

/// Directories that hold a `saves` folder, i.e. game directories.
fn game_dirs() -> Vec<(PathBuf, String)> {
    let h = home();
    let data = dirs::data_dir().unwrap_or_default();
    let mut out = vec![
        (h.join(".minecraft"), "Minecraft".to_string()),
        (data.join(".minecraft"), "Minecraft".into()),
        (data.join("minecraft"), "Minecraft".into()),
        (
            h.join(".var/app/com.mojang.Minecraft/.minecraft"),
            "Minecraft".into(),
        ),
        (
            h.join(".var/app/com.mojang.Minecraft/data/minecraft"),
            "Minecraft".into(),
        ),
    ];
    for (root, _) in launcher_roots() {
        for sub in ["instances", "profiles", "Instances"] {
            for e in std::fs::read_dir(root.join(sub))
                .into_iter()
                .flatten()
                .flatten()
            {
                let p = e.path();
                let name = e.file_name().to_string_lossy().into_owned();
                for g in [p.join(".minecraft"), p.join("minecraft"), p.clone()] {
                    if g.join("saves").is_dir() {
                        out.push((g, name.clone()));
                        break;
                    }
                }
            }
        }
    }
    out.retain(|(p, _)| p.join("saves").is_dir());
    out.sort();
    out.dedup_by(|a, b| a.0 == b.0);
    out
}

fn launcher_roots() -> Vec<(PathBuf, &'static str)> {
    let h = home();
    let data = dirs::data_dir().unwrap_or_default();
    let mut v = Vec::new();
    for n in [
        "PrismLauncher",
        "PolyMC",
        "multimc",
        "MultiMC",
        "ModrinthApp",
        "com.modrinth.theseus",
    ] {
        v.push((data.join(n), n));
    }
    for (app, n) in [
        ("org.prismlauncher.PrismLauncher", "PrismLauncher"),
        ("org.polymc.PolyMC", "PolyMC"),
        ("com.modrinth.ModrinthApp", "ModrinthApp"),
    ] {
        v.push((h.join(".var/app").join(app).join("data").join(n), n));
    }
    v.push((h.join(".local/share/multimc"), "MultiMC"));
    v.push((h.join("curseforge/minecraft"), "CurseForge"));
    v.push((h.join("Documents/curseforge/minecraft"), "CurseForge"));
    v
}

pub fn discover() -> Vec<WorldInfo> {
    let mut out: Vec<WorldInfo> = Vec::new();
    for (dir, source) in game_dirs() {
        for e in std::fs::read_dir(dir.join("saves"))
            .into_iter()
            .flatten()
            .flatten()
        {
            if let Ok(mut w) = open(&e.path()) {
                w.source = source.clone();
                out.push(w);
            }
        }
    }
    for p in added() {
        // Its drive may not be plugged in right now.
        if let Ok(mut w) = open(&p)
            && out.iter().all(|o| o.id != w.id)
        {
            w.source = match &w.store {
                Store::Zip(a, _) => a.path.file_name(),
                Store::Dir(d) => d.parent().and_then(Path::file_name),
            }
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
            out.push(w);
        }
    }
    out.sort_by_key(|w| -w.last_played);
    out
}

pub fn read_gz(dir: &Store, name: &str) -> Result<Vec<u8>> {
    use std::io::Read;
    let raw = dir
        .read(name)?
        .with_context(|| format!("there is no {name}"))?;
    if !raw.starts_with(&[0x1f, 0x8b]) {
        return Ok(raw.to_vec());
    }
    let mut v = Vec::new();
    flate2::read::GzDecoder::new(&raw[..]).read_to_end(&mut v)?;
    Ok(v)
}

/// Accepts a world folder, its `level.dat`, a server folder, or a zip of any of these.
pub fn open(path: &Path) -> Result<WorldInfo> {
    let path = if path.file_name().is_some_and(|n| n == "level.dat") {
        path.parent().unwrap()
    } else {
        path
    };
    let mut notes = Vec::new();
    let mut store = Store::open(path)?;
    if let Store::Dir(d) = &store {
        let d = d
            .canonicalize()
            .with_context(|| format!("there is nothing at {}", path.display()))?;
        if d.is_file() {
            bail!("{} is not a world folder or a zip", d.display());
        }
        store = Store::Dir(d);
    }
    if !store.has("level.dat") {
        let inside = match &store {
            Store::Zip(a, d) if d.is_empty() => a.worlds(),
            s => vec![s.join("world")],
        };
        let mut inside = inside.into_iter().filter(|s| s.has("level.dat"));
        let Some(first) = inside.next() else {
            bail!(
                "{} has no level.dat, so it is not a Minecraft world",
                path.display()
            );
        };
        let more: Vec<String> = inside.map(|s| s.path().display().to_string()).collect();
        if !more.is_empty() {
            notes.push(format!(
                "This zip holds {} worlds and the largest one is open. The others: {}",
                more.len() + 1,
                more.join(", ")
            ));
        }
        store = first;
    }
    let path = store.path();
    let raw = read_gz(&store, "level.dat")?;
    let root = nbt::parse(&raw).context("level.dat is damaged")?;
    let d = root.get("Data").unwrap_or(&root);
    let int = |k: &[&str]| d.path(k).and_then(Tag::int).unwrap_or(0);
    let spawn = match d.path(&["spawn", "pos"]).and_then(Tag::ints) {
        Some(p) if p.len() == 3 => [p[0], p[1], p[2]],
        _ => [
            int(&["SpawnX"]) as i32,
            int(&["SpawnY"]) as i32,
            int(&["SpawnZ"]) as i32,
        ],
    };
    let mut h = rustc_hash::FxHasher::default();
    path.hash(&mut h);
    let folder = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    Ok(WorldInfo {
        id: format!("{:016x}", h.finish()),
        name: d
            .get("LevelName")
            .and_then(Tag::str)
            .filter(|n| !n.is_empty())
            .unwrap_or(&folder)
            .to_string(),
        version: d
            .path(&["Version", "Name"])
            .and_then(Tag::str)
            .unwrap_or("unknown")
            .to_string(),
        data_version: int(&["DataVersion"]) as i32,
        last_played: int(&["LastPlayed"]),
        icon: icon(&store).is_some(),
        source: String::new(),
        spawn,
        dimensions: dimensions(&store),
        path,
        store,
        notes,
    })
}

/// The world's own picture, or that of the server it ran on.
pub fn icon(world: &Store) -> Option<(Store, &'static str)> {
    let up = world.parent();
    [(Some(world.clone()), "icon.png"), (up, "server-icon.png")]
        .into_iter()
        .find_map(|(s, n)| s.filter(|s| s.has(n)).map(|s| (s, n)))
}

/// Worlds opened by path are kept in a list, so they show up next time.
fn added_list() -> Option<PathBuf> {
    Some(dirs::data_dir()?.join("quarry/worlds.json"))
}

fn added() -> Vec<PathBuf> {
    added_list()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|d| serde_json::from_slice(&d).ok())
        .unwrap_or_default()
}

pub fn remember(world: &WorldInfo) {
    if discover().iter().any(|w| w.id == world.id) {
        return;
    }
    let mut list = added();
    list.push(world.path.clone());
    if let (Some(p), Ok(d)) = (added_list(), serde_json::to_vec_pretty(&list)) {
        let _ = std::fs::create_dir_all(p.parent().unwrap());
        let _ = std::fs::write(p, d);
    }
}

fn count_regions(dir: &Store) -> usize {
    dir.files()
        .iter()
        .filter(|f| f.len > 8192 && crate::region::parse_name(&f.name).is_some())
        .count()
}

fn dimensions(world: &Store) -> Vec<Dimension> {
    let mut cand = vec![
        ("minecraft:overworld".to_string(), world.join("region")),
        ("minecraft:the_nether".into(), world.join("DIM-1/region")),
        ("minecraft:the_end".into(), world.join("DIM1/region")),
    ];
    // Bukkit, Spigot and Paper servers keep these in folders of their own.
    for (id, suffix, sub) in [
        ("minecraft:the_nether", "_nether", "DIM-1/region"),
        ("minecraft:the_end", "_the_end", "DIM1/region"),
    ] {
        cand.extend(world.sibling(suffix).map(|s| (id.to_string(), s.join(sub))));
    }
    // `dimensions/<namespace>/<path…>/region`, where the path may be nested.
    let base = world.join("dimensions");
    for r in base.region_dirs() {
        if let Some((ns, rest)) = r.strip_suffix("/region").and_then(|r| r.split_once('/')) {
            cand.push((format!("{ns}:{rest}"), base.join(&r)));
        }
    }
    let mut out: Vec<Dimension> = Vec::new();
    for (id, dir) in cand {
        let regions = count_regions(&dir);
        if regions == 0 {
            continue;
        }
        let label = match id.as_str() {
            "minecraft:overworld" => "Overworld".into(),
            "minecraft:the_nether" => "Nether".into(),
            "minecraft:the_end" => "The End".into(),
            o => o.strip_prefix("minecraft:").unwrap_or(o).replace('_', " "),
        };
        match out.iter_mut().find(|d| d.id == id) {
            Some(d) if d.regions >= regions => {}
            Some(d) => {
                *d = Dimension {
                    id,
                    label,
                    regions,
                    dir,
                }
            }
            None => out.push(Dimension {
                id,
                label,
                regions,
                dir,
            }),
        }
    }
    let rank = |d: &Dimension| {
        [
            "minecraft:overworld",
            "minecraft:the_nether",
            "minecraft:the_end",
        ]
        .iter()
        .position(|i| *i == d.id)
        .unwrap_or(9)
    };
    out.sort_by(|a, b| rank(a).cmp(&rank(b)).then(a.id.cmp(&b.id)));
    out
}

/// Where the players were last seen.
pub fn players(world: &Store) -> Vec<Player> {
    let read = |t: &Tag, file: &str| -> Option<Player> {
        let p = t.get("Pos")?.list();
        let rot: Vec<f64> = t.get("Rotation").map(Tag::list).unwrap_or(&[]).iter().filter_map(Tag::float).collect();
        let (mut armor, mut armor_tint): ([Option<String>; 4], [Option<[u8; 3]>; 4]) = Default::default();
        let mut wear = |slot: usize, item: &Tag| {
            let (name, tint) = crate::creatures::item_look(&crate::things::owned(item, 0));
            (armor[slot], armor_tint[slot]) = (name, tint);
        };
        for item in t.get("Inventory").map(Tag::list).unwrap_or(&[]) {
            if let Some(slot @ 100..=103) = item.get("Slot").and_then(Tag::int) {
                wear(slot as usize - 100, item);
            }
        }
        if let Some(e) = t.get("equipment") {
            for (i, k) in ["feet", "legs", "chest", "head"].iter().enumerate() {
                if let Some(item) = e.get(k) {
                    wear(i, item);
                }
            }
        }
        let dim = match t.get("Dimension") {
            Some(Tag::String(s)) => s.to_string(),
            Some(t) => match t.int() {
                Some(-1) => "minecraft:the_nether".into(),
                Some(1) => "minecraft:the_end".into(),
                _ => "minecraft:overworld".into(),
            },
            None => "minecraft:overworld".into(),
        };
        Some(Player {
            pos: [p.first()?.float()?, p.get(1)?.float()?, p.get(2)?.float()?],
            dim,
            name: t
                .path(&["bukkit", "lastKnownName"])
                .and_then(Tag::str)
                .map(str::to_string),
            uuid: file.strip_suffix(".dat").filter(|u| u.len() == 36).map(str::to_string),
            yaw: rot.first().copied().unwrap_or(0.0) as f32,
            pitch: rot.get(1).copied().unwrap_or(0.0) as f32,
            armor,
            armor_tint,
        })
    };
    let mut out = Vec::new();
    for sub in ["playerdata", "players/data"] {
        let dir = world.join(sub);
        for f in dir
            .files()
            .iter()
            .filter(|f| f.name.ends_with(".dat"))
            .take(1000)
        {
            if let Ok(raw) = read_gz(&dir, &f.name)
                && let Ok(t) = nbt::parse(&raw)
            {
                out.extend(read(&t, &f.name));
            }
        }
    }
    if out.is_empty()
        && let Ok(raw) = read_gz(world, "level.dat")
        && let Ok(t) = nbt::parse(&raw)
    {
        out.extend(t.path(&["Data", "Player"]).and_then(|p| read(p, "")));
    }
    out
}

/// Every installed client jar with its version name.
pub fn client_jars() -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let h = home();
    let data = dirs::data_dir().unwrap_or_default();
    for (root, _) in launcher_roots() {
        for e in std::fs::read_dir(root.join("libraries/com/mojang/minecraft"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let v = e.file_name().to_string_lossy().into_owned();
            let p = e.path().join(format!("minecraft-{v}-client.jar"));
            if p.exists() {
                out.push((v, p));
            }
        }
    }
    let mut versions = vec![
        h.join(".minecraft/versions"),
        data.join(".minecraft/versions"),
        data.join("minecraft/versions"),
        h.join(".var/app/com.mojang.Minecraft/.minecraft/versions"),
        h.join("curseforge/minecraft/Install/versions"),
        h.join("Documents/curseforge/minecraft/Install/versions"),
    ];
    versions.extend(
        launcher_roots()
            .into_iter()
            .map(|r| r.0.join("meta/versions")),
    );
    for dir in versions {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let v = e.file_name().to_string_lossy().into_owned();
            let p = e.path().join(format!("{v}.jar"));
            if std::fs::metadata(&p).is_ok_and(|m| m.len() > 1 << 20) {
                out.push((v, p));
            }
        }
    }
    out
}

fn version_key(v: &str) -> Vec<u32> {
    v.split(|c: char| !c.is_ascii_digit())
        .filter_map(|p| p.parse().ok())
        .collect()
}

/// Whether `a` came out after `b`.
pub fn newer(a: &str, b: &str) -> bool {
    version_key(a) > version_key(b)
}

/// The jar for a version, or the closest one installed. The flag says whether it matched exactly.
pub fn jar_for(version: &str) -> Option<(String, PathBuf, bool)> {
    let jars = client_jars();
    if let Some((v, p)) = jars.iter().find(|(v, _)| v == version) {
        return Some((v.clone(), p.clone(), true));
    }
    let want = version_key(version);
    let dist = |v: &str| {
        let k = version_key(v);
        let g = |k: &[u32], i: usize| k.get(i).copied().unwrap_or(0) as i64;
        (0..3)
            .map(|i| (g(&k, i) - g(&want, i)).abs() * [10_000, 100, 1][i])
            .sum::<i64>()
    };
    jars.into_iter()
        .min_by_key(|(v, _)| dist(v))
        .map(|(v, p)| (v, p, false))
}

fn game_dir_of(world: &Path) -> Option<PathBuf> {
    let saves = world.parent()?;
    (saves.file_name()? == "saves").then(|| saves.parent().map(Path::to_path_buf))?
}

pub fn mods(world: &Path) -> Vec<PathBuf> {
    let Some(g) = game_dir_of(world) else {
        return vec![];
    };
    let mut v: Vec<PathBuf> = std::fs::read_dir(g.join("mods"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "jar"))
        .collect();
    v.sort();
    v
}

/// Resource packs next to the world, those switched on in the game first and in order.
pub fn packs(world: &Path) -> Vec<PackChoice> {
    let mut on: Vec<String> = Vec::new();
    let mut out = Vec::new();
    if let Some(g) = game_dir_of(world) {
        if let Ok(o) = std::fs::read_to_string(g.join("options.txt"))
            && let Some(l) = o.lines().find_map(|l| l.strip_prefix("resourcePacks:"))
        {
            on = serde_json::from_str(l).unwrap_or_default();
        }
        for e in std::fs::read_dir(g.join("resourcepacks"))
            .into_iter()
            .flatten()
            .flatten()
        {
            if crate::assets::is_pack(&e.path()) {
                let name = e.file_name().to_string_lossy().into_owned();
                let enabled = on
                    .iter()
                    .any(|n| n.strip_prefix("file/").unwrap_or(n) == name);
                out.push(PackChoice {
                    path: e.path(),
                    name,
                    enabled,
                });
            }
        }
    }
    let rank = |n: &str| {
        on.iter()
            .position(|o| o.strip_prefix("file/").unwrap_or(o) == n)
    };
    out.sort_by_key(|p| (rank(&p.name).unwrap_or(usize::MAX), p.name.clone()));
    let own = world.join("resources.zip");
    if own.exists() {
        out.push(PackChoice {
            path: own,
            name: "World's own pack".into(),
            enabled: true,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_parts() {
        assert_eq!(version_key("1.21.11"), [1, 21, 11]);
        assert_eq!(version_key("26.2"), [26, 2]);
    }
}
