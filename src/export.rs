//! Writing the result: raw scene data for Blender, a `.blend` built by running
//! Blender in the background, and a portable `.glb`.

use crate::assets::{Assets, MISSING, TexId, encode_png};
use crate::blender;
use crate::blocks::Registry;
use crate::mesh::{Face, Material, Mesh, Sink, Stats, Surface, Turns, glow_weight};
use crate::model::{V3, normal};
use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ExportOptions {
    pub name: String,
    pub out_dir: Option<PathBuf>,
    pub blend: bool,
    pub glb: bool,
    /// Keep the scene folder that the Blender add-on can import.
    pub raw: bool,
    /// Share corners between touching faces.
    pub weld: bool,
    /// Put lamps at light-giving blocks.
    pub lights: bool,
    /// 0 to 24.
    pub time: f32,
    /// 0 is the game's flat water, 1 is clear refracting water.
    pub water: f32,
    /// `none`, `turntable` or `buildup`.
    pub animation: String,
    /// Place the model at its real coordinates instead of the centre.
    pub world_coords: bool,
    /// Metres per block.
    pub scale: f32,
    /// Views saved in the preview. Two or more also become a fly-through.
    pub cameras: Vec<Shot>,
    /// A ready-made style: natural, miniature, clay, blueprint, dawn, rain or snow.
    pub look: String,
}

/// A camera position in world coordinates.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Shot {
    pub pos: [f64; 3],
    pub look: [f64; 3],
    /// Vertical field of view in radians.
    #[serde(default = "default_fov")]
    pub fov: f32,
}

fn default_fov() -> f32 {
    0.75
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            name: "quarry".into(),
            out_dir: None,
            blend: true,
            glb: false,
            raw: false,
            weld: true,
            lights: true,
            time: 16.0,
            water: 0.35,
            animation: "none".into(),
            world_coords: false,
            scale: 1.0,
            cameras: vec![],
            look: "natural".into(),
        }
    }
}

#[derive(Serialize, Clone)]
pub struct Output {
    pub folder: PathBuf,
    pub files: Vec<PathBuf>,
    pub stats: Stats,
    pub materials: usize,
    pub objects: usize,
    pub lights: usize,
    pub seconds: f32,
    pub notes: Vec<String>,
}

pub fn default_dir() -> PathBuf {
    dirs::document_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_default()
        .join("Quarry")
}

/// A folder-safe version of whatever the user typed.
pub fn clean_name(s: &str) -> String {
    let s: String = s
        .trim()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || " -_().".contains(c) {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    let s = s.trim_matches(['.', ' ']).to_string();
    if s.is_empty() { "quarry".into() } else { s }
}

/// A folder that does not exist yet, so nothing is ever overwritten.
fn fresh_dir(base: &Path, name: &str) -> PathBuf {
    let mut p = base.join(name);
    let mut n = 2;
    while p.exists() {
        p = base.join(format!("{name} {n}"));
        n += 1;
    }
    p
}

/// Only the scene folder, for a Blender that is already open and listening.
/// Just the scene folder, written tile by tile as `feed` produces them.
pub fn scene_only(
    reg: &Registry,
    eo: &ExportOptions,
    dir: &Path,
    source: Value,
    feed: &mut dyn FnMut(&mut Sink) -> Result<Mesh>,
) -> Result<Stats> {
    let mut w = SceneWriter::new(dir, eo.weld)?;
    let mut mesh = feed(&mut |m, faces, tile| w.add(m, &faces, tile))?;
    if !eo.lights {
        mesh.lights.clear();
    }
    w.finish(&reg.assets, &mesh, eo, &clean_name(&eo.name), source)?;
    Ok(mesh.stats)
}

/// Export a selection of any size. `feed` meshes it and hands the faces over
/// one tile at a time; they go straight to disk, so nothing large is held.
pub fn run_tiles(
    reg: &Registry,
    eo: &ExportOptions,
    source: Value,
    progress: &(dyn Fn(&str, f32) + Sync),
    feed: &mut dyn FnMut(&mut Sink) -> Result<Mesh>,
) -> Result<Output> {
    if !(eo.blend || eo.glb || eo.raw) {
        bail!("choose at least one output format");
    }
    if eo.glb {
        // A GLB is one file with everything in it, so it needs it all at once.
        let mut parts: Vec<Vec<Face>> = Vec::new();
        let mut mesh = feed(&mut |_, faces, _| {
            parts.push(faces);
            Ok(())
        })?;
        mesh.faces = parts.into_iter().flatten().collect();
        return run(reg, mesh, eo, source, progress);
    }
    let t0 = std::time::Instant::now();
    let name = clean_name(&eo.name);
    let base = std::path::absolute(eo.out_dir.clone().unwrap_or_else(default_dir))?;
    let folder = fresh_dir(&base, &name);
    std::fs::create_dir_all(&folder).with_context(|| format!("creating {}", folder.display()))?;
    let raw = folder.join("scene");
    let mut w = SceneWriter::new(&raw, eo.weld)?;
    let fed = feed(&mut |m, faces, tile| w.add(m, &faces, tile));
    let mut mesh = match fed {
        Ok(m) => m,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&folder);
            return Err(e);
        }
    };
    if !eo.lights {
        mesh.lights.clear();
    }
    progress("Writing scene", 0.0);
    let objects = w.finish(&reg.assets, &mesh, eo, &name, source)?;
    let mut out = Output {
        folder: folder.clone(),
        files: vec![],
        stats: mesh.stats.clone(),
        materials: mesh.materials.len(),
        objects,
        lights: mesh.lights.len(),
        seconds: 0.0,
        notes: vec![],
    };
    drop(mesh);
    (out.files, out.notes) = blend_or_keep(eo, &folder, &raw, &name, progress)?;
    out.seconds = t0.elapsed().as_secs_f32();
    Ok(out)
}

