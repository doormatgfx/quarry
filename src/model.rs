//! Turning block model JSON into quads. This mirrors what the game's own model
//! baker does: parents, texture variables, element and blockstate rotation, uvlock.

use crate::assets::{Assets, TexId, asset_path, full_id};
use rustc_hash::FxHashMap;
use serde::Serialize;
use serde_json::Value;

pub type V3 = [f32; 3];
pub type Mask = [u16; 16];

/// Direction indices used everywhere: down, up, north, south, west, east.
pub const DIRS: [[i32; 3]; 6] = [
    [0, -1, 0],
    [0, 1, 0],
    [0, 0, -1],
    [0, 0, 1],
    [-1, 0, 0],
    [1, 0, 0],
];
pub const fn opposite(d: usize) -> usize {
    d ^ 1
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Tint {
    None,
    Fixed([u8; 3]),
    Grass,
    Foliage,
    DryFoliage,
    Water,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Surface {
    Solid,
    Cutout,
    Translucent,
    Water,
}

/// How much a material reacts to the season control in Blender.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Plant {
    No,
    Grass,
    Leaf,
    Evergreen,
}

/// Random texture turns that the material makes, block by block, so that the
/// faces themselves can be joined.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Turns {
    #[default]
    No,
    /// Any of the four quarter turns.
    Quarter,
    /// Mirrored along either side, or both.
    Flips,
    MirrorU,
    MirrorV,
    /// Upright or upside down.
    Half,
    /// All eight ways a square fits on itself.
    Any,
}

#[derive(Clone, Debug)]
pub struct Quad {
    /// Corners in block space (0..1), counter-clockwise seen from the front.
    pub p: [V3; 4],
    pub uv: [[f32; 2]; 4],
    pub tex: TexId,
    pub tint_index: i32,
    pub tint: Tint,
    pub emit: u8,
    /// Which of the six directions the quad mostly faces.
    pub dir: u8,
    /// Set when the quad lies on the block's boundary in direction `dir`.
    pub boundary: bool,
    /// The part of the boundary it covers, one bit per texel-sized cell.
    pub mask: Mask,
    /// Covers the whole boundary with exactly one repeat of its texture.
    pub full: bool,
    /// A second texture painted over this one (grass side overlays).
    pub overlay: Option<(TexId, Tint)>,
    pub force_translucent: bool,
    // The rest is known once the quad has become part of a block.
    pub surface: Surface,
    pub plant: Plant,
    /// For a full face, how it wears its texture; see `turn_of`.
    pub turn: [i8; 6],
}

pub fn sub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
pub fn cross(a: V3, b: V3) -> V3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
pub fn dot(a: V3, b: V3) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
pub fn normal(p: &[V3; 4]) -> V3 {
    let n = cross(sub(p[2], p[0]), sub(p[3], p[1]));
    let l = dot(n, n).sqrt().max(1e-12);
    [n[0] / l, n[1] / l, n[2] / l]
}

/// Right-handed rotation about an axis, in degrees; exact for quarter turns.
pub fn rotate(p: V3, axis: usize, deg: f32) -> V3 {
    let (s, c) = match deg.rem_euclid(360.0) {
        0.0 => return p,
        90.0 => (1.0, 0.0),
        180.0 => (0.0, -1.0),
        270.0 => (-1.0, 0.0),
        d => d.to_radians().sin_cos(),
    };
    let (a, b) = ((axis + 1) % 3, (axis + 2) % 3);
    let mut q = p;
    q[a] = p[a] * c - p[b] * s;
    q[b] = p[a] * s + p[b] * c;
    q
}

impl Quad {
    pub fn new(p: [V3; 4], uv: [[f32; 2]; 4], tex: TexId) -> Self {
        let mut q = Quad {
            p,
            uv,
            tex,
            tint_index: -1,
            tint: Tint::None,
            emit: 0,
            dir: 0,
            boundary: false,
            mask: [0; 16],
            full: false,
            overlay: None,
            force_translucent: false,
            surface: Surface::Solid,
            plant: Plant::No,
            turn: [0; 6],
        };
        q.classify();
        q
    }

