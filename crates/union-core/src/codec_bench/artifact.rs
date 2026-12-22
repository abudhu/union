//! A single bounded, offline hardware result. All scalar fields are little
//! endian. The version binds the generator and the fixed 180-frame timeline.
use super::{Case, Encoded, FRAMES, MAGIC, MAX_CASE, MAX_FRAME, MAX_HEADER, matrix};

#[derive(Debug)]
pub struct Sample<'a> {
    pub prepare_us: u64,
    pub encode_us: u64,
    pub data: &'a [u8],
}

pub struct Recording<'a> {
    pub encoder: &'a str,
    pub header: &'a [u8],
    pub frames: Vec<Sample<'a>>,
}

type Result<T, E = &'static str> = std::result::Result<T, E>;

fn take<'a>(src: &mut &'a [u8], len: usize) -> Result<&'a [u8]> {
    let (head, tail) = src
        .split_at_checked(len)
        .ok_or("truncated codec recording")?;
    *src = tail;
    Ok(head)
}
fn scalar(src: &mut &[u8]) -> Result<u32> {
    Ok(u32::from_le_bytes(take(src, 4)?.try_into().unwrap()))
}
fn block<'a>(src: &mut &'a [u8], limit: usize) -> Result<&'a [u8]> {
    let n = scalar(src)? as usize;
    if n > limit {
        return Err("oversized codec record");
    }
    take(src, n)
}

impl<'a> Recording<'a> {
    pub fn parse(mut src: &'a [u8], expected: Case) -> Result<Self> {
        if src.len() > MAX_CASE
            || take(&mut src, MAGIC.len())? != MAGIC
            || !matrix().any(|c| c == expected)
            || scalar(&mut src)? != expected.codec as u32
            || scalar(&mut src)? != expected.mbps
        {
            return Err("unexpected recording version, codec, rate or size");
        }
        let encoder = std::str::from_utf8(block(&mut src, 256)?).map_err(|_| "bad encoder name")?;
        if encoder.trim().is_empty() || encoder.chars().any(char::is_control) {
            return Err("bad encoder name");
        }
        let header = block(&mut src, MAX_HEADER)?;
        let mut frames = Vec::with_capacity(FRAMES);
        for _ in 0..FRAMES {
            let prepare_us = scalar(&mut src)?.into();
            let encode_us = scalar(&mut src)?.into();
            let data = block(&mut src, MAX_FRAME)?;
            if data.is_empty() {
                return Err("missing encoded picture");
            }
            frames.push(Sample {
                prepare_us,
                encode_us,
                data,
            });
        }
        if !src.is_empty() {
            return Err("extra data after final picture");
        }
        Ok(Self {
            encoder,
            header,
            frames,
        })
    }
}

impl Encoded {
    /// Emit to an already-bounded sink without allocating another recording.
    pub fn emit(&self, case: Case, mut send: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        if self.frames.len() != FRAMES || self.encoder.len() > 256 || self.header.len() > MAX_HEADER
        {
            return Err("wrong picture count or oversized codec header");
        }
        let mut remaining = MAX_CASE;
        let mut write = |data: &[u8]| {
            remaining = remaining
                .checked_sub(data.len())
                .ok_or("codec case too large")?;
            send(data)
        };
        write(MAGIC)?;
        write(&(case.codec as u32).to_le_bytes())?;
        write(&case.mbps.to_le_bytes())?;
        for data in [self.encoder.as_bytes(), self.header.as_slice()] {
            write(&(data.len() as u32).to_le_bytes())?;
            write(data)?;
        }
        for f in &self.frames {
            if f.data.is_empty() || f.data.len() > MAX_FRAME {
                return Err("invalid picture size");
            }
            for v in [f.prepare_us, f.encode_us, f.data.len() as u64] {
                write(
                    &u32::try_from(v)
                        .map_err(|_| "timing overflow")?
                        .to_le_bytes(),
                )?;
            }
            write(&f.data)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec_bench::Frame;
    #[test]
    fn reject_partial_swapped_oversized_or_concatenated_results() {
        let case = matrix().next().unwrap();
        let encoded = Encoded {
            encoder: "test".into(),
            header: vec![8],
            frames: (0..FRAMES)
                .map(|i| Frame {
                    prepare_us: 1,
                    encode_us: 30 + i as u64,
                    data: vec![i as u8],
                })
                .collect(),
        };
        let mut data = Vec::new();
        encoded
            .emit(case, |b| {
                data.extend_from_slice(b);
                Ok(())
            })
            .unwrap();
        let parsed = Recording::parse(&data, case).unwrap();
        assert_eq!(parsed.frames[42].encode_us, 72);
        assert_eq!(parsed.frames[42].data, [42]);
        for len in [0, 8, 17, 21, data.len() - 1] {
            assert!(Recording::parse(&data[..len], case).is_err());
        }
        for wrong in matrix().skip(1) {
            assert!(Recording::parse(&data, wrong).is_err());
        }
        data.push(1);
        assert!(Recording::parse(&data, case).is_err());
        data.pop();
        data[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(Recording::parse(&data, case).is_err());
    }
}
