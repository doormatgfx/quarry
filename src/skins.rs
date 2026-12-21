//! Players' own skins, fetched from Mojang when asked to and kept on disk.
//! This is the only part of Quarry that goes online, and it is off by default.

use std::path::PathBuf;
use std::process::Command;

pub struct Skin {
    /// 64×64 RGBA.
    pub rgba: Vec<u8>,
    pub slim: bool,
    pub name: Option<String>,
}

fn dir() -> Option<PathBuf> {
    Some(dirs::cache_dir()?.join("quarry").join("skins"))
}

/// Accounts bought from Mojang have random ids; offline servers make theirs
/// up from the name, and those have no skin to fetch.
pub fn is_account(uuid: &str) -> bool {
    let hex: String = uuid.chars().filter(|c| *c != '-').collect();
    hex.len() == 32 && hex.chars().all(|c| c.is_ascii_hexdigit()) && hex.as_bytes()[12] == b'4'
}

fn curl(url: &str) -> Option<Vec<u8>> {
    let out = Command::new("curl")
        .args(["-fsSL", "--max-time", "8", "--proto", "=https", url])
        .output()
        .ok()?;
    (out.status.success() && !out.stdout.is_empty()).then_some(out.stdout)
}

fn base64(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.bytes().filter(|c| *c != b'=' && !c.is_ascii_whitespace()) {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        };
        acc = acc << 6 | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// Skins from before 2014 are 64×32 and use one arm and one leg for both sides.
fn modernise(w: u32, h: u32, px: Vec<u8>) -> Option<Vec<u8>> {
    if (w, h) == (64, 64) {
        return Some(px);
    }
    if (w, h) != (64, 32) {
        return None;
    }
    let mut out = vec![0u8; 64 * 64 * 4];
    out[..px.len()].copy_from_slice(&px);
    // Old skins often have the hat area painted solid; the game then shows no hat.
    let area = |x0: usize, y0: usize, x1: usize, y1: usize| (y0..y1).flat_map(move |y| (x0..x1).map(move |x| (y * 64 + x) * 4 + 3));
    if area(32, 0, 64, 32).all(|i| out[i] >= 128) {
        area(32, 0, 64, 32).for_each(|i| out[i] = 0);
    }
    for (x0, y0, x1, y1) in [(0, 0, 32, 16), (0, 16, 64, 32)] {
        area(x0, y0, x1, y1).for_each(|i| out[i] = 255);
    }
    // Each limb is a 16×16 block of the sheet; the left one is the right one mirrored.
    let at = |x: usize, y: usize| (y * 64 + x) * 4;
    for (sx, sy, dx, dy) in [(0, 16, 16, 48), (40, 16, 32, 48)] {
        for y in 0..16 {
            for x in 0..16 {
                // The unwrapped box: top and bottom in the first four rows, then
                // side, front, side, back. Each is flipped, and the sides trade places.
                let from = match (y < 4, x) {
                    (true, 4..=7) => 11 - x,
                    (true, 8..=11) => 19 - x,
                    (true, _) => x,
                    (false, 0..=11) => 11 - x,
                    (false, _) => 27 - x,
                };
                let (s, d) = (at(sx + from, sy + y), at(dx + x, dy + y));
                let p: [u8; 4] = out[s..s + 4].try_into().unwrap();
                out[d..d + 4].copy_from_slice(&p);
            }
        }
    }
    Some(out)
}

fn load(uuid: &str) -> Option<Skin> {
    let d = dir()?;
    let meta: serde_json::Value = serde_json::from_slice(&std::fs::read(d.join(format!("{uuid}.json"))).ok()?).ok()?;
    let (w, h, px) = crate::assets::decode_png(&std::fs::read(d.join(format!("{uuid}.png"))).ok()?).ok()?;
    Some(Skin {
        rgba: modernise(w, h, px)?,
        slim: meta["slim"].as_bool().unwrap_or(false),
        name: meta["name"].as_str().map(str::to_string),
    })
}

/// A player's skin from the disk cache, or from Mojang if `online` allows it.
pub fn get(uuid: &str, online: bool) -> Option<Skin> {
    let uuid: String = uuid.chars().filter(|c| *c != '-').collect::<String>().to_lowercase();
    if !is_account(&uuid) {
        return None;
    }
    if let Some(s) = load(&uuid) {
        return Some(s);
    }
    if !online {
        return None;
    }
    let profile = curl(&format!("https://sessionserver.mojang.com/session/minecraft/profile/{uuid}"))?;
    let profile: serde_json::Value = serde_json::from_slice(&profile).ok()?;
    let value = profile["properties"].as_array()?.iter().find(|p| p["name"] == "textures")?["value"].as_str()?;
    let textures: serde_json::Value = serde_json::from_slice(&base64(value)?).ok()?;
    let skin = &textures["textures"]["SKIN"];
    let url = skin["url"].as_str()?.replacen("http://", "https://", 1);
    if !url.starts_with("https://textures.minecraft.net/texture/") {
        return None;
    }
    let png = curl(&url)?;
    crate::assets::decode_png(&png).ok()?;
    let d = dir()?;
    std::fs::create_dir_all(&d).ok()?;
    let meta = serde_json::json!({ "slim": skin["metadata"]["model"] == "slim", "name": profile["name"] });
    std::fs::write(d.join(format!("{uuid}.png")), png).ok()?;
    std::fs::write(d.join(format!("{uuid}.json")), meta.to_string()).ok()?;
    load(&uuid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_real_accounts_are_looked_up() {
        assert!(is_account("069a79f4-44e9-4726-a5be-fca90e38aaf5"));
        assert!(!is_account("b50ad385-829d-3141-a216-7e7d7539ba7f"), "made up from a name by an offline server");
        assert!(!is_account("../../etc/passwd"));
    }

    /// Goes online: `cargo test --release known_skin -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn fetches_a_known_skin() {
        let s = get("069a79f4-44e9-4726-a5be-fca90e38aaf5", true).expect("Notch has a skin");
        assert_eq!(s.rgba.len(), 64 * 64 * 4);
        println!("{:?}, slim: {}", s.name, s.slim);
    }

    #[test]
    fn old_skins_get_a_left_side() {
        let mut px = vec![0u8; 64 * 32 * 4];
        // One marked pixel on the outer side of the right leg, top row.
        px[(20 * 64) * 4] = 200;
        let out = modernise(64, 32, px).unwrap();
        // It lands on the far edge of the left leg's outer side.
        assert_eq!(out[(52 * 64 + 16 + 11) * 4], 200);
        assert!(modernise(64, 64, vec![0; 64 * 64 * 4]).is_some());
        assert!(modernise(128, 128, vec![]).is_none());
    }

    #[test]
    fn base64_round_trip() {
        assert_eq!(base64("eyJhIjoxfQ==").unwrap(), b"{\"a\":1}");
        assert!(base64("not base64!").is_none());
    }
}
