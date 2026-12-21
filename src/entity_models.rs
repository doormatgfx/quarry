//! Chests, beds, signs, skulls and friends. The game draws these with code, so
//! their shapes are written out here as the same textured boxes.

use crate::assets::{Assets, TexId};
use crate::blocks::State;
use crate::model::{Quad, Tint, V3, cross, dot, rotate, sub};

struct Build<'a> {
    assets: &'a Assets,
    out: Vec<Quad>,
}

type Xf<'f> = &'f dyn Fn(V3) -> V3;

impl Build<'_> {
    fn first(&self, names: &[String]) -> Option<TexId> {
        names
            .iter()
            .find(|n| self.assets.has_texture(n))
            .map(|n| self.assets.texture(n))
    }

    /// One `ModelPart` box: texture offset, origin and size in texels, then a
    /// transform into block texels (0..16).
    fn cube(&mut self, tex: TexId, (u, v): (f32, f32), o: V3, s: V3, grow: f32, xf: Xf) {
        let t = self.assets.tex(tex);
        // These sheets have a fixed layout; resource packs may scale them up.
        let small = ["entity/bell/", "entity/conduit/", "entity/decorated_pot/"];
        let scale = t.w as f32
            / if small.iter().any(|p| t.id.contains(p)) {
                32.0
            } else {
                64.0
            };
        let (tw, th) = (t.w as f32 / scale, t.h as f32 / scale);
        let [w, h, d] = s;
        let (a, b) = (
            o.map(|v| v - grow),
            [o[0] + w + grow, o[1] + h + grow, o[2] + d + grow],
        );
        let c = |i: usize| -> V3 {
            [
                [a[0], b[0]][i & 1],
                [a[1], b[1]][i >> 1 & 1],
                [a[2], b[2]][i >> 2 & 1],
            ]
        };
        let (f5, f6, f7) = (u + d, u + d + w, u + d + w + w);
        let (f8, f9) = (u + d + w + d, u + d + w + d + w);
        let (g10, g11, g12) = (v, v + d, v + d + h);
        // Corner order and texture rectangle for each side of the box.
        let faces: [([usize; 4], [f32; 4]); 6] = [
            ([5, 4, 0, 1], [f5, g10, f6, g11]),
            ([3, 2, 6, 7], [f6, g11, f7, g10]),
            ([0, 4, 6, 2], [u, g11, f5, g12]),
            ([1, 0, 2, 3], [f5, g11, f6, g12]),
            ([5, 1, 3, 7], [f6, g11, f8, g12]),
            ([4, 5, 7, 6], [f8, g11, f9, g12]),
        ];
        let mid = xf([
            (a[0] + b[0]) / 2.0,
            (a[1] + b[1]) / 2.0,
            (a[2] + b[2]) / 2.0,
        ]);
        for (idx, [u1, v1, u2, v2]) in faces {
            let p = idx.map(|i| xf(c(i)));
            let uv = [[u2, v1], [u1, v1], [u1, v2], [u2, v2]].map(|[x, y]| [x / tw, y / th]);
            let n = cross(sub(p[2], p[0]), sub(p[3], p[1]));
            if dot(n, n) < 1e-6 {
                continue;
            }
            let flip = dot(n, sub(p[0], mid)) < 0.0;
            let (mut p, mut uv) = (p.map(|q| q.map(|v| v / 16.0)), uv);
            if flip {
                p.reverse();
                uv.reverse();
            }
            self.out.push(Quad::new(p, uv, tex));
        }
    }
}

pub fn yaw_of(facing: &str) -> f32 {
    match facing {
        "west" => 90.0,
        "north" => 180.0,
        "east" => 270.0,
        _ => 0.0,
    }
}

fn about_center(p: V3, axis: usize, deg: f32) -> V3 {
    rotate(p.map(|v| v - 8.0), axis, deg).map(|v| v + 8.0)
}

fn add(a: V3, b: V3) -> V3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

