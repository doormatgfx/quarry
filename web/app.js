import { MapView, FONT } from "/map.js";
import { Viewer } from "/viewer.js";

const $ = (id) => document.getElementById(id);
const fmt = (n) => n.toLocaleString("en-US");
const nice = (s) => s.replace(/^minecraft:/, "").replaceAll("_", " ");

const LAYERS = ["terrain", "vegetation", "water", "lava", "glass", "lights", "builds", "players", "creatures", "details"];
const PRESETS = {
  Landscape: { skip: [], hide_caves: true, cave_depth: 24, cut_faces: true, tidy_edges: true, dense_leaves: true, merge: false },
  Diorama: { skip: [], hide_caves: true, cave_depth: 10, cut_faces: true, tidy_edges: true, dense_leaves: true, merge: false, animation: "turntable" },
  "Builds only": { skip: ["terrain", "vegetation", "water", "lava"], hide_caves: false, cut_faces: false, tidy_edges: false },
  "Cave system": { skip: ["vegetation"], hide_caves: false, cut_faces: false, tidy_edges: false },
  "Distant backdrop": { skip: ["players", "creatures", "details"], hide_caves: true, cave_depth: 4, cut_faces: false, tidy_edges: true, dense_leaves: false, merge: true },
};
const LOOKS = {
  natural: ["Natural", "As in the game, with real light"],
  miniature: ["Miniature", "Tilt-shift: a sliver is sharp, the rest blurs, like a model on a table"],
  clay: ["Clay model", "One matte material, so only the shapes speak"],
  blueprint: ["Blueprint", "White lines on blue, one line per block edge"],
  dawn: ["Misty dawn", "Low sun through mist that hangs in the valleys"],
  rain: ["Rain", "Falling rain, wet ground and puddles"],
  snow: ["Snowfall", "Falling flakes and a white blanket on everything under open sky"],
};
const DEEP = ["mineshaft", "trial_chambers", "ancient_city", "stronghold", "buried_treasure", "fossil"];

const state = { world: null, dim: 0, y: [0, 0], autoY: true, skip: new Set(), range: null, profile: null, shots: [] };

// ------------------------------------------------------------------ server

async function api(path, body) {
  const r = await fetch(path, body && { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body) })
    .catch(() => { throw new Error("Quarry is not responding. Is it still running in the terminal?"); });
  if (!r.ok) throw new Error((await r.json().catch(() => null))?.error ?? `The server answered ${r.status}`);
  return r;
}
const get = async (p, b) => (await api(p, b)).json();

let toastTimer;
function toast(text, ms = 5000) {
  $("toast").textContent = text;
  $("toast").classList.add("on");
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => $("toast").classList.remove("on"), ms);
}
const guard = (f) => async (...a) => {
  try { return await f(...a); } catch (e) { toast(e.message, 8000); }
};
function debounce(f, ms) {
  let t;
  return (...a) => { clearTimeout(t); t = setTimeout(() => f(...a), ms); };
}

// --------------------------------------------------------------------- map

const map = new MapView($("map"), {
  snap: (s) => {
    if (!$("snap").checked || s.polygon) return s;
    return { x0: s.x0 & ~15, z0: s.z0 & ~15, x1: s.x1 | 15, z1: s.z1 | 15 };
  },
  hover: (x, z) => hover(x, z),
  moved: debounce((v) => state.world && localStorage.setItem(viewKey(), JSON.stringify(v)), 400),
  drafting: (s) => s && showSize(s),
  selected: (s, adjusted) => {
    if (!adjusted) { state.autoY = true; leaveDeep(); }
    setSelection(s);
  },
  marker: (m) => pickMarker(m),
});
const viewer = new Viewer($("view3d"));
const viewKey = () => `quarry:${state.world.info.id}:${state.dim}`;
const base = () => `/api/w/${state.world.info.id}/${state.dim}`;

// How much of a slider's bar is filled.
function fillBar(id) {
  const r = $(id);
  r.parentElement.style.setProperty("--p", (r.value - r.min) / (r.max - r.min));
}

function setTool(t) {
  map.set({ tool: t });
  document.querySelectorAll("[data-tool]").forEach((b) => b.setAttribute("aria-pressed", b.dataset.tool === t));
}
document.querySelectorAll("[data-tool]").forEach((b) => (b.onclick = () => setTool(b.dataset.tool)));
document.querySelectorAll("[data-style]").forEach((b) => (b.onclick = () => {
  map.set({ style: b.dataset.style });
  document.querySelectorAll("[data-style]").forEach((o) => o.setAttribute("aria-pressed", o === b));
  $("heat").hidden = b.dataset.style !== "activity";
  loadPlaces();
}));
$("zoom-in").onclick = () => map.zoom(2);
$("zoom-out").onclick = () => map.zoom(0.5);
$("show-structures").onchange = (e) => map.set({ showMarkers: e.target.checked });
function showIcons(on) {
  $("show-icons").checked = on;
  $("structures-row").hidden = !on;
  localStorage.setItem("quarry:icons", on ? "on" : "off");
  map.set({ showIcons: on, hover: null });
}
$("show-icons").onchange = (e) => showIcons(e.target.checked);

const applySlice = debounce(() => {
  map.set({ ceil: $("slice").checked ? $("slice-y").value : "sky" });
  if (map.sel) loadProfile(map.sel); // the suggested heights follow the map
}, 250);
const showSlice = () => {
  $("slice-box").hidden = !$("slice").checked;
  $("slice-out").textContent = $("slice-y").value;
  fillBar("slice-y");
};
$("slice").onchange = $("slice-y").oninput = () => { showSlice(); applySlice(); };