    /// Work out facing, boundary contact and coverage from the corner positions.
    pub fn classify(&mut self) {
        let n = normal(&self.p);
        let d = (0..6)
            .max_by(|&a, &b| {
                let f = |d: usize| dot(n, DIRS[d].map(|v| v as f32));
                f(a).total_cmp(&f(b))
            })
            .unwrap();
        self.dir = d as u8;
        self.boundary = false;
        self.full = false;
        self.mask = [0; 16];
        let axis = DIRS[d].iter().position(|&v| v != 0).unwrap();
        let plane = if DIRS[d][axis] > 0 { 1.0 } else { 0.0 };
        if self.p.iter().any(|p| (p[axis] - plane).abs() > 1e-4) {
            return;
        }
        let (a, b) = face_axes(axis);
        let lo = |k: usize| self.p.iter().map(|p| p[k]).fold(f32::MAX, f32::min);
        let hi = |k: usize| self.p.iter().map(|p| p[k]).fold(f32::MIN, f32::max);
        let (a0, a1, b0, b1) = (lo(a), hi(a), lo(b), hi(b));
        let on_rect = |p: &V3| {
            let near = |x: f32, y: f32| (x - y).abs() < 1e-4;
            (near(p[a], a0) || near(p[a], a1)) && (near(p[b], b0) || near(p[b], b1))
        };
        if !self.p.iter().all(on_rect) || a0 < -1e-4 || b0 < -1e-4 || a1 > 1.0001 || b1 > 1.0001 {
            return;
        }
        self.boundary = true;
        let span = |lo: f32, hi: f32| -> u16 {
            let (l, h) = (
                (lo * 16.0 + 1e-3).floor() as u32,
                (hi * 16.0 - 1e-3).ceil() as u32,
            );
            (((1u32 << h.min(16)) - 1) & !((1u32 << l.min(16)) - 1)) as u16
        };
        let (row, rows) = (span(a0, a1), span(b0, b1));
        for (i, m) in self.mask.iter_mut().enumerate() {
            if rows >> i & 1 == 1 {
                *m = row;
            }
        }
        // Coverage used for hiding neighbours must not be rounded up.
        let exact = |v: f32| ((v * 16.0).round() - v * 16.0).abs() < 1e-3;
        let uv_unit = self
            .uv
            .iter()
            .flatten()
            .all(|&t| t.abs() < 1e-5 || (t - 1.0).abs() < 1e-5)
            && self.uv[0] != self.uv[2]
            && self.uv[1] != self.uv[3];
        self.full = self.mask == [0xffff; 16] && [a0, a1, b0, b1].into_iter().all(exact) && uv_unit;
    }
}

/// How a whole block face wears its texture: the texture corner at the face's
/// origin, then the steps along its two axes.
pub fn turn_of(q: &Quad) -> Option<[i8; 6]> {
    let (a, b) = face_axes([1, 2, 0][q.dir as usize / 2]);
    let at = |x: f32, y: f32| {
        (0..4)
            .find(|&i| (q.p[i][a] - x).abs() < 0.01 && (q.p[i][b] - y).abs() < 0.01)
            .map(|i| q.uv[i])
    };
    let (o, u, v) = (at(0.0, 0.0)?, at(1.0, 0.0)?, at(0.0, 1.0)?);
    let r = |t: f32| t.round() as i8;
    Some([
        r(o[0]),
        r(o[1]),
        r(u[0] - o[0]),
        r(u[1] - o[1]),
        r(v[0] - o[0]),
        r(v[1] - o[1]),
    ])
}

/// In-plane axes for a boundary with the given normal axis. Both sides of a
/// boundary use the same axes, so their masks can be compared directly.
pub fn face_axes(axis: usize) -> (usize, usize) {
    match axis {
        0 => (2, 1),
        1 => (0, 2),
        _ => (0, 1),
    }
}

// ---------------------------------------------------------------- model files

#[derive(Clone, Default)]
pub struct RawModel {
    pub elements: Vec<Value>,
    pub textures: FxHashMap<String, Value>,
}

