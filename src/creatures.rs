//! Players, mobs and free-standing decorations. The game draws these with
//! code, so their shapes are written out here as the same textured boxes, in
//! the game's own terms: sixteenths of a block, measured downwards from a point
//! a block and a half above the feet.

use crate::assets::{Assets, TexId};
use crate::blocks::Registry;
use crate::entity_models::dye;
use crate::mesh::Surface;
use crate::model::{Tint, V3, cross, dot, rotate, sub};
use crate::things::{Thing, flag, int, plain_text, text};
use serde_json::Value;

pub struct CFace {
    pub p: [V3; 4],
    pub uv: [[f32; 2]; 4],
    pub tex: TexId,
    pub tint: [u8; 3],
    /// Decided from the texture when not given.
    pub surface: Option<Surface>,
    pub emit: u8,
}

/// One thing that becomes an object of its own.
pub struct Figure {
    pub name: String,
    /// `Players`, `Creatures` or `Details`.
    pub kind: &'static str,
    /// Where it stands, relative to the selection.
    pub origin: V3,
    pub faces: Vec<CFace>,
    /// A name to float above it.
    pub label: Option<String>,
    pub height: f32,
}

/// A player as the world file remembers them.
#[derive(Clone, Debug, Default)]
pub struct Person {
    pub name: Option<String>,
    pub pos: [f64; 3],
    pub yaw: f32,
    pub pitch: f32,
    /// Their own skin and whether it has slim arms; a default one otherwise.
    pub skin: Option<(TexId, bool)>,
    /// Armour as item names: feet, legs, chest, head.
    pub armor: [Option<String>; 4],
    pub armor_tint: [Option<[u8; 3]>; 4],
}

// ------------------------------------------------------------------- boxes

#[derive(Clone, Copy)]
struct B {
    uv: [f32; 2],
    at: V3,
    size: V3,
    grow: f32,
    pivot: V3,
    rot: V3,
    mirror: bool,
    head: bool,
    layer: u8,
    parent: Option<(V3, V3)>,
}

fn bx(u: f32, v: f32, at: V3, size: V3) -> B {
    B {
        uv: [u, v],
        at,
        size,
        grow: 0.0,
        pivot: [0.0; 3],
        rot: [0.0; 3],
        mirror: false,
        head: false,
        layer: 0,
        parent: None,
    }
}

impl B {
    fn p(mut self, x: f32, y: f32, z: f32) -> Self {
        self.pivot = [x, y, z];
        self
    }
    fn r(mut self, x: f32, y: f32, z: f32) -> Self {
        self.rot = [x, y, z];
        self
    }
    fn g(mut self, grow: f32) -> Self {
        self.grow = grow;
        self
    }
    fn m(mut self) -> Self {
        self.mirror = true;
        self
    }
    fn h(mut self) -> Self {
        self.head = true;
        self
    }
    fn l(mut self, layer: u8) -> Self {
        self.layer = layer;
        self
    }
    fn par(mut self, pivot: V3, rot: V3) -> Self {
        self.parent = Some((pivot, rot));
        self
    }
}

#[derive(Clone, Copy)]
struct Skin {
    tex: TexId,
    size: [f32; 2],
    tint: [u8; 3],
    surface: Option<Surface>,
    emit: u8,
}

/// How a model's own space maps into the world.
#[derive(Clone, Copy)]
struct Frame {
    pos: V3,
    yaw: f32,
    scale: f32,
    /// Height of the model's origin above the feet, in blocks.
    lift: f32,
    /// A turn about the vertical inside model space (boats, minecarts).
    pre_yaw: f32,
    /// Young animals: head scale and where the head moves to.
    baby: Option<(f32, f32, f32)>,
    /// Models that shrink towards the ground: scale and shift.
    squash: Option<(f32, V3)>,
}

impl Frame {
    fn new(pos: V3, yaw: f32) -> Self {
        Self {
            pos,
            yaw,
            scale: 1.0,
            lift: 1.501,
            pre_yaw: 0.0,
            baby: None,
            squash: None,
        }
    }
    fn place(&self, mut q: V3, head: bool) -> V3 {
        if let Some((hs, y, z)) = self.baby {
            q = if head {
                [q[0] * hs, (q[1] + y) * hs, (q[2] + z) * hs]
            } else {
                [q[0] * 0.5, (q[1] + 24.0) * 0.5, q[2] * 0.5]
            };
        }
        if let Some((s, o)) = self.squash {
            q = [(q[0] + o[0]) * s, (q[1] + o[1]) * s, (q[2] + o[2]) * s];
        }
        q = rotate(q, 1, self.pre_yaw);
        let s = self.scale;
        let l = [-q[0] / 16.0 * s, (self.lift - q[1] / 16.0) * s, q[2] / 16.0 * s];
        let w = rotate(l, 1, 180.0 - self.yaw);
        [w[0] + self.pos[0], w[1] + self.pos[1], w[2] + self.pos[2]]
    }
}

fn turn(p: V3, r: V3) -> V3 {
    rotate(rotate(rotate(p, 0, r[0]), 1, r[1]), 2, r[2])
}

fn add(a: V3, b: V3) -> V3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

/// One of the game's model boxes, unwrapped onto its texture the way the game does.
fn cube(out: &mut Vec<CFace>, skin: &Skin, b: &B, f: &Frame) {
    let [w, h, d] = b.size;
    let (mut a, mut e) = (
        b.at.map(|v| v - b.grow),
        [b.at[0] + w + b.grow, b.at[1] + h + b.grow, b.at[2] + d + b.grow],
    );
    if b.mirror {
        std::mem::swap(&mut a[0], &mut e[0]);
    }
    let corner = |i: usize| -> V3 {
        let p = [[a[0], e[0]][i & 1], [a[1], e[1]][i >> 1 & 1], [a[2], e[2]][i >> 2 & 1]];
        let mut q = add(turn(p, b.rot), b.pivot);
        if let Some((pp, pr)) = b.parent {
            q = add(turn(q, pr), pp);
        }
        f.place(q, b.head)
    };
    let [u, v] = b.uv;
    let (f5, f6, f7) = (u + d, u + d + w, u + d + w + w);
    let (f8, f9) = (u + d + w + d, u + d + w + d + w);
    let (g10, g11, g12) = (v, v + d, v + d + h);
    let faces: [([usize; 4], [f32; 4], usize); 6] = [
        ([5, 4, 0, 1], [f5, g10, f6, g11], 1),
        ([3, 2, 6, 7], [f6, g11, f7, g10], 1),
        ([0, 4, 6, 2], [u, g11, f5, g12], 0),
        ([1, 0, 2, 3], [f5, g11, f6, g12], 2),
        ([5, 1, 3, 7], [f6, g11, f8, g12], 0),
        ([4, 5, 7, 6], [f8, g11, f9, g12], 2),
    ];
    let mid = {
        let (lo, hi) = (corner(0), corner(7));
        [(lo[0] + hi[0]) / 2.0, (lo[1] + hi[1]) / 2.0, (lo[2] + hi[2]) / 2.0]
    };
    // A box without thickness is a sheet: one face of it is enough.
    let flat = (0..3).find(|&i| b.size[i] == 0.0 && b.grow == 0.0);
    let mut sheet_done = false;
    for (idx, [u1, v1, u2, v2], axis) in faces {
        if flat.is_some_and(|fl| fl != axis) || flat == Some(axis) && sheet_done {
            continue;
        }
        sheet_done = true;
        let mut p = idx.map(corner);
        let mut uv = [[u2, v1], [u1, v1], [u1, v2], [u2, v2]].map(|[x, y]| [x / skin.size[0], y / skin.size[1]]);
        let n = cross(sub(p[2], p[0]), sub(p[3], p[1]));
        if dot(n, n) < 1e-12 {
            continue;
        }
        if flat.is_none() && dot(n, sub(p[0], mid)) < 0.0 {
            p.reverse();
            uv.reverse();
        }
        out.push(CFace {
            p,
            uv,
            tex: skin.tex,
            tint: skin.tint,
            surface: skin.surface,
            emit: skin.emit,
        });
    }
}

fn build(out: &mut Vec<CFace>, skins: &[Skin], parts: &[B], f: &Frame) {
    for b in parts {
        if let Some(s) = skins.get(b.layer as usize) {
            cube(out, s, b, f);
        }
    }
}

// ------------------------------------------------------------------ shapes

struct Pose {
    head: V3,
    body: V3,
    right_arm: V3,
    left_arm: V3,
    right_leg: V3,
    left_leg: V3,
}

impl Default for Pose {
    fn default() -> Self {
        Self {
            head: [0.0; 3],
            body: [0.0; 3],
            right_arm: [0.0; 3],
            left_arm: [0.0; 3],
            right_leg: [0.0; 3],
            left_leg: [0.0; 3],
        }
    }
}

/// The player shape. `arm` is 4, or 3 for slim skins; `outer` adds the hat,
/// jacket and sleeve layers of a skin; `old` is the 64×32 layout that mobs use,
/// where the left limbs are mirrored copies of the right ones.
fn humanoid(arm: f32, outer: bool, old: bool, grow: f32, pose: &Pose) -> Vec<B> {
    let ay = if arm == 3.0 { 2.5 } else { 2.0 };
    let (rx, lx) = if arm == 3.0 { (-2.0, -1.0) } else { (-3.0, -1.0) };
    let mut v = vec![
        bx(0.0, 0.0, [-4.0, -8.0, -4.0], [8.0, 8.0, 8.0]).g(grow).r(pose.head[0], pose.head[1], pose.head[2]).h(),
        bx(16.0, 16.0, [-4.0, 0.0, -2.0], [8.0, 12.0, 4.0]).g(grow).r(pose.body[0], pose.body[1], pose.body[2]),
        bx(40.0, 16.0, [rx, -2.0, -2.0], [arm, 12.0, 4.0]).g(grow).p(-5.0, ay, 0.0).r(pose.right_arm[0], pose.right_arm[1], pose.right_arm[2]),
        bx(0.0, 16.0, [-2.0, 0.0, -2.0], [4.0, 12.0, 4.0]).g(grow).p(-1.9, 12.0, 0.0).r(pose.right_leg[0], pose.right_leg[1], pose.right_leg[2]),
    ];
    let la = bx(0.0, 0.0, [lx, -2.0, -2.0], [arm, 12.0, 4.0]).g(grow).p(5.0, ay, 0.0).r(pose.left_arm[0], pose.left_arm[1], pose.left_arm[2]);
    let ll = bx(0.0, 0.0, [-2.0, 0.0, -2.0], [4.0, 12.0, 4.0]).g(grow).p(1.9, 12.0, 0.0).r(pose.left_leg[0], pose.left_leg[1], pose.left_leg[2]);
    if old {
        v.push(B { uv: [40.0, 16.0], ..la }.m());
        v.push(B { uv: [0.0, 16.0], ..ll }.m());
    } else {
        v.push(B { uv: [32.0, 48.0], ..la });
        v.push(B { uv: [16.0, 48.0], ..ll });
    }
    if outer {
        let over = |b: B, u: f32, w: f32, g: f32| B { uv: [u, w], grow: grow + g, ..b };
        v.push(over(v[0], 32.0, 0.0, 0.5));
        v.push(over(v[1], 16.0, 32.0, 0.25));
        v.push(over(v[2], 40.0, 32.0, 0.25));
        v.push(over(v[3], 0.0, 32.0, 0.25));
        v.push(over(v[4], 48.0, 48.0, 0.25));
        v.push(over(v[5], 0.0, 48.0, 0.25));
    } else if old {
        v.push(B { uv: [32.0, 0.0], grow: grow + 0.5, ..v[0] });
    }
    v
}