const askProbe = debounce(async (x, z) => {
  const p = await get(`${base()}/probe?x=${x}&z=${z}&ceil=${map.ceil}`).catch(() => null);
  if (state.at?.[0] !== x || state.at?.[1] !== z) return;
  status(x, z, p);
}, 60);
function hover(x, z) {
  if (x === null || !state.world) { state.at = null; $("status").replaceChildren(); return; }
  if (state.at?.[0] === x && state.at?.[1] === z) return;
  state.at = [x, z];
  status(x, z, null);
  if (map.view.s > 0.12) askProbe(x, z);
}
function status(x, z, p) {
  const b = document.createElement("b");
  b.textContent = p ? `${x}, ${p.y}, ${z}` : `${x}, ${z}`;
  const s = document.createElement("span");
  if (p) s.textContent = `${nice(p.block)} in ${nice(p.biome)}`;
  $("status").replaceChildren(b, ...(p ? [s] : []));
}

// Busy spots are only looked for once the activity map has been asked for.
let placeTimer;
const hours = (h) => (h < 1 ? `${Math.round(h * 60)} min` : `${h < 10 ? h.toFixed(1) : fmt(Math.round(h))} h`);
const loadPlaces = async () => {
  clearTimeout(placeTimer);
  if (!state.world || map.style !== "activity") return showMarkers();
  const w = state.world, dim = state.dim;
  const found = await get(`${base()}/places`).catch(() => null);
  if (!found || state.world !== w || state.dim !== dim || map.style !== "activity") return;
  const reading = found.scanned < found.total;
  $("heat-note").textContent = reading ? `Reading ${Math.round((found.scanned / found.total) * 100)}%` : "";
  if (reading) {
    placeTimer = setTimeout(loadPlaces, 1500);
    // Tiles drawn before their regions were read fill in as the reading goes on.
    if (found.scanned - (state.placesRead ?? 0) > found.total / 12) { state.placesRead = found.scanned; map.clearTiles(); }
  } else if (state.placesRead) { state.placesRead = 0; map.clearTiles(); }
  state.places = found.list.map((p, i) => {
    const [x0, z0, x1, z1] = p.bounds;
    return { kind: "place", label: `${i ? "Busy spot" : "Busiest spot"}, ${hours(p.hours)}`, x: (x0 + x1 + 1) / 2, z: (z0 + z1 + 1) / 2, bounds: p.bounds, hours: p.hours };
  });
  showMarkers();
};
function showMarkers() {
  const spots = $("spots").hidden ? [] : listedSpots();
  const places = map.style === "activity" && !spots.length ? state.places ?? [] : spots;
  map.set({ markers: [...(state.markers ?? []), ...places] });
  if ($("goto").open) listPlaces();
}

let markerTimer;
const loadMarkers = async () => {
  if (!state.world) return;
  const w = state.world, dim = state.dim;
  const found = await get(`${base()}/structures`).catch(() => null);
  if (!found || state.world !== w || state.dim !== dim) return;
  state.scan = found;
  clearTimeout(markerTimer);
  if (found.scanned < found.total) markerTimer = setTimeout(loadMarkers, 1200);
  const id = w.info.dimensions[dim].id;
  const out = found.list.map((s) => {
    const [x0, , z0, x1, , z1] = s.bounds;
    const name = s.id.replace(/^.*:/, "");
    return { kind: "structure", label: nice(s.id), x: (x0 + x1 + 1) / 2, z: (z0 + z1 + 1) / 2, bounds: s.bounds, deep: DEEP.some((d) => name.startsWith(d)) };
  });
  // Surface structures are drawn first, so they win when markers collide.
  out.sort((a, b) => a.deep - b.deep);
  if (id === "minecraft:overworld") out.push({ kind: "spawn", label: "Spawn", x: w.info.spawn[0] + 0.5, z: w.info.spawn[2] + 0.5 });
  w.players.filter((p) => p.dim === id).forEach((p) => out.push({ kind: "player", label: p.name ?? "Player", x: p.pos[0], z: p.pos[2] }));
  state.markers = out;
  showMarkers();
};

// Options picked for an underground structure must not stick to the next selection.
function leaveDeep() {
  if (state.deep && state.preset === "Builds only") applyPreset("Landscape");
  state.deep = false;
}
function pickMarker(m) {
  leaveDeep();
  if (m.spot) return goToSpot(m.spot);
  if (m.kind === "place") {
    const [x0, z0, x1, z1] = m.bounds;
    const sel = { x0, z0, x1, z1 };
    map.set({ sel });
    map.frame(x0, z0, x1, z1, 1.6);
    state.autoY = true;
    return setSelection(sel);
  }
  if (m.kind !== "structure") return map.frame(m.x - 100, m.z - 100, m.x + 100, m.z + 100);
  const [x0, y0, z0, x1, y1, z1] = m.bounds, pad = m.deep ? 1 : 8;
  const sel = { x0: x0 - pad, z0: z0 - pad, x1: x1 + pad, z1: z1 + pad };
  map.set({ sel });
  map.frame(sel.x0, sel.z0, sel.x1, sel.z1, 1.5);
  state.autoY = !m.deep;
  if (m.deep) {
    state.y = [y0 - 1, y1 + 1];
    state.deep = state.preset !== "Builds only";
    applyPreset("Builds only");
    toast("This structure is underground, so terrain is hidden. Turn layers back on under Keep.");
  }
  $("name").value = m.label;
  setSelection(sel);
}

// ---------------------------------------------------------- far-off spots

