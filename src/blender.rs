//! Finding Blender and driving it in the background.

use anyhow::{Context, Result, bail};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

pub const SCRIPT: &str = include_str!("../blender/quarry_blender.py");
const MANIFEST: &str = include_str!("../blender/blender_manifest.toml");

/// Set from the command line; wins over anything found.
pub static OVERRIDE: OnceLock<PathBuf> = OnceLock::new();

#[derive(Clone, Debug)]
pub struct Blender {
    program: PathBuf,
    args: Vec<String>,
}

impl Blender {
    fn command(&self) -> Command {
        let mut c = Command::new(&self.program);
        c.args(&self.args);
        c
    }
    pub fn label(&self) -> String {
        match self.args.is_empty() {
            true => self.program.display().to_string(),
            false => format!("{} {}", self.program.display(), self.args.join(" ")),
        }
    }
}

fn on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

pub fn find() -> Option<Blender> {
    static FOUND: OnceLock<Option<Blender>> = OnceLock::new();
    FOUND.get_or_init(search).clone()
}

fn search() -> Option<Blender> {
    let plain = |p: PathBuf| Blender {
        program: p,
        args: vec![],
    };
    if let Some(p) = OVERRIDE.get() {
        return Some(plain(p.clone()));
    }
    if let Some(p) = on_path(if cfg!(windows) {
        "blender.exe"
    } else {
        "blender"
    }) {
        return Some(plain(p));
    }
    if let Some(f) = on_path("flatpak") {
        // Ask flatpak itself; its folders are not always visible from inside other sandboxes.
        let known = Command::new(&f)
            .args(["info", "org.blender.Blender"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if known {
            return Some(Blender {
                program: f,
                args: vec!["run".into(), "org.blender.Blender".into()],
            });
        }
    }
    let mut cand = vec![
        PathBuf::from("/snap/bin/blender"),
        PathBuf::from("/Applications/Blender.app/Contents/MacOS/Blender"),
        PathBuf::from(home()).join(".steam/steam/steamapps/common/Blender/blender"),
        PathBuf::from(r"C:\Program Files (x86)\Steam\steamapps\common\Blender\blender.exe"),
    ];
    for root in [r"C:\Program Files\Blender Foundation", "/opt"] {
        let mut v: Vec<PathBuf> = std::fs::read_dir(root)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .collect();
        v.sort();
        v.reverse();
        cand.extend(v.into_iter().map(|p| {
            p.join(if cfg!(windows) {
                "blender.exe"
            } else {
                "blender"
            })
        }));
    }
    cand.into_iter().find(|p| p.is_file()).map(plain)
}

fn home() -> String {
    dirs::home_dir()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// Run the import script headless and save a `.blend`.
pub fn build(
    b: &Blender,
    scene: &Path,
    out: &Path,
    progress: &(dyn Fn(&str, f32) + Sync),
) -> Result<()> {
    let script = scene.join("quarry_blender.py");
    std::fs::write(&script, SCRIPT)?;
    let mut child = b
        .command()
        .args([
            "--background",
            "--factory-startup",
            "-noaudio",
            "--python-exit-code",
            "3",
            "--python",
        ])
        .arg(&script)
        .arg("--")
        .arg(scene)
        .arg(out)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {}", b.label()))?;
    let err = child.stderr.take().unwrap();
    let errors = std::thread::spawn(move || {
        BufReader::new(err)
            .lines()
            .map_while(Result::ok)
            .collect::<Vec<_>>()
            .join("\n")
    });
    let mut log = String::new();
    for l in BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
    {
        if let Some(p) = l
            .strip_prefix("QUARRY ")
            .and_then(|p| p.parse::<f32>().ok())
        {
            progress("Building .blend in Blender", p);
        }
        log.push_str(&l);
        log.push('\n');
    }
    let status = child.wait()?;
    log.push_str(&errors.join().unwrap_or_default());
    let _ = std::fs::remove_file(&script);
    if !status.success() || !out.exists() {
        let tail: Vec<&str> = log
            .lines()
            .rev()
            .filter(|l| !l.trim().is_empty())
            .take(6)
            .collect();
        bail!("{}", tail.into_iter().rev().collect::<Vec<_>>().join(" / "));
    }
    Ok(())
}

/// Open a finished file in Blender's normal window.
pub fn open(file: &Path) -> Result<()> {
    let b = find().context("Blender was not found")?;
    detach(b.command().arg(file))
}

pub fn detach(c: &mut Command) -> Result<()> {
    let mut child = c
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// Write the add-on as an installable zip.
pub fn write_addon(path: &Path) -> Result<()> {
    let mut z = zip::ZipWriter::new(std::fs::File::create(path)?);
    let o = zip::write::SimpleFileOptions::default();
    for (n, d) in [("blender_manifest.toml", MANIFEST), ("__init__.py", SCRIPT)] {
        z.start_file(n, o)?;
        z.write_all(d.as_bytes())?;
    }
    z.finish()?;
    Ok(())
}
