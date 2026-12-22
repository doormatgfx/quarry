//! The local web app: map tiles, selection helpers, previews and export jobs.
//! Listens on this computer only.

use crate::export::{self, ExportOptions, Output};
use crate::mesh::{MeshOptions, Selection};
use crate::session::Session;
use crate::surface::{SKY, Style};
use crate::{blender, world};
use anyhow::{Context, Result, anyhow, bail};
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use parking_lot::{Mutex, RwLock};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

struct Job {
    stage: String,
    progress: f32,
    result: Option<Result<Done, String>>,
}

/// What a finished job left behind.
#[derive(Clone)]
struct Done {
    /// What the page is told.
    report: Value,
    folder: PathBuf,
    files: Vec<PathBuf>,
}

impl From<Output> for Done {
    fn from(o: Output) -> Self {
        Self {
            report: serde_json::to_value(&o).unwrap_or_default(),
            folder: o.folder,
            files: o.files,
        }
    }
}

struct App {
    jar: Option<PathBuf>,
    sessions: RwLock<HashMap<String, Arc<Session>>>,
    jobs: Mutex<Vec<Arc<Mutex<Job>>>>,
    /// One export at a time; each already uses every core.
    exporting: Mutex<()>,
    /// Keeps heavy map work from starving quick requests.
    heavy: tokio::sync::Semaphore,
    link: Mutex<Link>,
}

/// The live link: a Blender with the add-on asks here for the newest scene.
struct Link {
    /// When the add-on last asked.
    heard: Option<std::time::Instant>,
    /// What it has open, as it tells us.
    file: String,
    rev: u64,
    folder: Option<PathBuf>,
}

fn link_dir() -> PathBuf {
    dirs::cache_dir().unwrap_or_else(std::env::temp_dir).join("quarry").join("link")
}

type Shared = State<Arc<App>>;

struct Fail(anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for Fail {
    fn from(e: E) -> Self {
        Self(e.into())
    }
}
impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("{:#}", self.0) })),
        )
            .into_response()
    }
}
type Reply<T> = Result<T, Fail>;

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| anyhow!("something went wrong while working on that"))?
}