fn skeleton() -> Vec<B> {
    vec![
        bx(0.0, 0.0, [-4.0, -8.0, -4.0], [8.0, 8.0, 8.0]).h(),
        bx(16.0, 16.0, [-4.0, 0.0, -2.0], [8.0, 12.0, 4.0]),
        bx(40.0, 16.0, [-1.0, -2.0, -1.0], [2.0, 12.0, 2.0]).p(-5.0, 2.0, 0.0),
        bx(40.0, 16.0, [-1.0, -2.0, -1.0], [2.0, 12.0, 2.0]).p(5.0, 2.0, 0.0).m(),
        bx(0.0, 16.0, [-1.0, 0.0, -1.0], [2.0, 12.0, 2.0]).p(-2.0, 12.0, 0.0),
        bx(0.0, 16.0, [-1.0, 0.0, -1.0], [2.0, 12.0, 2.0]).p(2.0, 12.0, 0.0).m(),
    ]
}

fn creeper() -> Vec<B> {
    let leg = |x: f32, z: f32| bx(0.0, 16.0, [-2.0, 0.0, -2.0], [4.0, 6.0, 4.0]).p(x, 18.0, z);
    vec![
        bx(0.0, 0.0, [-4.0, -8.0, -4.0], [8.0, 8.0, 8.0]).p(0.0, 6.0, 0.0).h(),
        bx(16.0, 16.0, [-4.0, 0.0, -2.0], [8.0, 12.0, 4.0]).p(0.0, 6.0, 0.0),
        leg(-2.0, 4.0),
        leg(2.0, 4.0),
        leg(-2.0, -4.0),
        leg(2.0, -4.0),
    ]
}

fn four_legs(u: f32, v: f32, h: f32, y: f32, x: f32, back: f32, front: f32) -> Vec<B> {
    let leg = |x: f32, z: f32| bx(u, v, [-2.0, 0.0, -2.0], [4.0, h, 4.0]).p(x, y, z);
    vec![leg(-x, back), leg(x, back), leg(-x, front), leg(x, front)]
}

fn pig() -> Vec<B> {
    let mut v = vec![
        bx(0.0, 0.0, [-4.0, -4.0, -8.0], [8.0, 8.0, 8.0]).p(0.0, 12.0, -6.0).h(),
        bx(16.0, 16.0, [-2.0, 0.0, -9.0], [4.0, 3.0, 1.0]).p(0.0, 12.0, -6.0).h(),
        bx(28.0, 8.0, [-5.0, -10.0, -7.0], [10.0, 16.0, 8.0]).p(0.0, 11.0, 2.0).r(90.0, 0.0, 0.0),
    ];
    v.extend(four_legs(0.0, 16.0, 6.0, 18.0, 3.0, 7.0, -5.0));
    v
}

fn cow() -> Vec<B> {
    let mut v = vec![
        bx(0.0, 0.0, [-4.0, -4.0, -6.0], [8.0, 8.0, 6.0]).p(0.0, 4.0, -8.0).h(),
        bx(22.0, 0.0, [-5.0, -5.0, -4.0], [1.0, 3.0, 1.0]).p(0.0, 4.0, -8.0).h(),
        bx(22.0, 0.0, [4.0, -5.0, -4.0], [1.0, 3.0, 1.0]).p(0.0, 4.0, -8.0).h(),
        bx(18.0, 4.0, [-6.0, -10.0, -7.0], [12.0, 18.0, 10.0]).p(0.0, 5.0, 2.0).r(90.0, 0.0, 0.0),
        bx(52.0, 0.0, [-2.0, 2.0, -8.0], [4.0, 6.0, 1.0]).p(0.0, 5.0, 2.0).r(90.0, 0.0, 0.0),
    ];
    v.extend(four_legs(0.0, 16.0, 12.0, 12.0, 4.0, 7.0, -6.0));
    v
}

fn sheep(wool: bool) -> Vec<B> {
    let mut v = vec![
        bx(0.0, 0.0, [-3.0, -4.0, -6.0], [6.0, 6.0, 8.0]).p(0.0, 6.0, -8.0).h(),
        bx(28.0, 8.0, [-4.0, -10.0, -7.0], [8.0, 16.0, 6.0]).p(0.0, 5.0, 2.0).r(90.0, 0.0, 0.0),
    ];
    v.extend(four_legs(0.0, 16.0, 12.0, 12.0, 3.0, 7.0, -5.0));
    if wool {
        v.push(bx(0.0, 0.0, [-3.0, -4.0, -4.0], [6.0, 6.0, 6.0]).p(0.0, 6.0, -8.0).g(0.6).h().l(1));
        v.push(bx(28.0, 8.0, [-4.0, -10.0, -7.0], [8.0, 16.0, 6.0]).p(0.0, 5.0, 2.0).r(90.0, 0.0, 0.0).g(1.75).l(1));
        v.extend(four_legs(0.0, 16.0, 6.0, 12.0, 3.0, 7.0, -5.0).into_iter().map(|b| b.g(0.5).l(1)));
    }
    v
}

fn chicken() -> Vec<B> {
    vec![
        bx(0.0, 0.0, [-2.0, -6.0, -2.0], [4.0, 6.0, 3.0]).p(0.0, 15.0, -4.0).h(),
        bx(14.0, 0.0, [-2.0, -4.0, -4.0], [4.0, 2.0, 2.0]).p(0.0, 15.0, -4.0).h(),
        bx(14.0, 4.0, [-1.0, -2.0, -3.0], [2.0, 2.0, 2.0]).p(0.0, 15.0, -4.0).h(),
        bx(0.0, 9.0, [-3.0, -4.0, -3.0], [6.0, 8.0, 6.0]).p(0.0, 16.0, 0.0).r(90.0, 0.0, 0.0),
        bx(26.0, 0.0, [-1.0, 0.0, -3.0], [3.0, 5.0, 3.0]).p(-2.0, 19.0, 1.0),
        bx(26.0, 0.0, [-1.0, 0.0, -3.0], [3.0, 5.0, 3.0]).p(1.0, 19.0, 1.0),
        bx(24.0, 13.0, [0.0, 0.0, -3.0], [1.0, 4.0, 6.0]).p(-4.0, 13.0, 0.0),
        bx(24.0, 13.0, [-1.0, 0.0, -3.0], [1.0, 4.0, 6.0]).p(4.0, 13.0, 0.0),
    ]
}

fn villager(zombie: bool) -> Vec<B> {
    let mut v = vec![
        bx(0.0, 0.0, [-4.0, -10.0, -4.0], [8.0, 10.0, 8.0]).h(),
        bx(24.0, 0.0, [-1.0, -1.0, -6.0], [2.0, 4.0, 2.0]).p(0.0, -2.0, 0.0).h(),
        bx(32.0, 0.0, [-4.0, -10.0, -4.0], [8.0, 10.0, 8.0]).g(0.51).h(),
        bx(30.0, 47.0, [-8.0, -8.0, -6.0], [16.0, 16.0, 1.0]).r(-90.0, 0.0, 0.0).h(),
        bx(16.0, 20.0, [-4.0, 0.0, -3.0], [8.0, 12.0, 6.0]),
        bx(0.0, 38.0, [-4.0, 0.0, -3.0], [8.0, 20.0, 6.0]).g(if zombie { 0.05 } else { 0.5 }),
        bx(0.0, 22.0, [-2.0, 0.0, -2.0], [4.0, 12.0, 4.0]).p(-2.0, 12.0, 0.0),
        bx(0.0, 22.0, [-2.0, 0.0, -2.0], [4.0, 12.0, 4.0]).p(2.0, 12.0, 0.0).m(),
    ];
    if zombie {
        v.push(bx(44.0, 22.0, [-3.0, -2.0, -2.0], [4.0, 12.0, 4.0]).p(-5.0, 2.0, 0.0).r(-85.0, 0.0, 0.0));
        v.push(bx(44.0, 22.0, [-1.0, -2.0, -2.0], [4.0, 12.0, 4.0]).p(5.0, 2.0, 0.0).r(-85.0, 0.0, 0.0).m());
    } else {
        let fold = |b: B| b.p(0.0, 3.0, -1.0).r(-43.0, 0.0, 0.0);
        v.push(fold(bx(44.0, 22.0, [-8.0, -2.0, -2.0], [4.0, 8.0, 4.0])));
        v.push(fold(bx(44.0, 22.0, [4.0, -2.0, -2.0], [4.0, 8.0, 4.0])).m());
        v.push(fold(bx(40.0, 38.0, [-4.0, 2.0, -2.0], [8.0, 4.0, 4.0])));
    }
    v
}

fn witch_hat() -> Vec<B> {
    vec![
        bx(0.0, 64.0, [0.0, 0.0, 0.0], [10.0, 2.0, 10.0]).p(-5.0, -10.03, -5.0).h(),
        bx(0.0, 76.0, [0.0, 0.0, 0.0], [7.0, 4.0, 7.0]).p(-3.25, -14.03, -3.0).r(-3.0, 0.0, 1.5).h(),
        bx(0.0, 87.0, [0.0, 0.0, 0.0], [4.0, 4.0, 4.0]).p(-1.5, -18.03, -1.0).r(-6.0, 0.0, 3.0).h(),
        bx(0.0, 95.0, [0.0, 0.0, 0.0], [1.0, 2.0, 1.0]).g(0.25).p(0.25, -20.0, 1.0).r(-12.0, 0.0, 6.0).h(),
    ]
}

fn iron_golem() -> Vec<B> {
    vec![
        bx(0.0, 0.0, [-4.0, -12.0, -5.5], [8.0, 10.0, 8.0]).p(0.0, -7.0, -2.0).h(),
        bx(24.0, 0.0, [-1.0, -5.0, -7.5], [2.0, 4.0, 2.0]).p(0.0, -7.0, -2.0).h(),
        bx(0.0, 40.0, [-9.0, -2.0, -6.0], [18.0, 12.0, 11.0]).p(0.0, -7.0, 0.0),
        bx(0.0, 70.0, [-4.5, 10.0, -3.0], [9.0, 5.0, 6.0]).g(0.5).p(0.0, -7.0, 0.0),
        bx(60.0, 21.0, [-13.0, -2.5, -3.0], [4.0, 30.0, 6.0]).p(0.0, -7.0, 0.0),
        bx(60.0, 58.0, [9.0, -2.5, -3.0], [4.0, 30.0, 6.0]).p(0.0, -7.0, 0.0),
        bx(37.0, 0.0, [-3.5, -3.0, -3.0], [6.0, 16.0, 5.0]).p(-4.0, 11.0, 0.0),
        bx(60.0, 0.0, [-3.5, -3.0, -3.0], [6.0, 16.0, 5.0]).p(5.0, 11.0, 0.0).m(),
    ]
}

