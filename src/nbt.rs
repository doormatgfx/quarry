//! A small borrowing NBT reader. Arrays stay as big-endian byte slices so that
//! chunks can be scanned without copying data nobody looks at. `Walk` goes
//! further and only stops at the fields that are asked for.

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

#[derive(Clone)]
struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

const DEEPEST: u32 = 512;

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
        if depth > DEEPEST {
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
    /// Steps over a value.
    fn skip(&mut self, ty: u8, depth: u32) -> Result<()> {
        if depth > DEEPEST {
            bail!("NBT nested too deeply");
        }
        let n = match ty {
            1 => 1,
            2 => 2,
            3 | 5 => 4,
            4 | 6 => 8,
            7 => self.len()?,
            8 => u16::from_be_bytes(self.arr()?) as usize,
            9 => {
                let et = self.arr::<1>()?[0];
                let n = self.len()?;
                match et {
                    0 => 0,
                    1 => n,
                    2 => n * 2,
                    3 | 5 => n * 4,
                    4 | 6 => n * 8,
                    _ => {
                        for _ in 0..n {
                            self.skip(et, depth + 1)?;
                        }
                        0
                    }
                }
            }
            10 => {
                loop {
                    let t = self.arr::<1>()?[0];
                    if t == 0 {
                        break;
                    }
                    let n = u16::from_be_bytes(self.arr()?) as usize;
                    self.take(n)?;
                    self.skip(t, depth + 1)?;
                }
                0
            }
            11 => self.len()? * 4,
            12 => self.len()? * 8,
            _ => bail!("unknown NBT tag type {ty}"),
        };
        self.take(n).map(drop)
    }
}

/// Goes through a document from front to back. Whoever is called with a value's
/// type has to step past that value, with `value`, `skip`, `fields` or `items`.
#[derive(Clone)]
pub struct Walk<'a>(Reader<'a>);

impl<'a> Walk<'a> {
    /// Starts at the fields of the root compound.
    pub fn root(buf: &'a [u8]) -> Result<Self> {
        let mut r = Reader { buf, pos: 0 };
        if r.arr::<1>()?[0] != 10 {
            bail!("NBT root is not a compound");
        }
        r.skip(8, 0)?;
        Ok(Self(r))
    }

    /// Calls `f` with the name and type of every field of the compound here.
    pub fn fields(&mut self, mut f: impl FnMut(&mut Self, &'a [u8], u8) -> Result<()>) -> Result<()> {
        loop {
            let ty = self.0.arr::<1>()?[0];
            if ty == 0 {
                return Ok(());
            }
            let n = u16::from_be_bytes(self.0.arr()?) as usize;
            let key = self.0.take(n)?;
            f(self, key, ty)?;
        }
    }

    /// Calls `f` with the type of every item, if there is a list here. Steps
    /// over anything else.
    pub fn items(&mut self, ty: u8, mut f: impl FnMut(&mut Self, u8) -> Result<()>) -> Result<()> {
        if ty != 9 {
            return self.skip(ty);
        }
        let et = self.0.arr::<1>()?[0];
        let n = self.0.len()?;
        for _ in 0..if et == 0 { 0 } else { n } {
            f(self, et)?;
        }
        Ok(())
    }

    pub fn value(&mut self, ty: u8) -> Result<Tag<'a>> {
        self.0.value(ty, 0)
    }

    pub fn skip(&mut self, ty: u8) -> Result<()> {
        self.0.skip(ty, 0)
    }

    /// Steps over a value and gives its bytes.
    pub fn bytes(&mut self, ty: u8) -> Result<&'a [u8]> {
        let start = self.0.pos;
        self.skip(ty)?;
        Ok(&self.0.buf[start..self.0.pos])
    }
}

/// The value that `Walk::bytes` gave the bytes of.
pub fn value_of(bytes: &[u8], ty: u8) -> Result<Tag<'_>> {
    Reader { buf: bytes, pos: 0 }.value(ty, 0)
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