/// Turn a written scene folder into a `.blend`, keeping the folder if asked
/// to or if Blender cannot do it.
fn blend_or_keep(
    eo: &ExportOptions,
    folder: &Path,
    raw: &Path,
    name: &str,
    progress: &(dyn Fn(&str, f32) + Sync),
) -> Result<(Vec<PathBuf>, Vec<String>)> {
    let (mut files, mut notes) = (Vec::new(), Vec::new());
    let mut keep = eo.raw;
    if eo.blend {
        let blend = folder.join(format!("{name}.blend"));
        match blender::find() {
            Some(b) => {
                progress("Building .blend in Blender", 0.0);
                match blender::build(&b, raw, &blend, progress) {
                    Ok(()) => files.push(blend),
                    Err(e) => {
                        keep = true;
                        notes.push(format!("Blender could not build the file: {e:#}. The scene folder was kept so you can import it with the add-on."));
                    }
                }
            }
            None => {
                keep = true;
                notes.push("Blender was not found, so the scene folder was kept instead. Import it with the Quarry add-on, or set the path with --blender.".into());
            }
        }
    }
    if keep {
        files.push(raw.to_path_buf());
    } else {
        std::fs::remove_dir_all(raw)?;
    }
    Ok((files, notes))
}

/// Export a mesh that is already in memory.
pub fn run(
    reg: &Registry,
    mut mesh: Mesh,
    eo: &ExportOptions,
    source: Value,
    progress: &(dyn Fn(&str, f32) + Sync),
) -> Result<Output> {
    let t0 = std::time::Instant::now();
    if !(eo.blend || eo.glb || eo.raw) {
        bail!("choose at least one output format");
    }
    if !eo.lights {
        mesh.lights.clear();
    }
    let name = clean_name(&eo.name);
    // Blender may run with another working directory, so paths must be absolute.
    let base = std::path::absolute(eo.out_dir.clone().unwrap_or_else(default_dir))?;
    let folder = fresh_dir(&base, &name);
    std::fs::create_dir_all(&folder).with_context(|| format!("creating {}", folder.display()))?;
    let mut files = Vec::new();
    if eo.glb {
        progress("Writing GLB", 0.0);
        let p = folder.join(format!("{name}.glb"));
        std::fs::write(&p, glb(&reg.assets, &mesh, eo))?;
        files.push(p);
    }
    let objects = mesh
        .faces
        .iter()
        .map(|f| f.group)
        .collect::<FxHashSet<_>>()
        .len();
    let mut out = Output {
        folder: folder.clone(),
        files: vec![],
        stats: mesh.stats.clone(),
        materials: mesh.materials.len(),
        objects,
        lights: mesh.lights.len(),
        seconds: 0.0,
        notes: vec![],
    };
    if eo.blend || eo.raw {
        progress("Writing scene", 0.0);
        let raw = folder.join("scene");
        write_scene(&reg.assets, &mesh, eo, &raw, &name, source)?;
        drop(mesh);
        let (more, notes) = blend_or_keep(eo, &folder, &raw, &name, progress)?;
        files.extend(more);
        out.notes = notes;
    }
    out.files = files;
    out.seconds = t0.elapsed().as_secs_f32();
    Ok(out)
}

