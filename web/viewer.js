// A small WebGL2 viewer for the preview mesh.

// Each face is one record, drawn as a fan of its four corners.
const VERT = `#version 300 es
layout(location=0) in vec3 p0;
layout(location=1) in vec3 p1;
layout(location=2) in vec3 p2;
layout(location=3) in vec3 p3;
layout(location=4) in vec4 uv01;
layout(location=5) in vec4 uv23;
layout(location=6) in vec4 tint;
layout(location=7) in uvec4 info;
layout(location=8) in vec4 nrm;
uniform mat4 proj;
out vec3 tex; out vec4 col; out vec3 n; flat out float water; out float dist;
void main() {
  int i = gl_VertexID;
  vec3 pos = i == 0 ? p0 : i == 1 ? p1 : i == 2 ? p2 : p3;
  vec2 uv = i == 0 ? uv01.xy : i == 1 ? uv01.zw : i == 2 ? uv23.xy : uv23.zw;
  gl_Position = proj * vec4(pos, 1.0);
  tex = vec3(uv, float(info.x + info.y * 256u));
  col = tint; n = nrm.xyz; water = float(info.w); dist = gl_Position.w;
}`;

const FRAG = `#version 300 es
precision highp float; precision highp sampler2DArray;
uniform sampler2DArray atlas;
uniform vec3 sun, sunColor, skyColor; uniform float solid;
in vec3 tex; in vec4 col; in vec3 n; flat in float water; in float dist;
out vec4 frag;
void main() {
  vec4 t = texture(atlas, tex);
  if (solid > 0.5) { if (t.a < 0.35) discard; t.a = 1.0; }
  else { t.a = water > 0.5 ? 0.72 : t.a; if (t.a < 0.02) discard; }
  vec3 m = normalize(gl_FrontFacing ? n : -n);
  // Crossed plant sheets are lit like the ground they grow from.
  if (abs(m.x) > 0.2 && abs(m.z) > 0.2) m = vec3(0.0, 1.0, 0.0);
  float d = max(dot(m, sun), 0.0);
  vec3 light = skyColor * (0.72 + 0.28 * m.y) + sunColor * d;
  vec3 c = t.rgb * col.rgb;
  light = mix(light, vec3(1.35), col.a * smoothstep(0.35, 0.8, max(t.r, max(t.g, t.b))));
  frag = vec4(c * light, t.a);
}`;

// Bytes in a face's record: corners, their places in the texture, and looks.
const FACE = 48 + 32 + 12;

// Top to bottom, in radians. Blender's cameras are given the same.
const FOV = 0.75;

export class Viewer {
  constructor(canvas) {
    this.c = canvas;
    this.cam = { yaw: 0.65, pitch: 0.62, dist: 100, at: [0, 0, 0] };
    this.time = 16;
    this.bind();
    new ResizeObserver(() => this.draw()).observe(canvas);
  }
  init() {
    if (this.gl) return true;
    const gl = this.c.getContext("webgl2", { antialias: true });
    if (!gl) return false;
    this.gl = gl;
    const p = (this.prog = gl.createProgram());
    for (const [k, src] of [[gl.VERTEX_SHADER, VERT], [gl.FRAGMENT_SHADER, FRAG]]) {
      const s = gl.createShader(k);
      gl.shaderSource(s, src);
      gl.compileShader(s);
      if (!gl.getShaderParameter(s, gl.COMPILE_STATUS)) throw new Error(gl.getShaderInfoLog(s));
      gl.attachShader(p, s);
    }
    gl.linkProgram(p);
    this.u = Object.fromEntries(["proj", "sun", "sunColor", "skyColor", "solid"].map((n) => [n, gl.getUniformLocation(p, n)]));
    return true;
  }