// Places away from the main area, above all those with untouched land all
// around them: somebody was teleported there.
const THUMB = 76, NEAR = 0.5; // pixels on screen, and pixels per block
const about = (n) => (n >= 999_500 ? `${(n / 1e6).toFixed(1)} million` : fmt(n >= 10_000 ? Math.round(n / 1000) * 1000 : Math.round(n / 100) * 100));
const stayed = (h) => (h * 60 < 1 ? "under a minute" : hours(h));
let spotTimer;
const loadSpots = async () => {
  clearTimeout(spotTimer);
  if (!state.world || $("spots").hidden) return;
  const w = state.world, dim = state.dim;
  const found = await get(`${base()}/spots`).catch((e) => ({ error: e.message }));
  if (state.world !== w || state.dim !== dim || $("spots").hidden) return;
  if (found.error) return void ($("spots-note").textContent = found.error);
  if (!found.home) {
    $("spots-note").textContent = `Reading the whole world once: ${found.total ? Math.floor((found.scanned / found.total) * 100) : 0}%`;
    spotTimer = setTimeout(loadSpots, 700);
    return;
  }
  const [hx, hz] = found.home;
  state.home = found.home;
  state.spots = found.list.map((s) => ({ ...s, away: Math.hypot(s.at[0] - hx, s.at[1] - hz) }));
  listSpots();
};
function shownSpots() {
  const by = document.querySelector("[data-sort][aria-pressed=true]").dataset.sort;
  return (state.spots ?? []).filter((s) => s.apart || !$("spots-apart").checked)
    .sort((a, b) => b[by] - a[by] || b.hours - a.hours);
}
const listedSpots = () => shownSpots().map((s) => ({ kind: "place", spot: s, label: s.chests ? count(s.chests, "chest", "chests") : stayed(s.hours), x: s.at[0], z: s.at[1], hours: s.hours }));
// The picture of a spot is put together from the map's own tiles, once it scrolls into sight.
const thumbs = new IntersectionObserver((seen) => {
  for (const { target, isIntersecting } of seen) {
    if (!isIntersecting) continue;
    thumbs.unobserve(target);
    const [x, z] = target.spot.at, r = THUMB / 2 / NEAR, parts = [];
    for (let rz = (z - r) >> 9; rz <= (z + r) >> 9; rz++)
      for (let rx = (x - r) >> 9; rx <= (x + r) >> 9; rx++)
        if (map.regions.has(`${rx},${rz}`)) parts.push([`url(${base()}/tile/surface/${map.ceil}/0/${rx}/${rz})`, `${(rx * 512 - x + r) * NEAR}px ${(rz * 512 - z + r) * NEAR}px`]);
    target.style.backgroundSize = `${512 * NEAR}px`;
    target.style.backgroundImage = parts.map((p) => p[0]).join();
    target.style.backgroundPosition = parts.map((p) => p[1]).join();
  }
}, { root: $("spot-list"), rootMargin: "160px" });
function listSpots() {
  const list = shownSpots();
  const apart = $("spots-apart").checked;
  $("spots-note").textContent = list.length
    ? apart ? `${count(list.length, "place", "places")} with untouched land all around, so someone probably came by ${state.dim === 1 ? "portal or teleport" : "teleport"}.` : `${count(list.length, "place", "places")} far from the main area.`
    : apart ? "Nothing here is cut off from the rest." : "Nothing here lies far from the main area.";
  $("spots-options").hidden = !state.spots?.length;
  $("spots-home").hidden = !state.home;
  thumbs.disconnect();
  $("spot-list").replaceChildren(...list.map((s) => {
    const pic = Object.assign(el("i"), { spot: s });
    thumbs.observe(pic);
    const b = el("button", { onclick: () => goToSpot(s) }, pic, el("span", {},
      el("strong", { textContent: s.at.map(fmt).join(", ") }),
      el("small", { textContent: `${s.chests ? `${count(s.chests, "chest", "chests")}, ` : ""}${stayed(s.hours)}` }),
      el("small", { textContent: `${about(s.away)} blocks away` })));
    b.spot = s;
    b.setAttribute("aria-current", s === state.spot);
    return b;
  }));
  $("spot-list").scrollTop = 0;
  showMarkers();
}
function goToSpot(s) {
  state.spot = s;
  leaveDeep();
  const [x0, z0, x1, z1] = s.bounds, sel = { x0, z0, x1, z1 };
  map.set({ sel });
  map.frame(x0, z0, x1, z1, 1.6);
  if (innerWidth <= 860) openSpots(false); // it covers the map there
  else if (!$("spots").hidden) {
    // In the middle of the map that the list leaves free.
    map.view.x += $("spots").offsetWidth / 2 / map.view.s;
    map.moved();
  }
  state.autoY = true;
  setSelection(sel);
  for (const b of $("spot-list").children) {
    b.setAttribute("aria-current", b.spot === s);
    if (b.spot === s) b.scrollIntoView({ block: "nearest" });
  }
}
function openSpots(on) {
  $("spots").hidden = !on;
  $("spots-btn").setAttribute("aria-pressed", on);
  if (!on) return showMarkers();
  if (state.spots) listSpots();
  else {
    $("spots-options").hidden = $("spots-home").hidden = true;
    $("spot-list").replaceChildren();
    $("spots-note").textContent = "Reading the whole world once…";
  }
  loadSpots();
}
$("spots-btn").onclick = () => state.world && openSpots($("spots").hidden);
$("spots-close").onclick = () => { openSpots(false); $("spots-btn").focus(); };
$("spots-apart").onchange = listSpots;
$("spots-home").onclick = () => {
  const [x, z] = state.home;
  map.frame(x - 400, z - 400, x + 400, z + 400);
  if (innerWidth <= 860) openSpots(false);
};
document.querySelectorAll("[data-sort]").forEach((b) => (b.onclick = () => {
  document.querySelectorAll("[data-sort]").forEach((o) => o.setAttribute("aria-pressed", o === b));
  listSpots();
}));
// Up and down leaf through the spots, and the map follows.
$("spot-list").onkeydown = (e) => {
  const step = { ArrowDown: "nextElementSibling", ArrowUp: "previousElementSibling" }[e.key];
  if (!step) return;
  e.preventDefault();
  const next = e.target.closest("button")?.[step];
  if (next) { next.focus(); goToSpot(next.spot); }
};

// --------------------------------------------------------------- selection