// ------------------------------------------------------------------ materials

pub struct MatInfo {
    pub name: String,
    pub color: String,
    pub overlay: Option<String>,
    pub glow: Option<String>,
}

fn base_name(assets: &Assets, t: TexId) -> String {
    if t == MISSING {
        return "missing_texture".into();
    }
    let id = assets.tex(t).id.clone();
    let (ns, p) = id.split_once(':').unwrap_or(("minecraft", &id));
    let p = p.strip_prefix("block/").unwrap_or(p).replace('/', "_");
    if ns == "minecraft" {
        p
    } else {
        format!("{ns}_{p}")
    }
}

/// Unique, readable names for materials and their images.
pub fn name_materials(assets: &Assets, mats: &[Material]) -> Vec<MatInfo> {
    let mut used: FxHashMap<String, u32> = FxHashMap::default();
    mats.iter()
        .map(|m| {
            let color = base_name(assets, m.tex);
            let mut name = color.clone();
            if m.emit > 0 {
                name.push_str(" (lit)");
            }
            // A name of its own, so the live link never hands these faces a
            // material without the turns, or the other way round.
            name.push_str(match m.turns {
                Turns::No => "",
                Turns::Quarter => " (turning)",
                Turns::Flips => " (flipping)",
                Turns::MirrorU => " (mirroring)",
                Turns::MirrorV => " (mirroring upward)",
                Turns::Half => " (half turns)",
                Turns::Any => " (any way up)",
            });
            let n = used.entry(name.clone()).or_default();
            *n += 1;
            if *n > 1 {
                name = format!("{name} {n}");
            }
            MatInfo {
                name,
                overlay: m.overlay.map(|o| base_name(assets, o)),
                glow: (m.emit > 0).then(|| format!("{color}_glow")),
                color,
            }
        })
        .collect()
}

/// What shines in a light block's texture, as its own image.
fn glow_image(assets: &Assets, t: TexId) -> Vec<u8> {
    let tex = assets.tex(t);
    let whole = !tex.id.contains("campfire_log")
        && ["lava", "fire", "portal", "emissive"]
            .iter()
            .any(|k| tex.id.contains(k));
    let weigh = |p: &[u8]| {
        if whole {
            p[3] as f32 / 255.0
        } else {
            glow_weight([p[0], p[1], p[2], p[3]])
        }
    };
    let mean = tex.rgba.chunks_exact(4).map(weigh).sum::<f32>() / (tex.rgba.len() / 4) as f32;
    tex.rgba
        .chunks_exact(4)
        .flat_map(|p| {
            // Dim light sources have no bright texels; let their own colour glow a little.
            let w = if mean < 0.004 {
                0.25 * p[3] as f32 / 255.0
            } else {
                weigh(p)
            };
            [
                (p[0] as f32 * w) as u8,
                (p[1] as f32 * w) as u8,
                (p[2] as f32 * w) as u8,
                255,
            ]
        })
        .collect()
}

/// LabPBR companions (`_n`, `_s`) shipped by some resource packs.
fn companion(assets: &Assets, t: TexId, suffix: &str) -> Option<(String, Vec<u8>)> {
    if t == MISSING {
        return None;
    }
    let id = format!("{}{suffix}", assets.tex(t).id);
    let path = crate::assets::asset_path(&id, "textures", "png");
    Some((
        format!("{}{suffix}", base_name(assets, t)),
        assets.read(&path)?,
    ))
}

// ---------------------------------------------------------- scene for Blender

/// Blender is Z-up: game (x, y, z) becomes (x, -z, y).
fn to_blender(p: V3, c: V3) -> V3 {
    [p[0] - c[0], -(p[2] - c[2]), p[1] - c[1]]
}

/// Centre of the footprint, on whole blocks so the grid stays aligned.
fn center(mesh: &Mesh) -> V3 {
    [(mesh.size[0] / 2) as f32, 0.0, (mesh.size[2] / 2) as f32]
}

fn write_scene(
    assets: &Assets,
    mesh: &Mesh,
    eo: &ExportOptions,
    dir: &Path,
    name: &str,
    source: Value,
) -> Result<()> {
    let mut w = SceneWriter::new(dir, eo.weld)?;
    w.add(mesh, &mesh.faces, None)?;
    w.finish(assets, mesh, eo, name, source).map(|_| ())
}