  load(buf, keepCamera) {
    if (!this.init()) throw new Error("This browser has no WebGL 2, which the preview needs.");
    const gl = this.gl;
    const n = new DataView(buf).getUint32(0, true);
    const head = JSON.parse(new TextDecoder().decode(new Uint8Array(buf, 4, n)));
    const px = head.layers * head.texSize ** 2 * 4;
    const max = gl.getParameter(gl.MAX_ARRAY_TEXTURE_LAYERS);
    if (head.layers > max) throw new Error(`This area uses ${head.layers} textures; your graphics card can preview ${max}.`);
    if (this.tex) gl.deleteTexture(this.tex);
    if (this.vbo) gl.deleteBuffer(this.vbo);
    for (const p of this.parts ?? []) gl.deleteVertexArray(p.vao);

    this.tex = gl.createTexture();
    gl.bindTexture(gl.TEXTURE_2D_ARRAY, this.tex);
    gl.texImage3D(gl.TEXTURE_2D_ARRAY, 0, gl.RGBA8, head.texSize, head.texSize, head.layers, 0, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array(buf, 4 + n, px));
    gl.generateMipmap(gl.TEXTURE_2D_ARRAY);
    gl.texParameteri(gl.TEXTURE_2D_ARRAY, gl.TEXTURE_MAG_FILTER, gl.NEAREST);
    gl.texParameteri(gl.TEXTURE_2D_ARRAY, gl.TEXTURE_MIN_FILTER, gl.NEAREST_MIPMAP_LINEAR);

    this.vbo = gl.createBuffer();
    gl.bindBuffer(gl.ARRAY_BUFFER, this.vbo);
    gl.bufferData(gl.ARRAY_BUFFER, new Uint8Array(buf, 4 + n + px), gl.STATIC_DRAW);
    // Solid faces come first, see-through ones after them. WebGL cannot begin in
    // the middle of a list, so each part gets its own way into it.
    this.parts = [[0, head.solid], [head.solid, head.faces - head.solid]].map(([first, count]) => {
      const vao = gl.createVertexArray(), at = first * FACE;
      gl.bindVertexArray(vao);
      for (let c = 0; c < 4; c++) gl.vertexAttribPointer(c, 3, gl.FLOAT, false, FACE, at + c * 12);
      gl.vertexAttribPointer(4, 4, gl.FLOAT, false, FACE, at + 48);
      gl.vertexAttribPointer(5, 4, gl.FLOAT, false, FACE, at + 64);
      gl.vertexAttribPointer(6, 4, gl.UNSIGNED_BYTE, true, FACE, at + 80);
      gl.vertexAttribIPointer(7, 4, gl.UNSIGNED_BYTE, FACE, at + 84);
      gl.vertexAttribPointer(8, 4, gl.BYTE, true, FACE, at + 88);
      for (let i = 0; i < 9; i++) {
        gl.enableVertexAttribArray(i);
        gl.vertexAttribDivisor(i, 1);
      }
      return { vao, count };
    });

    this.head = head;
    if (!keepCamera) {
      this.cam = this.fit(new Float32Array(buf, 4 + n + px), 0.65, 0.62);
    }
    this.draw();
    return head;
  }

  draw() {
    if (this.pending || !this.head) return;
    this.pending = requestAnimationFrame(() => {
      this.pending = null;
      this.paint();
    });
  }
  paint() {
    const gl = this.gl, r = this.c.getBoundingClientRect(), dpr = window.devicePixelRatio || 1;
    if (!r.width) return;
    this.c.width = r.width * dpr;
    this.c.height = r.height * dpr;
    gl.viewport(0, 0, this.c.width, this.c.height);
    const h = Math.sin(((this.time - 6) / 12) * Math.PI);
    const day = Math.min(1, Math.max(0, (h + 0.12) / 0.42));
    const mix = (a, b, t) => a.map((v, i) => v + (b[i] - v) * t);
    const dusk = Math.max(0, 1 - Math.abs(h - 0.04) * 4);
    const bg = mix(mix([0.06, 0.08, 0.16], [0.7, 0.8, 0.88], day), [0.9, 0.58, 0.4], dusk * 0.7);
    gl.clearColor(...bg, 1);
    gl.clear(gl.COLOR_BUFFER_BIT | gl.DEPTH_BUFFER_BIT);
    gl.enable(gl.DEPTH_TEST);
    gl.useProgram(this.prog);
    gl.bindTexture(gl.TEXTURE_2D_ARRAY, this.tex);

    const { yaw, pitch, dist, at } = this.cam;
    const dir = [Math.sin(yaw) * Math.cos(pitch), Math.sin(pitch), Math.cos(yaw) * Math.cos(pitch)];
    const eye = at.map((v, i) => v + dir[i] * dist);
    const near = Math.max(0.1, dist / 400), far = dist * 4 + 600;
    gl.uniformMatrix4fv(this.u.proj, false, mul(persp(FOV, r.width / r.height, near, far), look(eye, at)));
    const a = Math.max(Math.abs(h), 0.06) * 1.1, az = ((12 - this.time) / 12) * Math.PI + (h < 0 ? Math.PI : 0);
    gl.uniform3f(this.u.sun, Math.cos(a) * Math.sin(az), Math.sin(a), Math.cos(a) * Math.cos(az));
    gl.uniform3fv(this.u.sunColor, mix([0.1, 0.13, 0.24], mix([0.72, 0.68, 0.6], [0.8, 0.42, 0.2], dusk), day));
    gl.uniform3fv(this.u.skyColor, mix([0.16, 0.19, 0.3], [0.56, 0.6, 0.66], day));

    gl.blendFunc(gl.SRC_ALPHA, gl.ONE_MINUS_SRC_ALPHA);
    this.parts.forEach(({ vao, count }, clear) => {
      if (!count) return;
      (clear ? gl.enable : gl.disable).call(gl, gl.BLEND);
      gl.uniform1f(this.u.solid, clear ? 0 : 1);
      gl.bindVertexArray(vao);
      gl.drawArraysInstanced(gl.TRIANGLE_FAN, 0, 4, count);
    });
  }