fn spider() -> Vec<B> {
    let mut v = vec![
        bx(32.0, 4.0, [-4.0, -4.0, -8.0], [8.0, 8.0, 8.0]).p(0.0, 15.0, -3.0).h(),
        bx(0.0, 0.0, [-3.0, -3.0, -3.0], [6.0, 6.0, 6.0]).p(0.0, 15.0, 0.0),
        bx(0.0, 12.0, [-5.0, -4.0, -6.0], [10.0, 8.0, 12.0]).p(0.0, 15.0, 9.0),
    ];
    for (z, yaw, roll) in [(2.0, 45.0, 45.0), (1.0, 22.5, 33.3), (0.0, -22.5, 33.3), (-1.0, -45.0, 45.0)] {
        v.push(bx(18.0, 0.0, [-15.0, -1.0, -1.0], [16.0, 2.0, 2.0]).p(-4.0, 15.0, z).r(0.0, yaw, -roll));
        v.push(bx(18.0, 0.0, [-1.0, -1.0, -1.0], [16.0, 2.0, 2.0]).p(4.0, 15.0, z).r(0.0, -yaw, roll));
    }
    v
}

fn enderman() -> Vec<B> {
    vec![
        bx(0.0, 0.0, [-4.0, -8.0, -4.0], [8.0, 8.0, 8.0]).p(0.0, -13.0, 0.0).h(),
        bx(0.0, 16.0, [-4.0, -8.0, -4.0], [8.0, 8.0, 8.0]).g(-0.5).p(0.0, -13.0, 0.0).h(),
        bx(32.0, 16.0, [-4.0, 0.0, -2.0], [8.0, 12.0, 4.0]).p(0.0, -14.0, 0.0),
        bx(56.0, 0.0, [-1.0, -2.0, -1.0], [2.0, 30.0, 2.0]).p(-5.0, -12.0, 0.0),
        bx(56.0, 0.0, [-1.0, -2.0, -1.0], [2.0, 30.0, 2.0]).p(5.0, -12.0, 0.0).m(),
        bx(56.0, 0.0, [-1.0, 0.0, -1.0], [2.0, 30.0, 2.0]).p(-2.0, -5.0, 0.0),
        bx(56.0, 0.0, [-1.0, 0.0, -1.0], [2.0, 30.0, 2.0]).p(2.0, -5.0, 0.0).m(),
    ]
}

fn wolf() -> Vec<B> {
    let leg = |x: f32, z: f32| bx(0.0, 18.0, [0.0, 0.0, -1.0], [2.0, 8.0, 2.0]).p(x, 16.0, z);
    vec![
        bx(0.0, 0.0, [-2.0, -3.0, -2.0], [6.0, 6.0, 4.0]).p(-1.0, 13.5, -7.0).h(),
        bx(16.0, 14.0, [-2.0, -5.0, 0.0], [2.0, 2.0, 1.0]).p(-1.0, 13.5, -7.0).h(),
        bx(16.0, 14.0, [2.0, -5.0, 0.0], [2.0, 2.0, 1.0]).p(-1.0, 13.5, -7.0).h(),
        bx(0.0, 10.0, [-0.5, 0.0, -5.0], [3.0, 3.0, 4.0]).p(-1.0, 13.5, -7.0).h(),
        bx(18.0, 14.0, [-3.0, -2.0, -3.0], [6.0, 9.0, 6.0]).p(0.0, 14.0, 2.0).r(90.0, 0.0, 0.0),
        bx(21.0, 0.0, [-3.0, -3.0, -3.0], [8.0, 6.0, 7.0]).p(-1.0, 14.0, -3.0).r(90.0, 0.0, 0.0),
        leg(-2.5, 7.0),
        leg(0.5, 7.0),
        leg(-2.5, -4.0),
        leg(0.5, -4.0),
        bx(9.0, 18.0, [0.0, 0.0, -1.0], [2.0, 8.0, 2.0]).p(-1.0, 12.0, 8.0).r(36.0, 0.0, 0.0),
    ]
}

fn cat() -> Vec<B> {
    vec![
        bx(0.0, 0.0, [-2.5, -2.0, -3.0], [5.0, 4.0, 5.0]).p(0.0, 15.0, -9.0).h(),
        bx(0.0, 24.0, [-1.5, 0.0, -4.0], [3.0, 2.0, 2.0]).p(0.0, 15.0, -9.0).h(),
        bx(0.0, 10.0, [-2.0, -3.0, 0.0], [1.0, 1.0, 2.0]).p(0.0, 15.0, -9.0).h(),
        bx(6.0, 10.0, [1.0, -3.0, 0.0], [1.0, 1.0, 2.0]).p(0.0, 15.0, -9.0).h(),
        bx(20.0, 0.0, [-2.0, 3.0, -8.0], [4.0, 16.0, 6.0]).p(0.0, 12.0, -10.0).r(90.0, 0.0, 0.0),
        bx(0.0, 15.0, [-0.5, 0.0, 0.0], [1.0, 8.0, 1.0]).p(0.0, 15.0, 8.0).r(52.0, 0.0, 0.0),
        bx(4.0, 15.0, [-0.5, 0.0, 0.0], [1.0, 8.0, 1.0]).p(0.0, 20.0, 14.0).r(82.0, 0.0, 0.0),
        bx(8.0, 13.0, [-1.0, 0.0, 1.0], [2.0, 6.0, 2.0]).p(1.1, 18.0, 5.0),
        bx(8.0, 13.0, [-1.0, 0.0, 1.0], [2.0, 6.0, 2.0]).p(-1.1, 18.0, 5.0),
        bx(40.0, 0.0, [-1.0, 0.0, 0.0], [2.0, 10.0, 2.0]).p(1.2, 14.1, -5.0),
        bx(40.0, 0.0, [-1.0, 0.0, 0.0], [2.0, 10.0, 2.0]).p(-1.2, 14.1, -5.0),
    ]
}

fn rabbit() -> Vec<B> {
    vec![
        bx(26.0, 24.0, [-1.0, 5.5, -3.7], [2.0, 1.0, 7.0]).p(3.0, 17.5, 3.7),
        bx(8.0, 24.0, [-1.0, 5.5, -3.7], [2.0, 1.0, 7.0]).p(-3.0, 17.5, 3.7),
        bx(30.0, 15.0, [-1.0, 0.0, 0.0], [2.0, 4.0, 5.0]).p(3.0, 17.5, 3.7).r(-20.0, 0.0, 0.0),
        bx(16.0, 15.0, [-1.0, 0.0, 0.0], [2.0, 4.0, 5.0]).p(-3.0, 17.5, 3.7).r(-20.0, 0.0, 0.0),
        bx(0.0, 0.0, [-3.0, -2.0, -10.0], [6.0, 5.0, 10.0]).p(0.0, 19.0, 8.0).r(-20.0, 0.0, 0.0),
        bx(8.0, 15.0, [-1.0, 0.0, -1.0], [2.0, 7.0, 2.0]).p(3.0, 17.0, -1.0).r(-10.0, 0.0, 0.0),
        bx(0.0, 15.0, [-1.0, 0.0, -1.0], [2.0, 7.0, 2.0]).p(-3.0, 17.0, -1.0).r(-10.0, 0.0, 0.0),
        bx(32.0, 0.0, [-2.5, -4.0, -5.0], [5.0, 4.0, 5.0]).p(0.0, 16.0, -1.0),
        bx(52.0, 0.0, [-2.5, -9.0, -1.0], [2.0, 5.0, 1.0]).p(0.0, 16.0, -1.0).r(0.0, -15.0, 0.0),
        bx(58.0, 0.0, [0.5, -9.0, -1.0], [2.0, 5.0, 1.0]).p(0.0, 16.0, -1.0).r(0.0, 15.0, 0.0),
        bx(52.0, 6.0, [-1.5, -1.5, 0.0], [3.0, 3.0, 2.0]).p(0.0, 20.0, 7.0).r(-20.0, 0.0, 0.0),
        bx(32.0, 9.0, [-0.5, -2.5, -5.5], [1.0, 1.0, 1.0]).p(0.0, 16.0, -1.0),
    ]
}

fn squid() -> Vec<B> {
    let mut v = vec![bx(0.0, 0.0, [-6.0, -8.0, -6.0], [12.0, 16.0, 12.0]).p(0.0, 8.0, 0.0)];
    for i in 0..8 {
        let a = i as f32 * std::f32::consts::TAU / 8.0;
        v.push(
            bx(48.0, 0.0, [-1.0, 0.0, -1.0], [2.0, 18.0, 2.0])
                .p(a.cos() * 5.0, 15.0, a.sin() * 5.0)
                .r(0.0, 90.0 - a.to_degrees(), 0.0),
        );
    }
    v
}

fn horse(long_ears: bool) -> Vec<B> {
    let neck = ([0.0, 4.0, -12.0], [30.0, 0.0, 0.0]);
    let on_neck = |b: B| b.par(neck.0, neck.1).h();
    let mut v = vec![
        bx(0.0, 32.0, [-5.0, -8.0, -17.0], [10.0, 10.0, 22.0]).g(0.05).p(0.0, 11.0, 5.0),
        on_neck(bx(0.0, 35.0, [-2.05, -6.0, -2.0], [4.0, 12.0, 7.0])),
        on_neck(bx(0.0, 13.0, [-3.0, -11.0, -2.0], [6.0, 5.0, 7.0])),
        on_neck(bx(56.0, 36.0, [-1.0, -11.0, 5.01], [2.0, 16.0, 2.0])),
        on_neck(bx(0.0, 25.0, [-2.0, -11.0, -7.0], [4.0, 5.0, 5.0])),
        on_neck(bx(19.0, 16.0, [0.55, -13.0, 4.0], [2.0, 3.0, 1.0])),
        on_neck(bx(19.0, 16.0, [-2.55, -13.0, 4.0], [2.0, 3.0, 1.0])),
        bx(48.0, 21.0, [-3.0, -1.01, -1.0], [4.0, 11.0, 4.0]).p(4.0, 14.0, 7.0).m(),
        bx(48.0, 21.0, [-1.0, -1.01, -1.0], [4.0, 11.0, 4.0]).p(-4.0, 14.0, 7.0),
        bx(48.0, 21.0, [-3.0, -1.01, -1.9], [4.0, 11.0, 4.0]).p(4.0, 14.0, -12.0).m(),
        bx(48.0, 21.0, [-1.0, -1.01, -1.9], [4.0, 11.0, 4.0]).p(-4.0, 14.0, -12.0),
        bx(42.0, 36.0, [-1.5, 0.0, 0.0], [3.0, 14.0, 4.0]).p(0.0, 6.0, 7.0).r(30.0, 0.0, 0.0),
    ];
    if long_ears {
        v.push(on_neck(bx(0.0, 12.0, [-1.0, -7.0, 0.0], [2.0, 7.0, 1.0]).p(1.25, -10.0, 4.0).r(15.0, 0.0, 15.0)));
        v.push(on_neck(bx(0.0, 12.0, [-1.0, -7.0, 0.0], [2.0, 7.0, 1.0]).p(-1.25, -10.0, 4.0).r(15.0, 0.0, -15.0)));
    }
    v
}