pub fn load(assets: &Assets, id: &str) -> RawModel {
    let mut out = RawModel::default();
    let mut next = Some(full_id(id));
    let mut have_elements = false;
    for _ in 0..32 {
        let Some(cur) = next.take() else { break };
        let Some(v) = assets.json(&asset_path(&cur, "models", "json")) else {
            break;
        };
        if let Some(t) = v.get("textures").and_then(Value::as_object) {
            for (k, t) in t {
                out.textures.entry(k.clone()).or_insert_with(|| t.clone());
            }
        }
        if !have_elements && let Some(e) = v.get("elements").and_then(Value::as_array) {
            out.elements = e.clone();
            have_elements = true;
        }
        next = v.get("parent").and_then(Value::as_str).map(full_id);
    }
    out
}

impl RawModel {
    /// Follow `#name` references to a texture id.
    pub fn texture(&self, name: &str) -> Option<(String, bool)> {
        let mut name = name.trim_start_matches('#').to_string();
        for _ in 0..16 {
            let v = self.textures.get(&name)?;
            let translucent = v
                .get("force_translucent")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let s = v
                .as_str()
                .or_else(|| v.get("sprite").and_then(Value::as_str))?;
            match s.strip_prefix('#') {
                Some(n) => name = n.to_string(),
                None => return Some((full_id(s), translucent)),
            }
        }
        None
    }
}

fn vec3(v: Option<&Value>) -> Option<V3> {
    let a = v?.as_array()?;
    let f = |i: usize| a.get(i)?.as_f64().map(|v| v as f32);
    Some([f(0)?, f(1)?, f(2)?])
}

const FACES: [&str; 6] = ["down", "up", "north", "south", "west", "east"];

fn face_corners(dir: usize, a: V3, b: V3) -> [V3; 4] {
    let [x0, y0, z0] = a;
    let [x1, y1, z1] = b;
    match dir {
        0 => [[x0, y0, z1], [x0, y0, z0], [x1, y0, z0], [x1, y0, z1]],
        1 => [[x0, y1, z0], [x0, y1, z1], [x1, y1, z1], [x1, y1, z0]],
        2 => [[x1, y1, z0], [x1, y0, z0], [x0, y0, z0], [x0, y1, z0]],
        3 => [[x0, y1, z1], [x0, y0, z1], [x1, y0, z1], [x1, y1, z1]],
        4 => [[x0, y1, z0], [x0, y0, z0], [x0, y0, z1], [x0, y1, z1]],
        _ => [[x1, y1, z1], [x1, y0, z1], [x1, y0, z0], [x1, y1, z0]],
    }
}

/// Default texture coordinates of a point on a face of the unit block.
fn project(dir: usize, p: V3) -> [f32; 2] {
    let [x, y, z] = p;
    match dir {
        0 => [x, 1.0 - z],
        1 => [x, z],
        2 => [1.0 - x, 1.0 - y],
        3 => [x, 1.0 - y],
        4 => [z, 1.0 - y],
        _ => [1.0 - z, 1.0 - y],
    }
}

fn unproject(dir: usize, uv: [f32; 2]) -> V3 {
    let [u, v] = uv;
    match dir {
        0 => [u, 0.0, 1.0 - v],
        1 => [u, 1.0, v],
        2 => [1.0 - u, 1.0 - v, 0.0],
        3 => [u, 1.0 - v, 1.0],
        4 => [0.0, 1.0 - v, u],
        _ => [1.0, 1.0 - v, 1.0 - u],
    }
}

fn rotate_dir(dir: usize, rot: [f32; 3]) -> usize {
    let n = blockstate_rotate(DIRS[dir].map(|v| v as f32 + 0.5), rot);
    DIRS.iter()
        .position(|d| (0..3).all(|i| (n[i] - 0.5 - d[i] as f32).abs() < 1e-3))
        .unwrap_or(dir)
}

/// Blockstate `x`/`y`/`z` rotation about the block centre.
fn blockstate_rotate(p: V3, [x, y, z]: [f32; 3]) -> V3 {
    let mut q = p.map(|v| v - 0.5);
    q = rotate(q, 2, -z);
    q = rotate(q, 0, -x);
    q = rotate(q, 1, -y);
    q.map(|v| v + 0.5)
}