pub fn serve(port: u16, open: bool, jar: Option<PathBuf>) -> Result<()> {
    let app = Arc::new(App {
        jar,
        sessions: Default::default(),
        jobs: Default::default(),
        exporting: Mutex::new(()),
        heavy: tokio::sync::Semaphore::new(6),
        link: Mutex::new(Link {
            heard: None,
            file: String::new(),
            // Never a number an add-on still remembers from an earlier run.
            rev: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_secs()),
            folder: None,
        }),
    });
    let _ = std::fs::remove_dir_all(link_dir());
    let routes = Router::new()
        .route(
            "/",
            get(|| {
                file(
                    "text/html; charset=utf-8",
                    include_str!("../web/index.html"),
                )
            }),
        )
        .route(
            "/app.js",
            get(|| file("text/javascript", include_str!("../web/app.js"))),
        )
        .route(
            "/map.js",
            get(|| file("text/javascript", include_str!("../web/map.js"))),
        )
        .route(
            "/viewer.js",
            get(|| file("text/javascript", include_str!("../web/viewer.js"))),
        )
        .route(
            "/style.css",
            get(|| file("text/css", include_str!("../web/style.css"))),
        )
        .route("/fonts/{name}", get(font))
        .route("/looks/{name}", get(look))
        .route("/api/worlds", get(worlds))
        .route("/api/open", post(open_world))
        .route("/api/addon.zip", get(addon))
        .route("/api/icon/{id}", get(icon))
        .route("/api/w/{id}/{dim}/regions", get(regions))
        .route(
            "/api/w/{id}/{dim}/tile/{style}/{ceil}/{lod}/{x}/{z}",
            get(tile),
        )
        .route("/api/w/{id}/{dim}/detail/{ceil}/{x}/{z}", get(detail))
        .route("/api/w/{id}/{dim}/probe", get(probe))
        .route("/api/w/{id}/{dim}/structures", get(structures))
        .route("/api/w/{id}/{dim}/places", get(places))
        .route("/api/w/{id}/{dim}/spots", get(spots))
        .route("/api/w/{id}/{dim}/profile", get(profile))
        .route("/api/w/{id}/{dim}/preview", post(preview))
        .route("/api/w/{id}/{dim}/export", post(start_export))
        .route("/api/job/{n}", get(job))
        .route("/api/job/{n}/open/{what}", post(open_result))
        .route("/api/job/{n}/render", post(start_render))
        .route("/api/link", get(link_state))
        .route("/api/link/poll", get(link_poll))
        .route("/api/w/{id}/{dim}/send", post(start_send))
        .route("/api/job/{n}/file", get(job_file))
        .layer(middleware::from_fn(guard))
        .with_state(app);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(async move {
        let mut listener = None;
        for p in port..port.saturating_add(10) {
            if let Ok(l) = tokio::net::TcpListener::bind(("127.0.0.1", p)).await {
                listener = Some(l);
                break;
            }
        }
        let listener =
            listener.with_context(|| format!("ports {port} to {} are all in use", port + 9))?;
        let url = format!("http://localhost:{}", listener.local_addr()?.port());
        println!("Quarry is running at {url}\nPress Ctrl+C to stop.");
        if open {
            let opener = if cfg!(target_os = "macos") {
                "open"
            } else if cfg!(windows) {
                "explorer"
            } else {
                "xdg-open"
            };
            let _ = blender::detach(std::process::Command::new(opener).arg(&url));
        }
        axum::serve(listener, routes)
            .with_graceful_shutdown(async {
                let _ = tokio::signal::ctrl_c().await;
                // Open browser connections would otherwise keep us waiting.
                std::process::exit(0);
            })
            .await?;
        Ok(())
    })
}

/// Other websites must not be able to talk to this server through the browser.
fn is_local(h: &HeaderMap) -> bool {
    let local = |h: &str| {
        let host = h.rsplit_once(':').map_or(h, |p| p.0);
        matches!(host, "localhost" | "127.0.0.1")
    };
    let get = |n: header::HeaderName| h.get(n).and_then(|v| v.to_str().ok());
    let origin = get(header::ORIGIN).is_none_or(|o| o.strip_prefix("http://").is_some_and(local));
    get(header::HOST).is_some_and(local) && origin
}

async fn guard(req: Request, next: Next) -> Response {
    if !is_local(req.headers()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(req).await
}

async fn file(kind: &'static str, body: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, kind),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response()
}

async fn font(Path(name): Path<String>) -> Response {
    let body: &'static [u8] = match name.as_str() {
        "RedHatText-Regular.otf" => include_bytes!("../web/fonts/RedHatText-Regular.otf"),
        "RedHatText-Medium.otf" => include_bytes!("../web/fonts/RedHatText-Medium.otf"),
        "RedHatText-SemiBold.otf" => include_bytes!("../web/fonts/RedHatText-SemiBold.otf"),
        "RedHatDisplay-SemiBold.otf" => include_bytes!("../web/fonts/RedHatDisplay-SemiBold.otf"),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    asset("font/otf", body)
}

/// One small scene in each of the looks.
async fn look(Path(name): Path<String>) -> Response {
    let body: &'static [u8] = match name.as_str() {
        "natural.jpg" => include_bytes!("../web/looks/natural.jpg"),
        "miniature.jpg" => include_bytes!("../web/looks/miniature.jpg"),
        "clay.jpg" => include_bytes!("../web/looks/clay.jpg"),
        "blueprint.jpg" => include_bytes!("../web/looks/blueprint.jpg"),
        "dawn.jpg" => include_bytes!("../web/looks/dawn.jpg"),
        "rain.jpg" => include_bytes!("../web/looks/rain.jpg"),
        "snow.jpg" => include_bytes!("../web/looks/snow.jpg"),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    asset("image/jpeg", body)
}

fn asset(kind: &'static str, body: &'static [u8]) -> Response {
    (
        [
            (header::CONTENT_TYPE, kind),
            (header::CACHE_CONTROL, "max-age=86400"),
        ],
        body,
    )
        .into_response()
}

fn png(data: Vec<u8>) -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        data,
    )
        .into_response()
}

