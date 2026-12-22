// The map: tiles, selection drawing and everything the pointer does.

export const FONT = '"Red Hat Text", system-ui, sans-serif';
const BONE = "#ededed", DARK = "#161616";
const DETAIL = 32; // blocks per close-up tile

export class MapView {
  constructor(canvas, hooks) {
    this.c = canvas;
    this.g = canvas.getContext("2d");
    this.hooks = hooks;
    this.view = { x: 0, z: 0, s: 1 };
    this.world = null;
    this.style = "surface";
    this.ceil = "sky";
    this.tool = "rect";
    this.sel = null; // {x0,z0,x1,z1, polygon?}
    this.draft = null;
    this.markers = [];
    this.showMarkers = true; // structures
    this.showIcons = true; // any marker at all
    this.regions = new Set();
    this.tiles = new Map();
    this.queue = [];
    this.busy = 0;
    this.keys = new Set();
    this.hover = null;
    new ResizeObserver(() => this.resize()).observe(canvas);
    this.bind();
  }

  // ------------------------------------------------------------- state

  open(world, dim, regions, at) {
    this.world = world;
    this.dim = dim;
    // Which tiles hold anything, at each zoom level.
    this.levels = [0, 1, 2, 3, 4, 5].map((l) => new Set(regions.map(([x, z]) => (x >> l) + "," + (z >> l))));
    this.regions = this.levels[0];
    this.clearTiles();
    this.sel = null;
    this.view = at;
    this.draw();
  }
  clearTiles() {
    for (const t of this.tiles.values()) t.img?.close?.();
    this.tiles.clear();
    this.queue = [];
    this.draw();
  }
  set(props) {
    const fresh = ["style", "ceil"].some((k) => k in props && props[k] !== this[k]);
    Object.assign(this, props);
    fresh ? this.clearTiles() : this.draw();
  }
  resize() {
    const r = this.c.getBoundingClientRect();
    if (!r.width) return;
    this.dpr = window.devicePixelRatio || 1;
    this.w = r.width;
    this.h = r.height;
    this.c.width = Math.round(r.width * this.dpr);
    this.c.height = Math.round(r.height * this.dpr);
    this.draw();
  }
  toWorld(px, py) {
    const v = this.view;
    return [v.x + (px - this.w / 2) / v.s, v.z + (py - this.h / 2) / v.s];
  }
  toScreen(x, z) {
    const v = this.view;
    return [(x - v.x) * v.s + this.w / 2, (z - v.z) * v.s + this.h / 2];
  }
  zoom(f, px = this.w / 2, py = this.h / 2) {
    const [x, z] = this.toWorld(px, py);
    const v = this.view;
    v.s = Math.min(40, Math.max(1 / 40, v.s * f));
    v.x = x - (px - this.w / 2) / v.s;
    v.z = z - (py - this.h / 2) / v.s;
    this.moved();
  }
  frame(x0, z0, x1, z1, pad = 1.35) {
    const s = Math.min(this.w / ((x1 - x0 + 1) * pad), this.h / ((z1 - z0 + 1) * pad));
    this.view = { x: (x0 + x1 + 1) / 2, z: (z0 + z1 + 1) / 2, s: Math.min(16, Math.max(1 / 40, s)) };
    this.moved();
  }
  moved() {
    this.draw();
    this.hooks.moved?.(this.view);
  }

  // ------------------------------------------------------------- tiles

