//! Quarry: cut pieces out of Minecraft worlds and bring them into Blender.

mod area;
mod assets;
mod biome;
mod blender;
mod blocks;
mod chunk;
mod creatures;
mod entity_models;
mod export;
mod grid;
mod mesh;
mod model;
mod nbt;
mod region;
mod server;
mod session;
mod skins;
mod store;
mod surface;
mod things;
mod weld;
mod world;

use anyhow::{Result, anyhow, bail};
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "quarry",
    version,
    about = "Cut pieces out of Minecraft worlds and bring them into Blender"
)]
struct Cli {
    /// Blender executable, if it is not found by itself
    #[arg(long, global = true)]
    blender: Option<PathBuf>,
    /// Minecraft client jar to take models and textures from
    #[arg(long, global = true)]
    jar: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Open the map in your browser (the default)
    Serve(Serve),
    /// List the worlds found on this computer
    Worlds,
    /// Export without the map
    Export(Box<Export>),
    /// Save the Blender add-on as an installable zip
    Addon {
        #[arg(default_value = "quarry_blender_addon.zip")]
        out: PathBuf,
    },
}

#[derive(Args, Default)]
struct Serve {
    #[arg(long, default_value_t = 7272)]
    port: u16,
    /// Do not open a browser window
    #[arg(long)]
    no_open: bool,
}

#[derive(Args)]
struct Export {
    /// World folder, or the name of a world from `quarry worlds`
    world: String,
    /// One corner, as x,y,z
    #[arg(long, value_parser = corner, allow_hyphen_values = true)]
    from: [i32; 3],
    /// The opposite corner, as x,y,z
    #[arg(long, value_parser = corner, allow_hyphen_values = true)]
    to: [i32; 3],
    #[arg(long, default_value = "minecraft:overworld")]
    dimension: String,
    #[arg(long, default_value = "quarry")]
    name: String,
    /// Folder to create the result in
    #[arg(short, long)]
    out: Option<PathBuf>,
    /// Also write a .glb
    #[arg(long)]
    glb: bool,
    /// Skip the .blend
    #[arg(long)]
    no_blend: bool,
    /// Keep the scene folder for the Blender add-on
    #[arg(long)]
    keep_scene: bool,
    /// Join flat areas into larger faces, at the cost of the random texture turns
    #[arg(long)]
    merge: bool,
    /// Keep every block face on its own instead of joining identical neighbours
    #[arg(long)]
    separate: bool,
    /// Keep every cave, however deep
    #[arg(long)]
    caves: bool,
    /// Layers to leave out: terrain, vegetation, water, lava, glass, lights, builds,
    /// players, creatures, details
    #[arg(long, value_delimiter = ',')]
    without: Vec<String>,
    /// Download players' own skins from Mojang (the only time Quarry goes online)
    #[arg(long)]
    skins: bool,
    /// Blocks to leave out; * is a wildcard
    #[arg(long, value_delimiter = ',')]
    hide: Vec<String>,
    /// How to split objects: layers, blocks, chunks or single
    #[arg(long, default_value = "layers")]
    group: String,
    /// none, turntable or buildup
    #[arg(long, default_value = "none")]
    animation: String,
    /// Time of day, 0 to 24
    #[arg(long, default_value_t = 16.0)]
    time: f32,
    /// A ready-made style: natural, miniature, clay, blueprint, dawn, rain or snow
    #[arg(long, default_value = "natural")]
    look: String,
    /// Resource packs to use on top, lowest first
    #[arg(long)]
    pack: Vec<PathBuf>,
}

