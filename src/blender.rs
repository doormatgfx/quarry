//! Finding Blender and driving it in the background.

use anyhow::{Context, Result, anyhow};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::thread::JoinHandle;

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

/// Run the import script headless to save a `.blend`. With `early` this can be
/// called before the scene is there: Blender starts up, and then waits until
/// `finish` tells it to go ahead.
pub fn build(b: &Blender, scene: &Path, out: &Path, early: bool) -> Result<Job> {
    let mut c = b.command();
    c.args(["--background", "--factory-startup", "-noaudio"]);
    let mut args = vec![scene.as_os_str(), out.as_os_str()];
    if early {
        args.push("--early".as_ref());
        c.stdin(Stdio::piped());
    }
    Job::start(c, scene.join("quarry_blender.py"), &args, out)
}

/// What to make of a finished `.blend` without opening Blender's window.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct RenderOptions {
    /// The whole animation as a film instead of one picture.
    pub video: bool,
    /// `eevee` is quick, `cycles` traces every ray.
    pub engine: String,
    /// Picture height in pixels; the width follows at 16:9.
    pub height: u32,
    /// The camera to look through, by its name in the file.
    pub camera: Option<String>,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            video: false,
            engine: "eevee".into(),
            height: 1080,
            camera: None,
        }
    }
}

/// Render a picture or a film of a `.blend` Quarry made.
pub fn render(
    b: &Blender,
    blend: &Path,
    out: &Path,
    opts: &RenderOptions,
    progress: &(dyn Fn(&str, f32) + Sync),
) -> Result<()> {
    let script = blend.with_file_name(".quarry_render.py");
    let mut c = b.command();
    c.args(["--background", "--factory-startup", "-noaudio"]).arg(blend);
    let o = serde_json::to_string(opts)?;
    let stage = if opts.video { "Rendering the film" } else { "Rendering the picture" };
    let job = Job::start(c, script, &["--render".as_ref(), out.as_os_str(), o.as_ref()], out)?;
    job.finish(stage, progress).map_err(|e| anyhow!(e.why))
}

/// Blender busy with the script, or waiting to begin.
pub struct Job {
    child: Option<Child>,
    script: PathBuf,
    out: PathBuf,
    errors: Option<JoinHandle<String>>,
}

pub struct Failed {
    pub why: String,
    /// Whether it ever got to work.
    pub began: bool,
}

impl Job {
    fn start(mut c: Command, script: PathBuf, args: &[&std::ffi::OsStr], out: &Path) -> Result<Self> {
        std::fs::write(&script, SCRIPT)?;
        let label = format!("{:?}", c.get_program());
        let mut child = c
            .args(["--python-exit-code", "3", "--python"])
            .arg(&script)
            .arg("--")
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("starting {label}"))?;
        let err = child.stderr.take().unwrap();
        let errors = std::thread::spawn(move || {
            BufReader::new(err)
                .lines()
                .map_while(Result::ok)
                .collect::<Vec<_>>()
                .join("\n")
        });
        Ok(Self { child: Some(child), script, out: out.to_path_buf(), errors: Some(errors) })
    }

    /// See it through to the end.
    pub fn finish(mut self, stage: &str, progress: &(dyn Fn(&str, f32) + Sync)) -> Result<(), Failed> {
        let mut child = self.child.take().unwrap();
        if let Some(mut waiting) = child.stdin.take() {
            // If it is gone already, that shows soon enough.
            let _ = waiting.write_all(b"go\n");
        }
        let (mut log, mut began) = (String::new(), false);
        for l in BufReader::new(child.stdout.take().unwrap())
            .lines()
            .map_while(Result::ok)
        {
            if let Some(p) = l
                .strip_prefix("QUARRY ")
                .and_then(|p| p.parse::<f32>().ok())
            {
                began = true;
                progress(stage, p);
            }
            log.push_str(&l);
            log.push('\n');
        }
        let status = child.wait();
        log.push_str(&self.errors.take().and_then(|e| e.join().ok()).unwrap_or_default());
        if status.is_ok_and(|s| s.success()) && self.out.exists() {
            return Ok(());
        }
        let tail: Vec<&str> = log
            .lines()
            .rev()
            .filter(|l| !l.trim().is_empty())
            .take(6)
            .collect();
        let why = tail.into_iter().rev().collect::<Vec<_>>().join(" / ");
        Err(Failed { why, began })
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.script);
        if let Some(mut child) = self.child.take() {
            // It hears that there will be no scene, and leaves.
            child.stdin = None;
            std::thread::spawn(move || child.wait());
        }
    }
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