async fn worlds() -> Reply<Json<Value>> {
    let list = blocking(|| Ok(world::discover())).await?;
    Ok(Json(
        json!({ "worlds": list, "blender": blocking(|| Ok(blender::find().map(|b| b.label()))).await? }),
    ))
}

#[derive(Deserialize)]
struct OpenBody {
    path: PathBuf,
    /// Names of resource packs to use; the game's own choice when absent.
    packs: Option<Vec<String>>,
}

async fn open_world(State(app): Shared, Json(b): Json<OpenBody>) -> Reply<Json<Value>> {
    let s = blocking(move || {
        let info = world::open(&b.path)?;
        let packs: Vec<PathBuf> = world::packs(&info.path)
            .into_iter()
            .filter(|p| b.packs.as_ref().map_or(p.enabled, |l| l.contains(&p.name)))
            .map(|p| p.path)
            .collect();
        if let Some(s) = app.sessions.read().get(&info.id)
            && s.active_packs == packs
            && s.info.last_played == info.last_played
        {
            return Ok(s.clone());
        }
        let s = Arc::new(Session::open(info, app.jar.clone(), packs)?);
        app.sessions.write().insert(s.info.id.clone(), s.clone());
        world::remember(&s.info);
        Ok(s)
    })
    .await?;
    let packs: Vec<Value> = s
        .packs
        .iter()
        .map(|p| json!({ "name": p.name, "enabled": s.active_packs.contains(&p.path) }))
        .collect();
    Ok(Json(json!({
        "info": s.info,
        "players": s.players,
        "packs": packs,
        "jar": s.jar_version,
        "mods": s.reg.assets.paths.len() - 1 - s.active_packs.len(),
        "notes": s.notes,
        "outDir": export::default_dir(),
    })))
}

impl App {
    fn session(&self, id: &str, dim: usize) -> Result<Arc<Session>> {
        let s = self
            .sessions
            .read()
            .get(id)
            .cloned()
            .context("that world is not open any more; reload the page")?;
        if dim >= s.info.dimensions.len() {
            bail!("no such dimension");
        }
        Ok(s)
    }
}

async fn addon() -> Reply<Response> {
    let data = blocking(|| {
        let p = std::env::temp_dir().join(format!("quarry-addon-{}.zip", std::process::id()));
        blender::write_addon(&p)?;
        let d = std::fs::read(&p)?;
        let _ = std::fs::remove_file(&p);
        Ok(d)
    })
    .await?;
    let h = [
        (header::CONTENT_TYPE, "application/zip"),
        (
            header::CONTENT_DISPOSITION,
            "attachment; filename=\"quarry_blender_addon.zip\"",
        ),
    ];
    Ok((h, data).into_response())
}

async fn icon(Path(id): Path<String>) -> Reply<Response> {
    let data = blocking(move || {
        let w = world::discover()
            .into_iter()
            .find(|w| w.id == id)
            .context("unknown world")?;
        let (dir, name) = world::icon(&w.store).context("this world has no icon")?;
        Ok(dir.read(name)?.context("this world has no icon")?.to_vec())
    })
    .await?;
    Ok(png(data))
}

async fn regions(State(app): Shared, Path((id, dim)): Path<(String, usize)>) -> Reply<Json<Value>> {
    let s = app.session(&id, dim)?;
    Ok(Json(json!(blocking(move || Ok(s.regions(dim))).await?)))
}

fn ceiling(s: &str) -> Result<i32> {
    if s == "sky" {
        Ok(SKY)
    } else {
        s.parse().context("bad height")
    }
}