function showSize(s) {
  const h = state.y[1] - state.y[0] + 1;
  if (!s) return void ($("sel-size").textContent = "Select an area");
  $("sel-size").replaceChildren(`${fmt(s.x1 - s.x0 + 1)} × ${fmt(s.z1 - s.z0 + 1)}${h > 1 ? ` × ${h}` : ""} `, el("small", { textContent: "blocks" }));
}
function setSelection(s) {
  $("sel-empty").hidden = !!s;
  $("sel-body").hidden = !s;
  $("export").disabled = $("preview").disabled = !s;
  if (!s) return showSize(null);
  for (const k of ["x0", "z0", "x1", "z1"]) $(k).value = s[k];
  fillY();
  showSize(s);
  state.profile = null;
  drawProfile();
  $("profile-msg").textContent = "Drawing side view…";
  loadProfile(s);
}
function fillY() {
  $("y0").value = state.y[0];
  $("y1").value = state.y[1];
}
let profileTurn = 0;
const loadProfile = debounce(async (s) => {
  const turn = ++profileTurn;
  const spot = state.spot?.bounds.join() === [s.x0, s.z0, s.x1, s.z1].join() ? state.spot : null;
  try {
    const r = await api(`${base()}/profile?x0=${s.x0}&z0=${s.z0}&x1=${s.x1}&z1=${s.z1}&ceil=${map.ceil}&chests=${!!spot}`);
    const [lo, hi, a, b, buried] = JSON.parse(r.headers.get("x-range"));
    const img = await createImageBitmap(await r.blob());
    if (turn !== profileTurn) return;
    state.profile = img;
    state.range = { lo, hi, fit: [a, b] };
    if (state.autoY) state.y = [a, b];
    $("profile-msg").textContent = "";
    fillY();
    showSize(map.sel);
    drawProfile();
    queuePreview();
    if (buried && spot.told !== true) {
      spot.told = true;
      toast(`${count(buried, "chest", "chests")} here ${buried === 1 ? "is" : "are"} below the ground, and the height reaches down to ${buried === 1 ? "it" : "them"}.${$("hide_caves").checked ? " To export closed-off rooms too, turn off “Hide caves nobody can see”." : ""}`, 9000);
    }
  } catch (e) {
    if (turn === profileTurn) $("profile-msg").textContent = e.message;
  }
}, 180);

for (const k of ["x0", "z0", "x1", "z1"]) $(k).onchange = () => {
  const v = (i) => Math.round(+$(i).value) || 0;
  const sel = map.hooks.snap({
    x0: Math.min(v("x0"), v("x1")), x1: Math.max(v("x0"), v("x1")),
    z0: Math.min(v("z0"), v("z1")), z1: Math.max(v("z0"), v("z1")),
  });
  map.set({ sel });
  setSelection(sel);
};
for (const [i, k] of ["y0", "y1"].entries()) $(k).onchange = () => {
  state.y[i] = Math.round(+$(k).value) || 0;
  if (state.y[0] > state.y[1]) state.y.reverse();
  state.autoY = false;
  yChanged();
};
$("fit").onclick = () => {
  if (!state.range) return;
  state.y = [...state.range.fit];
  state.autoY = true;
  yChanged();
};
$("snap").onchange = () => {
  if (!map.sel || map.sel.polygon || !$("snap").checked) return;
  const sel = map.hooks.snap(map.sel);
  map.set({ sel });
  setSelection(sel);
};
function yChanged() {
  fillY();
  showSize(map.sel);
  drawProfile();
  queuePreview();
}

// Side view with draggable top and bottom.
const pc = $("profile-canvas");
function span() {
  const r = state.range, pad = 4;
  return [Math.min(r.lo, state.y[0]) - pad, Math.max(r.hi, state.y[1]) + pad];
}
function drawProfile() {
  const g = pc.getContext("2d"), r = pc.getBoundingClientRect(), dpr = devicePixelRatio || 1;
  if (!r.width) return;
  pc.width = r.width * dpr;
  pc.height = r.height * dpr;
  g.scale(dpr, dpr);
  if (!state.profile) return;
  const [lo, hi] = span(), H = r.height, k = H / (hi - lo);
  const y = (v) => (hi - v) * k;
  g.imageSmoothingEnabled = false;
  g.drawImage(state.profile, 0, y(state.range.hi + 1), r.width, (state.range.hi - state.range.lo + 1) * k);
  g.fillStyle = "rgb(18 18 18 / .72)";
  const top = y(state.y[1] + 1), bottom = y(state.y[0]);
  g.fillRect(0, 0, r.width, top);
  g.fillRect(0, bottom, r.width, H - bottom);
  g.font = `600 13px ${FONT}`;
  g.textBaseline = "middle";
  g.textAlign = "center";
  for (const [p, v] of [[top, state.y[1]], [bottom, state.y[0]]]) {
    const at = Math.min(H - 1.5, Math.max(1.5, p));
    g.fillStyle = "rgb(0 0 0 / .4)";
    g.fillRect(0, at - 2.5, r.width, 5);
    g.fillStyle = "#ededed";
    g.fillRect(0, at - 1.5, r.width, 3);
    // The grip carries the height.
    const w = Math.max(40, g.measureText(v).width + 20), ty = Math.min(H - 16, Math.max(16, p));
    g.beginPath();
    g.roundRect(r.width - w - 12, ty - 12, w, 24, 8);
    g.fill();
    g.fillStyle = "#161616";
    g.fillText(v, r.width - w / 2 - 12, ty + 1);
  }
}
let grab = null;
pc.onpointerdown = (e) => {
  if (!state.profile) return;
  const r = pc.getBoundingClientRect(), [lo, hi] = span();
  const at = hi - ((e.clientY - r.top) / r.height) * (hi - lo);
  grab = { i: Math.abs(at - state.y[1]) < Math.abs(at - state.y[0]) ? 1 : 0, lo, hi };
  pc.setPointerCapture(e.pointerId);
  pc.onpointermove(e);
};
pc.onpointermove = (e) => {
  if (!grab) return;
  const r = pc.getBoundingClientRect();
  const v = Math.round(grab.hi - ((e.clientY - r.top) / r.height) * (grab.hi - grab.lo));
  state.y[grab.i] = grab.i ? Math.max(state.y[0], v) : Math.min(state.y[1], v);
  state.autoY = false;
  fillY();
  showSize(map.sel);
  drawProfile();
};
pc.onpointerup = pc.onpointercancel = () => { if (grab) { grab = null; queuePreview(); } };