fn magma_cube() -> Vec<B> {
    let mut v = vec![bx(0.0, 16.0, [-2.0, 18.0, -2.0], [4.0, 4.0, 4.0])];
    for i in 0..8 {
        let (u, t) = match i {
            2 => (24.0, 10.0),
            3 => (24.0, 19.0),
            _ => (0.0, i as f32),
        };
        v.push(bx(u, t, [-4.0, 16.0 + i as f32, -4.0], [8.0, 1.0, 8.0]));
    }
    v
}

fn llama() -> Vec<B> {
    let mut v = vec![
        bx(0.0, 0.0, [-2.0, -14.0, -10.0], [4.0, 4.0, 9.0]).p(0.0, 7.0, -6.0).h(),
        bx(0.0, 14.0, [-4.0, -16.0, -6.0], [8.0, 18.0, 6.0]).p(0.0, 7.0, -6.0).h(),
        bx(17.0, 0.0, [-4.0, -19.0, -4.0], [3.0, 3.0, 2.0]).p(0.0, 7.0, -6.0).h(),
        bx(17.0, 0.0, [1.0, -19.0, -4.0], [3.0, 3.0, 2.0]).p(0.0, 7.0, -6.0).h(),
        bx(29.0, 0.0, [-6.0, -10.0, -7.0], [12.0, 18.0, 10.0]).p(0.0, 5.0, 2.0).r(90.0, 0.0, 0.0),
    ];
    v.extend(four_legs(29.0, 29.0, 14.0, 10.0, 3.5, 6.0, -5.0));
    v
}

fn slime(outer: bool) -> Vec<B> {
    let mut v = vec![
        bx(0.0, 16.0, [-3.0, 17.0, -3.0], [6.0, 6.0, 6.0]),
        bx(32.0, 0.0, [-3.25, 18.0, -3.5], [2.0, 2.0, 2.0]),
        bx(32.0, 4.0, [1.25, 18.0, -3.5], [2.0, 2.0, 2.0]),
        bx(32.0, 8.0, [0.0, 21.0, -3.5], [1.0, 1.0, 1.0]),
    ];
    if outer {
        v.push(bx(0.0, 0.0, [-4.0, 16.0, -4.0], [8.0, 8.0, 8.0]).l(1));
    }
    v
}

fn piglin() -> Vec<B> {
    let mut v = humanoid(4.0, true, false, 0.0, &Pose::default());
    v[0] = bx(0.0, 0.0, [-5.0, -8.0, -4.0], [10.0, 8.0, 8.0]).g(-0.02).h();
    v.remove(6); // the hat layer of a player skin
    v.push(bx(31.0, 1.0, [-2.0, -4.0, -5.0], [4.0, 4.0, 1.0]).h());
    v.push(bx(2.0, 4.0, [2.0, -2.0, -5.0], [1.0, 2.0, 1.0]).h());
    v.push(bx(2.0, 0.0, [-3.0, -2.0, -5.0], [1.0, 2.0, 1.0]).h());
    v.push(bx(51.0, 6.0, [0.0, 0.0, -2.0], [1.0, 5.0, 4.0]).p(4.5, -6.0, 0.0).r(0.0, 0.0, -30.0).h());
    v.push(bx(39.0, 6.0, [-1.0, 0.0, -2.0], [1.0, 5.0, 4.0]).p(-4.5, -6.0, 0.0).r(0.0, 0.0, 30.0).h());
    v
}

fn armor_stand(arms: bool, plate: bool, pose: &Pose) -> Vec<B> {
    let r = |b: B, a: V3| b.r(a[0], a[1], a[2]);
    let mut v = vec![
        r(bx(0.0, 0.0, [-1.0, -7.0, -1.0], [2.0, 7.0, 2.0]).p(0.0, 1.0, 0.0), pose.head),
        r(bx(0.0, 26.0, [-6.0, 0.0, -1.5], [12.0, 3.0, 3.0]), pose.body),
        r(bx(8.0, 0.0, [-1.0, 0.0, -1.0], [2.0, 11.0, 2.0]).p(-1.9, 12.0, 0.0), pose.right_leg),
        r(bx(40.0, 16.0, [-1.0, 0.0, -1.0], [2.0, 11.0, 2.0]).p(1.9, 12.0, 0.0).m(), pose.left_leg),
        r(bx(16.0, 0.0, [-3.0, 3.0, -1.0], [2.0, 7.0, 2.0]), pose.body),
        r(bx(48.0, 16.0, [1.0, 3.0, -1.0], [2.0, 7.0, 2.0]), pose.body),
        r(bx(0.0, 48.0, [-4.0, 10.0, -1.0], [8.0, 2.0, 2.0]), pose.body),
    ];
    if arms {
        v.push(r(bx(24.0, 0.0, [-2.0, -2.0, -1.0], [2.0, 12.0, 2.0]).p(-5.0, 2.0, 0.0), pose.right_arm));
        v.push(r(bx(32.0, 16.0, [0.0, -2.0, -1.0], [2.0, 12.0, 2.0]).p(5.0, 2.0, 0.0).m(), pose.left_arm));
    }
    if plate {
        v.push(bx(0.0, 32.0, [-6.0, 11.0, -6.0], [12.0, 1.0, 12.0]).p(0.0, 12.0, 0.0));
    }
    v
}

fn boat() -> Vec<B> {
    vec![
        bx(0.0, 0.0, [-14.0, -9.0, -3.0], [28.0, 16.0, 3.0]).p(0.0, 3.0, 1.0).r(90.0, 0.0, 0.0),
        bx(0.0, 19.0, [-13.0, -7.0, -1.0], [18.0, 6.0, 2.0]).p(-15.0, 4.0, 4.0).r(0.0, 270.0, 0.0),
        bx(0.0, 27.0, [-8.0, -7.0, -1.0], [16.0, 6.0, 2.0]).p(15.0, 4.0, 0.0).r(0.0, 90.0, 0.0),
        bx(0.0, 35.0, [-14.0, -7.0, -1.0], [28.0, 6.0, 2.0]).p(0.0, 4.0, -9.0).r(0.0, 180.0, 0.0),
        bx(0.0, 43.0, [-14.0, -7.0, -1.0], [28.0, 6.0, 2.0]).p(0.0, 4.0, 9.0),
    ]
}

fn minecart() -> Vec<B> {
    let side = |x: f32, z: f32, yaw: f32| bx(0.0, 0.0, [-8.0, -9.0, -1.0], [16.0, 8.0, 2.0]).p(x, 4.0, z).r(0.0, yaw, 0.0);
    vec![
        bx(0.0, 10.0, [-10.0, -8.0, -1.0], [20.0, 16.0, 2.0]).p(0.0, 4.0, 0.0).r(90.0, 0.0, 0.0),
        side(-9.0, 0.0, 270.0),
        side(9.0, 0.0, 90.0),
        side(0.0, -7.0, 180.0),
        side(0.0, 7.0, 0.0),
    ]
}

// ------------------------------------------------------------------ making

/// Player seconds do not matter here; what does is where things stand.
pub struct Maker<'a> {
    pub reg: &'a Registry,
    /// The selection's lowest corner.
    pub origin: [i32; 3],
    /// Reads the colours of a filled map by its number.
    pub map: &'a (dyn Fn(i64) -> Option<Vec<u8>> + Sync),
}

const DYES: [&str; 16] = [
    "white", "orange", "magenta", "light_blue", "yellow", "lime", "pink", "gray", "light_gray", "cyan", "purple",
    "blue", "brown", "green", "red", "black",
];

fn title(id: &str) -> String {
    let mut s = id.replace('_', " ");
    if let Some(c) = s.get_mut(0..1) {
        c.make_ascii_uppercase();
    }
    s
}