type TilePath = (String, usize, String, String, u32, i32, i32);

async fn tile(
    State(app): Shared,
    Path((id, dim, style, ceil, lod, x, z)): Path<TilePath>,
) -> Reply<Response> {
    let s = app.session(&id, dim)?;
    let style = match style.as_str() {
        "height" => Style::Height,
        "biome" => Style::Biome,
        "activity" => Style::Activity,
        _ => Style::Surface,
    };
    let ceil = ceiling(&ceil)?;
    if lod > 5 || x.abs() > 100_000 || z.abs() > 100_000 {
        bail_reply("tile out of range")?;
    }
    let _turn = app.heavy.acquire().await?;
    let (t, partial) = blocking(move || Ok(s.tile(dim, lod, x, z, ceil, style))).await?;
    let mut r = t.map_or_else(|| StatusCode::NO_CONTENT.into_response(), png);
    if partial {
        r.headers_mut()
            .insert("x-partial", header::HeaderValue::from_static("1"));
    }
    Ok(r)
}

fn bail_reply(m: &str) -> Reply<()> {
    Err(Fail(anyhow!("{m}")))
}

async fn detail(
    State(app): Shared,
    Path((id, dim, ceil, x, z)): Path<(String, usize, String, i32, i32)>,
) -> Reply<Response> {
    let s = app.session(&id, dim)?;
    let ceil = ceiling(&ceil)?;
    if x.abs() > 1_000_000 || z.abs() > 1_000_000 {
        bail_reply("tile out of range")?;
    }
    let _turn = app.heavy.acquire().await?;
    Ok(png(blocking(move || Ok(s.detail(dim, x, z, ceil))).await?))
}

#[derive(Deserialize)]
struct At {
    x: i32,
    z: i32,
    ceil: String,
}

async fn probe(
    State(app): Shared,
    Path((id, dim)): Path<(String, usize)>,
    Query(q): Query<At>,
) -> Reply<Json<Value>> {
    let s = app.session(&id, dim)?;
    let ceil = ceiling(&q.ceil)?;
    let hit = blocking(move || Ok(s.probe(dim, q.x, q.z, ceil))).await?;
    Ok(Json(match hit {
        Some((y, block, biome)) => json!({ "y": y, "block": block, "biome": biome }),
        None => Value::Null,
    }))
}

async fn structures(
    State(app): Shared,
    Path((id, dim)): Path<(String, usize)>,
) -> Reply<Json<Value>> {
    let s = app.session(&id, dim)?;
    s.scan(dim);
    let (list, [scanned, total]) = s.structures(dim);
    Ok(Json(
        json!({ "list": list, "scanned": scanned, "total": total }),
    ))
}

/// Where players spent their time. Asking starts the reading of the whole dimension.
async fn places(State(app): Shared, Path((id, dim)): Path<(String, usize)>) -> Reply<Json<Value>> {
    let s = app.session(&id, dim)?;
    s.scan_activity(dim);
    let (list, [scanned, total]) = blocking(move || Ok(s.places(dim))).await?;
    Ok(Json(
        json!({ "list": list, "scanned": scanned, "total": total, "range": crate::surface::HEAT_RANGE }),
    ))
}

async fn spots(State(app): Shared, Path((id, dim)): Path<(String, usize)>) -> Reply<Json<Value>> {
    let s = app.session(&id, dim)?;
    s.scan_activity(dim);
    let (found, [scanned, total]) = blocking(move || Ok(s.spots(dim))).await?;
    let (list, home) = found.as_deref().map_or((&[][..], None), |f| (&f.0[..], Some(f.1)));
    Ok(Json(json!({ "list": list, "home": home, "scanned": scanned, "total": total })))
}

#[derive(Deserialize)]
struct Rect {
    x0: i32,
    z0: i32,
    x1: i32,
    z1: i32,
    ceil: String,
    #[serde(default)]
    chests: bool,
}