  tile(url, want) {
    let t = this.tiles.get(url);
    if (!t) {
      if (!want) return null;
      t = { state: "new" };
      this.tiles.set(url, t);
    }
    t.used = this.tick;
    if (t.again && want && performance.now() > t.again) { t.state = "new"; t.again = 0; }
    if (t.state === "new" && want) this.queue.push([want, url, t]);
    return t;
  }
  pump() {
    this.queue.sort((a, b) => a[0] - b[0]);
    while (this.busy < 6 && this.queue.length) {
      const [, url, t] = this.queue.shift();
      if (t.state !== "new") continue;
      t.state = "loading";
      this.busy++;
      fetch(url)
        .then(async (r) => {
          if (r.status === 200) {
            const old = t.img;
            t.img = await createImageBitmap(await r.blob());
            old?.close?.();
          }
          t.state = "done";
          if (r.headers.has("x-partial")) {
            t.again = performance.now() + 100;
            setTimeout(() => this.draw(), 120);
          }
        })
        .catch(() => (t.state = "done"))
        .finally(() => {
          this.busy--;
          this.hooks.loading?.(this.busy + this.queue.length);
          this.draw();
        });
    }
    this.hooks.loading?.(this.busy + this.queue.length);
    if (this.tiles.size > 500) {
      const old = [...this.tiles].filter(([, t]) => t.state === "done").sort((a, b) => a[1].used - b[1].used);
      for (const [k, t] of old.slice(0, 150)) {
        t.img?.close?.();
        this.tiles.delete(k);
      }
    }
  }
  drawTiles(span, url, test, want) {
    const g = this.g;
    const [x0, z0] = this.toWorld(0, 0);
    const [x1, z1] = this.toWorld(this.w, this.h);
    const a = [Math.floor(x0 / span), Math.floor(z0 / span), Math.floor(x1 / span), Math.floor(z1 / span)];
    if ((a[2] - a[0] + 1) * (a[3] - a[1] + 1) > 600) return;
    for (let tz = a[1]; tz <= a[3]; tz++)
      for (let tx = a[0]; tx <= a[2]; tx++) {
        if (!test(tx, tz)) continue;
        const far = Math.hypot((tx + 0.5) * span - this.view.x, (tz + 0.5) * span - this.view.z) / span;
        const t = this.tile(url(tx, tz), want && far + 0.01);
        if (!t?.img) continue;
        const [px, py] = this.toScreen(tx * span, tz * span);
        const [qx, qy] = this.toScreen((tx + 1) * span, (tz + 1) * span);
        const r = (v) => Math.round(v * this.dpr) / this.dpr;
        g.drawImage(t.img, r(px), r(py), r(qx) - r(px), r(qy) - r(py));
      }
  }

  draw() {
    if (this.pending) return;
    this.pending = requestAnimationFrame(() => {
      this.pending = null;
      this.paint();
    });
  }
  paint() {
    const g = this.g;
    if (!this.w) return;
    this.tick = (this.tick || 0) + 1;
    this.queue = [];
    g.setTransform(this.dpr, 0, 0, this.dpr, 0, 0);
    g.fillStyle = "#121212";
    g.fillRect(0, 0, this.w, this.h);
    this.floor();
    if (!this.world) return;
    const s = this.view.s * this.dpr;
    const base = `/api/w/${this.world}/${this.dim}`;
    const region = (l) => (tx, tz) => this.levels[l].has(tx + "," + tz);
    const lod = Math.min(5, Math.max(0, Math.ceil(-Math.log2(s) - 0.25)));
    const level = (l) => (tx, tz) => `${base}/tile/${this.style}/${this.ceil}/${l}/${tx}/${tz}`;
    g.imageSmoothingEnabled = s < 1;
    g.imageSmoothingQuality = "medium";
    // Whatever coarser or finer tiles are already here fill in while the right ones load.
    for (let l = Math.min(5, lod + 2); l > lod; l--) this.drawTiles(512 << l, level(l), region(l), 0);
    if (lod > 0) this.drawTiles(512 << (lod - 1), level(lod - 1), region(lod - 1), 0);
    this.drawTiles(512 << lod, level(lod), region(lod), 1);
    if (s >= 7 && this.style === "surface") {
      this.drawTiles(
        DETAIL,
        (tx, tz) => `${base}/detail/${this.ceil}/${tx}/${tz}`,
        (tx, tz) => this.regions.has(Math.floor(tx / 16) + "," + Math.floor(tz / 16)),
        1,
      );
    }
    this.pump();
    if (this.view.s >= 12) this.chunkLines();
    this.drawMarkers();
    this.drawSelection();
  }
  // Where nothing has been generated: a quiet checkerboard that shows the scale.
  floor() {
    const g = this.g;
    let step = 16;
    while (step * this.view.s < 40) step *= 4;
    g.fillStyle = "#171717";
    const [x0, z0] = this.toWorld(0, 0).map((v) => Math.floor(v / step));
    const [x1, z1] = this.toWorld(this.w, this.h).map((v) => Math.ceil(v / step));
    for (let i = x0; i < x1; i++) {
      for (let j = z0; j < z1; j++) {
        if ((i + j) & 1) continue;
        const [a, b] = this.toScreen(i * step, j * step).map(Math.round);
        const [c, d] = this.toScreen((i + 1) * step, (j + 1) * step).map(Math.round);
        g.fillRect(a, b, c - a, d - b);
      }
    }
  }
  chunkLines() {
    const g = this.g;
    g.strokeStyle = "rgb(0 0 0 / .22)";
    g.lineWidth = 1;
    g.beginPath();
    const [x0, z0] = this.toWorld(0, 0);
    const [x1, z1] = this.toWorld(this.w, this.h);
    for (let x = Math.ceil(x0 / 16) * 16; x < x1; x += 16) {
      const p = Math.round(this.toScreen(x, 0)[0]) + 0.5;
      g.moveTo(p, 0);
      g.lineTo(p, this.h);
    }
    for (let z = Math.ceil(z0 / 16) * 16; z < z1; z += 16) {
      const p = Math.round(this.toScreen(0, z)[1]) + 0.5;
      g.moveTo(0, p);
      g.lineTo(this.w, p);
    }
    g.stroke();
  }