pub fn dye(name: &str) -> Option<[u8; 3]> {
    let c: u32 = match name {
        "white" => 0xf9fffe,
        "orange" => 0xf9801d,
        "magenta" => 0xc74ebd,
        "light_blue" => 0x3ab3da,
        "yellow" => 0xfed83d,
        "lime" => 0x80c71f,
        "pink" => 0xf38baa,
        "gray" => 0x474f52,
        "light_gray" => 0x9d9d97,
        "cyan" => 0x169c9c,
        "purple" => 0x8932b8,
        "blue" => 0x3c44aa,
        "brown" => 0x835432,
        "green" => 0x5e7c16,
        "red" => 0xb02e26,
        "black" => 0x1d1d21,
        _ => return None,
    };
    Some([(c >> 16) as u8, (c >> 8) as u8, c as u8])
}

/// Extra quads for a block, or `None` if it has no built-in shape. `bare` tells
/// whether its model files drew nothing.
pub fn build(assets: &Assets, s: &State, bare: bool) -> Option<Vec<Quad>> {
    let n = s.name.strip_prefix("minecraft:")?;
    let mut b = Build {
        assets,
        out: Vec::new(),
    };
    let facing = s.prop("facing").unwrap_or("north");
    let yaw = yaw_of(facing);
    let rotation = || {
        s.prop("rotation")
            .and_then(|r| r.parse::<f32>().ok())
            .unwrap_or(0.0)
            * 22.5
    };

    if n == "bell" {
        let t = b.first(&["entity/bell/bell_body".into()])?;
        b.cube(t, (0.0, 0.0), [5.0, 6.0, 5.0], [6.0, 7.0, 6.0], 0.0, &|p| p);
        b.cube(
            t,
            (0.0, 13.0),
            [4.0, 4.0, 4.0],
            [8.0, 2.0, 8.0],
            0.0,
            &|p| p,
        );
        return Some(b.out);
    }
    if !bare {
        return None;
    }

    if n.ends_with("chest") {
        chest(&mut b, s, n, yaw)?;
    } else if n.ends_with("shulker_box") {
        let color = n.strip_suffix("shulker_box").unwrap().trim_end_matches('_');
        let name = if color.is_empty() {
            "shulker".into()
        } else {
            format!("shulker_{color}")
        };
        let t = b.first(&[format!("entity/shulker/{name}")])?;
        let up = s.prop("facing").unwrap_or("up").to_string();
        let xf = move |p: V3| {
            let p = [p[0], -(p[1] - 16.0), -p[2]]; // the model hangs upside down
            let p = match up.as_str() {
                "down" => rotate(p, 0, 180.0),
                "north" => rotate(p, 0, -90.0),
                "south" => rotate(p, 0, 90.0),
                "west" => rotate(p, 2, 90.0),
                "east" => rotate(p, 2, -90.0),
                _ => p,
            };
            p.map(|v| v + 8.0)
        };
        b.cube(
            t,
            (0.0, 28.0),
            [-8.0, 16.0, -8.0],
            [16.0, 8.0, 16.0],
            0.0,
            &xf,
        );
        b.cube(
            t,
            (0.0, 0.0),
            [-8.0, 8.0, -8.0],
            [16.0, 12.0, 16.0],
            0.0,
            &|p| {
                // Keep the lid a hair larger so it does not share planes with the base.
                let q = xf(p);
                q.map(|v| 8.0 + (v - 8.0) * 1.001)
            },
        );
    } else if let Some(color) = n.strip_suffix("_bed") {
        let t = b.first(&[format!("entity/bed/{color}")])?;
        let xf = move |p: V3| {
            let p = rotate(p.map(|v| v - 8.0), 2, 180.0 + yaw).map(|v| v + 8.0);
            add(rotate(p, 0, 90.0), [0.0, 9.0, 0.0])
        };
        let leg = |o: V3, z: f32| move |p: V3| xf(add(rotate(rotate(p, 0, 90.0), 2, z), o));
        let zero = [0.0; 3];
        if s.prop("part") == Some("head") {
            b.cube(t, (0.0, 0.0), zero, [16.0, 16.0, 6.0], 0.0, &xf);
            b.cube(
                t,
                (50.0, 6.0),
                [0.0, 6.0, 0.0],
                [3.0; 3],
                0.0,
                &leg(zero, 90.0),
            );
            b.cube(
                t,
                (50.0, 18.0),
                [-16.0, 6.0, 0.0],
                [3.0; 3],
                0.0,
                &leg(zero, 180.0),
            );
        } else {
            b.cube(t, (0.0, 22.0), zero, [16.0, 16.0, 6.0], 0.0, &xf);
            b.cube(
                t,
                (50.0, 0.0),
                [0.0, 6.0, -16.0],
                [3.0; 3],
                0.0,
                &leg(zero, 0.0),
            );
            b.cube(
                t,
                (50.0, 12.0),
                [-16.0, 6.0, -16.0],
                [3.0; 3],
                0.0,
                &leg(zero, 270.0),
            );
        }
    } else if n.ends_with("hanging_sign") {
        hanging_sign(&mut b, s, n, yaw, rotation())?;
    } else if n.ends_with("_sign") {
        let wall = n.ends_with("_wall_sign");
        let wood = n.trim_end_matches("_sign").trim_end_matches("_wall");
        let t = b.first(&[format!("entity/signs/{wood}")])?;
        let angle = if wall { yaw } else { rotation() };
        let k = 2.0 / 3.0;
        let xf = move |p: V3| {
            let mut p = [p[0] * k, -p[1] * k, -p[2] * k];
            if wall {
                p = add(p, [0.0, -5.0, -7.0]);
            }
            rotate(p, 1, -angle).map(|v| v + 8.0)
        };
        b.cube(
            t,
            (0.0, 0.0),
            [-12.0, -14.0, -1.0],
            [24.0, 12.0, 2.0],
            0.0,
            &xf,
        );
        if !wall {
            b.cube(
                t,
                (0.0, 14.0),
                [-1.0, -2.0, -1.0],
                [2.0, 14.0, 2.0],
                0.0,
                &xf,
            );
        }
    } else if n.ends_with("_banner") {
        let wall = n.ends_with("_wall_banner");
        let color = dye(n.trim_end_matches("_banner").trim_end_matches("_wall"))?;
        let wood = b.first(&[
            "entity/banner/banner_base".into(),
            "entity/banner_base".into(),
        ])?;
        let cloth = b.first(&["entity/banner/base".into(), "entity/banner_base".into()])?;
        let angle = if wall { yaw } else { rotation() };
        let k = 2.0 / 3.0;
        let xf = move |p: V3| {
            let p = [p[0] * k, -p[1] * k, -p[2] * k];
            if wall {
                add(
                    rotate(add(p, [0.0, -5.0, -7.0]), 1, -angle),
                    [8.0, -16.0 / 6.0, 8.0],
                )
            } else {
                rotate(p, 1, -angle).map(|v| v + 8.0)
            }
        };
        if !wall {
            b.cube(
                wood,
                (44.0, 0.0),
                [-1.0, -30.0, -1.0],
                [2.0, 42.0, 2.0],
                0.0,
                &xf,
            );
        }
        b.cube(
            wood,
            (0.0, 42.0),
            [-10.0, -32.0, -1.0],
            [20.0, 2.0, 2.0],
            0.0,
            &xf,
        );
        let from = b.out.len();
        b.cube(
            cloth,
            (0.0, 0.0),
            [-10.0, -32.0, -2.0],
            [20.0, 40.0, 1.0],
            0.0,
            &xf,
        );
        for q in &mut b.out[from..] {
            q.tint = Tint::Fixed(color);
        }
    } else if n.ends_with("_skull") || n.ends_with("_head") && n != "piston_head" {
        skull(&mut b, n, facing, rotation())?;
    } else if n == "conduit" {
        let t = b.first(&["entity/conduit/base".into()])?;
        b.cube(t, (0.0, 0.0), [5.0; 3], [6.0; 3], 0.0, &|p| p);
    } else if n == "decorated_pot" {
        let base = b.first(&["entity/decorated_pot/decorated_pot_base".into()])?;
        let side = b.first(&["entity/decorated_pot/decorated_pot_side".into()])?;
        b.cube(
            base,
            (0.0, 0.0),
            [4.0, 17.0, 4.0],
            [8.0, 3.0, 8.0],
            -0.1,
            &|p| p,
        );
        b.cube(
            base,
            (0.0, 5.0),
            [5.0, 16.0, 5.0],
            [6.0, 1.0, 6.0],
            0.2,
            &|p| p,
        );
        for i in 0..4 {
            let p = [
                [1.0, 16.0, 15.0],
                [1.0, 0.0, 15.0],
                [15.0, 0.0, 15.0],
                [15.0, 16.0, 15.0],
            ]
            .map(|p| about_center(p, 1, 90.0 * i as f32).map(|v| v / 16.0));
            let (l, r) = (1.0 / 16.0, 15.0 / 16.0);
            b.out
                .push(Quad::new(p, [[l, 0.0], [l, 1.0], [r, 1.0], [r, 0.0]], side));
        }
        for (y, u) in [(16.0, 14.0), (0.0, 0.0)] {
            let mut p = [
                [1.0, y, 1.0],
                [1.0, y, 15.0],
                [15.0, y, 15.0],
                [15.0, y, 1.0],
            ]
            .map(|p| p.map(|v| v / 16.0));
            let (u0, u1, v0, v1) = (u / 32.0, (u + 14.0) / 32.0, 13.0 / 32.0, 27.0 / 32.0);
            let mut uv = [[u0, v0], [u0, v1], [u1, v1], [u1, v0]];
            if y == 0.0 {
                p.reverse();
                uv.reverse();
            }
            b.out.push(Quad::new(p, uv, base));
        }
    } else if n == "end_portal" {
        let t = b.first(&[
            "entity/end_portal/end_portal".into(),
            "entity/end_portal".into(),
        ])?;
        let y = 0.75;
        let p = [[0.0, y, 0.0], [0.0, y, 1.0], [1.0, y, 1.0], [1.0, y, 0.0]];
        b.out.push(Quad::new(
            p,
            [[0.0, 0.0], [0.0, 1.0], [1.0, 1.0], [1.0, 0.0]],
            t,
        ));
    } else {
        return None;
    }
    Some(b.out)
}