// ----------------------------------------------------------------- options

for (const l of LAYERS) {
  const b = el("button", { textContent: { vegetation: "Plants" }[l] ?? l[0].toUpperCase() + l.slice(1) });
  b.insertAdjacentHTML("beforeend", '<svg viewBox="0 0 12 12" aria-hidden="true"><path d="M2 6.500l2.800 2.700L10 3"/></svg>');
  b.title = { players: "Everyone who has played, standing where they logged out", creatures: "Animals, monsters and villagers", details: "Sign text, banners, item frames, paintings, armour stands, boats and minecarts" }[l] ?? "";
  b.dataset.layer = l;
  b.onclick = () => { state.skip.has(l) ? state.skip.delete(l) : state.skip.add(l); options(); };
  $("keep").append(b);
}
for (const [id, [name, title]] of Object.entries(LOOKS)) {
  const b = el("button", { title }, el("img", { src: `/looks/${id}.jpg`, alt: "", width: 360, height: 216 }), name);
  b.dataset.look = id;
  b.onclick = () => { state.look = id; showOptions(); };
  $("looks").append(b);
}
for (const p of Object.keys(PRESETS)) {
  const b = document.createElement("button");
  b.textContent = p;
  b.onclick = () => { applyPreset(p); options(); };
  $("presets").append(b);
}
function applyPreset(name) {
  const p = PRESETS[name];
  state.skip = new Set(p.skip);
  for (const [k, v] of Object.entries(p)) {
    if (k === "skip") continue;
    typeof v === "boolean" ? ($(k).checked = v) : ($(k).value = v);
  }
  state.preset = name;
  showOptions();
}
const clock = (t) => `${String(Math.floor(t) % 24).padStart(2, "0")}:${String(Math.round((t % 1) * 60)).padStart(2, "0")}`;
function showOptions() {
  document.querySelectorAll("[data-layer]").forEach((b) => b.setAttribute("aria-pressed", !state.skip.has(b.dataset.layer)));
  document.querySelectorAll("[data-look]").forEach((b) => b.setAttribute("aria-pressed", b.dataset.look === (state.look ?? "natural")));
  document.querySelectorAll("#presets button").forEach((b) => b.setAttribute("aria-pressed", b.textContent === state.preset));
  const out = (id, t) => ($(id).parentElement.querySelector("output").textContent = t);
  out("cave_depth", `${$("cave_depth").value} deep`);
  out("time", clock(+$("time").value));
  const w = +$("water").value;
  out("water", w < 0.15 ? "game" : w > 0.85 ? "real" : `${Math.round(w * 100)}%`);
  ["cave_depth", "time", "water"].forEach(fillBar);
  $("cave-row").hidden = !$("hide_caves").checked;
}
function options() {
  showOptions();
  queuePreview();
}
$("player_skins").addEventListener("input", options);
for (const id of ["hide_caves", "cave_depth", "cut_faces", "tidy_edges", "dense_leaves", "skip-blocks"])
  $(id).addEventListener("input", () => { state.preset = null; options(); });
for (const id of ["merge", "water"]) $(id).addEventListener("input", showOptions);
$("time").addEventListener("input", () => {
  showOptions();
  viewer.time = +$("time").value;
  viewer.draw();
});

function ask() {
  const s = map.sel, on = (id) => $(id).checked;
  return {
    selection: { min: [s.x0, state.y[0], s.z0], max: [s.x1, state.y[1], s.z1], polygon: s.polygon ?? null },
    mesh: {
      hide_caves: on("hide_caves"), cave_depth: +$("cave_depth").value, cut_faces: on("cut_faces"),
      merge: on("merge"), tidy_edges: on("tidy_edges"), dense_leaves: on("dense_leaves"), group: $("group").value,
      skip_layers: [...state.skip],
      skip_blocks: $("skip-blocks").value.split(/[\s,]+/).filter(Boolean),
      player_skins: on("player_skins"),
    },
    export: {
      name: $("name").value || state.world.info.name, out_dir: $("out_dir").value || null,
      blend: on("blend"), glb: on("glb"), raw: on("raw"), lights: on("lights"), world_coords: on("world_coords"),
      time: +$("time").value, water: +$("water").value, animation: $("animation").value,
      cameras: state.shots, look: state.look ?? "natural",
    },
  };
}

// ----------------------------------------------------------------- preview

let previewTurn = 0;
const preview = guard(async (keep) => {
  if (!map.sel) return;
  const turn = ++previewTurn;
  $("preview").textContent = "Building…";
  try {
    const r = await api(`${base()}/preview`, ask());
    const buf = await r.arrayBuffer();
    if (turn !== previewTurn) return;
    $("viewer").hidden = false;
    $("stage").classList.add("viewing");
    viewer.time = +$("time").value;
    const h = viewer.load(buf, keep);
    const b = document.createElement("b");
    b.textContent = `${fmt(h.stats.blocks)} blocks, ${h.materials} materials${living(h.stats)}`;
    const odd = h.stats.unsupported;
    const lines = ["Drag to turn, right-drag to slide, scroll to zoom, WASD and Q/E to fly"];
    if (odd.length) lines.push(`Not drawn: ${odd.slice(0, 4).map(([n]) => nice(n)).join(", ")}${odd.length > 4 ? ` and ${odd.length - 4} more` : ""}`);
    $("viewer-info").replaceChildren(b, ...lines.map((t) => el("span", { textContent: t })));
    if (!keep) $("view3d").focus();
  } finally {
    if (turn === previewTurn) $("preview").textContent = "3D preview";
  }
});
const count = (n, one, many) => `${fmt(n)} ${n === 1 ? one : many}`;
function living(st) {
  const l = [];
  if (st.players) l.push(count(st.players, "player", "players"));
  if (st.creatures) l.push(count(st.creatures, "creature", "creatures"));
  return l.length ? `, ${l.join(", ")}` : "";
}
const refreshPreview = debounce(() => { if (!$("viewer").hidden) preview(true); }, 350);
const queuePreview = () => { refreshPreview(); follow(); };
$("preview").onclick = () => preview(false);
const closeViewer = () => {
  viewer.stop();
  previewTurn++;
  $("preview").textContent = "3D preview";
  $("viewer").hidden = true;
  $("stage").classList.remove("viewing");
  map.resize();
};
$("viewer-close").onclick = closeViewer;