impl Maker<'_> {
    fn assets(&self) -> &Assets {
        &self.reg.assets
    }

    fn rel(&self, p: [f64; 3]) -> V3 {
        std::array::from_fn(|i| (p[i] - self.origin[i] as f64) as f32)
    }

    fn skin(&self, names: &[&str]) -> Option<Skin> {
        let tex = self.assets().first(names)?;
        let t = self.assets().tex(tex);
        // Mob sheets are 64 wide unless the game says otherwise; packs may scale them.
        Some(Skin {
            tex,
            size: [64.0, 64.0 * t.h as f32 / t.w as f32],
            tint: [255; 3],
            surface: None,
            emit: 0,
        })
    }

    fn wide(&self, names: &[&str], w: f32) -> Option<Skin> {
        let mut s = self.skin(names)?;
        s.size = [w, s.size[1] * w / 64.0];
        Some(s)
    }

    /// Several textures laid over each other as one, the way the game stacks
    /// a villager's clothes on its skin.
    fn layered(&self, names: &[String]) -> Option<Skin> {
        let found: Vec<&str> = names
            .iter()
            .map(String::as_str)
            .filter(|n| self.assets().has_texture(n))
            .collect();
        let base = self.assets().tex(self.assets().texture(found.first()?));
        if found.len() == 1 {
            return self.skin(&found);
        }
        let id = format!("quarry:layered/{}", found.join("+").replace(['/', ':'], "."));
        let tex = self.assets().made(&id, || {
            let (w, h) = (base.w, base.h);
            let mut px = base.frame(0).to_vec();
            for n in &found[1..] {
                let t = self.assets().tex(self.assets().texture(n));
                for y in 0..h {
                    for x in 0..w {
                        let s = t.sample((x as f32 + 0.5) / w as f32, (y as f32 + 0.5) / h as f32);
                        let a = s[3] as u32;
                        let o = ((y * w + x) * 4) as usize;
                        for c in 0..3 {
                            px[o + c] = ((s[c] as u32 * a + px[o + c] as u32 * (255 - a)) / 255) as u8;
                        }
                        px[o + 3] = px[o + 3].max(s[3]);
                    }
                }
            }
            Some((w, h, px))
        });
        Some(Skin {
            tex,
            size: [64.0, 64.0 * base.h as f32 / base.w as f32],
            tint: [255; 3],
            surface: None,
            emit: 0,
        })
    }

    /// Armour pieces for anything shaped like a player.
    fn armor(&self, out: &mut Vec<CFace>, items: &[Option<String>; 4], tints: &[Option<[u8; 3]>; 4], pose: &Pose, f: &Frame) {
        for (slot, item) in items.iter().enumerate() {
            let Some(item) = item else { continue };
            let item = item.strip_prefix("minecraft:").unwrap_or(item);
            let Some((mat, _)) = item.rsplit_once('_') else { continue };
            let mat = match mat {
                "golden" => "gold",
                "turtle" => "turtle",
                m => m,
            };
            let legs = slot == 1;
            let (old, new) = (if legs { 2 } else { 1 }, if legs { "humanoid_leggings" } else { "humanoid" });
            let new_mat = if mat == "turtle" { "turtle_scute" } else { mat };
            let names = [format!("entity/equipment/{new}/{new_mat}"), format!("models/armor/{mat}_layer_{old}")];
            let Some(mut skin) = self.skin(&[&names[0], &names[1]]) else { continue };
            skin.surface = Some(Surface::Cutout);
            if mat == "leather" {
                skin.tint = tints[slot].unwrap_or([0xa0, 0x65, 0x40]);
            }
            let all = humanoid(4.0, false, true, if legs { 0.5 } else { 1.0 }, pose);
            let keep: &[usize] = match slot {
                0 => &[3, 5],
                1 => &[1, 3, 5],
                2 => &[1, 2, 4],
                _ => &[0, 6],
            };
            let parts: Vec<B> = keep.iter().map(|&i| all[i]).collect();
            build(out, &[skin], &parts, f);
        }
    }

    pub fn person(&self, who: &Person) -> Figure {
        let pos = self.rel(who.pos);
        let mut f = Frame::new(pos, who.yaw);
        f.scale = 0.9375;
        let (skin, slim) = match who.skin {
            Some((tex, slim)) => (
                Some(Skin { tex, size: [64.0, 64.0], tint: [255; 3], surface: Some(Surface::Cutout), emit: 0 }),
                slim,
            ),
            None => (self.skin(&["entity/player/wide/steve", "entity/steve"]), false),
        };
        let pose = Pose {
            head: [who.pitch.clamp(-60.0, 60.0), 0.0, 0.0],
            ..Default::default()
        };
        let mut faces = Vec::new();
        if let Some(mut s) = skin {
            s.surface = Some(Surface::Cutout);
            build(&mut faces, &[s], &humanoid(if slim { 3.0 } else { 4.0 }, true, false, 0.0, &pose), &f);
        }
        self.armor(&mut faces, &who.armor, &who.armor_tint, &pose, &f);
        Figure {
            name: who.name.clone().unwrap_or_else(|| "Player".into()),
            kind: "Players",
            origin: pos,
            faces,
            label: who.name.clone(),
            height: 1.8,
        }
    }

    /// The figure for a mob or decoration, or `None` if Quarry cannot draw it.
    pub fn thing(&self, t: &Thing) -> Option<Figure> {
        let d = &t.data;
        let pos = self.rel(t.pos);
        let mut f = Frame::new(pos, t.yaw);
        let baby = flag(d, "IsBaby") || int(d, "Age").is_some_and(|a| a < 0);
        let mut faces = Vec::new();
        let (mut kind, mut height) = ("Creatures", 1.0);
        let id = t.id.as_str();
        let young = |f: &mut Frame, scale_head: bool, y: f32, z: f32| {
            if baby {
                f.baby = Some((if scale_head { 0.75 } else { 1.0 }, y, z));
            }
        };
        match id {
            "zombie" | "husk" | "drowned" | "zombified_piglin" | "piglin" | "piglin_brute" => {
                young(&mut f, true, 16.0, 0.0);
                height = 1.95;
                if id.contains("piglin") {
                    let s = self.skin(&[&format!("entity/piglin/{id}")])?;
                    build(&mut faces, &[s], &piglin(), &f);
                } else {
                    if id == "husk" {
                        f.scale = 1.0625;
                    }
                    let s = self.skin(&[&format!("entity/zombie/{id}")])?;
                    let pose = Pose { right_arm: [-85.0, 0.0, 0.0], left_arm: [-85.0, 0.0, 0.0], ..Default::default() };
                    build(&mut faces, &[s], &humanoid(4.0, false, true, 0.0, &pose), &f);
                    let (armor, tints) = worn(d);
                    self.armor(&mut faces, &armor, &tints, &pose, &f);
                }
            }
            "skeleton" | "stray" | "wither_skeleton" | "bogged" => {
                height = 1.99;
                if id == "wither_skeleton" {
                    f.scale = 1.2;
                }
                let s = self.skin(&[&format!("entity/skeleton/{id}")])?;
                build(&mut faces, &[s], &skeleton(), &f);
                let (armor, tints) = worn(d);
                self.armor(&mut faces, &armor, &tints, &Pose::default(), &f);
            }
            "creeper" => {
                height = 1.7;
                build(&mut faces, &[self.skin(&["entity/creeper/creeper"])?], &creeper(), &f);
            }
            "pig" => {
                young(&mut f, false, 4.0, 4.0);
                height = 0.9;
                let s = self.skin(&["entity/pig/pig", "entity/pig/temperate_pig", "entity/pig/pig_temperate"])?;
                build(&mut faces, &[s], &pig(), &f);
            }
            "cow" | "mooshroom" => {
                young(&mut f, false, 10.0, 4.0);
                height = 1.4;
                let s = if id == "cow" {
                    self.skin(&["entity/cow/cow", "entity/cow/temperate_cow", "entity/cow/cow_temperate"])?
                } else {
                    self.skin(&["entity/cow/red_mooshroom", "entity/cow/mooshroom_red"])?
                };
                build(&mut faces, &[s], &cow(), &f);
            }
            "sheep" => {
                young(&mut f, false, 8.0, 4.0);
                height = 1.3;
                let body = self.skin(&["entity/sheep/sheep"])?;
                let mut wool = self.skin(&["entity/sheep/sheep_fur", "entity/sheep/sheep_wool"]);
                let c = dye(DYES[(int(d, "Color").unwrap_or(0) & 15) as usize]).unwrap_or([255; 3]);
                if let Some(w) = &mut wool {
                    w.tint = c.map(|v| (v as f32 * 0.94) as u8);
                    w.surface = Some(Surface::Cutout);
                }
                let shorn = flag(d, "Sheared") || wool.is_none();
                let skins: Vec<Skin> = [Some(body), wool].into_iter().flatten().collect();
                build(&mut faces, &skins, &sheep(!shorn), &f);
            }
            "chicken" => {
                young(&mut f, false, 5.0, 2.0);
                height = 0.7;
                let s = self.skin(&["entity/chicken", "entity/chicken/temperate_chicken", "entity/chicken/chicken_temperate"])?;
                build(&mut faces, &[s], &chicken(), &f);
            }
            "villager" | "wandering_trader" | "zombie_villager" | "witch" => {
                young(&mut f, true, 16.0, 0.0);
                height = 1.95;
                let zombie = id == "zombie_villager";
                let dir = if zombie { "zombie_villager" } else { "villager" };
                let vd = d.get("VillagerData").cloned().unwrap_or(Value::Null);
                let tail = |k: &str| text(&vd, k).map(|s| s.rsplit(':').next().unwrap_or(s).to_string());
                let mut names = vec![format!("entity/{dir}/{dir}")];
                if id == "wandering_trader" || id == "witch" {
                    let own = format!("entity/{id}/{id}");
                    names = vec![if self.assets().first(&[&own]).is_some() { own } else { format!("entity/{id}") }];
                } else {
                    names.push(format!("entity/{dir}/type/{}", tail("type").unwrap_or("plains".into())));
                    if let Some(p) = tail("profession").filter(|p| p != "none") {
                        names.push(format!("entity/{dir}/profession/{p}"));
                    }
                }
                let s = self.layered(&names)?;
                let mut parts = villager(zombie);
                if id == "witch" {
                    parts.extend(witch_hat());
                }
                build(&mut faces, &[s], &parts, &f);
            }
            "iron_golem" => {
                height = 2.7;
                build(&mut faces, &[self.wide(&["entity/iron_golem/iron_golem", "entity/iron_golem"], 128.0)?], &iron_golem(), &f);
            }
            "spider" | "cave_spider" => {
                height = 0.9;
                if id == "cave_spider" {
                    f.scale = 0.7;
                }
                build(&mut faces, &[self.skin(&[&format!("entity/spider/{id}")])?], &spider(), &f);
            }
            "enderman" => {
                height = 2.9;
                build(&mut faces, &[self.skin(&["entity/enderman/enderman"])?], &enderman(), &f);
            }
            "wolf" => {
                young(&mut f, false, 5.0, 2.0);
                height = 0.85;
                let tame = d.get("Owner").is_some();
                let s = self.skin(if tame { &["entity/wolf/wolf_tame", "entity/wolf/wolf"] } else { &["entity/wolf/wolf"] })?;
                build(&mut faces, &[s], &wolf(), &f);
            }
            "cat" | "ocelot" => {
                young(&mut f, true, 10.0, 4.0);
                height = 0.7;
                const CATS: [&str; 11] = [
                    "tabby", "black", "red", "siamese", "british_shorthair", "calico", "persian", "ragdoll", "white", "jellie",
                    "all_black",
                ];
                let look = match (id, text(d, "variant")) {
                    ("ocelot", _) => "ocelot".to_string(),
                    (_, Some(v)) => v.rsplit(':').next().unwrap_or(v).to_string(),
                    _ => CATS[(int(d, "CatType").unwrap_or(0) as usize).min(10)].to_string(),
                };
                if id == "cat" {
                    f.scale = 0.8;
                }
                build(&mut faces, &[self.skin(&[&format!("entity/cat/{look}"), &format!("entity/cat/cat_{look}"), "entity/cat/tabby", "entity/cat/cat_tabby"])?], &cat(), &f);
            }
            "rabbit" => {
                height = 0.5;
                const KINDS: [&str; 6] = ["brown", "white", "black", "white_splotched", "gold", "salt"];
                let n = int(d, "RabbitType").unwrap_or(0);
                let look = match text(d, "variant") {
                    Some(v) => v.rsplit(':').next().unwrap_or(v).to_string(),
                    None if n == 99 => "caerbannog".into(),
                    None => KINDS[(n as usize).min(5)].into(),
                };
                f.squash = Some(if baby { (0.56, [0.0, 22.0, 0.0]) } else { (0.6, [0.0, 16.0, 0.0]) });
                build(&mut faces, &[self.skin(&[&format!("entity/rabbit/{look}"), &format!("entity/rabbit/rabbit_{look}"), "entity/rabbit/brown", "entity/rabbit/rabbit_brown"]).filter(classic)?], &rabbit(), &f);
            }
            "squid" | "glow_squid" => {
                height = 0.8;
                f.lift -= 0.7;
                let s = self.skin(&[&format!("entity/squid/{id}"), "entity/squid"])?;
                build(&mut faces, &[s], &squid(), &f);
            }
            "horse" | "donkey" | "mule" | "skeleton_horse" | "zombie_horse" => {
                height = 1.6;
                young(&mut f, false, 16.0, 4.0);
                let names = match id {
                    "horse" => {
                        const COLORS: [&str; 7] = ["white", "creamy", "chestnut", "brown", "black", "gray", "darkbrown"];
                        const MARKS: [&str; 5] = ["", "white", "whitefield", "whitedots", "blackdots"];
                        let v = int(d, "Variant").unwrap_or(0);
                        let mut n = vec![format!("entity/horse/horse_{}", COLORS[((v & 255) as usize).min(6)])];
                        let m = MARKS[(((v >> 8) & 255) as usize).min(4)];
                        if !m.is_empty() {
                            n.push(format!("entity/horse/horse_markings_{m}"));
                        }
                        f.scale = 1.1;
                        n
                    }
                    "donkey" | "mule" => {
                        f.scale = if id == "donkey" { 0.87 } else { 0.92 };
                        vec![format!("entity/horse/{id}")]
                    }
                    _ => vec![format!("entity/horse/horse_{}", id.trim_end_matches("_horse"))],
                };
                build(&mut faces, &[self.layered(&names)?], &horse(matches!(id, "donkey" | "mule")), &f);
            }
            "llama" | "trader_llama" => {
                height = 1.87;
                young(&mut f, false, 20.0, 5.0);
                const COATS: [&str; 4] = ["creamy", "white", "brown", "gray"];
                let coat = match text(d, "Variant") {
                    Some(v) => v.to_string(),
                    None => COATS[(int(d, "Variant").unwrap_or(0) as usize).min(3)].to_string(),
                };
                build(&mut faces, &[self.wide(&[&format!("entity/llama/{coat}"), &format!("entity/llama/llama_{coat}"), "entity/llama/creamy", "entity/llama/llama_creamy"], 128.0)?], &llama(), &f);
            }
            "slime" | "magma_cube" => {
                let size = (int(d, "Size").unwrap_or(0) + 1) as f32;
                f.scale = 0.999 * size;
                f.lift = 1.501;
                height = 0.52 * size;
                if id == "slime" {
                    let inner = self.skin(&["entity/slime/slime"])?;
                    let outer = Skin { surface: Some(Surface::Translucent), ..inner };
                    build(&mut faces, &[inner, outer], &slime(true), &f);
                } else {
                    let mut s = self.skin(&["entity/slime/magmacube"]).filter(classic)?;
                    s.emit = 6;
                    build(&mut faces, &[s], &magma_cube(), &f);
                }
            }
            "armor_stand" => {
                if flag(d, "Marker") || flag(d, "Invisible") && d.get("ArmorItems").is_none() {
                    return None;
                }
                kind = "Details";
                height = 1.975;
                let small = flag(d, "Small");
                if small {
                    f.baby = Some((0.75, 16.0, 0.0));
                    height = 0.99;
                }
                let angles = |k: &str, def: V3| -> V3 {
                    let a = d.get("Pose").and_then(|p| p.get(k)).and_then(Value::as_array);
                    match a {
                        Some(a) if a.len() == 3 => std::array::from_fn(|i| a[i].as_f64().unwrap_or(0.0) as f32),
                        _ => def,
                    }
                };
                let pose = Pose {
                    head: angles("Head", [0.0; 3]),
                    body: angles("Body", [0.0; 3]),
                    right_arm: angles("RightArm", [-10.0, 0.0, 10.0]),
                    left_arm: angles("LeftArm", [-10.0, 0.0, -10.0]),
                    right_leg: angles("RightLeg", [1.0, 0.0, 1.0]),
                    left_leg: angles("LeftLeg", [-1.0, 0.0, -1.0]),
                };
                if !flag(d, "Invisible") {
                    let s = self.skin(&["entity/armorstand/wood", "entity/armorstand/armorstand"])?;
                    build(&mut faces, &[s], &armor_stand(flag(d, "ShowArms"), !flag(d, "NoBasePlate"), &pose), &f);
                }
                let (armor, tints) = worn(d);
                self.armor(&mut faces, &armor, &tints, &pose, &f);
            }
            "boat" | "chest_boat" => self.boat(&mut faces, text(d, "Type").unwrap_or("oak"), &mut f, &mut kind)?,
            _ if id.ends_with("_boat") || id.ends_with("_raft") => {
                let wood = id.trim_end_matches("_boat").trim_end_matches("_raft").trim_end_matches("_chest");
                self.boat(&mut faces, wood, &mut f, &mut kind)?
            }
            _ if id.ends_with("minecart") => {
                kind = "Details";
                f.lift = 0.375;
                build(&mut faces, &[self.skin(&["entity/minecart", "entity/minecart/minecart"])?], &minecart(), &f);
                let load = match id {
                    "chest_minecart" => Some(("minecraft:chest", vec![("facing", "north")])),
                    "furnace_minecart" => Some(("minecraft:furnace", vec![("facing", "north")])),
                    "tnt_minecart" => Some(("minecraft:tnt", vec![])),
                    "hopper_minecart" => Some(("minecraft:hopper", vec![])),
                    _ => None,
                };
                if let Some((block, props)) = load {
                    let turn = move |p: V3| {
                        let q = [(p[0] - 0.5) * 0.75, (p[1] - 0.125) * 0.75 + 0.375, (p[2] - 0.5) * 0.75];
                        add(rotate(q, 1, 90.0 - t.yaw), pos)
                    };
                    self.block(&mut faces, block, &props, &turn);
                }
            }
            "item_frame" | "glow_item_frame" => {
                kind = "Details";
                self.item_frame(&mut faces, t, id == "glow_item_frame")?;
            }
            "painting" => {
                kind = "Details";
                self.painting(&mut faces, t)?;
            }
            _ => return None,
        }
        if faces.is_empty() {
            return None;
        }
        Some(Figure {
            name: title(id),
            kind,
            origin: pos,
            faces,
            label: d.get("CustomName").map(plain_text).filter(|n| !n.is_empty()),
            height,
        })
    }

    fn boat(&self, faces: &mut Vec<CFace>, wood: &str, f: &mut Frame, kind: &mut &'static str) -> Option<()> {
        *kind = "Details";
        f.lift = 0.375;
        f.pre_yaw = 90.0;
        let s = self.wide(&[&format!("entity/boat/{wood}"), "entity/boat/oak"], 128.0)?;
        build(faces, &[s], &boat(), f);
        Some(())
    }

    /// A block's own model, moved to wherever `xf` puts the unit cube.
    fn block(&self, faces: &mut Vec<CFace>, name: &str, props: &[(&str, &str)], xf: &dyn Fn(V3) -> V3) -> bool {
        let state = self.reg.state(self.reg.intern(name, props));
        let b = self.reg.baked(&state);
        let before = faces.len();
        for part in &b.parts {
            for q in part.choices[0].1.iter() {
                let tint = match q.overlay.map_or(q.tint, |o| o.1) {
                    Tint::None => [255; 3],
                    Tint::Fixed(c) => c,
                    Tint::Water => [63, 118, 228],
                    _ => [124, 189, 107],
                };
                faces.push(CFace {
                    p: q.p.map(xf),
                    uv: q.uv,
                    tex: q.overlay.map_or(q.tex, |o| o.0),
                    tint,
                    surface: None,
                    emit: q.emit,
                });
                if q.overlay.is_some() {
                    let n = faces.len() - 1;
                    faces[n].surface = Some(Surface::Cutout);
                    faces.insert(n, CFace { p: q.p.map(xf), uv: q.uv, tex: q.tex, tint: [255; 3], surface: None, emit: q.emit });
                }
            }
        }
        faces.len() > before
    }

    /// The flat picture an item shows in the hand or in a frame, if it has one.
    fn item_sprite(&self, item: &str) -> Option<TexId> {
        let short = item.strip_prefix("minecraft:").unwrap_or(item);
        let mut model = format!("item/{short}");
        for _ in 0..8 {
            let path = crate::assets::asset_path(&model, "models", "json");
            let Some(j) = self.assets().json(&path) else { break };
            if let Some(t) = j.get("textures").and_then(|t| t.get("layer0")).and_then(Value::as_str) {
                let t = self.assets().texture(t);
                return (t != crate::assets::MISSING).then_some(t);
            }
            match j.get("parent").and_then(Value::as_str) {
                Some(p) => model = p.strip_prefix("minecraft:").unwrap_or(p).to_string(),
                None => break,
            }
        }
        // Newer versions describe items elsewhere; the picture is still named after them.
        self.assets().first(&[&format!("item/{short}")])
    }

    fn item_frame(&self, faces: &mut Vec<CFace>, t: &Thing, glow: bool) -> Option<()> {
        let d = &t.data;
        let facing = int(d, "Facing").unwrap_or(3);
        let cell = t.pos.map(|v| v.floor());
        let base = self.rel(cell);
        // The model hangs on the south side of its cell and looks north.
        let stand = move |p: V3| {
            let c = p.map(|v| v - 0.5);
            let c = match facing {
                0 => rotate(c, 0, -90.0),
                1 => rotate(c, 0, 90.0),
                3 => rotate(c, 1, 180.0),
                4 => rotate(c, 1, 90.0),
                5 => rotate(c, 1, 270.0),
                _ => c,
            };
            add(c.map(|v| v + 0.5), base)
        };
        let item = d.get("Item").and_then(|i| text(i, "id")).unwrap_or("");
        let map = d.get("Item").filter(|_| item.ends_with("filled_map")).and_then(|i| {
            let n = i.get("tag").and_then(|t| int(t, "map")).or_else(|| i.get("components").and_then(|c| int(c, "minecraft:map_id")))?;
            self.map_texture(n)
        });
        if !flag(d, "Invisible") {
            let name = if glow { "minecraft:glow_item_frame" } else { "minecraft:item_frame" };
            let model = if map.is_some() { "true" } else { "false" };
            let drawn = self.block(faces, name, &[("map", model)], &stand);
            if !drawn {
                self.frame_from_model(faces, if map.is_some() { "block/item_frame_map" } else { "block/item_frame" }, &stand);
            }
        }
        let spin = int(d, "ItemRotation").unwrap_or(0) as f32;
        if let Some(tex) = map {
            // A map covers the whole face of the block, a little in front of its frame.
            let z = 15.0 / 16.0 - 0.008;
            let c = |x: f32, y: f32| stand(add(rotate([x - 0.5, y - 0.5, 0.0], 2, spin * 90.0), [0.5, 0.5, z]));
            faces.push(CFace {
                p: [c(1.0, 1.0), c(0.0, 1.0), c(0.0, 0.0), c(1.0, 0.0)],
                uv: [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
                tex,
                tint: [255; 3],
                surface: Some(Surface::Solid),
                emit: if glow { 9 } else { 0 },
            });
        } else if !item.is_empty() {
            let z = 14.6 / 16.0;
            if let Some(tex) = self.item_sprite(item) {
                let c = |x: f32, y: f32| stand(add(rotate([x * 0.25, y * 0.25, 0.0], 2, spin * 45.0), [0.5, 0.5, z]));
                faces.push(CFace {
                    p: [c(1.0, 1.0), c(-1.0, 1.0), c(-1.0, -1.0), c(1.0, -1.0)],
                    uv: [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
                    tex,
                    tint: [255; 3],
                    surface: Some(Surface::Cutout),
                    emit: if glow { 9 } else { 0 },
                });
            } else {
                let turn = |p: V3| {
                    let q = rotate(rotate(p.map(|v| (v - 0.5) * 0.25), 1, 180.0), 2, spin * 45.0);
                    stand(add(q, [0.5, 0.5, 13.9 / 16.0]))
                };
                self.block(faces, item, &[], &turn);
            }
        }
        Some(())
    }

    /// The frame's model file, for versions where it is not a block.
    fn frame_from_model(&self, faces: &mut Vec<CFace>, model: &str, xf: &dyn Fn(V3) -> V3) {
        let raw = crate::model::load(self.assets(), model);
        for q in crate::model::bake(self.assets(), &raw, [0.0; 3], false) {
            faces.push(CFace { p: q.p.map(xf), uv: q.uv, tex: q.tex, tint: [255; 3], surface: None, emit: 0 });
        }
    }

    fn map_texture(&self, n: i64) -> Option<TexId> {
        let colors = (self.map)(n)?;
        if colors.len() != 128 * 128 {
            return None;
        }
        let id = format!("quarry:map/{n}/{:08x}", colors.iter().fold(0u32, |h, &c| h.wrapping_mul(31).wrapping_add(c as u32)));
        let t = self.assets().made(&id, || {
            let mut px = Vec::with_capacity(128 * 128 * 4);
            for &c in &colors {
                px.extend(map_color(c));
            }
            Some((128, 128, px))
        });
        (t != crate::assets::MISSING).then_some(t)
    }

    fn painting(&self, faces: &mut Vec<CFace>, t: &Thing) -> Option<()> {
        let d = &t.data;
        let name = text(d, "variant").or(text(d, "Motive")).unwrap_or("kebab");
        let name = name.rsplit(':').next().unwrap_or(name);
        let tex = self.assets().first(&[&format!("painting/{name}")])?;
        let back = self.assets().first(&["painting/back"]).unwrap_or(tex);
        let (w, h) = painting_size(name).unwrap_or_else(|| {
            let t = self.assets().tex(tex);
            let px = t.w.min(t.h).max(1) as f32;
            ((t.w as f32 / px).round().max(1.0), (t.h as f32 / px).round().max(1.0))
        });
        // South, west, north, east.
        let facing = int(d, "facing").or(int(d, "Facing")).unwrap_or(0) & 3;
        let mid = self.rel(t.pos);
        let at = |x: f32, y: f32, z: f32| add(rotate([x, y, z], 1, -90.0 * facing as f32), mid);
        let (x, y, z) = (w / 2.0, h / 2.0, 1.0 / 32.0);
        let quad = |p: [V3; 4], uv: [[f32; 2]; 4], tex: TexId| CFace { p, uv, tex, tint: [255; 3], surface: Some(Surface::Solid), emit: 0 };
        let whole = [[0.0, 0.0], [0.0, 1.0], [1.0, 1.0], [1.0, 0.0]];
        faces.push(quad([at(-x, y, z), at(-x, -y, z), at(x, -y, z), at(x, y, z)], whole, tex));
        faces.push(quad([at(x, y, -z), at(x, -y, -z), at(-x, -y, -z), at(-x, y, -z)], whole, back));
        let edge = [[0.0, 0.0], [0.0, 1.0 / 16.0], [1.0, 1.0 / 16.0], [1.0, 0.0]];
        faces.push(quad([at(-x, y, -z), at(-x, y, z), at(x, y, z), at(x, y, -z)], edge, back));
        faces.push(quad([at(-x, -y, z), at(-x, -y, -z), at(x, -y, -z), at(x, -y, z)], edge, back));
        faces.push(quad([at(-x, y, -z), at(-x, -y, -z), at(-x, -y, z), at(-x, y, z)], edge, back));
        faces.push(quad([at(x, y, z), at(x, -y, z), at(x, -y, -z), at(x, y, -z)], edge, back));
        Some(())
    }
}

/// Redrawn mobs of recent versions come on a square sheet these shapes do not fit.
fn classic(s: &Skin) -> bool {
    s.size[1] == 32.0
}

/// Armour of a mob or armour stand, in either spelling: feet, legs, chest, head.
fn worn(d: &Value) -> ([Option<String>; 4], [Option<[u8; 3]>; 4]) {
    let mut out: ([Option<String>; 4], [Option<[u8; 3]>; 4]) = Default::default();
    let mut put = |slot: usize, item: &Value| {
        let (name, tint) = item_look(item);
        out.0[slot] = name;
        out.1[slot] = tint;
    };
    if let Some(list) = d.get("ArmorItems").and_then(Value::as_array) {
        list.iter().take(4).enumerate().for_each(|(i, v)| put(i, v));
    }
    if let Some(e) = d.get("equipment") {
        for (i, k) in ["feet", "legs", "chest", "head"].iter().enumerate() {
            if let Some(v) = e.get(k) {
                put(i, v);
            }
        }
    }
    out
}

/// An armour item's name and, for leather, its dye.
pub fn item_look(item: &Value) -> (Option<String>, Option<[u8; 3]>) {
    let name = text(item, "id").filter(|n| {
        ["_helmet", "_chestplate", "_leggings", "_boots"].iter().any(|s| n.ends_with(s))
    });
    let color = item
        .get("tag")
        .and_then(|t| t.get("display"))
        .and_then(|d| int(d, "color"))
        .or_else(|| {
            let c = item.get("components")?.get("minecraft:dyed_color")?;
            c.as_i64().or_else(|| int(c, "rgb"))
        });
    (
        name.map(str::to_string),
        color.map(|c| [(c >> 16) as u8, (c >> 8) as u8, c as u8]),
    )
}

fn painting_size(name: &str) -> Option<(f32, f32)> {
    Some(match name {
        "kebab" | "aztec" | "alban" | "aztec2" | "bomb" | "plant" | "wasteland" | "meditative" => (1.0, 1.0),
        "pool" | "courbet" | "sea" | "sunset" | "creebet" => (2.0, 1.0),
        "wanderer" | "graham" | "prairie_ride" => (1.0, 2.0),
        "match" | "bust" | "stage" | "void" | "skull_and_roses" | "wither" | "earth" | "wind" | "water" | "fire" | "humble" => (2.0, 2.0),
        "fighters" | "changing" | "finding" | "lowmist" | "passage" => (4.0, 2.0),
        "skeleton" | "donkey_kong" => (4.0, 3.0),
        "pointer" | "pigscene" | "burning_skull" | "orb" | "unpacked" => (4.0, 4.0),
        "bouquet" | "cavebird" | "cotan" | "endboss" | "fern" | "owlemons" | "sunflowers" | "tides" | "dennis" => (3.0, 3.0),
        "backyard" | "pond" => (3.0, 4.0),
        _ => return None,
    })
}

/// A map pixel: one of the game's base colours in one of four shades.
fn map_color(c: u8) -> [u8; 4] {
    const BASE: [[u8; 3]; 62] = [
        [0, 0, 0], [127, 178, 56], [247, 233, 163], [199, 199, 199], [255, 0, 0], [160, 160, 255], [167, 167, 167],
        [0, 124, 0], [255, 255, 255], [164, 168, 184], [151, 109, 77], [112, 112, 112], [64, 64, 255], [143, 119, 72],
        [255, 252, 245], [216, 127, 51], [178, 76, 216], [102, 153, 216], [229, 229, 51], [127, 204, 25],
        [242, 127, 165], [76, 76, 76], [153, 153, 153], [76, 127, 153], [127, 63, 178], [51, 76, 178], [102, 76, 51],
        [102, 127, 51], [153, 51, 51], [25, 25, 25], [250, 238, 77], [92, 219, 213], [74, 128, 255], [0, 217, 58],
        [129, 86, 49], [112, 2, 0], [209, 177, 161], [159, 82, 36], [149, 87, 108], [112, 108, 138], [186, 133, 36],
        [103, 117, 53], [160, 77, 78], [57, 41, 35], [135, 107, 98], [87, 92, 92], [122, 73, 88], [76, 62, 92],
        [76, 50, 35], [76, 82, 42], [142, 60, 46], [37, 22, 16], [189, 48, 49], [148, 63, 97], [92, 25, 29],
        [22, 126, 134], [58, 142, 140], [86, 44, 62], [20, 180, 133], [100, 100, 100], [216, 175, 147],
        [127, 167, 150],
    ];
    let base = (c >> 2) as usize;
    if base == 0 || base >= BASE.len() {
        // An empty map shows its parchment.
        return [214, 190, 150, 255];
    }
    let k = [180u32, 220, 255, 135][(c & 3) as usize];
    let [r, g, b] = BASE[base].map(|v| (v as u32 * k / 255) as u8);
    [r, g, b, 255]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_box_faces_outwards_and_stands_on_the_ground() {
        let skin = Skin { tex: 0, size: [64.0, 32.0], tint: [255; 3], surface: None, emit: 0 };
        let mut out = Vec::new();
        let f = Frame::new([10.0, 5.0, 10.0], 0.0);
        build(&mut out, &[skin], &creeper(), &f);
        assert_eq!(out.len(), 36);
        let lowest = out.iter().flat_map(|f| f.p).map(|p| p[1]).fold(f32::MAX, f32::min);
        assert!((lowest - 5.0).abs() < 0.01, "feet at {lowest}");
        let highest = out.iter().flat_map(|f| f.p).map(|p| p[1]).fold(f32::MIN, f32::max);
        assert!((highest - 6.63).abs() < 0.02, "top at {highest}");
        for face in &out[..6] {
            // The head: every face looks away from its middle.
            let n = crate::model::normal(&face.p);
            let mid = [10.0, 5.0 + 1.501 + 0.125 - 0.375, 10.0];
            assert!(dot(n, sub(face.p[0], mid)) > 0.0);
        }
    }

    #[test]
    fn looking_south_means_facing_plus_z() {
        // A box in front of the model's face, which is its -Z side.
        let skin = Skin { tex: 0, size: [64.0, 64.0], tint: [255; 3], surface: None, emit: 0 };
        let nose = [bx(0.0, 0.0, [-1.0, 0.0, -10.0], [2.0, 2.0, 2.0])];
        for (yaw, want) in [(0.0, [0.0, 1.0]), (90.0, [-1.0, 0.0]), (180.0, [0.0, -1.0]), (-90.0, [1.0, 0.0])] {
            let mut out = Vec::new();
            build(&mut out, &[skin], &nose, &Frame::new([0.0; 3], yaw));
            let n = out.len() as f32 * 4.0;
            let mid: V3 = out.iter().flat_map(|f| f.p).fold([0.0; 3], |a, p| add(a, p)).map(|v| v / n);
            assert!((mid[0] - want[0] * 0.5625).abs() < 0.01 && (mid[2] - want[1] * 0.5625).abs() < 0.01, "{yaw}: {mid:?}");
        }
    }

    #[test]
    fn map_colours() {
        assert_eq!(map_color(4 * 12 + 2), [64, 64, 255, 255]);
        assert_eq!(map_color(4 + 3), [67, 94, 29, 255]);
    }
}

// ------------------------------------------------------- signs and banners

/// What one side of a sign says.
pub struct SignText {
    pub pos: [i32; 3],
    pub wall: bool,
    /// Degrees, as the sign board itself is turned.
    pub angle: f32,
    pub back: bool,
    pub lines: [String; 4],
    pub color: [u8; 3],
    pub glow: bool,
}

/// The colour a dyed sign writes in; plain signs write in black.
pub fn sign_ink(color: Option<&str>, glow: bool) -> [u8; 3] {
    let c: u32 = match color.unwrap_or("black") {
        "white" => 0xffffff,
        "orange" => 0xff681f,
        "magenta" => 0xff00ff,
        "light_blue" => 0x9ac0cd,
        "yellow" => 0xffff00,
        "lime" => 0xbfff00,
        "pink" => 0xff69b4,
        "gray" => 0x808080,
        "light_gray" => 0xd3d3d3,
        "cyan" => 0x00ffff,
        "purple" => 0xa020f0,
        "blue" => 0x0000ff,
        "brown" => 0x8b4513,
        "green" => 0x00ff00,
        "red" => 0xff0000,
        _ if glow => 0xf0ebcc,
        _ => 0,
    };
    let rgb = [(c >> 16) as u8, (c >> 8) as u8, c as u8];
    if glow { rgb } else { rgb.map(|v| (v as f32 * 0.4) as u8) }
}

/// The game's own 8×8 letters, with the width of each.
struct Font {
    /// One bit per pixel, a byte per row, for the characters 32 to 126.
    rows: Vec<[u8; 8]>,
    width: Vec<u8>,
}

impl Font {
    fn load(assets: &Assets) -> Option<Self> {
        let t = assets.tex(assets.first(&["font/ascii"])?);
        let cell = (t.w / 16) as usize;
        if cell == 0 || t.h < t.w {
            return None;
        }
        let (mut rows, mut width) = (Vec::new(), Vec::new());
        for c in 32usize..127 {
            let (cx, cy) = (c % 16 * cell, c / 16 * cell);
            let mut g = [0u8; 8];
            for (y, row) in g.iter_mut().enumerate() {
                for x in 0..8 {
                    // Sharper packs are read at the middle of each of the 64 squares.
                    let (px, py) = (cx + (x * cell + cell / 2) / 8, cy + (y * cell + cell / 2) / 8);
                    if t.rgba[(py * t.w as usize + px) * 4 + 3] > 127 {
                        *row |= 1 << x;
                    }
                }
            }
            let used = g.iter().fold(0u8, |a, r| a | r);
            width.push(if c == 32 { 3 } else { 8 - used.leading_zeros() as u8 });
            rows.push(g);
        }
        Some(Self { rows, width })
    }

    fn glyph(&self, c: char) -> Option<usize> {
        let i = (c as usize).checked_sub(32)?;
        (i < self.rows.len()).then_some(i)
    }

    fn measure(&self, s: &str) -> usize {
        s.chars().filter_map(|c| self.glyph(c)).map(|i| self.width[i] as usize + 1).sum::<usize>().saturating_sub(1)
    }

    /// Writes one line into an RGBA picture, centred on `mid`.
    #[allow(clippy::too_many_arguments)]
    fn write(&self, px: &mut [u8], stride: usize, mid: usize, top: usize, span: usize, s: &str, ink: [u8; 3]) {
        let w = self.measure(s).min(span);
        let mut x = mid - w / 2;
        let end = mid - w / 2 + w;
        for i in s.chars().filter_map(|c| self.glyph(c)) {
            for (dy, row) in self.rows[i].iter().enumerate() {
                for dx in 0..8 {
                    if row >> dx & 1 == 1 && x + dx < end {
                        let o = ((top + dy) * stride + x + dx) * 4;
                        px[o..o + 4].copy_from_slice(&[ink[0], ink[1], ink[2], 255]);
                    }
                }
            }
            x += self.width[i] as usize + 1;
            if x >= end {
                break;
            }
        }
    }
}

const CELL: [usize; 2] = [96, 48];
const ACROSS: usize = 8;

impl Maker<'_> {
    /// Every sign's writing as one object with one picture, a cell per sign.
    pub fn sign_text(&self, signs: &[SignText]) -> Option<Figure> {
        let signs: Vec<&SignText> = signs.iter().filter(|s| s.lines.iter().any(|l| !l.trim().is_empty())).collect();
        let font = Font::load(self.assets())?;
        if signs.is_empty() {
            return None;
        }
        let down = signs.len().div_ceil(ACROSS);
        let (w, h) = (CELL[0] * ACROSS, CELL[1] * down);
        let mut key = rustc_hash::FxHasher::default();
        for s in &signs {
            std::hash::Hash::hash(&(&s.lines, s.color), &mut key);
        }
        let id = format!("quarry:signs/{:016x}", std::hash::Hasher::finish(&key));
        let tex = self.assets().made(&id, || {
            let mut px = vec![0u8; w * h * 4];
            for (n, s) in signs.iter().enumerate() {
                let (cx, cy) = (n % ACROSS * CELL[0], n / ACROSS * CELL[1]);
                for (i, line) in s.lines.iter().enumerate() {
                    font.write(&mut px, w, cx + CELL[0] / 2, cy + 5 + i * 10, 90, line.trim(), s.color);
                }
            }
            Some((w as u32, h as u32, px))
        });
        let mut faces = Vec::new();
        for (n, s) in signs.iter().enumerate() {
            let side = if s.back { -1.0 } else { 1.0 };
            let at = |x: f32, y: f32| -> V3 {
                let mut p = [x * side, y, (2.0 / 3.0 + 0.03) * side];
                if s.wall {
                    p = add(p, [0.0, -5.0, -7.0]);
                }
                let p = rotate(p, 1, -s.angle).map(|v| (v + 8.0) / 16.0);
                std::array::from_fn(|i| p[i] + (s.pos[i] - self.origin[i]) as f32)
            };
            let (lo, hi) = (4.0 / 3.0, 28.0 / 3.0);
            let (u0, v0) = ((n % ACROSS) as f32 / ACROSS as f32, (n / ACROSS) as f32 / down as f32);
            let (u1, v1) = (u0 + 1.0 / ACROSS as f32, v0 + 1.0 / down as f32);
            faces.push(CFace {
                p: [at(-8.0, lo), at(8.0, lo), at(8.0, hi), at(-8.0, hi)],
                uv: [[u0, v1], [u1, v1], [u1, v0], [u0, v0]],
                tex,
                tint: [255; 3],
                surface: Some(Surface::Cutout),
                emit: if s.glow { 12 } else { 0 },
            });
        }
        Some(Figure {
            name: "Sign text".into(),
            kind: "Details",
            origin: [0.0; 3],
            faces,
            label: None,
            height: 0.0,
        })
    }

    /// A banner's cloth with its patterns painted on. `patterns` are pattern
    /// names with their colours, lowest first.
    pub fn banner(&self, base: [u8; 3], patterns: &[(String, [u8; 3])]) -> Option<TexId> {
        let cloth = self.assets().first(&["entity/banner/base", "entity/banner_base"])?;
        let key: String = patterns.iter().map(|(n, c)| format!("{n}.{:02x}{:02x}{:02x}", c[0], c[1], c[2])).collect::<Vec<_>>().join("+");
        let id = format!("quarry:banner/{:02x}{:02x}{:02x}/{key}", base[0], base[1], base[2]);
        let t = self.assets().made(&id, || {
            let c = self.assets().tex(cloth);
            let (w, h) = (c.w, c.h);
            let mut px = c.frame(0).to_vec();
            for p in px.chunks_exact_mut(4) {
                (0..3).for_each(|i| p[i] = (p[i] as u32 * base[i] as u32 / 255) as u8);
            }
            for (name, ink) in patterns {
                let Some(t) = self.assets().first(&[&format!("entity/banner/{name}")]) else { continue };
                let t = self.assets().tex(t);
                for y in 0..h {
                    for x in 0..w {
                        let s = t.sample((x as f32 + 0.5) / w as f32, (y as f32 + 0.5) / h as f32);
                        let o = ((y * w + x) * 4) as usize;
                        let a = s[3] as u32;
                        for i in 0..3 {
                            let c = s[i] as u32 * ink[i] as u32 / 255;
                            px[o + i] = ((c * a + px[o + i] as u32 * (255 - a)) / 255) as u8;
                        }
                    }
                }
            }
            Some((w, h, px))
        });
        (t != crate::assets::MISSING).then_some(t)
    }
}