fn chest(b: &mut Build, s: &State, n: &str, yaw: f32) -> Option<()> {
    let kind = match n {
        "chest" => "normal",
        "trapped_chest" => "trapped",
        "ender_chest" => "ender",
        _ => match n.trim_start_matches("waxed_") {
            "copper_chest" => "copper",
            "exposed_copper_chest" => "copper_exposed",
            "weathered_copper_chest" => "copper_weathered",
            "oxidized_copper_chest" => "copper_oxidized",
            _ => return None,
        },
    };
    let half = s.prop("type").unwrap_or("single");
    let name = if half == "single" {
        kind.to_string()
    } else {
        format!("{kind}_{half}")
    };
    let t = b.first(&[
        format!("entity/chest/{name}"),
        format!("entity/chest/{kind}"),
    ])?;
    let (x, w, lx, lw) = match half {
        "left" => (0.0, 15.0, 0.0, 1.0),
        "right" => (1.0, 15.0, 15.0, 1.0),
        _ => (1.0, 14.0, 7.0, 2.0),
    };
    let xf = move |p: V3| about_center(p, 1, -yaw);
    b.cube(t, (0.0, 19.0), [x, 0.0, 1.0], [w, 10.0, 14.0], 0.0, &xf);
    // The lid overlaps the base by one texel; shave it so the planes stay apart.
    b.cube(t, (0.0, 0.0), [x, 9.0, 1.0], [w, 5.0, 14.0], 0.01, &xf);
    b.cube(t, (0.0, 0.0), [lx, 7.0, 15.0], [lw, 4.0, 1.0], 0.0, &xf);
    Some(())
}