fn element_rotate(mut p: V3, rot: &Value) -> V3 {
    let Some(origin) = vec3(rot.get("origin")) else {
        return p;
    };
    let f = |k: &str| rot.get(k).and_then(Value::as_f64).unwrap_or(0.0) as f32;
    let rescale = rot.get("rescale").and_then(Value::as_bool).unwrap_or(false);
    p = sub(p, origin);
    if let Some(axis) = rot.get("axis").and_then(Value::as_str) {
        let axis = match axis {
            "x" => 0,
            "y" => 1,
            _ => 2,
        };
        let angle = f("angle");
        p = rotate(p, axis, angle);
        if rescale {
            let a = angle.rem_euclid(90.0);
            let s = 1.0 / a.min(90.0 - a).to_radians().cos();
            for (i, v) in p.iter_mut().enumerate() {
                if i != axis {
                    *v *= s;
                }
            }
        }
    } else {
        for (axis, k) in ["x", "y", "z"].into_iter().enumerate() {
            p = rotate(p, axis, f(k));
        }
    }
    [p[0] + origin[0], p[1] + origin[1], p[2] + origin[2]]
}

/// Bake a model with a blockstate rotation into quads in block space.
pub fn bake(assets: &Assets, raw: &RawModel, rot: [f32; 3], uvlock: bool) -> Vec<Quad> {
    let mut out = Vec::new();
    for el in &raw.elements {
        let (Some(from), Some(to)) = (vec3(el.get("from")), vec3(el.get("to"))) else {
            continue;
        };
        let emission = el
            .get("light_emission")
            .and_then(Value::as_u64)
            .unwrap_or(0) as u8;
        let Some(faces) = el.get("faces").and_then(Value::as_object) else {
            continue;
        };
        for (fname, face) in faces {
            let Some(dir) = FACES.iter().position(|f| f == fname) else {
                continue;
            };
            let Some(tex) = face.get("texture").and_then(Value::as_str) else {
                continue;
            };
            let (tex, translucent) = match raw.texture(tex) {
                Some((id, t)) => (assets.texture(&id), t),
                None => (crate::assets::MISSING, false),
            };
            let corners = face_corners(dir, from, to);
            let r: Option<Vec<f32>> = face.get("uv").and_then(Value::as_array).map(|a| {
                a.iter()
                    .map(|v| v.as_f64().unwrap_or(0.0) as f32 / 16.0)
                    .collect()
            });
            let [u0, v0, u1, v1] = match r.as_deref() {
                Some(&[a, b, c, d]) => [a, b, c, d],
                _ => {
                    let a = project(dir, corners[0].map(|v| v / 16.0));
                    let b = project(dir, corners[2].map(|v| v / 16.0));
                    [a[0], a[1], b[0], b[1]]
                }
            };
            let turn = face
                .get("rotation")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .rem_euclid(360)
                / 90;
            let mut uv = [[0.0; 2]; 4];
            for (i, t) in uv.iter_mut().enumerate() {
                let j = (i + turn as usize) % 4;
                *t = [
                    if j == 0 || j == 1 { u0 } else { u1 },
                    if j == 0 || j == 3 { v0 } else { v1 },
                ];
            }
            if uvlock && rot != [0.0; 3] {
                let nd = rotate_dir(dir, rot);
                uv = uv.map(|t| project(nd, blockstate_rotate(unproject(dir, t), rot)));
                for t in uv.iter_mut().flatten() {
                    if (*t - t.round()).abs() < 1e-5 {
                        *t = t.round();
                    }
                }
            }
            let p = corners.map(|c| {
                let c = match el.get("rotation") {
                    Some(r) => element_rotate(c, r),
                    None => c,
                };
                blockstate_rotate(c.map(|v| v / 16.0), rot)
            });
            let mut q = Quad::new(p, uv, tex);
            // Faces with no area (edges of flat elements) would only be noise.
            let area = cross(sub(p[2], p[0]), sub(p[3], p[1]));
            if dot(area, area) < 1e-10 {
                continue;
            }
            q.tint_index = face.get("tintindex").and_then(Value::as_i64).unwrap_or(-1) as i32;
            q.emit = emission;
            q.force_translucent = translucent;
            out.push(q);
        }
    }
    out
}