/// A scene folder being written: the faces as they come, then all the rest.
pub struct SceneWriter {
    dir: PathBuf,
    bin: std::io::BufWriter<std::fs::File>,
    at: u64,
    objects: Vec<Value>,
    names: FxHashSet<String>,
    weld: bool,
}

impl SceneWriter {
    pub fn new(dir: &Path, weld: bool) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            bin: std::io::BufWriter::new(std::fs::File::create(dir.join("mesh.bin"))?),
            at: 0,
            objects: Vec::new(),
            names: FxHashSet::default(),
            weld,
        })
    }

    /// Append the faces of one tile as objects, one per group. `mesh` is only
    /// consulted for what the faces refer to.
    pub fn add(&mut self, mesh: &Mesh, faces: &[Face], tile: Option<[i32; 2]>) -> Result<()> {
        use std::io::Write;
        let mut by_group: Vec<Vec<u32>> = vec![Vec::new(); mesh.groups.len()];
        for (i, f) in faces.iter().enumerate() {
            by_group[f.group as usize].push(i as u32);
        }
        let c = center(mesh);
        let weld = self.weld;
        let built: Vec<(Value, Vec<u8>, usize)> = by_group
            .par_iter()
            .enumerate()
            .filter(|(_, l)| !l.is_empty())
            .map(|(g, list)| {
                // Mobs and players get their own origin, at their feet.
                let stand = mesh.stands.iter().find(|s| s.group == g as u32);
                let (mut v, data) = object_data(faces, &mesh.groups[g], list, c, stand.map(|s| s.origin), weld);
                if let Some(s) = stand {
                    v["origin"] = json!(to_blender(s.origin, c));
                    v["kind"] = json!(s.kind);
                }
                (v, data, g)
            })
            .collect();
        for (mut v, data, g) in built {
            let group = &mesh.groups[g];
            let piece = |[x, z]: [i32; 2]| format!("{group} x{x} z{z}");
            // Each tile holds its own piece of every layer.
            let mut name = match tile {
                Some(t) if v.get("origin").is_none() => {
                    v["shelf"] = json!(group);
                    piece(t)
                }
                _ => group.clone(),
            };
            if self.names.contains(&name) {
                name = piece(tile.unwrap_or_default());
                let mut n = 2;
                while self.names.contains(&name) {
                    name = format!("{} {n}", piece(tile.unwrap_or_default()));
                    n += 1;
                }
            }
            self.names.insert(name.clone());
            v["name"] = json!(name);
            v["offset"] = json!(self.at);
            self.at += data.len() as u64;
            self.bin.write_all(&data)?;
            self.objects.push(v);
        }
        Ok(())
    }

    /// Write the textures and the description. Gives the number of objects.
    pub fn finish(mut self, assets: &Assets, mesh: &Mesh, eo: &ExportOptions, name: &str, source: Value) -> Result<usize> {
        std::io::Write::flush(&mut self.bin)?;
        let dir = self.dir.as_path();
        let objects = std::mem::take(&mut self.objects);
        let count = objects.len();
        finish_scene(assets, mesh, eo, dir, name, source, objects)?;
        Ok(count)
    }
}