  bind() {
    const c = this.c;
    let last = null;
    c.addEventListener("pointerdown", (e) => {
      c.focus({ preventScroll: true });
      this.stop();
      c.setPointerCapture(e.pointerId);
      last = [e.clientX, e.clientY, e.button || e.shiftKey];
    });
    c.addEventListener("pointermove", (e) => {
      if (!last) return;
      const dx = e.clientX - last[0], dy = e.clientY - last[1];
      [last[0], last[1]] = [e.clientX, e.clientY];
      if (last[2]) this.slide(-dx, dy);
      else {
        this.cam.yaw -= dx * 0.006;
        this.cam.pitch = Math.min(1.55, Math.max(-1.2, this.cam.pitch + dy * 0.006));
      }
      this.draw();
    });
    for (const ev of ["pointerup", "pointercancel"]) c.addEventListener(ev, () => (last = null));
    c.addEventListener("contextmenu", (e) => e.preventDefault());
    c.addEventListener("wheel", (e) => {
      e.preventDefault();
      this.stop();
      this.cam.dist = Math.min(6000, Math.max(1.5, this.cam.dist * Math.exp(e.deltaY * (e.deltaMode ? 0.05 : 0.0013))));
      this.draw();
    }, { passive: false });
    c.addEventListener("keydown", (e) => {
      if (e.ctrlKey || e.metaKey || e.altKey) return;
      const key = e.key.length === 1 ? e.key.toLowerCase() : e.key;
      if (key === "c") {
        e.preventDefault();
        return c.dispatchEvent(new CustomEvent("saveview"));
      }
      const m = { w: [0, 1, 0], s: [0, -1, 0], a: [-1, 0, 0], d: [1, 0, 0], q: [0, 0, -1], e: [0, 0, 1], ArrowUp: [0, 1, 0], ArrowDown: [0, -1, 0], ArrowLeft: [-1, 0, 0], ArrowRight: [1, 0, 0] }[key];
      if (!m) return;
      e.preventDefault();
      this.stop();
      const s = this.cam.dist * 0.05, { yaw, at } = this.cam;
      at[0] += (m[0] * Math.cos(yaw) - m[1] * Math.sin(yaw)) * s;
      at[1] += m[2] * s;
      at[2] += (-m[0] * Math.sin(yaw) - m[1] * Math.cos(yaw)) * s;
      this.draw();
    });
  }