  drawMarkers() {
    const g = this.g;
    this.hits = [];
    if (!this.showIcons) return;
    g.font = `600 12.5px ${FONT}`;
    g.textBaseline = "middle";
    g.textAlign = "left";
    const taken = [], written = [];
    for (const m of this.markers) {
      if (m.kind === "structure" && !this.showMarkers) continue;
      const [x, y] = this.toScreen(m.x, m.z);
      if (x < -80 || y < -30 || x > this.w + 80 || y > this.h + 30) continue;
      // Crowded maps keep the first marker and drop those on top of it.
      const room = m.kind === "structure" ? 17 : 0;
      if (room && taken.some(([a, b]) => Math.abs(a - x) < room && Math.abs(b - y) < room)) continue;
      taken.push([x, y]);
      const hot = this.hover === m;
      g.beginPath();
      if (m.kind === "player") {
        g.moveTo(x, y - 9);
        g.lineTo(x + 7, y + 7);
        g.lineTo(x, y + 3);
        g.lineTo(x - 7, y + 7);
        g.closePath();
      } else if (m.kind === "place") {
        g.arc(x, y, 4.5 + Math.min(4.5, Math.log10(1 + m.hours) * 2.2), 0, 7);
      } else if (m.kind === "spawn") {
        for (let i = 0; i < 10; i++) {
          const r = i % 2 ? 3.6 : 9, a = (i * Math.PI) / 5 - Math.PI / 2;
          g.lineTo(x + r * Math.cos(a), y + r * Math.sin(a));
        }
        g.closePath();
      } else {
        const r = hot ? 7 : 5.5;
        g.roundRect(x - r, y - r, r * 2, r * 2, 3);
      }
      g.lineWidth = hot ? 6 : 4;
      g.lineJoin = "round";
      g.strokeStyle = DARK;
      g.stroke();
      // Things underground are a shade darker than those on the surface.
      g.fillStyle = hot ? "#fff" : m.deep ? "#9c9c9c" : BONE;
      g.fill();
      this.hits.push([x, y, m]);
      if (hot || (m.kind !== "structure" && m.kind !== "place") || this.view.s > (m.kind === "place" ? 0.2 : 0.9)) {
        const w = g.measureText(m.label).width;
        // Leave out names that would cover another one.
        if (!hot && written.some(([a, b, c]) => Math.abs(b - y) < 24 && x < a + c + 32 && a < x + w + 32)) continue;
        written.push([x, y, w]);
        g.fillStyle = hot ? BONE : "rgb(22 22 22 / .88)";
        g.beginPath();
        g.roundRect(x + 13, y - 11, w + 16, 22, 7);
        g.fill();
        g.fillStyle = hot ? DARK : "#f4f4f4";
        g.fillText(m.label, x + 21, y + 1);
      }
    }
  }

  // --------------------------------------------------------- selection