/// Resolve quads that occupy the same spot. The game leans on back-face culling
/// and draw order there; in Blender they would flicker.
pub fn untangle(quads: &mut Vec<Quad>, assets: &Assets) {
    let close = |a: V3, b: V3| (0..3).all(|i| (a[i] - b[i]).abs() < 1e-4);
    let mut i = 0;
    while i < quads.len() {
        let mut j = i + 1;
        while j < quads.len() {
            let (a, b) = (&quads[i], &quads[j]);
            let same_spot = a.p.iter().all(|&c| b.p.iter().any(|&d| close(c, d)));
            if !same_spot {
                j += 1;
                continue;
            }
            let facing = dot(normal(&a.p), normal(&b.p)) > 0.0;
            if !facing {
                if a.tex == b.tex {
                    quads.remove(j); // two sides of one flat sheet
                } else {
                    for k in [i, j] {
                        nudge(&mut quads[k], 0.0008);
                    }
                    j += 1;
                }
                continue;
            }
            let uv_match = (0..4).all(|k| {
                let m = (0..4).find(|&m| close(a.p[k], b.p[m])).unwrap();
                (0..2).all(|c| (a.uv[k][c] - b.uv[m][c]).abs() < 1e-4)
            });
            let (ta, tb) = (assets.tex(a.tex), assets.tex(b.tex));
            let compatible = uv_match
                && a.overlay.is_none()
                && a.emit == b.emit
                && (ta.w, ta.h, ta.frames) == (tb.w, tb.h, 1);
            if tb.opaque {
                let b = quads.remove(j);
                quads[i] = b; // fully hides what is beneath it
            } else if compatible {
                let b = quads.remove(j);
                quads[i].overlay = Some((b.tex, b.tint));
            } else {
                nudge(&mut quads[j], 0.0015);
                j += 1;
            }
        }
        i += 1;
    }
}

fn nudge(q: &mut Quad, by: f32) {
    let n = normal(&q.p);
    for p in &mut q.p {
        for i in 0..3 {
            p[i] += n[i] * by;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projection_round_trips() {
        for d in 0..6 {
            let uv = [0.25, 0.75];
            let back = project(d, unproject(d, uv));
            assert!(
                (back[0] - uv[0]).abs() < 1e-6 && (back[1] - uv[1]).abs() < 1e-6,
                "dir {d}"
            );
        }
    }

    #[test]
    fn faces_point_outwards() {
        for d in 0..6 {
            let n = normal(&face_corners(d, [0.0; 3], [1.0; 3]));
            for i in 0..3 {
                assert!((n[i] - DIRS[d][i] as f32).abs() < 1e-6, "dir {d}: {n:?}");
            }
        }
    }

    #[test]
    fn blockstate_rotation_matches_the_game() {
        // y=90 turns north to east, x=90 tips up towards north.
        assert_eq!(rotate_dir(2, [0.0, 90.0, 0.0]), 5);
        assert_eq!(rotate_dir(1, [90.0, 0.0, 0.0]), 2);
    }

    #[test]
    fn full_and_partial_coverage() {
        let uv = [[0.0, 0.0], [0.0, 1.0], [1.0, 1.0], [1.0, 0.0]];
        let q = Quad::new(face_corners(1, [0.0; 3], [1.0; 3]), uv, 0);
        assert!(q.boundary && q.full && q.dir == 1);
        let half = Quad::new(face_corners(2, [0.0; 3], [1.0, 0.5, 1.0]), uv, 0);
        assert!(half.boundary && !half.full);
        assert_eq!(half.mask.iter().filter(|&&r| r == 0xffff).count(), 8);
        let inner = Quad::new(face_corners(1, [0.0; 3], [1.0, 0.5, 1.0]), uv, 0);
        assert!(!inner.boundary);
    }
}
