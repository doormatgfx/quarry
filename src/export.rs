//! Writing the result: raw scene data for Blender, a `.blend` built by running
//! Blender in the background, and a portable `.glb`.

use crate::assets::{Assets, MISSING, TexId, encode_png};
use crate::blender;
use crate::blocks::Registry;
use crate::mesh::{Face, Material, Mesh, Sink, Stats, Surface, Turns, glow_weight};
use crate::model::{V3, normal};
use crate::weld::{self, Object, put, shares, starts};
use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::thread::JoinHandle;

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

/// Only the scene folder, for a Blender that is already open and listening,
/// written tile by tile as `feed` produces them.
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
pub fn run(
    reg: &Registry,
    eo: &ExportOptions,
    source: Value,
    progress: &(dyn Fn(&str, f32) + Sync),
    feed: &mut dyn FnMut(&mut Sink) -> Result<Mesh>,
) -> Result<Output> {
    if !(eo.blend || eo.glb || eo.raw) {
        bail!("choose at least one output format");
    }
    // Blender may run with another working directory, so paths must be absolute.
    let base = std::path::absolute(eo.out_dir.clone().unwrap_or_else(default_dir))?;
    let folder = fresh_dir(&base, &clean_name(&eo.name));
    std::fs::create_dir_all(&folder).with_context(|| format!("creating {}", folder.display()))?;
    let done = write_all(reg, eo, &folder, source, progress, feed);
    if done.is_err() {
        let _ = std::fs::remove_dir_all(&folder);
    }
    done
}