  // Where the camera is and what it looks at, in the world's own coordinates.
  view() {
    const { yaw, pitch, dist, at } = this.cam, o = this.head?.origin ?? [0, 0, 0];
    const dir = [Math.sin(yaw) * Math.cos(pitch), Math.sin(pitch), Math.cos(yaw) * Math.cos(pitch)];
    // The picture is 16:9. In a narrower window the bright frame is cut from the
    // middle of the view, so the camera sees less from top to bottom than we do.
    const r = this.c.getBoundingClientRect(), narrow = Math.min(1, ((r.width / r.height) * 9) / 16);
    const fov = 2 * Math.atan(Math.tan(FOV / 2) * narrow);
    return { pos: at.map((v, i) => v + dir[i] * dist + o[i]), look: at.map((v, i) => v + o[i]), fov };
  }
  lookFrom(pos, look) {
    const o = this.head?.origin ?? [0, 0, 0];
    const d = pos.map((v, i) => v - look[i]), dist = Math.max(Math.hypot(...d), 0.01);
    this.cam = { yaw: Math.atan2(d[0], d[2]), pitch: Math.asin(d[1] / dist), dist, at: look.map((v, i) => v - o[i]) };
  }
  goTo(shot) {
    this.stop();
    this.lookFrom(shot.pos, shot.look);
    this.draw();
  }
  // Fly through saved views the way the camera in Blender will.
  play(shots, seconds, done) {
    this.stop();
    const t0 = performance.now(), last = shots.length - 1;
    const pick = (k, i) => shots[Math.min(last, Math.max(0, i))][k];
    const curve = (k, i, f) => [0, 1, 2].map((a) => {
      const [p0, p1, p2, p3] = [-1, 0, 1, 2].map((n) => pick(k, i + n)[a]);
      return 0.5 * (2 * p1 + (p2 - p0) * f + (2 * p0 - 5 * p1 + 4 * p2 - p3) * f * f + (3 * p1 - p0 - 3 * p2 + p3) * f ** 3);
    });
    const step = (now) => {
      const t = Math.min(last, (now - t0) / 1000 / seconds), i = Math.min(last - 1, Math.floor(t));
      this.lookFrom(curve("pos", i, t - i), curve("look", i, t - i));
      this.paint();
      if (t < last) this.playing = requestAnimationFrame(step);
      else { this.playing = null; done?.(); }
    };
    this.onStop = done;
    this.playing = requestAnimationFrame(step);
  }
  stop() {
    if (!this.playing) return;
    cancelAnimationFrame(this.playing);
    this.playing = null;
    this.onStop?.();
  }
  // Stand where the whole shape just fills the view.
  fit(data, yaw, pitch) {
    const right = [Math.cos(yaw), 0, -Math.sin(yaw)];
    const d = [Math.sin(yaw) * Math.cos(pitch), Math.sin(pitch), Math.cos(yaw) * Math.cos(pitch)];
    const up = [-Math.sin(yaw) * Math.sin(pitch), Math.cos(pitch), -Math.cos(yaw) * Math.sin(pitch)];
    const r = this.c.getBoundingClientRect(), ty = Math.tan(0.375), tx = (ty * r.width) / r.height;
    let [R, L, T, B, far, close] = Array(6).fill(-Infinity);
    const size = FACE / 4, corners = (data.length / size) * 4;
    const step = Math.max(1, Math.floor(corners / 400000));
    for (let c = 0; c < corners; c += step) {
      const i = (c >> 2) * size + (c & 3) * 3;
      const dot = (v) => v[0] * data[i] + v[1] * data[i + 1] + v[2] * data[i + 2];
      const x = dot(right), y = dot(up), z = dot(d);
      R = Math.max(R, tx * z + x); L = Math.max(L, tx * z - x);
      T = Math.max(T, ty * z + y); B = Math.max(B, ty * z - y);
      close = Math.max(close, z); far = Math.max(far, -z);
    }
    if (R === -Infinity) return { yaw, pitch, dist: 50, at: [0, 0, 0] };
    const mid = (close - far) / 2, x = (R - L) / 2, y = (T - B) / 2;
    const dist = Math.max((R + L) / 2 / tx, (T + B) / 2 / ty) - mid;
    return { yaw, pitch, dist: dist * 1.08 + 1, at: d.map((v, i) => v * mid + right[i] * x + up[i] * y) };
  }
  slide(dx, dy) {
    const { yaw, pitch, dist, at } = this.cam;
    const k = (dist * 0.79) / this.c.getBoundingClientRect().height;
    at[0] += (dx * Math.cos(yaw) - dy * Math.sin(pitch) * Math.sin(yaw)) * k;
    at[1] += dy * Math.cos(pitch) * k;
    at[2] += (-dx * Math.sin(yaw) - dy * Math.sin(pitch) * Math.cos(yaw)) * k;
  }
}

function persp(f, aspect, n, r) {
  const t = 1 / Math.tan(f / 2);
  return [t / aspect, 0, 0, 0, 0, t, 0, 0, 0, 0, (r + n) / (n - r), -1, 0, 0, (2 * r * n) / (n - r), 0];
}
function look(e, a) {
  const sub = (p, q) => p.map((v, i) => v - q[i]);
  const norm = (v) => { const l = Math.hypot(...v) || 1; return v.map((x) => x / l); };
  const cross = (p, q) => [p[1] * q[2] - p[2] * q[1], p[2] * q[0] - p[0] * q[2], p[0] * q[1] - p[1] * q[0]];
  const dot = (p, q) => p[0] * q[0] + p[1] * q[1] + p[2] * q[2];
  const z = norm(sub(e, a)), x = norm(cross([0, 1, 0], z)), y = cross(z, x);
  return [x[0], y[0], z[0], 0, x[1], y[1], z[1], 0, x[2], y[2], z[2], 0, -dot(x, e), -dot(y, e), -dot(z, e), 1];
}
function mul(a, b) {
  const o = new Float32Array(16);
  for (let c = 0; c < 4; c++) for (let r = 0; r < 4; r++) for (let k = 0; k < 4; k++) o[c * 4 + r] += a[k * 4 + r] * b[c * 4 + k];
  return o;
}