fn finish_scene(
    assets: &Assets,
    mesh: &Mesh,
    eo: &ExportOptions,
    dir: &Path,
    name: &str,
    source: Value,
    objects: Vec<Value>,
) -> Result<()> {
    let tex_dir = dir.join("textures");
    std::fs::create_dir_all(&tex_dir)?;
    let infos = name_materials(assets, &mesh.materials);
    let mut images: FxHashMap<String, Vec<u8>> = FxHashMap::default();
    let mut mats = Vec::new();
    for (m, i) in mesh.materials.iter().zip(&infos) {
        let t = assets.tex(m.tex);
        let png = |t: TexId| {
            let t = assets.tex(t);
            encode_png(t.w, t.h * t.frames, &t.rgba)
        };
        images.entry(i.color.clone()).or_insert_with(|| png(m.tex));
        if let (Some(o), Some(n)) = (m.overlay, &i.overlay) {
            images.entry(n.clone()).or_insert_with(|| png(o));
        }
        if let Some(g) = &i.glow {
            images
                .entry(g.clone())
                .or_insert_with(|| encode_png(t.w, t.h * t.frames, &glow_image(assets, m.tex)));
        }
        let mut pbr = |s: &str| {
            let (n, data) = companion(assets, m.tex, s)?;
            images.entry(n.clone()).or_insert(data);
            Some(n)
        };
        let (normal, spec) = (pbr("_n"), pbr("_s"));
        mats.push(json!({
            "name": i.name,
            "color": i.color,
            "overlay": i.overlay,
            "glow": i.glow,
            "normal": normal,
            "specular": spec,
            "emit": m.emit,
            "surface": match m.surface {
                Surface::Solid => "solid",
                Surface::Cutout => "cutout",
                Surface::Translucent => "translucent",
                Surface::Water => "water",
            },
            "plant": m.plant,
            "turns": m.turns,
            "frames": t.frames,
            "frame_ticks": t.frame_ticks,
            "look": look_of(&i.color),
        }));
    }
    images
        .par_iter()
        .try_for_each(|(n, d)| std::fs::write(tex_dir.join(format!("{n}.png")), d))?;

    let c = center(mesh);
    let lights: Vec<Value> = mesh
        .lights
        .iter()
        .take(400)
        .map(|l| json!({ "pos": to_blender(l.pos, c), "color": l.color, "level": l.level, "count": l.count }))
        .collect();
    let o = mesh.origin;
    let world = [o[0] as f32 + c[0], -(o[2] as f32 + c[2]), o[1] as f32];
    let local = |p: [f64; 3]| to_blender(std::array::from_fn(|i| (p[i] - o[i] as f64) as f32), c);
    let cameras: Vec<Value> = eo
        .cameras
        .iter()
        .take(64)
        .map(|s| json!({ "pos": local(s.pos), "look": local(s.look), "fov": s.fov.clamp(0.05, 2.6) }))
        .collect();
    let scene = json!({
        "format": 1,
        "name": name,
        "source": source,
        "size": [mesh.size[0], mesh.size[2], mesh.size[1]],
        "world_location": world,
        "use_world_location": eo.world_coords,
        "scale": eo.scale,
        "time": eo.time,
        "water": eo.water,
        "animation": eo.animation,
        "materials": mats,
        "objects": objects,
        "lights": lights,
        "cameras": cameras,
        "look": eo.look,
        "labels": mesh.labels.iter().map(|l| json!({ "text": l.text, "pos": to_blender(l.pos, c) })).collect::<Vec<_>>(),
    });
    std::fs::write(dir.join("scene.json"), serde_json::to_vec_pretty(&scene)?)?;
    Ok(())
}

/// Roughness and metalness by block family, for packs without PBR maps.
fn look_of(tex: &str) -> [f32; 2] {
    let any = |l: &[&str]| l.iter().any(|k| tex.contains(k));
    if any(&["glass", "ice"]) {
        [0.08, 0.0]
    } else if any(&[
        "gold_block",
        "iron_block",
        "copper",
        "netherite_block",
        "chain",
        "iron_bars",
        "anvil",
        "cauldron",
        "hopper",
        "iron_door",
        "iron_trapdoor",
        "lantern",
    ]) && !any(&["ore", "raw_"])
    {
        [0.38, 0.75]
    } else if any(&[
        "diamond_block",
        "emerald_block",
        "lapis_block",
        "amethyst",
        "glazed",
        "quartz",
        "prismarine",
        "obsidian",
    ]) {
        [0.28, 0.0]
    } else if any(&["polished", "concrete", "tiles", "purpur", "smooth_"]) && !any(&["powder"]) {
        [0.55, 0.0]
    } else {
        [0.9, 0.0]
    }
}

