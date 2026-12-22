//! Reading chunks out of Anvil region files (`r.X.Z.mca`). Strictly read-only.

use crate::store::Store;
use anyhow::{Context, Result, bail};
use flate2::{Decompress, FlushDecompress, Status};
use std::cell::RefCell;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

pub struct RegionFile {
    data: Arc<Vec<u8>>,
    store: Store,
    pub rx: i32,
    pub rz: i32,
}

pub fn file_name(rx: i32, rz: i32) -> String {
    format!("r.{rx}.{rz}.mca")
}

pub fn parse_name(name: &str) -> Option<(i32, i32)> {
    let mut it = name.strip_prefix("r.")?.strip_suffix(".mca")?.split('.');
    let r = (it.next()?.parse().ok()?, it.next()?.parse().ok()?);
    it.next().is_none().then_some(r)
}

impl RegionFile {
    /// `None` when the region does not exist or is empty.
    pub fn open(store: &Store, rx: i32, rz: i32) -> Result<Option<Self>> {
        let data = store.read(&file_name(rx, rz))?;
        Ok(data.filter(|d| d.len() >= 8192).map(|data| Self {
            data,
            store: store.clone(),
            rx,
            rz,
        }))
    }

    /// Hands the unpacked NBT of one chunk to `f`; coordinates are local to the
    /// region (0..32). `None` when the region does not have the chunk.
    pub fn with_chunk<T>(&self, lx: usize, lz: usize, f: impl FnOnce(&[u8]) -> T) -> Result<Option<T>> {
        let Some((kind, body)) = self.packed(lx, lz)? else {
            return Ok(None);
        };
        let (cx, cz) = (self.rx * 32 + lx as i32, self.rz * 32 + lz as i32);
        decode(kind, body, &self.store, cx, cz, f).map(Some)
    }

    /// How a chunk is compressed, and its data as it sits in the file.
    fn packed(&self, lx: usize, lz: usize) -> Result<Option<(u8, &[u8])>> {
        let i = (lz * 32 + lx) * 4;
        let loc = u32::from_be_bytes(self.data[i..i + 4].try_into().unwrap());
        let off = (loc >> 8) as usize * 4096;
        if off < 8192 {
            return Ok(None);
        }
        let Some(head) = self.data.get(off..off + 5) else {
            bail!("chunk header out of range")
        };
        let len = u32::from_be_bytes(head[..4].try_into().unwrap()) as usize;
        if len == 0 {
            return Ok(None);
        }
        let body = if head[4] & 0x80 != 0 {
            Some(&[][..])
        } else {
            self.data.get(off + 5..off + 4 + len)
        };
        let Some(body) = body else {
            bail!("chunk data out of range")
        };
        Ok(Some((head[4], body)))
    }
}

/// Read a single chunk, without loading its whole region where that can be avoided.
pub fn read_chunk<T>(store: &Store, cx: i32, cz: i32, f: impl FnOnce(&[u8]) -> T) -> Result<Option<T>> {
    let (lx, lz) = ((cx & 31) as usize, (cz & 31) as usize);
    let Store::Dir(dir) = store else {
        // Packed regions can only be read from the start.
        return match RegionFile::open(store, cx >> 5, cz >> 5)? {
            Some(r) => r.with_chunk(lx, lz, f),
            None => Ok(None),
        };
    };
    let path = dir.join(file_name(cx >> 5, cz >> 5));
    let Ok(mut file) = std::fs::File::open(&path) else {
        return Ok(None);
    };
    let mut b4 = [0; 4];
    file.seek(SeekFrom::Start((((cz & 31) * 32 + (cx & 31)) * 4) as u64))?;
    if file.read_exact(&mut b4).is_err() {
        return Ok(None);
    }
    let off = (u32::from_be_bytes(b4) >> 8) as u64 * 4096;
    if off < 8192 {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(off))?;
    let mut head = [0; 5];
    file.read_exact(&mut head)?;
    let len = u32::from_be_bytes(head[..4].try_into().unwrap()) as u64;
    if len == 0 {
        return Ok(None);
    }
    let mut body = Vec::new();
    if head[4] & 0x80 == 0 {
        file.take(len - 1).read_to_end(&mut body)?;
    }
    decode(head[4], &body, store, cx, cz, f).map(Some)
}

/// What a thread keeps at hand to unpack with, so that chunks by the thousand
/// do not each ask for memory of their own.
struct Unpacker {
    zlib: Decompress,
    out: Vec<u8>,
}

thread_local!(static UNPACKER: RefCell<Option<Unpacker>> = const { RefCell::new(None) });