fn hanging_sign(b: &mut Build, s: &State, n: &str, yaw: f32, rot: f32) -> Option<()> {
    let wall = n.ends_with("_wall_hanging_sign");
    let wood = n
        .trim_end_matches("_hanging_sign")
        .trim_end_matches("_wall");
    let t = b.first(&[format!("entity/signs/hanging/{wood}")])?;
    let angle = if wall { yaw } else { rot };
    let xf = move |p: V3| {
        add(
            rotate([p[0], -p[1] - 5.0, -p[2]], 1, -angle),
            [8.0, 15.0, 8.0],
        )
    };
    b.cube(
        t,
        (0.0, 12.0),
        [-7.0, 0.0, -1.0],
        [14.0, 10.0, 2.0],
        0.0,
        &xf,
    );
    if wall {
        b.cube(
            t,
            (0.0, 0.0),
            [-8.0, -6.0, -2.0],
            [16.0, 2.0, 4.0],
            0.0,
            &xf,
        );
    }
    if !wall && s.prop("attached") == Some("true") {
        b.cube(
            t,
            (14.0, 6.0),
            [-6.0, -6.0, 0.0],
            [12.0, 6.0, 0.0],
            0.0,
            &xf,
        );
    } else {
        for (x, u, a) in [
            (-5.0, 0.0, -45.0),
            (-5.0, 6.0, 45.0),
            (5.0, 0.0, -45.0),
            (5.0, 6.0, 45.0),
        ] {
            b.cube(t, (u, 6.0), [-1.5, 0.0, 0.0], [3.0, 6.0, 0.0], 0.0, &|p| {
                xf(add(rotate(p, 1, a), [x, -6.0, 0.0]))
            });
        }
    }
    Some(())
}