// Views saved here become cameras in Blender; the bright frame is what they see.
const LEG = 4; // seconds from one view to the next, here and in Blender
function showShots() {
  $("shot-list").replaceChildren(...state.shots.map((s, i) => el("span", {},
    el("button", { textContent: `View ${i + 1}`, title: "Look from here again", onclick: () => viewer.goTo(s) }),
    el("button", { textContent: "×", title: `Forget view ${i + 1}`, ariaLabel: `Forget view ${i + 1}`, onclick: () => { state.shots.splice(i, 1); showShots(); } }))));
  $("shot-play").hidden = state.shots.length < 2;
}
function saveShot() {
  if (state.shots.length >= 24) return toast("That is plenty of views. Forget one first.");
  state.shots.push(viewer.view());
  showShots();
  toast(state.shots.length === 1 ? "Saved. The Blender file will open through this camera." : `Saved. The camera will fly through ${state.shots.length} views, ${(state.shots.length - 1) * LEG} seconds in all.`, 3500);
}
$("view3d").addEventListener("saveview", saveShot);
$("shot-add").onclick = () => { saveShot(); $("view3d").focus(); };
$("shot-play").onclick = () => {
  if (viewer.playing) return viewer.stop();
  $("shot-play").textContent = "Stop";
  viewer.play(state.shots, LEG, () => ($("shot-play").textContent = "Play"));
};

// --------------------------------------------------------------- live link

// A Blender with the add-on connected takes new selections as they are made.
const link = { on: false, busy: false, again: false, file: "", last: "" };
function showLink() {
  $("link").hidden = !link.on;
  $("link-hint").hidden = link.on;
  $("send").disabled = !map.sel || link.busy;
  if (!link.busy) $("link-note").textContent = link.last || `Blender is listening (${link.file})`;
}
async function pollLink() {
  try {
    const l = await (await fetch("/api/link")).json();
    [link.on, link.file] = [l.connected, l.file];
  } catch {
    link.on = false;
  }
  showLink();
}
setInterval(pollLink, 2000);
const send = guard(async () => {
  if (!map.sel || !state.world || !link.on) return;
  if (link.busy) return void (link.again = true);
  link.busy = true;
  showLink();
  try {
    const { job } = await get(`${base()}/send`, ask());
    for (;;) {
      const j = await get(`/api/job/${job}`);
      if (j.done) {
        if (j.error) throw new Error(j.error);
        link.last = `Sent to Blender: ${fmt(j.output.stats.faces)} faces${living(j.output.stats)}`;
        break;
      }
      $("link-note").textContent = `${j.stage}…`;
      await new Promise((r) => setTimeout(r, 250));
    }
  } finally {
    link.busy = false;
    showLink();
    if (link.again) { link.again = false; send(); }
  }
});
$("send").onclick = send;
const followSoon = debounce(() => { if (link.on && $("follow").checked) send(); }, 700);
function follow() { followSoon(); }
$("follow").onchange = follow;

// ------------------------------------------------------------------ export

function el(tag, props = {}, ...kids) {
  const e = Object.assign(document.createElement(tag), props);
  e.append(...kids);
  return e;
}
$("export").onclick = guard(async () => {
  const { job } = await get(`${base()}/export`, ask());
  const box = $("job");
  box.hidden = false;
  $("export").disabled = true;
  const stage = el("strong"), bar = el("i");
  box.replaceChildren(stage, el("div", { className: "bar" }, bar));
  try {
    for (;;) {
      const j = await get(`/api/job/${job}`);
      stage.textContent = j.stage;
      bar.style.width = `${Math.round(j.progress * 100)}%`;
      if (j.done) {
        j.error ? jobFailed(j.error) : jobDone(job, j.output);
        break;
      }
      await new Promise((r) => setTimeout(r, 250));
    }
  } catch (e) {
    jobFailed(e.message);
  } finally {
    $("export").disabled = !map.sel;
  }
});
function jobFailed(msg) {
  $("job").replaceChildren(el("strong", { textContent: "Export failed" }), el("p", { className: "bad", textContent: msg }));
}
function jobDone(n, o) {
  const odd = o.stats.unsupported;
  const open = (what) => guard(async () => {
    await api(`/api/job/${n}/open/${what}`, {});
    if (what === "blender") toast("Blender is starting");
  });
  const kids = [
    el("strong", { textContent: `Exported in ${o.seconds.toFixed(1)} s` }),
    el("p", { textContent: `${fmt(o.stats.faces)} faces, ${o.materials} materials, ${o.objects} objects${o.lights ? `, ${Math.min(400, o.lights)} lamps` : ""}${living(o.stats)}` }),
    el("p", { textContent: o.folder }),
  ];
  if (o.stats.missing_chunks) kids.push(el("p", { textContent: `${fmt(o.stats.missing_chunks)} chunks here are not generated yet and were left empty.` }));
  const shy = o.stats.undrawn ?? [];
  if (shy.length) kids.push(el("p", { textContent: `No model yet for: ${shy.slice(0, 5).map(([b, c]) => `${nice(b)} ×${c}`).join(", ")}${shy.length > 5 ? ` and ${shy.length - 5} more kinds` : ""}` }));
  if (odd.length) kids.push(el("p", { textContent: `Not drawn: ${odd.slice(0, 5).map(([b, c]) => `${nice(b)} ×${c}`).join(", ")}${odd.length > 5 ? ` and ${odd.length - 5} more kinds` : ""}` }));
  for (const t of o.notes) kids.push(el("p", { className: "bad", textContent: t }));
  const row = el("div", { className: "row" });
  if (o.files.some((f) => f.endsWith(".blend"))) row.append(el("button", { className: "btn small primary", textContent: "Open in Blender", onclick: open("blender") }));
  row.append(el("button", { className: "btn small", textContent: "Show folder", onclick: open("folder") }));
  $("job").replaceChildren(...kids, row);
  if (o.files.some((f) => f.endsWith(".blend"))) $("job").append(renderBox(n));
}