fn write_all(
    reg: &Registry,
    eo: &ExportOptions,
    folder: &Path,
    source: Value,
    progress: &(dyn Fn(&str, f32) + Sync),
    feed: &mut dyn FnMut(&mut Sink) -> Result<Mesh>,
) -> Result<Output> {
    let t0 = std::time::Instant::now();
    let name = clean_name(&eo.name);
    let raw = folder.join("scene");
    let mut scene = match eo.blend || eo.raw {
        true => Some(SceneWriter::new(&raw, eo.weld)?),
        false => None,
    };
    let blend = folder.join(format!("{name}.blend"));
    let blender = if eo.blend { blender::find() } else { None };
    // It takes a moment to start, and can do that while the scene is on its way.
    let mut early = blender.as_ref().and_then(|b| blender::build(b, &raw, &blend, true).ok());
    let mut all = Vec::new();
    let mut mesh = feed(&mut |mesh, faces, tile| match &mut scene {
        Some(s) if !eo.glb => s.add(mesh, &faces, tile),
        // A GLB is one file with everything in it, so it needs it all at once.
        _ => {
            all.extend(faces);
            Ok(())
        }
    })?;
    if !eo.lights {
        mesh.lights.clear();
    }
    let mut out = Output {
        folder: folder.to_path_buf(),
        files: vec![],
        stats: mesh.stats.clone(),
        materials: mesh.materials.len(),
        objects: 0,
        lights: mesh.lights.len(),
        seconds: 0.0,
        notes: vec![],
    };
    if eo.glb {
        progress("Writing GLB", 0.0);
        mesh.faces = all;
        let p = folder.join(format!("{name}.glb"));
        std::fs::write(&p, glb(&reg.assets, &mesh, eo))?;
        out.files.push(p);
        let mut used = vec![0; mesh.groups.len()];
        mesh.faces.iter().flatten().for_each(|f| used[f.group as usize] = 1);
        out.objects = used.iter().sum();
        if let Some(s) = &mut scene {
            s.add(&mesh, &mesh.faces, None)?;
        }
        mesh.faces = vec![];
    }
    let Some(scene) = scene else {
        out.seconds = t0.elapsed().as_secs_f32();
        return Ok(out);
    };
    progress("Writing scene", 0.0);
    out.objects = scene.finish(&reg.assets, &mesh, eo, &name, source)?;
    drop(mesh);

    let mut keep = eo.raw;
    if eo.blend && let Some(b) = blender {
        let stage = "Building .blend in Blender";
        progress(stage, 0.0);
        let mut built = early.take().map(|e| e.finish(stage, progress));
        if !matches!(&built, Some(Ok(())) | Some(Err(blender::Failed { began: true, .. }))) {
            // Waiting for the scene did not work out, so once more without.
            built = Some(blender::build(&b, &raw, &blend, false)?.finish(stage, progress));
        }
        match built {
            Some(Err(e)) => {
                keep = true;
                out.notes.push(format!("Blender could not build the file: {}. The scene folder was kept so you can import it with the add-on.", e.why));
            }
            _ => out.files.push(blend),
        }
    } else if eo.blend {
        keep = true;
        out.notes.push("Blender was not found, so the scene folder was kept instead. Import it with the Quarry add-on, or set the path with --blender.".into());
    }
    if keep {
        out.files.push(raw);
    } else {
        std::fs::remove_dir_all(raw)?;
    }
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
pub fn to_blender(p: V3, c: V3) -> V3 {
    [p[0] - c[0], -(p[2] - c[2]), p[1] - c[1]]
}

/// Centre of the footprint, on whole blocks so the grid stays aligned.
fn center(mesh: &Mesh) -> V3 {
    [(mesh.size[0] / 2) as f32, 0.0, (mesh.size[2] / 2) as f32]
}

/// A scene folder being written: the faces as they come, then all the rest.
pub struct SceneWriter {
    dir: PathBuf,
    /// Takes the arrays to the disk, while the next tile is already being made.
    queue: Option<SyncSender<Vec<Object>>>,
    porter: Option<JoinHandle<std::io::Result<()>>>,
    at: u64,
    objects: Vec<Value>,
    names: FxHashSet<String>,
    weld: bool,
}

impl SceneWriter {
    pub fn new(dir: &Path, weld: bool) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let mut bin = std::fs::File::create(dir.join("mesh.bin"))?;
        // Nothing waits in between, so there is never more than one tile on its way.
        let (queue, tiles) = sync_channel::<Vec<Object>>(0);
        let porter = std::thread::spawn(move || {
            for o in tiles.into_iter().flatten() {
                bin.write_all(&o.data)?;
            }
            Ok(())
        });
        Ok(Self {
            dir: dir.to_path_buf(),
            queue: Some(queue),
            porter: Some(porter),
            at: 0,
            objects: Vec::new(),
            names: FxHashSet::default(),
            weld,
        })
    }

    /// Append the faces of one tile as objects, one per group. `mesh` is only
    /// consulted for what the faces refer to.
    pub fn add(&mut self, mesh: &Mesh, faces: &[Vec<Face>], tile: Option<[i32; 2]>) -> Result<()> {
        let c = center(mesh);
        // Mobs and players get their own origin, at their feet.
        let stand = |g: u32| mesh.stands.iter().find(|s| s.group == g);
        let objects = weld::objects(faces, self.weld, &|g| stand(g).map_or(c, |s| s.origin));
        for o in &objects {
            let group = &mesh.groups[o.group as usize];
            let mut v = json!({ "verts": o.verts, "faces": o.faces, "materials": o.materials });
            if o.clean {
                v["clean"] = json!(true);
            }
            if let Some(s) = stand(o.group) {
                v["origin"] = json!(to_blender(s.origin, c));
                v["kind"] = json!(s.kind);
            }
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
            self.at += o.data.len() as u64;
            self.objects.push(v);
        }
        if self.queue.as_ref().is_none_or(|q| q.send(objects).is_err()) {
            self.arrive()?;
            bail!("the scene folder can no longer be written to");
        }
        Ok(())
    }

    /// Wait until everything is on the disk.
    fn arrive(&mut self) -> Result<()> {
        self.queue = None;
        match self.porter.take().map(JoinHandle::join) {
            Some(Ok(done)) => done.with_context(|| format!("writing to {}", self.dir.display())),
            Some(Err(_)) => bail!("writing to {} broke off", self.dir.display()),
            None => Ok(()),
        }
    }

    /// Write the textures and the description. Gives the number of objects.
    pub fn finish(mut self, assets: &Assets, mesh: &Mesh, eo: &ExportOptions, name: &str, source: Value) -> Result<usize> {
        self.arrive()?;
        let objects = std::mem::take(&mut self.objects);
        let count = objects.len();
        finish_scene(assets, mesh, eo, &self.dir, name, source, objects)?;
        Ok(count)
    }
}