  path(sel) {
    const p = new Path2D();
    if (sel.polygon) {
      sel.polygon.forEach(([x, z], i) => p[i ? "lineTo" : "moveTo"](...this.toScreen(x, z)));
      p.closePath();
    } else {
      const [a, b] = this.toScreen(sel.x0, sel.z0);
      const [c, d] = this.toScreen(sel.x1 + 1, sel.z1 + 1);
      p.rect(a, b, c - a, d - b);
    }
    return p;
  }
  drawSelection() {
    const sel = this.draft || this.sel;
    if (!sel) return;
    const g = this.g;
    const p = this.path(sel);
    const all = new Path2D();
    all.rect(0, 0, this.w, this.h);
    all.addPath(p);
    g.fillStyle = "rgb(12 12 12 / .52)";
    g.fill(all, "evenodd");
    // White on a dark edge, so it reads on sand and snow as well as on water.
    g.lineJoin = "round";
    g.lineWidth = 7;
    g.strokeStyle = "rgb(12 12 12 / .55)";
    g.stroke(p);
    g.lineWidth = 3;
    g.strokeStyle = "#fff";
    g.stroke(p);
    if (this.draft) return;
    for (const [x, y] of this.handles()) {
      g.beginPath();
      g.arc(x, y, 7, 0, 7);
      g.lineWidth = 4;
      g.strokeStyle = "rgb(12 12 12 / .55)";
      g.stroke();
      g.fillStyle = "#fff";
      g.fill();
    }
  }
  handles() {
    const s = this.sel;
    if (!s) return [];
    const [a, b] = this.toScreen(s.x0, s.z0);
    const [c, d] = this.toScreen(s.x1 + 1, s.z1 + 1);
    const mid = [(a + c) / 2, (b + d) / 2, "move", "move"];
    if (s.polygon) return [mid];
    const list = [
      [a, b, "x0 z0", "nwse-resize"], [c, b, "x1 z0", "nesw-resize"],
      [a, d, "x0 z1", "nesw-resize"], [c, d, "x1 z1", "nwse-resize"],
    ];
    if (c - a > 50) list.push([mid[0], b, "z0", "ns-resize"], [mid[0], d, "z1", "ns-resize"]);
    if (d - b > 50) list.push([a, mid[1], "x0", "ew-resize"], [c, mid[1], "x1", "ew-resize"]);
    if (c - a > 36 && d - b > 36) list.push(mid);
    return list;
  }
  handleAt(x, y) {
    return this.handles().find((h) => Math.abs(h[0] - x) < 10 && Math.abs(h[1] - y) < 10);
  }
  markerAt(x, y) {
    return this.hits?.findLast(([a, b]) => Math.hypot(a - x, b - y) < 11)?.[2];
  }

  // ----------------------------------------------------------- pointer