async fn profile(
    State(app): Shared,
    Path((id, dim)): Path<(String, usize)>,
    Query(r): Query<Rect>,
) -> Reply<Response> {
    let s = app.session(&id, dim)?;
    let ceil = ceiling(&r.ceil)?;
    let _turn = app.heavy.acquire().await?;
    let p = blocking(move || s.profile(dim, [r.x0, r.z0, r.x1, r.z1], ceil, r.chests)).await?;
    let mut h = HeaderMap::new();
    h.insert(header::CONTENT_TYPE, "image/png".parse()?);
    h.insert(
        "x-range",
        json!([p.lo, p.hi, p.fit[0], p.fit[1], p.buried])
            .to_string()
            .parse()?,
    );
    Ok((h, p.png).into_response())
}

#[derive(Deserialize)]
struct Ask {
    selection: Selection,
    #[serde(default)]
    mesh: MeshOptions,
    #[serde(default)]
    export: ExportOptions,
}

async fn preview(
    State(app): Shared,
    Path((id, dim)): Path<(String, usize)>,
    Json(mut a): Json<Ask>,
) -> Reply<Response> {
    let s = app.session(&id, dim)?;
    let _turn = app.heavy.acquire().await?;
    let data = blocking(move || {
        // The preview holds everything in memory at once, here and in the browser.
        let (w, d) = (
            (a.selection.max[0] - a.selection.min[0] + 1) as i64,
            (a.selection.max[2] - a.selection.min[2] + 1) as i64,
        );
        if w * d > 1_600_000 {
            bail!("{w} × {d} blocks is too much for a browser preview. The export itself will still work.");
        }
        a.mesh.merge = true; // fewer triangles
        let m = s.mesh(dim, &a.selection, &a.mesh, &|_, _| {})?;
        if m.stats.faces > 6_000_000 {
            bail!(
                "{:.1} million faces is too much for a browser preview. The export itself will still work.",
                m.stats.faces as f32 / 1e6
            );
        }
        Ok(export::preview(&s.reg.assets, &m))
    })
    .await?;
    Ok((
        [(header::CONTENT_TYPE, "application/octet-stream")],
        Body::from(Bytes::from(data)),
    )
        .into_response())
}

async fn start_export(
    State(app): Shared,
    Path((id, dim)): Path<(String, usize)>,
    Json(a): Json<Ask>,
) -> Reply<Json<Value>> {
    let s = app.session(&id, dim)?;
    let job = Arc::new(Mutex::new(Job {
        stage: "Waiting".into(),
        progress: 0.0,
        result: None,
    }));
    let n = {
        let mut j = app.jobs.lock();
        j.push(job.clone());
        j.len() - 1
    };
    std::thread::spawn(move || {
        let _one = app.exporting.lock();
        let work = std::panic::AssertUnwindSafe(|| {
            let dim = s.info.dimensions[dim].id.clone();
            s.export(&dim, &a.selection, &a.mesh, &a.export, &|stage, p| {
                let mut j = job.lock();
                if j.stage != stage {
                    j.stage = stage.to_string();
                }
                j.progress = p;
            })
        });
        let r = std::panic::catch_unwind(work)
            .unwrap_or_else(|_| Err(anyhow!("the export crashed; see the terminal")));
        job.lock().result = Some(r.map(Done::from).map_err(|e| format!("{e:#}")));
    });
    Ok(Json(json!({ "job": n })))
}

/// Whether a Blender is listening, for the page.
async fn link_state(State(app): Shared) -> Json<Value> {
    let l = app.link.lock();
    let on = l.heard.is_some_and(|t| t.elapsed().as_secs_f32() < 4.0);
    Json(json!({ "connected": on, "file": l.file, "rev": l.rev }))
}

#[derive(Deserialize)]
struct Poll {
    #[serde(default)]
    file: String,
}