// A picture or a film of the export, made by Blender in the background.
function renderBox(n) {
  const pick = (label, opts) => el("select", { ariaLabel: label }, ...opts.map(([v, t]) => el("option", { value: v, textContent: t })));
  const engine = pick("Quality", [["eevee", "Quick (EEVEE)"], ["cycles", "Best (Cycles)"]]);
  const height = pick("Size", [["1080", "1920 × 1080"], ["720", "1280 × 720"], ["2160", "3840 × 2160"]]);
  const still = el("button", { className: "btn small", textContent: "Render picture" });
  const film = el("button", { className: "btn small", textContent: "Render film" });
  const status = el("p"), bar = el("i"), meter = el("div", { className: "bar", hidden: true }, bar), result = el("div");
  const run = (video) => guard(async () => {
    still.disabled = film.disabled = true;
    meter.hidden = false;
    bar.style.width = "0";
    try {
      const { job } = await get(`/api/job/${n}/render`, { video, engine: engine.value, height: +height.value });
      for (;;) {
        const j = await get(`/api/job/${job}`);
        status.textContent = j.stage;
        bar.style.width = `${Math.round(j.progress * 100)}%`;
        if (j.done) {
          if (j.error) throw new Error(j.error);
          const src = `/api/job/${job}/file`;
          result.replaceChildren(video ? el("video", { src, controls: true, loop: true, autoplay: true, muted: true }) : el("a", { href: src, target: "_blank" }, el("img", { src, alt: "The rendered picture" })));
          status.textContent = `${j.output.file}, ${j.output.seconds.toFixed(0)} s`;
          break;
        }
        await new Promise((r) => setTimeout(r, 400));
      }
    } catch (e) {
      status.textContent = e.message;
      status.className = "bad";
      throw e;
    } finally {
      meter.hidden = true;
      still.disabled = film.disabled = false;
    }
  });
  still.onclick = () => { status.className = ""; run(false)(); };
  film.onclick = () => { status.className = ""; run(true)(); };
  return el("div", {}, el("div", { className: "render" }, engine, height, still, film), meter, status, result);
}

// ------------------------------------------------------------------ worlds

const ago = (ms) => {
  if (!ms) return "";
  const d = (Date.now() - ms) / 864e5;
  const f = new Intl.RelativeTimeFormat("en", { numeric: "auto" });
  return d < 1 ? "today" : d < 30 ? f.format(-Math.round(d), "day") : d < 365 ? f.format(-Math.round(d / 30), "month") : f.format(-Math.round(d / 365), "year");
};
async function showWorlds() {
  $("worlds").showModal();
  const { worlds } = await get("/api/worlds");
  $("world-list").replaceChildren(
    ...(worlds.length ? worlds.map((w) =>
      el("button", { className: state.world?.info.id === w.id ? "current" : "", onclick: guard(() => openWorld(w.path)) },
        w.icon ? el("img", { src: `/api/icon/${w.id}`, alt: "" }) : el("span", { className: "blank" }),
        el("span", {}, el("strong", { textContent: w.name }), el("small", { textContent: `Minecraft ${w.version}${w.source ? ` in ${w.source}` : ""}, ${w.dimensions.map((d) => d.label).join(", ") || "empty"}` })),
        el("time", { textContent: ago(w.last_played) }))) :
      [el("p", { textContent: "No worlds were found in the usual places. Enter the folder of one below." })]),
  );
}
$("world-btn").onclick = guard(showWorlds);
$("worlds-close").onclick = () => $("worlds").close();
$("open-path").onsubmit = (e) => { e.preventDefault(); guard(openWorld)($("path").value.trim()); };

async function openWorld(path, packs) {
  toast("Opening world…", 60000);
  const w = await get("/api/open", { path, packs });
  if (!w.info.dimensions.length) throw new Error("This world has no saved chunks yet.");
  state.world = w;
  localStorage.setItem("quarry:last", path);
  $("worlds").close();
  $("toast").classList.remove("on");
  $("world-name").textContent = w.info.name;
  $("world-sub").textContent = `Minecraft ${w.info.version}${w.mods ? `, ${w.mods} mods` : ""}`;
  $("world-icon").hidden = !w.info.icon;
  $("world-icon").src = w.info.icon ? `/api/icon/${w.info.id}` : "";
  if (!$("out_dir").value) $("out_dir").value = w.outDir;
  $("name").placeholder = w.info.name;
  $("dims").replaceChildren(...(w.info.dimensions.length > 1 ? w.info.dimensions.map((d, i) => el("button", { textContent: d.label, onclick: guard(() => openDim(i)) })) : []));
  $("packs-section").hidden = !w.packs.length;
  $("packs").replaceChildren(...w.packs.map((p) => {
    const c = el("input", { type: "checkbox", checked: p.enabled });
    c.onchange = guard(() => openWorld(path, [...$("packs").querySelectorAll("input")].flatMap((b, i) => (b.checked ? [w.packs[i].name] : []))));
    return el("label", { className: "check" }, c, p.name);
  }));
  for (const n of w.notes) toast(n, 9000);
  await openDim(0);
}
async function openDim(i) {
  state.dim = i;
  closeViewer();
  [...$("dims").children].forEach((b, j) => b.setAttribute("aria-pressed", i === j));
  const d = state.world.info.dimensions[i];
  // The Nether has a roof; start below it.
  const roofed = d.id.includes("nether");
  if ($("slice").checked !== roofed && (roofed || map.roofed)) {
    $("slice").checked = roofed;
    $("slice-y").value = roofed ? 90 : 40;
    showSlice();
  }
  map.roofed = roofed;
  map.ceil = $("slice").checked ? $("slice-y").value : "sky";
  const regions = await get(`${base()}/regions`);
  let at = JSON.parse(localStorage.getItem(viewKey()) ?? "null");
  if (!at) {
    const p = state.world.players.find((p) => p.dim === d.id);
    const spot = p ? [p.pos[0], p.pos[2]] : d.id === "minecraft:overworld" ? [state.world.info.spawn[0], state.world.info.spawn[2]] : null;
    const [rx, rz] = regions[regions.length >> 1] ?? [0, 0];
    const near = spot && regions.some(([x, z]) => x === spot[0] >> 9 && z === spot[1] >> 9);
    at = near ? { x: spot[0], z: spot[1], s: 1 } : { x: rx * 512 + 256, z: rz * 512 + 256, s: 0.5 };
  }
  map.markers = state.markers = [];
  state.places = [];
  state.placesRead = 0;
  state.spots = state.home = state.spot = null;
  state.scan = null;
  map.open(state.world.info.id, i, regions, at);
  setSelection(null);
  loadMarkers();
  loadPlaces();
  openSpots(!$("spots").hidden);
}