/// Reads a banner's patterns in either the old or the new spelling.
pub fn banner_patterns(d: &Value) -> Vec<(String, [u8; 3])> {
    const CODES: [(&str, &str); 40] = [
        ("bs", "stripe_bottom"), ("ts", "stripe_top"), ("ls", "stripe_left"), ("rs", "stripe_right"),
        ("cs", "stripe_center"), ("ms", "stripe_middle"), ("drs", "stripe_downright"), ("dls", "stripe_downleft"),
        ("ss", "small_stripes"), ("cr", "cross"), ("sc", "straight_cross"), ("ld", "diagonal_left"),
        ("rud", "diagonal_right"), ("lud", "diagonal_up_left"), ("rd", "diagonal_up_right"), ("vh", "half_vertical"),
        ("vhr", "half_vertical_right"), ("hh", "half_horizontal"), ("hhb", "half_horizontal_bottom"),
        ("bl", "square_bottom_left"), ("br", "square_bottom_right"), ("tl", "square_top_left"),
        ("tr", "square_top_right"), ("bt", "triangle_bottom"), ("tt", "triangle_top"), ("bts", "triangles_bottom"),
        ("tts", "triangles_top"), ("mc", "circle"), ("mr", "rhombus"), ("bo", "border"), ("cbo", "curly_border"),
        ("bri", "bricks"), ("gra", "gradient"), ("gru", "gradient_up"), ("cre", "creeper"), ("sku", "skull"),
        ("flo", "flower"), ("moj", "mojang"), ("glb", "globe"), ("pig", "piglin"),
    ];
    let list = d.get("patterns").or(d.get("Patterns")).and_then(Value::as_array);
    let mut out = Vec::new();
    for p in list.into_iter().flatten() {
        let name = match (text(p, "pattern"), text(p, "Pattern")) {
            (Some(n), _) => n.rsplit(':').next().unwrap_or(n).to_string(),
            (_, Some(code)) => match CODES.iter().find(|c| c.0 == code) {
                Some(c) => c.1.to_string(),
                None => continue,
            },
            _ => continue,
        };
        let color = match (text(p, "color"), int(p, "Color")) {
            (Some(c), _) => dye(c),
            (_, Some(n)) => dye(DYES[(n & 15) as usize]),
            _ => None,
        };
        if let Some(c) = color {
            out.push((name, c));
        }
    }
    out
}