fn skull(b: &mut Build, n: &str, facing: &str, rot: f32) -> Option<()> {
    let wall = n.contains("_wall_");
    let kind = n.replace("_wall_", "_");
    let (tex, hat, wide): (&[&str], bool, bool) = match kind.as_str() {
        "skeleton_skull" => (&["entity/skeleton/skeleton"], false, false),
        "wither_skeleton_skull" => (&["entity/skeleton/wither_skeleton"], false, false),
        "zombie_head" => (&["entity/zombie/zombie"], true, false),
        "creeper_head" => (&["entity/creeper/creeper"], false, false),
        "player_head" => (&["entity/player/wide/steve", "entity/steve"], true, false),
        "piglin_head" => (&["entity/piglin/piglin"], false, true),
        _ => return None,
    };
    let t = b.first(&tex.iter().map(|s| s.to_string()).collect::<Vec<_>>())?;
    let yaw = if wall { yaw_of(facing) + 180.0 } else { rot };
    let at = match (wall, facing) {
        (false, _) => [8.0, 0.0, 8.0],
        (_, "north") => [8.0, 4.0, 12.0],
        (_, "south") => [8.0, 4.0, 4.0],
        (_, "west") => [12.0, 4.0, 8.0],
        _ => [4.0, 4.0, 8.0],
    };
    let xf = move |p: V3| {
        let p = rotate(p, 1, yaw);
        add([-p[0], -p[1], p[2]], at)
    };
    if wide {
        b.cube(
            t,
            (0.0, 0.0),
            [-5.0, -8.0, -4.0],
            [10.0, 8.0, 8.0],
            0.0,
            &xf,
        );
    } else {
        b.cube(t, (0.0, 0.0), [-4.0, -8.0, -4.0], [8.0; 3], 0.0, &xf);
    }
    if hat {
        b.cube(t, (32.0, 0.0), [-4.0, -8.0, -4.0], [8.0; 3], 0.25, &xf);
    }
    Some(())
}
