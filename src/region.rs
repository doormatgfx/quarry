//! Reading chunks out of Anvil region files (`r.X.Z.mca`). Strictly read-only.

use crate::store::Store;
use anyhow::{Context, Result, bail};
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

    /// Decompressed NBT of one chunk; coordinates are local to the region (0..32).
    pub fn chunk(&self, lx: usize, lz: usize) -> Result<Option<Vec<u8>>> {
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
        let (cx, cz) = (self.rx * 32 + lx as i32, self.rz * 32 + lz as i32);
        decode(head[4], body, &self.store, cx, cz).map(Some)
    }
}

/// Read a single chunk, without loading its whole region where that can be avoided.
pub fn read_chunk(store: &Store, cx: i32, cz: i32) -> Result<Option<Vec<u8>>> {
    let (lx, lz) = ((cx & 31) as usize, (cz & 31) as usize);
    let Store::Dir(dir) = store else {
        // Packed regions can only be read from the start.
        return match RegionFile::open(store, cx >> 5, cz >> 5)? {
            Some(f) => f.chunk(lx, lz),
            None => Ok(None),
        };
    };
    let path = dir.join(file_name(cx >> 5, cz >> 5));
    let Ok(mut f) = std::fs::File::open(&path) else {
        return Ok(None);
    };
    let mut b4 = [0; 4];
    f.seek(SeekFrom::Start((((cz & 31) * 32 + (cx & 31)) * 4) as u64))?;
    if f.read_exact(&mut b4).is_err() {
        return Ok(None);
    }
    let off = (u32::from_be_bytes(b4) >> 8) as u64 * 4096;
    if off < 8192 {
        return Ok(None);
    }
    f.seek(SeekFrom::Start(off))?;
    let mut head = [0; 5];
    f.read_exact(&mut head)?;
    let len = u32::from_be_bytes(head[..4].try_into().unwrap()) as u64;
    if len == 0 {
        return Ok(None);
    }
    let mut body = Vec::new();
    if head[4] & 0x80 == 0 {
        f.take(len - 1).read_to_end(&mut body)?;
    }
    decode(head[4], &body, store, cx, cz).map(Some)
}

fn decode(kind: u8, body: &[u8], store: &Store, cx: i32, cz: i32) -> Result<Vec<u8>> {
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
    let mut out = Vec::with_capacity(body.len() * 6);
    match kind & 0x7f {
        1 => drop(flate2::read::GzDecoder::new(body).read_to_end(&mut out)?),
        2 => drop(flate2::read::ZlibDecoder::new(body).read_to_end(&mut out)?),
        3 => out.extend_from_slice(body),
        4 => lz4_blocks(body, &mut out)?,
        k => bail!("unsupported chunk compression {k}"),
    }
    Ok(out)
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
            0x20 => out.extend(lz4_flex::block::decompress(body, dlen)?),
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