/// The add-on asks this about once a second.
async fn link_poll(State(app): Shared, Query(q): Query<Poll>) -> Json<Value> {
    let mut l = app.link.lock();
    l.heard = Some(std::time::Instant::now());
    l.file = q.file.chars().take(200).collect();
    Json(json!({ "rev": l.rev, "folder": l.folder }))
}

/// Build the selection and hand it to the listening Blender.
async fn start_send(
    State(app): Shared,
    Path((id, dim)): Path<(String, usize)>,
    Json(a): Json<Ask>,
) -> Reply<Json<Value>> {
    let s = app.session(&id, dim)?;
    if !app.link.lock().heard.is_some_and(|t| t.elapsed().as_secs_f32() < 4.0) {
        return Err(Fail(anyhow!("No Blender is listening. In Blender, open the Quarry tab in the sidebar and press Connect.")));
    }
    let job = Arc::new(Mutex::new(Job {
        stage: "Waiting".into(),
        progress: 0.0,
        result: None,
    }));
    let n = {
        let mut j = app.jobs.lock();
        j.push(job.clone());
        j.len() - 1
    };
    std::thread::spawn(move || {
        let _one = app.exporting.lock();
        let rev = app.link.lock().rev + 1;
        let dir = link_dir().join(rev.to_string());
        let work = std::panic::AssertUnwindSafe(|| {
            s.send(dim, &a.selection, &a.mesh, &a.export, &dir, &|stage, p| {
                let mut j = job.lock();
                if j.stage != stage {
                    j.stage = stage.to_string();
                }
                j.progress = p;
            })
        });
        let r = std::panic::catch_unwind(work).unwrap_or_else(|_| Err(anyhow!("building the scene crashed; see the terminal")));
        if r.is_ok() {
            let mut l = app.link.lock();
            // Blender may still be reading the one before; anything older can go.
            let _ = std::fs::remove_dir_all(link_dir().join((rev - 2).to_string()));
            l.rev = rev;
            l.folder = Some(dir.clone());
        }
        job.lock().result = Some(
            r.map(|stats| Done {
                report: json!({ "sent": true, "stats": stats }),
                folder: dir.clone(),
                files: vec![],
            })
            .map_err(|e| format!("{e:#}")),
        );
    });
    Ok(Json(json!({ "job": n })))
}

/// Render the `.blend` of a finished export in the background.
async fn start_render(
    State(app): Shared,
    Path(n): Path<usize>,
    Json(opts): Json<blender::RenderOptions>,
) -> Reply<Json<Value>> {
    let done = match &find_job(&app, n)?.lock().result {
        Some(Ok(d)) => d.clone(),
        _ => return Err(Fail(anyhow!("that export has not finished"))),
    };
    let blend = done
        .files
        .iter()
        .find(|f| f.extension().is_some_and(|e| e == "blend"))
        .cloned()
        .context("Rendering needs the Blender file; tick it under Output and export again")?;
    let b = blender::find().context("Blender was not found")?;
    let ext = if opts.video { "mp4" } else { "png" };
    let stem = blend.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let out = (1..)
        .map(|i| done.folder.join(format!("{stem} render {i}.{ext}")))
        .find(|p| !p.exists())
        .unwrap();
    let job = Arc::new(Mutex::new(Job {
        stage: "Waiting".into(),
        progress: 0.0,
        result: None,
    }));
    let id = {
        let mut j = app.jobs.lock();
        j.push(job.clone());
        j.len() - 1
    };
    std::thread::spawn(move || {
        let _one = app.exporting.lock();
        let t0 = std::time::Instant::now();
        let r = blender::render(&b, &blend, &out, &opts, &|stage, p| {
            let mut j = job.lock();
            if j.stage != stage {
                j.stage = stage.to_string();
            }
            j.progress = p;
        });
        job.lock().result = Some(
            r.map(|()| Done {
                report: json!({ "file": out, "video": opts.video, "seconds": t0.elapsed().as_secs_f32() }),
                folder: done.folder.clone(),
                files: vec![out.clone()],
            })
            .map_err(|e| format!("{e:#}")),
        );
    });
    Ok(Json(json!({ "job": id })))
}