// -------------------------------------------------------------------- tabs

const tabs = [...document.querySelectorAll("[role=tab]")];
function openTab(t) {
  for (const o of tabs) {
    o.setAttribute("aria-selected", o === t);
    o.tabIndex = o === t ? 0 : -1;
    $(o.getAttribute("aria-controls")).hidden = o !== t;
  }
  // A new page starts at its top, without moving the area above out of sight.
  $("scroll").scrollTop = Math.min($("scroll").scrollTop, $("area").offsetHeight);
  localStorage.setItem("quarry:tab", t.id);
}
tabs.forEach((t, i) => {
  t.onclick = () => openTab(t);
  t.onkeydown = (e) => {
    const step = { ArrowRight: 1, ArrowLeft: -1 }[e.key];
    if (!step) return;
    const next = tabs.at((i + step) % tabs.length);
    openTab(next);
    next.focus();
  };
});

// -------------------------------------------------------------------- goto

const go = (x, z) => { map.view.x = x + 0.5; map.view.z = z + 0.5; map.view.s = Math.max(map.view.s, 2); map.moved(); $("goto").close(); };
function listPlaces() {
  const q = $("goto-text").value.trim().toLowerCase();
  const { x, z } = map.view;
  const hits = /^[-\d]/.test(q) ? [] : map.markers
    .filter((m) => m.label.toLowerCase().includes(q))
    .map((m) => [Math.hypot(m.x - x, m.z - z), m])
    .sort((a, b) => a[0] - b[0]).slice(0, 40);
  const { scanned = 0, total = 0 } = state.scan ?? {};
  $("goto-note").textContent = scanned < total ? `Still reading the world: ${Math.round((scanned / total) * 100)}%` : hits.length || /^[-\d]/.test(q) ? "" : "Nothing by that name here.";
  $("goto-list").replaceChildren(...hits.map(([d, m]) => el("button", { type: "button", onclick: () => { $("goto").close(); pickMarker(m); } }, m.label, el("span", { textContent: `${fmt(Math.round(d))} blocks away` }))));
}
const openGoto = () => { if (!state.world) return; $("goto").showModal(); $("goto-text").value = ""; listPlaces(); $("goto-text").focus(); };
$("find").onclick = openGoto;
$("goto-close").onclick = () => $("goto").close();
$("goto-text").oninput = listPlaces;
$("goto-form").onsubmit = (e) => {
  e.preventDefault();
  const n = $("goto-text").value.match(/-?\d+(\.\d+)?/g)?.map(Number);
  if (n?.length >= 2) return go(n[0], n.length > 2 ? n[2] : n[1]); // x z, or x y z
  $("goto-list").querySelector("button")?.click();
};

addEventListener("keydown", (e) => {
  if (e.target.matches("input, select, textarea") || e.ctrlKey || e.metaKey || e.altKey || document.querySelector("dialog[open]")) return;
  if (e.key === "Escape") {
    if (!$("viewer").hidden) return closeViewer();
    if (!$("spots").hidden) return openSpots(false);
    map.set({ sel: null });
    return setSelection(null);
  }
  if (!$("viewer").hidden) return;
  const k = e.key.toLowerCase();
  const tool = { h: "pan", r: "rect", c: "circle", l: "lasso" }[k];
  if (tool) setTool(tool);
  else if (k === "g") { e.preventDefault(); openGoto(); }
  else if (k === "f") $("spots-btn").click();
  else if (k === "i") showIcons(!map.showIcons);
  else if (k === "+" || k === "=") map.zoom(1.5);
  else if (k === "-") map.zoom(1 / 1.5);
});
addEventListener("resize", drawProfile);

// ------------------------------------------------------------------- start

setTool("rect");
showIcons(localStorage.getItem("quarry:icons") !== "off");
openTab($(localStorage.getItem("quarry:tab")) ?? tabs[0]);
document.fonts.load(`600 13px ${FONT}`).then(() => { map.draw(); drawProfile(); });
state.preset = "Landscape";
showOptions();
(async () => {
  const { worlds, blender } = await get("/api/worlds");
  if (!blender) {
    $("blender-note").hidden = false;
    $("blender-note").textContent = "Blender was not found. Start Quarry with --blender /path/to/blender, or export a scene folder and use the add-on.";
    $("blend").checked = false;
    $("raw").checked = true;
  }
  const last = localStorage.getItem("quarry:last");
  const pick = worlds.find((w) => w.path === last);
  if (last && pick) await openWorld(last);
  else await showWorlds();
})().catch((e) => toast(e.message, 12000));