/// Arrays for one object: positions, corner→vertex, UVs, tint+sky, material slots.
fn object_data(faces: &[Face], name: &str, list: &[u32], c: V3, origin: Option<V3>, weld: bool) -> (Value, Vec<u8>) {
    // An object with an origin of its own keeps its corners relative to it.
    let c = origin.unwrap_or(c);
    let mut verts: Vec<V3> = Vec::new();
    let mut index: FxHashMap<[i32; 3], u32> = FxHashMap::default();
    let mut corners: Vec<u32> = Vec::with_capacity(list.len() * 4);
    let mut slots: Vec<u32> = Vec::new();
    let mut slot_of: FxHashMap<u32, u16> = FxHashMap::default();
    let mut face_slot: Vec<u16> = Vec::with_capacity(list.len());
    for &i in list {
        let f = &faces[i as usize];
        for p in f.p {
            let next = verts.len() as u32;
            let v = if weld {
                *index
                    .entry(p.map(|v| (v * 2048.0).round() as i32))
                    .or_insert(next)
            } else {
                next
            };
            if v == next {
                verts.push(to_blender(p, c));
            }
            corners.push(v);
        }
        face_slot.push(*slot_of.entry(f.mat).or_insert_with(|| {
            slots.push(f.mat);
            slots.len() as u16 - 1
        }));
    }
    let mut d = Vec::with_capacity(verts.len() * 12 + list.len() * 54);
    d.extend(verts.iter().flatten().flat_map(|v| v.to_le_bytes()));
    d.extend(corners.iter().flat_map(|v| v.to_le_bytes()));
    for &i in list {
        for [u, v] in faces[i as usize].uv {
            d.extend(u.to_le_bytes());
            d.extend((1.0 - v).to_le_bytes());
        }
    }
    for &i in list {
        let f = &faces[i as usize];
        d.extend([f.tint[0], f.tint[1], f.tint[2], if f.sky { 255 } else { 0 }]);
    }
    d.extend(face_slot.iter().flat_map(|v| v.to_le_bytes()));
    let pad = d.len().next_multiple_of(4) - d.len();
    d.extend(std::iter::repeat_n(0u8, pad));
    (
        json!({ "name": name, "verts": verts.len(), "faces": list.len(), "materials": slots }),
        d,
    )
}

// ------------------------------------------------------------ flat face lists

/// Faces with their overlays split off as separate, slightly raised faces, for
/// outputs that cannot layer two textures in one material.
pub fn split_overlays(mesh: &Mesh) -> (Vec<Face>, Vec<Material>) {
    let mut mats: Vec<Material> = mesh
        .materials
        .iter()
        .map(|m| Material {
            overlay: None,
            ..*m
        })
        .collect();
    let over: Vec<Option<u32>> = mesh
        .materials
        .iter()
        .map(|m| {
            let tex = m.overlay?;
            mats.push(Material {
                tex,
                overlay: None,
                surface: Surface::Cutout,
                ..*m
            });
            Some(mats.len() as u32 - 1)
        })
        .collect();
    let mut faces = Vec::with_capacity(mesh.faces.len());
    for f in &mesh.faces {
        let Some(m) = over[f.mat as usize] else {
            faces.push(f.clone());
            continue;
        };
        faces.push(Face {
            tint: [255; 3],
            ..f.clone()
        });
        let n = normal(&f.p);
        let p = f.p.map(|p| std::array::from_fn(|i| p[i] + n[i] * 0.004));
        faces.push(Face {
            p,
            mat: m,
            ..f.clone()
        });
    }
    (faces, mats)
}