fn decode<T>(
    kind: u8,
    body: &[u8],
    store: &Store,
    cx: i32,
    cz: i32,
    f: impl FnOnce(&[u8]) -> T,
) -> Result<T> {
    let external;
    let body = if kind & 0x80 != 0 {
        // Oversized chunks live in their own file next to the region.
        external = store
            .read(&format!("c.{cx}.{cz}.mcc"))?
            .context("an oversized chunk's own file is missing")?;
        &external[..]
    } else {
        body
    };
    if kind & 0x7f == 3 {
        return Ok(f(body));
    }
    // Taken out for as long as it is in use, so that `f` could read chunks too.
    let mut u = UNPACKER.take().unwrap_or_else(|| Unpacker {
        zlib: Decompress::new(true),
        out: Vec::new(),
    });
    u.out.clear();
    let done = match kind & 0x7f {
        1 => flate2::read::GzDecoder::new(body).read_to_end(&mut u.out).map(drop).map_err(Into::into),
        2 => inflate(&mut u.zlib, body, &mut u.out),
        4 => lz4_blocks(body, &mut u.out),
        k => Err(anyhow::anyhow!("unsupported chunk compression {k}")),
    };
    let r = done.map(|_| f(&u.out));
    UNPACKER.set(Some(u));
    r
}

/// Unpacks zlib data in one go if `out` has the room, or in a few steps if not.
fn inflate(z: &mut Decompress, body: &[u8], out: &mut Vec<u8>) -> Result<()> {
    z.reset(true);
    out.reserve(body.len() * 6 + 64);
    loop {
        let rest = &body[z.total_in() as usize..];
        if z.decompress_vec(rest, out, FlushDecompress::Finish)? == Status::StreamEnd {
            return Ok(());
        }
        if out.len() < out.capacity() {
            return Ok(()); // cut short; reading the NBT will tell
        }
        out.reserve(out.len());
    }
}

/// lz4-java's `LZ4BlockOutputStream` framing, used by `region-file-compression=lz4`.
fn lz4_blocks(mut b: &[u8], out: &mut Vec<u8>) -> Result<()> {
    while b.len() >= 21 && &b[..8] == b"LZ4Block" {
        let method = b[8] & 0xf0;
        let clen = u32::from_le_bytes(b[9..13].try_into().unwrap()) as usize;
        let dlen = u32::from_le_bytes(b[13..17].try_into().unwrap()) as usize;
        if dlen == 0 {
            break;
        }
        let Some(body) = b.get(21..21 + clen) else {
            bail!("truncated lz4 block")
        };
        match method {
            0x10 => out.extend_from_slice(body),
            0x20 => {
                let at = out.len();
                out.resize(at + dlen, 0);
                let n = lz4_flex::block::decompress_into(body, &mut out[at..])?;
                out.truncate(at + n);
            }
            _ => bail!("unknown lz4 method"),
        }
        b = &b[21 + clen..];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(parse_name("r.-1.12.mca"), Some((-1, 12)));
        assert_eq!(parse_name("r.1.mca"), None);
        assert_eq!(parse_name("c.1.2.mcc"), None);
    }

    #[test]
    fn zlib_of_any_size() {
        use std::io::Write;
        let mut z = Decompress::new(true);
        let mut out = Vec::new();
        // Far better compression than anyone would set memory aside for.
        for len in [0usize, 1, 70_000, 3_000_000, 5] {
            let raw: Vec<u8> = (0..len).map(|i| (i / 5000) as u8).collect();
            let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            e.write_all(&raw).unwrap();
            let packed = e.finish().unwrap();
            out.clear();
            out.shrink_to_fit();
            inflate(&mut z, &packed, &mut out).unwrap();
            assert!(out == raw, "{len} bytes");
        }
        assert!(inflate(&mut z, b"no zlib at all", &mut out).is_err());
        // A damaged chunk may hold nothing whatsoever.
        let mut out = Vec::new();
        let _ = inflate(&mut z, b"", &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn lz4_framing() {
        let raw = b"hello hello hello hello hello".repeat(20);
        let c = lz4_flex::block::compress(&raw);
        let mut f = b"LZ4Block".to_vec();
        f.push(0x26);
        f.extend((c.len() as u32).to_le_bytes());
        f.extend((raw.len() as u32).to_le_bytes());
        f.extend([0; 4]);
        f.extend(&c);
        let mut out = Vec::new();
        lz4_blocks(&f, &mut out).unwrap();
        assert_eq!(out, raw);
    }
}