  bind() {
    const c = this.c;
    const pos = (e) => {
      const r = c.getBoundingClientRect();
      return [e.clientX - r.left, e.clientY - r.top];
    };
    const pointers = new Map();
    let drag = null;

    c.addEventListener("pointerdown", (e) => {
      c.focus({ preventScroll: true });
      c.setPointerCapture(e.pointerId);
      const [x, y] = pos(e);
      pointers.set(e.pointerId, [x, y]);
      if (pointers.size === 2) {
        this.draft = null;
        drag = { kind: "pinch" };
        return;
      }
      if (!this.world) return;
      const [wx, wz] = this.toWorld(x, y);
      const start = { x, y, wx, wz, view: { ...this.view } };
      const h = this.handleAt(x, y);
      if (e.button === 1 || e.button === 2 || this.keys.has(" ")) drag = { kind: "pan", ...start };
      else if (h) drag = { kind: "handle", edge: h[2], from: structuredClone(this.sel), ...start };
      else if (this.markerAt(x, y)) drag = { kind: "marker", marker: this.markerAt(x, y), ...start };
      else drag = { kind: this.tool, ...start, points: [[wx, wz]] };
      if (drag.kind === "pan") c.style.cursor = "grabbing";
    });

    c.addEventListener("pointermove", (e) => {
      const [x, y] = pos(e);
      if (pointers.has(e.pointerId)) {
        const before = [...pointers.values()];
        pointers.set(e.pointerId, [x, y]);
        if (drag?.kind === "pinch" && pointers.size === 2) {
          const now = [...pointers.values()];
          const len = (p) => Math.hypot(p[0][0] - p[1][0], p[0][1] - p[1][1]);
          const mx = (now[0][0] + now[1][0]) / 2, my = (now[0][1] + now[1][1]) / 2;
          this.view.x -= (mx - (before[0][0] + before[1][0]) / 2) / this.view.s;
          this.view.z -= (my - (before[0][1] + before[1][1]) / 2) / this.view.s;
          this.zoom(len(now) / Math.max(1, len(before)), mx, my);
          return;
        }
      }
      const [wx, wz] = this.toWorld(x, y);
      this.hooks.hover?.(Math.floor(wx), Math.floor(wz));
      if (!drag) {
        const h = this.handleAt(x, y);
        const m = h ? null : this.markerAt(x, y);
        if (m !== this.hover) {
          this.hover = m;
          this.draw();
        }
        c.style.cursor = h ? h[3] : m ? "pointer" : this.keys.has(" ") || this.tool === "pan" ? "grab" : "crosshair";
        return;
      }
      const far = Math.hypot(x - drag.x, y - drag.y) > 4;
      if (!far && !drag.on) return;
      drag.on = true;
      if (drag.kind === "pan" || drag.kind === "marker") {
        this.view.x = drag.view.x - (x - drag.x) / this.view.s;
        this.view.z = drag.view.z - (y - drag.y) / this.view.s;
        this.moved();
      } else if (drag.kind === "rect") {
        let [ax, az, bx, bz] = [drag.wx, drag.wz, wx, wz];
        if (e.shiftKey) {
          const d = Math.max(Math.abs(bx - ax), Math.abs(bz - az));
          bx = ax + d * Math.sign(bx - ax || 1);
          bz = az + d * Math.sign(bz - az || 1);
        }
        this.draft = this.hooks.snap(rect(ax, az, bx, bz));
        this.hooks.drafting?.(this.draft);
        this.draw();
      } else if (drag.kind === "circle") {
        const cx = Math.round(drag.wx * 2) / 2, cz = Math.round(drag.wz * 2) / 2;
        this.draft = circle(cx, cz, Math.max(1, Math.round(Math.hypot(wx - cx, wz - cz))));
        this.hooks.drafting?.(this.draft);
        this.draw();
      } else if (drag.kind === "lasso") {
        const last = drag.points.at(-1);
        if (Math.hypot(wx - last[0], wz - last[1]) * this.view.s > 5) drag.points.push([wx, wz]);
        if (drag.points.length > 2) this.draft = poly(drag.points);
        this.hooks.drafting?.(this.draft);
        this.draw();
      } else if (drag.kind === "handle") {
        const dx = Math.round(wx - drag.wx), dz = Math.round(wz - drag.wz);
        const s = structuredClone(drag.from);
        if (drag.edge === "move") {
          s.x0 += dx; s.x1 += dx; s.z0 += dz; s.z1 += dz;
          s.polygon = s.polygon?.map(([a, b]) => [a + dx, b + dz]);
        } else {
          for (const k of drag.edge.split(" ")) s[k] += k[0] === "x" ? dx : dz;
          if (s.x0 > s.x1) [s.x0, s.x1] = [s.x1, s.x0];
          if (s.z0 > s.z1) [s.z0, s.z1] = [s.z1, s.z0];
        }
        this.sel = this.hooks.snap(s);
        this.hooks.drafting?.(this.sel);
        this.draw();
      }
    });

    const up = (e) => {
      pointers.delete(e.pointerId);
      const d = drag;
      if (pointers.size) return;
      drag = null;
      c.style.cursor = "";
      if (!d || e.type === "pointercancel") {
        this.draft = null;
        return this.draw();
      }
      if (d.kind === "marker" && !d.on) this.hooks.marker?.(d.marker);
      if (this.draft) {
        this.sel = this.draft;
        this.draft = null;
        this.hooks.selected?.(this.sel);
      } else if (d.kind === "handle" && d.on) this.hooks.selected?.(this.sel, true);
      this.draw();
    };
    c.addEventListener("pointerup", up);
    c.addEventListener("pointercancel", up);
    c.addEventListener("pointerleave", () => this.hooks.hover?.(null));
    c.addEventListener("contextmenu", (e) => e.preventDefault());
    c.addEventListener("wheel", (e) => {
      e.preventDefault();
      this.zoom(Math.exp(-e.deltaY * (e.deltaMode ? 0.05 : 0.0016)), ...pos(e));
    }, { passive: false });
    c.addEventListener("keydown", (e) => {
      if (e.key === " ") e.preventDefault();
      this.keys.add(e.key);
      const step = { ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1] }[e.key];
      if (step) {
        e.preventDefault();
        this.view.x += (step[0] * 90) / this.view.s;
        this.view.z += (step[1] * 90) / this.view.s;
        this.moved();
      }
    });
    c.addEventListener("keyup", (e) => this.keys.delete(e.key));
    c.addEventListener("blur", () => this.keys.clear());
  }
}

const rect = (ax, az, bx, bz) => ({
  x0: Math.floor(Math.min(ax, bx)),
  z0: Math.floor(Math.min(az, bz)),
  x1: Math.floor(Math.max(ax, bx)),
  z1: Math.floor(Math.max(az, bz)),
});

function poly(points) {
  const xs = points.map((p) => p[0]), zs = points.map((p) => p[1]);
  return {
    x0: Math.floor(Math.min(...xs)),
    z0: Math.floor(Math.min(...zs)),
    x1: Math.ceil(Math.max(...xs)) - 1,
    z1: Math.ceil(Math.max(...zs)) - 1,
    polygon: points.map(([x, z]) => [+x.toFixed(2), +z.toFixed(2)]),
  };
}

const circle = (x, z, r) =>
  poly(Array.from({ length: 72 }, (_, i) => [x + r * Math.cos((i * Math.PI) / 36), z + r * Math.sin((i * Math.PI) / 36)]));