fn linear(c: u8) -> f32 {
    let c = c as f32 / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

pub fn glb(assets: &Assets, mesh: &Mesh, eo: &ExportOptions) -> Vec<u8> {
    let (faces, mats) = split_overlays(mesh);
    let infos = name_materials(assets, &mats);
    let mut bin: Vec<u8> = Vec::new();
    let mut views = Vec::new();
    let mut accessors = Vec::new();
    let mut images = Vec::new();
    let mut textures = Vec::new();
    let mut image_ix: FxHashMap<String, usize> = FxHashMap::default();
    let mut view = |bin: &mut Vec<u8>, data: &[u8], target: Option<u32>| {
        bin.resize(bin.len().next_multiple_of(4), 0);
        let mut v = json!({ "buffer": 0, "byteOffset": bin.len(), "byteLength": data.len() });
        if let Some(t) = target {
            v["target"] = json!(t);
        }
        bin.extend_from_slice(data);
        views.push(v);
        views.len() - 1
    };
    let mut materials = Vec::new();
    for (m, i) in mats.iter().zip(&infos) {
        let t = assets.tex(m.tex);
        let mut image = |bin: &mut Vec<u8>, name: &str, px: &dyn Fn() -> Vec<u8>| {
            *image_ix.entry(name.to_string()).or_insert_with(|| {
                let v = view(bin, &encode_png(t.w, t.h, &px()), None);
                images.push(json!({ "name": name, "bufferView": v, "mimeType": "image/png" }));
                textures.push(json!({ "source": images.len() - 1, "sampler": 0 }));
                textures.len() - 1
            })
        };
        let color = image(&mut bin, &i.color, &|| t.frame(0).to_vec());
        let [rough, metal] = look_of(&i.color);
        let mut v = json!({
            "name": i.name,
            "pbrMetallicRoughness": {
                "baseColorTexture": { "index": color },
                "roughnessFactor": rough,
                "metallicFactor": metal,
            },
            "doubleSided": m.surface != Surface::Solid,
        });
        match m.surface {
            Surface::Solid => {}
            Surface::Cutout => {
                v["alphaMode"] = json!("MASK");
                v["alphaCutoff"] = json!(0.5);
            }
            _ => v["alphaMode"] = json!("BLEND"),
        }
        if let Some(g) = &i.glow {
            let sz = (t.w * t.h * 4) as usize;
            let g = image(&mut bin, g, &|| glow_image(assets, m.tex)[..sz].to_vec());
            v["emissiveTexture"] = json!({ "index": g });
            v["emissiveFactor"] = json!([1.0, 1.0, 1.0]);
            v["extensions"] = json!({ "KHR_materials_emissive_strength": { "emissiveStrength": m.emit as f32 / 3.0 } });
        }
        materials.push(v);
    }
    let mut groups: Vec<std::collections::BTreeMap<u32, Vec<u32>>> =
        vec![Default::default(); mesh.groups.len()];
    for (i, f) in faces.iter().enumerate() {
        groups[f.group as usize]
            .entry(f.mat)
            .or_default()
            .push(i as u32);
    }
    let c = center(mesh);
    let (mut meshes, mut nodes) = (Vec::new(), Vec::new());
    for (g, by_mat) in groups.iter().enumerate().filter(|g| !g.1.is_empty()) {
        let mut prims = Vec::new();
        for (m, list) in by_mat {
            let n = list.len();
            let (mut pos, mut nor, mut uv, mut col, mut idx) = (
                Vec::with_capacity(n * 48),
                Vec::with_capacity(n * 48),
                Vec::with_capacity(n * 32),
                Vec::with_capacity(n * 32),
                Vec::with_capacity(n * 24),
            );
            let (mut lo, mut hi) = ([f32::MAX; 3], [f32::MIN; 3]);
            for (k, &i) in list.iter().enumerate() {
                let f = &faces[i as usize];
                let nrm = normal(&f.p);
                let rgb = f.tint.map(|t| (linear(t) * 65535.0).round() as u16);
                for j in 0..4 {
                    for a in 0..3 {
                        let v = (f.p[j][a] - c[a]) * eo.scale;
                        lo[a] = lo[a].min(v);
                        hi[a] = hi[a].max(v);
                        pos.extend(v.to_le_bytes());
                        nor.extend(nrm[a].to_le_bytes());
                        col.extend(rgb[a].to_le_bytes());
                    }
                    col.extend(u16::MAX.to_le_bytes());
                    uv.extend(f.uv[j].iter().flat_map(|v| v.to_le_bytes()));
                }
                for o in [0, 1, 2, 0, 2, 3] {
                    idx.extend((k as u32 * 4 + o).to_le_bytes());
                }
            }
            let mut acc =
                |bin: &mut Vec<u8>, data: &[u8], ty: &str, comp: u32, count: usize, idx: bool| {
                    let v = view(bin, data, Some(if idx { 34963 } else { 34962 }));
                    accessors.push(
                    json!({ "bufferView": v, "componentType": comp, "count": count, "type": ty }),
                );
                    accessors.len() - 1
                };
            let p = acc(&mut bin, &pos, "VEC3", 5126, n * 4, false);
            let no = acc(&mut bin, &nor, "VEC3", 5126, n * 4, false);
            let u = acc(&mut bin, &uv, "VEC2", 5126, n * 4, false);
            let co = acc(&mut bin, &col, "VEC4", 5123, n * 4, false);
            let ix = acc(&mut bin, &idx, "SCALAR", 5125, n * 6, true);
            accessors[p]["min"] = json!(lo);
            accessors[p]["max"] = json!(hi);
            accessors[co]["normalized"] = json!(true);
            prims.push(json!({
                "attributes": { "POSITION": p, "NORMAL": no, "TEXCOORD_0": u, "COLOR_0": co },
                "indices": ix,
                "material": m,
            }));
        }
        meshes.push(json!({ "name": mesh.groups[g], "primitives": prims }));
        nodes.push(json!({ "name": mesh.groups[g], "mesh": meshes.len() - 1 }));
    }
    bin.resize(bin.len().next_multiple_of(4), 0);
    let mut doc = json!({
        "asset": { "version": "2.0", "generator": "Quarry" },
        "scene": 0,
        "scenes": [{ "name": eo.name, "nodes": (0..nodes.len()).collect::<Vec<_>>() }],
        "nodes": nodes,
        "meshes": meshes,
        "materials": materials,
        "images": images,
        "textures": textures,
        // Nearest filtering keeps the pixels crisp.
        "samplers": [{ "magFilter": 9728, "minFilter": 9728, "wrapS": 10497, "wrapT": 10497 }],
        "accessors": accessors,
        "bufferViews": views,
        "buffers": [{ "byteLength": bin.len() }],
    });
    if mats.iter().any(|m| m.emit > 0) {
        doc["extensionsUsed"] = json!(["KHR_materials_emissive_strength"]);
    }
    let mut js = serde_json::to_vec(&doc).unwrap();
    js.resize(js.len().next_multiple_of(4), b' ');
    let total = 12 + 8 + js.len() + 8 + bin.len();
    let mut out = Vec::with_capacity(total);
    out.extend(b"glTF");
    out.extend(2u32.to_le_bytes());
    out.extend((total as u32).to_le_bytes());
    out.extend((js.len() as u32).to_le_bytes());
    out.extend(b"JSON");
    out.extend(js);
    out.extend((bin.len() as u32).to_le_bytes());
    out.extend(b"BIN\0");
    out.extend(bin);
    out
}

// -------------------------------------------------------------------- preview

/// Compact mesh for the browser: a JSON header, a stack of same-sized texture
/// layers, then per-face arrays.
pub fn preview(assets: &Assets, mesh: &Mesh) -> Vec<u8> {
    let (faces, mats) = split_overlays(mesh);
    let mut layer_of: FxHashMap<TexId, u16> = FxHashMap::default();
    let mut layers: Vec<TexId> = Vec::new();
    for m in &mats {
        layer_of.entry(m.tex).or_insert_with(|| {
            layers.push(m.tex);
            layers.len() as u16 - 1
        });
    }
    let size = layers
        .iter()
        .map(|&t| assets.tex(t).w.max(assets.tex(t).h))
        .max()
        .unwrap_or(16);
    let size = size
        .next_power_of_two()
        .clamp(16, if layers.len() > 600 { 32 } else { 64 });
    let mut px = Vec::with_capacity(layers.len() * (size * size * 4) as usize);
    for &t in &layers {
        let t = assets.tex(t);
        for y in 0..size {
            for x in 0..size {
                px.extend(t.sample(
                    (x as f32 + 0.5) / size as f32,
                    (y as f32 + 0.5) / size as f32,
                ));
            }
        }
    }
    // Opaque first, see-through last, so blending works out in one pass each.
    let rank = |f: &Face| match mats[f.mat as usize].surface {
        Surface::Solid | Surface::Cutout => 0u8,
        Surface::Translucent => 1,
        Surface::Water => 2,
    };
    let mut order: Vec<u32> = (0..faces.len() as u32).collect();
    order.sort_by_key(|&i| rank(&faces[i as usize]));
    let solid = order
        .iter()
        .take_while(|&&i| rank(&faces[i as usize]) == 0)
        .count();
    let head = json!({
        "faces": faces.len(),
        "solid": solid,
        "layers": layers.len(),
        "texSize": size,
        "size": mesh.size,
        "origin": mesh.origin,
        "stats": mesh.stats,
        "materials": mesh.materials.len(),
        "objects": mesh.groups,
        "lights": mesh.lights.len(),
    });
    let mut js = serde_json::to_vec(&head).unwrap();
    js.resize(js.len().next_multiple_of(4), b' ');
    let mut out = Vec::with_capacity(js.len() + px.len() + faces.len() * 4 * 28);
    out.extend((js.len() as u32).to_le_bytes());
    out.extend(js);
    out.extend(px);
    // Interleaved corners: position, uv, tint + glow, layer + facing.
    for i in order {
        let f = &faces[i as usize];
        let m = &mats[f.mat as usize];
        let n = normal(&f.p).map(|v| (v * 127.0) as i8 as u8);
        for j in 0..4 {
            out.extend(f.p[j].iter().chain(&f.uv[j]).flat_map(|v| v.to_le_bytes()));
            out.extend([f.tint[0], f.tint[1], f.tint[2], m.emit * 17]);
            let l = layer_of[&m.tex].to_le_bytes();
            out.extend([l[0], l[1], 0, (m.surface == Surface::Water) as u8]);
            out.extend([n[0], n[1], n[2], 0]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_safe_for_folders() {
        assert_eq!(clean_name("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(clean_name("  "), "quarry");
        assert_eq!(clean_name("My Castle (v2)"), "My Castle (v2)");
        assert_eq!(clean_name(".."), "quarry");
    }
}