/// The picture or film a render job made, for showing in the page.
async fn job_file(State(app): Shared, Path(n): Path<usize>, headers: HeaderMap) -> Reply<Response> {
    let file = match &find_job(&app, n)?.lock().result {
        Some(Ok(d)) => d.files.first().cloned(),
        _ => None,
    };
    let file = file.context("nothing to show yet")?;
    let kind = match file.extension().and_then(|e| e.to_str()) {
        Some("png") => "image/png",
        Some("mp4") => "video/mp4",
        _ => return Err(Fail(anyhow!("that job made no picture"))),
    };
    let data = blocking(move || Ok(std::fs::read(&file)?)).await?;
    let total = data.len();
    // Players ask for films in pieces so they can jump around in them.
    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("bytes="))
        .and_then(|v| v.split_once('-'))
        .and_then(|(a, b)| {
            let a: usize = a.parse().ok()?;
            let b: usize = b.parse().unwrap_or(total.saturating_sub(1)).min(total.saturating_sub(1));
            (a <= b).then_some((a, b))
        });
    Ok(match range {
        Some((a, b)) => (
            StatusCode::PARTIAL_CONTENT,
            [
                (header::CONTENT_TYPE, kind.to_string()),
                (header::ACCEPT_RANGES, "bytes".to_string()),
                (header::CONTENT_RANGE, format!("bytes {a}-{b}/{total}")),
            ],
            Body::from(Bytes::from(data[a..=b].to_vec())),
        )
            .into_response(),
        None => (
            [(header::CONTENT_TYPE, kind.to_string()), (header::ACCEPT_RANGES, "bytes".to_string())],
            Body::from(Bytes::from(data)),
        )
            .into_response(),
    })
}

fn find_job(app: &App, n: usize) -> Result<Arc<Mutex<Job>>> {
    app.jobs.lock().get(n).cloned().context("unknown job")
}

async fn job(State(app): Shared, Path(n): Path<usize>) -> Reply<Json<Value>> {
    let j = find_job(&app, n)?;
    let j = j.lock();
    Ok(Json(json!({
        "stage": j.stage,
        "progress": j.progress,
        "done": j.result.is_some(),
        "error": j.result.as_ref().and_then(|r| r.as_ref().err()),
        "output": j.result.as_ref().and_then(|r| r.as_ref().ok()).map(|d| &d.report),
    })))
}

/// Opens only what a finished export of this run produced.
async fn open_result(
    State(app): Shared,
    Path((n, what)): Path<(usize, String)>,
) -> Reply<Json<Value>> {
    let j = find_job(&app, n)?;
    let out = match &j.lock().result {
        Some(Ok(o)) => o.clone(),
        _ => return Err(Fail(anyhow!("that export has not finished"))),
    };
    blocking(move || {
        if what == "blender" {
            let f = out
                .files
                .iter()
                .find(|f| f.extension().is_some_and(|e| e == "blend"));
            return blender::open(f.context("there is no .blend in this export")?);
        }
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else if cfg!(windows) {
            "explorer"
        } else {
            "xdg-open"
        };
        blender::detach(std::process::Command::new(opener).arg(&out.folder))
    })
    .await?;
    Ok(Json(json!({ "ok": true })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_this_computer_may_ask() {
        let h = |host: &str, origin: Option<&str>| {
            let mut m = HeaderMap::new();
            m.insert(header::HOST, host.parse().unwrap());
            if let Some(o) = origin {
                m.insert(header::ORIGIN, o.parse().unwrap());
            }
            is_local(&m)
        };
        assert!(h("localhost:7272", None));
        assert!(h("127.0.0.1:7272", Some("http://localhost:7272")));
        assert!(!h("evil.example:7272", None), "DNS rebinding");
        assert!(
            !h("localhost:7272", Some("https://evil.example")),
            "another site's script"
        );
        assert!(!h("localhost:7272", Some("null")));
    }
}