fn corner(s: &str) -> Result<[i32; 3], String> {
    let v: Vec<i32> = s
        .split(',')
        .map(|p| {
            p.trim()
                .parse()
                .map_err(|_| format!("'{p}' is not a whole number"))
        })
        .collect::<Result<_, _>>()?;
    v.try_into()
        .map_err(|_| "expected three numbers, like 100,60,-200".into())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Some(b) = cli.blender {
        if !b.is_file() {
            bail!("no Blender at {}", b.display());
        }
        let _ = blender::OVERRIDE.set(b);
    }
    match cli.cmd.unwrap_or(Cmd::Serve(Serve {
        port: 7272,
        no_open: false,
    })) {
        Cmd::Serve(s) => server::serve(s.port, !s.no_open, cli.jar),
        Cmd::Worlds => {
            let all = world::discover();
            if all.is_empty() {
                println!(
                    "No worlds found. Pass a world folder to `quarry export`, or add one in the map."
                );
            }
            for w in all {
                let dims: Vec<&str> = w.dimensions.iter().map(|d| d.label.as_str()).collect();
                println!(
                    "{}  [{}; {}; {}]\n    {}",
                    w.name,
                    w.version,
                    w.source,
                    dims.join(", "),
                    w.path.display()
                );
            }
            Ok(())
        }
        Cmd::Addon { out } => {
            blender::write_addon(&out)?;
            println!(
                "Wrote {}. Drag it into a Blender window to install it.",
                out.display()
            );
            Ok(())
        }
        Cmd::Export(e) => export_cli(*e, cli.jar),
    }
}

fn export_cli(e: Export, jar: Option<PathBuf>) -> Result<()> {
    let path = PathBuf::from(&e.world);
    let in_zip = path.ancestors().any(|p| p.is_file());
    let info = if path.exists() || in_zip {
        world::open(&path)?
    } else {
        world::discover()
            .into_iter()
            .find(|w| w.name == e.world || w.id == e.world)
            .ok_or_else(|| anyhow!("no world called '{}'; see `quarry worlds`", e.world))?
    };
    let mut packs: Vec<PathBuf> = world::packs(&info.path)
        .into_iter()
        .filter(|p| p.enabled)
        .map(|p| p.path)
        .collect();
    packs.extend(e.pack);
    let s = session::Session::open(info, jar, packs)?;
    for n in &s.notes {
        eprintln!("note: {n}");
    }
    let group = serde_json::from_value(serde_json::json!(e.group))
        .map_err(|_| anyhow!("--group must be layers, blocks, chunks or single"))?;
    let mo = mesh::MeshOptions {
        hide_caves: !e.caves,
        merge: e.merge,
        join: !e.separate,
        group,
        skip_layers: e.without,
        skip_blocks: e.hide,
        player_skins: e.skins,
        ..Default::default()
    };
    let eo = export::ExportOptions {
        name: e.name,
        out_dir: e.out,
        blend: !e.no_blend,
        glb: e.glb,
        raw: e.keep_scene,
        time: e.time,
        animation: e.animation,
        look: e.look,
        ..Default::default()
    };
    let sel = mesh::Selection {
        min: e.from,
        max: e.to,
        polygon: None,
    };
    let last = parking_lot::Mutex::new(String::new());
    let out = s.export(&e.dimension, &sel, &mo, &eo, &|stage, _| {
        let mut l = last.lock();
        if *l != stage {
            eprintln!("{stage}…");
            *l = stage.to_string();
        }
    })?;
    println!(
        "{} blocks, {} faces, {} materials, {} objects in {:.1}s",
        out.stats.blocks, out.stats.faces, out.materials, out.objects, out.seconds
    );
    if out.stats.players + out.stats.creatures + out.stats.details > 0 {
        println!(
            "{} players, {} creatures, {} details",
            out.stats.players, out.stats.creatures, out.stats.details
        );
    }
    for (n, c) in out.stats.undrawn.iter().take(10) {
        println!("  no model yet: {n} ×{c}");
    }
    for (n, c) in out.stats.unsupported.iter().take(10) {
        println!("  not drawn: {n} ×{c}");
    }
    for n in &out.notes {
        println!("  {n}");
    }
    for f in &out.files {
        println!("{}", f.display());
    }
    Ok(())
}