impl Drop for SceneWriter {
    fn drop(&mut self) {
        let _ = self.arrive();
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
    enum Image {
        Texture(TexId),
        Glow(TexId),
        File(Vec<u8>),
    }
    let mut images: FxHashMap<String, Image> = FxHashMap::default();
    let mut mats = Vec::new();
    for (m, i) in mesh.materials.iter().zip(&infos) {
        let t = assets.tex(m.tex);
        images.entry(i.color.clone()).or_insert(Image::Texture(m.tex));
        if let (Some(o), Some(n)) = (m.overlay, &i.overlay) {
            images.entry(n.clone()).or_insert(Image::Texture(o));
        }
        if let Some(g) = &i.glow {
            images.entry(g.clone()).or_insert(Image::Glow(m.tex));
        }
        let mut pbr = |s: &str| {
            let (n, data) = companion(assets, m.tex, s)?;
            images.entry(n.clone()).or_insert(Image::File(data));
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
    images.into_par_iter().try_for_each(|(name, image)| {
        let png = |t: TexId, rgba: &[u8]| {
            let t = assets.tex(t);
            encode_png(t.w, t.h * t.frames, rgba)
        };
        let data = match image {
            Image::Texture(t) => png(t, &assets.tex(t).rgba),
            Image::Glow(t) => png(t, &glow_image(assets, t)),
            Image::File(data) => data,
        };
        std::fs::write(tex_dir.join(format!("{name}.png")), data)
    })?;

    let c = center(mesh);
    let lights: Vec<Value> = mesh
        .lights
        .iter()
        .map(|l| {
            json!({
                "pos": to_blender(l.pos, c), "color": l.color, "level": l.level,
                "count": l.count, "size": l.size, "lava": l.lava,
            })
        })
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

// ------------------------------------------------------------ flat face lists

/// Faces with their overlays split off as separate, slightly raised faces, for
/// outputs that cannot layer two textures in one material.
fn split_overlays(mesh: &Mesh) -> (Vec<Vec<Face>>, Vec<Material>) {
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
    let split = |portion: &Vec<Face>| {
        let mut faces = Vec::with_capacity(portion.len());
        for f in portion {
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
        faces
    };
    (mesh.faces.par_iter().map(split).collect(), mats)
}

fn linear(c: u8) -> f32 {
    let c = c as f32 / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// The faces of one object that share a material: which ones of each portion.
#[derive(Default)]
struct Batch(Vec<(usize, Vec<u32>)>);

impl Batch {
    fn len(&self) -> usize {
        self.0.iter().map(|(_, l)| l.len()).sum()
    }

    /// The corners that its box reaches between.
    fn reach(&self, faces: &[Vec<Face>], at: &(dyn Fn(V3) -> V3 + Sync)) -> [V3; 2] {
        let wider = |[lo, hi]: [V3; 2], [a, b]: [V3; 2]| {
            [std::array::from_fn(|i| lo[i].min(a[i])), std::array::from_fn(|i| hi[i].max(b[i]))]
        };
        let none = [[f32::MAX; 3], [f32::MIN; 3]];
        let of = |(n, list): &(usize, Vec<u32>)| {
            let corners = list.iter().flat_map(|&i| faces[*n][i as usize].p);
            corners.map(at).fold(none, |r, p| wider(r, [p, p]))
        };
        self.0.par_iter().map(of).reduce(|| none, wider)
    }
}

/// Bytes that a face takes up in a GLB: positions, normals, UVs, colours and
/// the corners of its two triangles.
const GLB_FACE: [usize; 5] = [48, 48, 32, 32, 24];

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
    let mut last = None;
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
    bin.resize(bin.len().next_multiple_of(4), 0);
    let sort = |portion: &Vec<Face>| {
        let mut lists: FxHashMap<(u32, u32), Vec<u32>> = FxHashMap::default();
        for (i, f) in portion.iter().enumerate() {
            lists.entry((f.group, f.mat)).or_default().push(i as u32);
        }
        lists
    };
    let mut batches: BTreeMap<(u32, u32), Batch> = BTreeMap::new();
    for (n, lists) in faces.par_iter().map(sort).collect::<Vec<_>>().into_iter().enumerate() {
        for (key, list) in lists {
            batches.entry(key).or_default().0.push((n, list));
        }
    }
    let c = center(mesh);
    let at = |p: V3| std::array::from_fn(|a| (p[a] - c[a]) * eo.scale);
    let (mut meshes, mut nodes) = (Vec::<Value>::new(), Vec::new());
    // Where everything goes comes first, so that it can all be filled in at once.
    let mut end = bin.len();
    for (&(group, m), batch) in &batches {
        let n = batch.len();
        let [lo, hi] = batch.reach(&faces, &at);
        let mut array = |each: usize, target: u32, ty: &str, comp: u32, count: usize| {
            views.push(json!({ "buffer": 0, "byteOffset": end, "byteLength": n * each, "target": target }));
            end += n * each;
            accessors.push(json!({ "bufferView": views.len() - 1, "componentType": comp, "count": count, "type": ty }));
            accessors.len() - 1
        };
        let [each_p, each_n, each_u, each_c, each_i] = GLB_FACE;
        let p = array(each_p, 34962, "VEC3", 5126, n * 4);
        let no = array(each_n, 34962, "VEC3", 5126, n * 4);
        let u = array(each_u, 34962, "VEC2", 5126, n * 4);
        let co = array(each_c, 34962, "VEC4", 5123, n * 4);
        let ix = array(each_i, 34963, "SCALAR", 5125, n * 6);
        accessors[p]["min"] = json!(lo);
        accessors[p]["max"] = json!(hi);
        accessors[co]["normalized"] = json!(true);
        let prim = json!({
            "attributes": { "POSITION": p, "NORMAL": no, "TEXCOORD_0": u, "COLOR_0": co },
            "indices": ix,
            "material": m,
        });
        let name = &mesh.groups[group as usize];
        match meshes.last_mut().filter(|_| last == Some(group)) {
            Some(m) => m["primitives"].as_array_mut().unwrap().push(prim),
            None => {
                meshes.push(json!({ "name": name, "primitives": [prim] }));
                nodes.push(json!({ "name": name, "mesh": meshes.len() - 1 }));
            }
        }
        last = Some(group);
    }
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
        "buffers": [{ "byteLength": end }],
    });
    if mats.iter().any(|m| m.emit > 0) {
        doc["extensionsUsed"] = json!(["KHR_materials_emissive_strength"]);
    }
    let mut js = serde_json::to_vec(&doc).unwrap();
    js.resize(js.len().next_multiple_of(4), b' ');
    let head = 12 + 8 + js.len() + 8;
    let mut out = vec![0; head + end];
    let sizes = |n: usize| (n as u32).to_le_bytes();
    let start: [&[u8]; 9] = [
        b"glTF",
        &sizes(2),
        &sizes(head + end),
        &sizes(js.len()),
        b"JSON",
        &js,
        &sizes(end),
        b"BIN\0",
        &bin,
    ];
    let start = start.concat();
    let (first, mut rest) = out.split_at_mut(start.len());
    first.copy_from_slice(&start);
    let shade: Vec<[u8; 2]> = (0..=255).map(|t| ((linear(t) * 65535.0).round() as u16).to_le_bytes()).collect();
    let mut jobs = Vec::new();
    for batch in batches.values() {
        let before = starts(batch.0.iter().map(|(_, l)| l.len()));
        let mut arrays = GLB_FACE.map(|each| {
            let (now, later) = std::mem::take(&mut rest).split_at_mut(batch.len() * each);
            rest = later;
            shares(now, &before, each).into_iter()
        });
        for ((n, list), k) in batch.0.iter().zip(before) {
            jobs.push((&faces[*n], list, k, arrays.each_mut().map(|a| a.next().unwrap())));
        }
    }
    jobs.into_par_iter().for_each(|(faces, list, before, [pos, nor, uv, col, idx])| {
        let list = || list.iter().map(|&i| &faces[i as usize]);
        put(pos, list().flat_map(|f| f.p).flat_map(at).map(f32::to_le_bytes));
        put(nor, list().flat_map(|f| [normal(&f.p); 4]).flatten().map(f32::to_le_bytes));
        put(uv, list().flat_map(|f| f.uv).flatten().map(f32::to_le_bytes));
        let rgba = |f: &Face| [shade[f.tint[0] as usize], shade[f.tint[1] as usize], shade[f.tint[2] as usize], [255; 2]];
        put(col, list().flat_map(|f| [rgba(f); 4]).flatten());
        let corners = (before..).flat_map(|k| [0, 1, 2, 0, 2, 3].map(|c| (k as u32 * 4 + c).to_le_bytes()));
        put(idx, corners);
    });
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
    // Opaque first, see-through last, so blending works out in one pass each.
    let ranks: Vec<usize> = mats
        .iter()
        .map(|m| match m.surface {
            Surface::Solid | Surface::Cutout => 0,
            Surface::Translucent => 1,
            Surface::Water => 2,
        })
        .collect();
    let count = |portion: &Vec<Face>| {
        let mut n = [0; 3];
        portion.iter().for_each(|f| n[ranks[f.mat as usize]] += 1);
        n
    };
    let counts: Vec<[usize; 3]> = faces.par_iter().map(count).collect();
    let total: usize = counts.iter().flatten().sum();
    let head = json!({
        "faces": total,
        "solid": counts.iter().map(|c| c[0]).sum::<usize>(),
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
    let layer = (size * size * 4) as usize;
    let mut out = vec![0; 4 + js.len() + layers.len() * layer + total * PREVIEW_FACE];
    let (text, rest) = out.split_at_mut(4 + js.len());
    text[..4].copy_from_slice(&(js.len() as u32).to_le_bytes());
    text[4..].copy_from_slice(&js);
    let (px, rest) = rest.split_at_mut(layers.len() * layer);
    px.par_chunks_exact_mut(layer).zip(&layers).for_each(|(px, &t)| {
        let t = &assets.tex(t);
        let middle = |v: u32| (v as f32 + 0.5) / size as f32;
        put(px, (0..size).flat_map(|y| (0..size).map(move |x| t.sample(middle(x), middle(y)))));
    });
    // A record per face: its corners, their places in the texture, tint + glow,
    // layer and facing. Saying what the corners share only once makes a third less to send.
    let before = starts((0..3).flat_map(|rank| counts.iter().map(move |c| c[rank])));
    shares(rest, &before, PREVIEW_FACE).into_par_iter().enumerate().for_each(|(i, to)| {
        let (rank, portion) = (i / faces.len(), &faces[i % faces.len()]);
        let list = portion.iter().filter(|f| ranks[f.mat as usize] == rank);
        for (to, f) in to.chunks_exact_mut(PREVIEW_FACE).zip(list) {
            let m = &mats[f.mat as usize];
            let n = normal(&f.p).map(|v| (v * 127.0) as i8 as u8);
            let l = layer_of[&m.tex].to_le_bytes();
            let look = [
                [f.tint[0], f.tint[1], f.tint[2], m.emit * 17],
                [l[0], l[1], 0, (m.surface == Surface::Water) as u8],
                [n[0], n[1], n[2], 0],
            ];
            let places = f.p.iter().flatten().chain(f.uv.iter().flatten());
            put(to, places.map(|v| v.to_le_bytes()).chain(look));
        }
    });
    out
}

/// Bytes that a face takes up in the preview.
const PREVIEW_FACE: usize = 4 * (12 + 8 + 3);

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
