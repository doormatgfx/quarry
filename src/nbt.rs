//! A small borrowing NBT reader. Arrays stay as big-endian byte slices so that
//! chunks can be scanned without copying data nobody looks at.

use anyhow::{Result, bail};
use std::borrow::Cow;

#[derive(Debug, Clone)]
pub enum Tag<'a> {
    Byte(i8),
    Short(i16),
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    ByteArray(&'a [u8]),
    String(Cow<'a, str>),
    List(Vec<Tag<'a>>),
    Compound(Vec<(Cow<'a, str>, Tag<'a>)>),
    IntArray(&'a [u8]),
    LongArray(&'a [u8]),
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let Some(s) = self
            .pos
            .checked_add(n)
            .and_then(|end| self.buf.get(self.pos..end))
        else {
            bail!("NBT data ends early");
        };
        self.pos += n;
        Ok(s)
    }
    fn arr<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.take(N)?.try_into().unwrap())
    }
    fn len(&mut self) -> Result<usize> {
        let n = i32::from_be_bytes(self.arr()?);
        Ok(n.max(0) as usize)
    }
    fn string(&mut self) -> Result<Cow<'a, str>> {
        let n = u16::from_be_bytes(self.arr()?) as usize;
        Ok(String::from_utf8_lossy(self.take(n)?))
    }
    fn value(&mut self, ty: u8, depth: u32) -> Result<Tag<'a>> {
        if depth > 512 {
            bail!("NBT nested too deeply");
        }
        Ok(match ty {
            1 => Tag::Byte(self.arr::<1>()?[0] as i8),
            2 => Tag::Short(i16::from_be_bytes(self.arr()?)),
            3 => Tag::Int(i32::from_be_bytes(self.arr()?)),
            4 => Tag::Long(i64::from_be_bytes(self.arr()?)),
            5 => Tag::Float(f32::from_be_bytes(self.arr()?)),
            6 => Tag::Double(f64::from_be_bytes(self.arr()?)),
            7 => {
                let n = self.len()?;
                Tag::ByteArray(self.take(n)?)
            }
            8 => Tag::String(self.string()?),
            9 => {
                let et = self.arr::<1>()?[0];
                let n = self.len()?;
                if et == 0 {
                    return Ok(Tag::List(Vec::new()));
                }
                let mut v = Vec::with_capacity(n.min(4096));
                for _ in 0..n {
                    v.push(self.value(et, depth + 1)?);
                }
                Tag::List(v)
            }
            10 => {
                let mut v = Vec::with_capacity(8);
                loop {
                    let t = self.arr::<1>()?[0];
                    if t == 0 {
                        break;
                    }
                    let k = self.string()?;
                    v.push((k, self.value(t, depth + 1)?));
                }
                Tag::Compound(v)
            }
            11 => {
                let n = self.len()?;
                Tag::IntArray(self.take(n * 4)?)
            }
            12 => {
                let n = self.len()?;
                Tag::LongArray(self.take(n * 8)?)
            }
            _ => bail!("unknown NBT tag type {ty}"),
        })
    }
}

/// Parse a document with a named root tag, as stored on disk.
pub fn parse(buf: &[u8]) -> Result<Tag<'_>> {
    let mut r = Reader { buf, pos: 0 };
    let ty = r.arr::<1>()?[0];
    if ty != 10 {
        bail!("NBT root is not a compound");
    }
    r.string()?;
    r.value(10, 0)
}

impl<'a> Tag<'a> {
    pub fn get(&self, key: &str) -> Option<&Tag<'a>> {
        match self {
            Tag::Compound(v) => v.iter().find(|(k, _)| k == key).map(|(_, t)| t),
            _ => None,
        }
    }
    pub fn path(&self, keys: &[&str]) -> Option<&Tag<'a>> {
        keys.iter().try_fold(self, |t, k| t.get(k))
    }
    pub fn int(&self) -> Option<i64> {
        Some(match self {
            Tag::Byte(v) => *v as i64,
            Tag::Short(v) => *v as i64,
            Tag::Int(v) => *v as i64,
            Tag::Long(v) => *v,
            _ => return None,
        })
    }
    pub fn float(&self) -> Option<f64> {
        match self {
            Tag::Float(v) => Some(*v as f64),
            Tag::Double(v) => Some(*v),
            _ => self.int().map(|v| v as f64),
        }
    }
    pub fn str(&self) -> Option<&str> {
        match self {
            Tag::String(s) => Some(s),
            // Lists of mixed types box their plain entries as `{"": value}`.
            Tag::Compound(v) if v.len() == 1 && v[0].0.is_empty() => v[0].1.str(),
            _ => None,
        }
    }
    pub fn list(&self) -> &[Tag<'a>] {
        match self {
            Tag::List(v) => v,
            _ => &[],
        }
    }
    pub fn entries(&self) -> &[(Cow<'a, str>, Tag<'a>)] {
        match self {
            Tag::Compound(v) => v,
            _ => &[],
        }
    }
    pub fn ints(&self) -> Option<Vec<i32>> {
        match self {
            Tag::IntArray(b) => Some(
                b.chunks_exact(4)
                    .map(|c| i32::from_be_bytes(c.try_into().unwrap()))
                    .collect(),
            ),
            Tag::ByteArray(b) => Some(b.iter().map(|&b| b as i32).collect()),
            _ => None,
        }
    }
    pub fn longs(&self) -> Option<Vec<u64>> {
        match self {
            Tag::LongArray(b) => Some(
                b.chunks_exact(8)
                    .map(|c| u64::from_be_bytes(c.try_into().unwrap()))
                    .collect(),
            ),
            _ => None,
        }
    }
}
