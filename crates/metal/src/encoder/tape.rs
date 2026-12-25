//! What a rendering thread writes for the recorder thread to read: every command in as
//! few words as it takes. The two threads run on different cores, so each word less is
//! memory that need not travel between them.
use std::mem::MaybeUninit;

use super::*;

/// How many words a rendering thread writes before it hands them over: about 500
/// commands, so that recording starts long before a large pass is encoded.
const CHUNK_WORDS: usize = 1024;

/// The words an operation takes when it is written whole.
const WHOLE: usize = size_of::<Op>().div_ceil(size_of::<u64>());

type Word = MaybeUninit<u64>;

/// Operations, one after another. The first word of each holds its kind in the lowest
/// byte, then a byte, two bytes and four bytes of its own.
#[derive(Default)]
pub(super) struct Tape(Vec<Word>);

mod kind {
    pub const WHOLE: u8 = 0;
    pub const BUFFER: u8 = 1;
    pub const OFFSET: u8 = 2;
    pub const UPLOAD: u8 = 3;
    pub const TEXTURE: u8 = 4;
    pub const SAMPLER: u8 = 5;
    pub const PIPELINE: u8 = 6;
    pub const DEPTH_STENCIL: u8 = 7;
    pub const DRAW: u8 = 8;
    pub const DRAW_INDEXED: u8 = 9;
    pub const SCISSOR: u8 = 10;
}

#[inline(always)]
fn head(kind: u8, a: u8, b: u16, c: u32) -> u64 {
    u64::from(kind) | u64::from(a) << 8 | u64::from(b) << 16 | u64::from(c) << 32
}

#[inline(always)]
fn pair(low: u32, high: u32) -> u64 {
    u64::from(low) | u64::from(high) << 32
}

impl Tape {
    pub fn with_room() -> Self {
        Self(Vec::with_capacity(CHUNK_WORDS + 1 + WHOLE))
    }

    pub fn has_room(&self) -> bool {
        self.0.capacity() > CHUNK_WORDS + WHOLE
    }

    #[inline(always)]
    pub fn is_full(&self) -> bool {
        self.0.len() >= CHUNK_WORDS
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[inline(always)]
    fn put<const N: usize>(&mut self, words: [u64; N]) {
        self.0.extend_from_slice(&words.map(Word::new));
    }

    /// Writes `op`, short when its numbers fit and whole when they do not.
    #[inline(always)]
    pub fn push(&mut self, op: Op) {
        const SHORT: u64 = u32::MAX as u64;
        const NEAR: u32 = u16::MAX as u32;
        match op {
            Op::SetBuffer {
                stage,
                index: index @ 0..=NEAR,
                buffer,
                offset: offset @ 0..=SHORT,
            } => self.put([
                head(kind::BUFFER, stage, index as u16, offset as u32),
                buffer as u64,
            ]),
            Op::SetBufferOffset {
                stage,
                index: index @ 0..=NEAR,
                offset: offset @ 0..=SHORT,
            } => self.put([head(kind::OFFSET, stage, index as u16, offset as u32)]),
            Op::SetUpload {
                stage,
                index: index @ 0..=NEAR,
                buffer,
                offset,
                length,
            } => self.put([
                head(kind::UPLOAD, stage, index as u16, length),
                vk::Handle::as_raw(buffer),
                offset,
            ]),
            Op::SetTexture {
                stage,
                index,
                texture,
            } => self.put([head(kind::TEXTURE, stage, 0, index), texture as u64]),
            Op::SetSampler {
                stage,
                index,
                sampler,
            } => self.put([head(kind::SAMPLER, stage, 0, index), sampler as u64]),
            Op::SetRenderPipeline(pipeline) => {
                self.put([head(kind::PIPELINE, 0, 0, 0), pipeline as u64]);
            }
            Op::SetDepthStencil(state) => {
                self.put([head(kind::DEPTH_STENCIL, 0, 0, 0), state as u64]);
            }
            Op::SetScissor(area) => self.put([
                head(kind::SCISSOR, 0, 0, 0),
                pair(area.offset.x as u32, area.offset.y as u32),
                pair(area.extent.width, area.extent.height),
            ]),
            Op::Draw {
                primitive,
                first,
                count,
                instances,
                base_instance,
            } => self.put([
                head(kind::DRAW, primitive, 0, count),
                pair(first, instances),
                u64::from(base_instance),
            ]),
            Op::DrawIndexed(DrawIndexed {
                buffer,
                offset: offset @ 0..=SHORT,
                count,
                instances,
                base_vertex,
                base_instance,
                primitive,
                index_type,
            }) => self.put([
                head(kind::DRAW_INDEXED, primitive, u16::from(index_type), count),
                buffer as u64,
                pair(offset as u32, instances),
                pair(base_vertex as u32, base_instance),
            ]),
            op => self.put_whole(op),
        }
    }

    fn put_whole(&mut self, op: Op) {
        self.0.reserve(1 + WHOLE);
        self.0.push(Word::new(head(kind::WHOLE, 0, 0, 0)));
        let at = self.0.len();
        // SAFETY: there is room for the operation, aligned as words are, and its words
        // may hold padding. It is read out once, by a drain.
        unsafe {
            self.0.as_mut_ptr().add(at).cast::<Op>().write(op);
            self.0.set_len(at + WHOLE);
        }
    }

    /// Reads every operation back, in order, and leaves the tape empty.
    pub fn drain(&mut self) -> Drain<'_> {
        Drain { tape: self, at: 0 }
    }
}

const _: () = assert!(align_of::<Op>() <= align_of::<u64>());

impl Drop for Tape {
    fn drop(&mut self) {
        // An operation written whole may own memory.
        self.drain();
    }
}

pub(super) struct Drain<'a> {
    tape: &'a mut Tape,
    at: usize,
}

impl Drain<'_> {
    #[inline(always)]
    fn word(&mut self) -> u64 {
        let word = self.tape.0[self.at];
        self.at += 1;
        // SAFETY: a drain asks for exactly the words `push` wrote for the kind.
        unsafe { word.assume_init() }
    }

    #[inline(always)]
    fn id(&mut self) -> Id {
        self.word() as Id
    }

    #[inline(always)]
    fn two(&mut self) -> (u32, u32) {
        let word = self.word();
        (word as u32, (word >> 32) as u32)
    }
}

impl Iterator for Drain<'_> {
    type Item = Op;

    #[inline]
    fn next(&mut self) -> Option<Op> {
        if self.at == self.tape.0.len() {
            return None;
        }
        let head = self.word();
        let (stage, near, wide) = ((head >> 8) as u8, (head >> 16) as u16, (head >> 32) as u32);
        let index = u32::from(near);
        Some(match head as u8 {
            kind::BUFFER => Op::SetBuffer {
                stage,
                index,
                buffer: self.id(),
                offset: u64::from(wide),
            },
            kind::OFFSET => Op::SetBufferOffset {
                stage,
                index,
                offset: u64::from(wide),
            },
            kind::UPLOAD => Op::SetUpload {
                stage,
                index,
                buffer: vk::Handle::from_raw(self.word()),
                offset: self.word(),
                length: wide,
            },
            kind::TEXTURE => Op::SetTexture {
                stage,
                index: wide,
                texture: self.id(),
            },
            kind::SAMPLER => Op::SetSampler {
                stage,
                index: wide,
                sampler: self.id(),
            },
            kind::PIPELINE => Op::SetRenderPipeline(self.id()),
            kind::DEPTH_STENCIL => Op::SetDepthStencil(self.id()),
            kind::SCISSOR => {
                let ((x, y), (width, height)) = (self.two(), self.two());
                Op::SetScissor(vk::Rect2D {
                    offset: vk::Offset2D {
                        x: x as i32,
                        y: y as i32,
                    },
                    extent: vk::Extent2D { width, height },
                })
            }
            kind::DRAW => {
                let (first, instances) = self.two();
                Op::Draw {
                    primitive: stage,
                    first,
                    count: wide,
                    instances,
                    base_instance: self.word() as u32,
                }
            }
            kind::DRAW_INDEXED => {
                let buffer = self.id();
                let ((offset, instances), (base_vertex, base_instance)) = (self.two(), self.two());
                Op::DrawIndexed(DrawIndexed {
                    buffer,
                    offset: u64::from(offset),
                    count: wide,
                    instances,
                    base_vertex: base_vertex as i32,
                    base_instance,
                    primitive: stage,
                    index_type: near as u8,
                })
            }
            _ => {
                let at = self.at;
                self.at += WHOLE;
                // SAFETY: `put_whole` wrote an operation here, and it is read this once.
                unsafe { self.tape.0[at..self.at].as_ptr().cast::<Op>().read() }
            }
        })
    }
}

impl Drop for Drain<'_> {
    fn drop(&mut self) {
        while self.next().is_some() {}
        self.tape.0.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tape_reads_back_what_was_written_short_or_whole() {
        let id = |n: usize| n as Id;
        let mut tape = Tape::with_room();
        let far = u64::from(u32::MAX) + 5;
        let draw = |offset| DrawIndexed {
            buffer: id(64),
            offset,
            count: 36,
            instances: 7,
            base_vertex: -3,
            base_instance: 9,
            primitive: 3,
            index_type: 1,
        };
        for offset in [12, far] {
            tape.push(Op::SetBuffer {
                stage: 1,
                index: 30,
                buffer: id(16),
                offset,
            });
            tape.push(Op::SetBufferOffset {
                stage: 2,
                index: 4,
                offset,
            });
            tape.push(Op::DrawIndexed(draw(offset)));
        }
        tape.push(Op::SetTexture {
            stage: 2,
            index: u32::MAX,
            texture: id(32),
        });
        tape.push(Op::SetCullMode(2));
        tape.push(Op::Draw {
            primitive: 4,
            first: 1,
            count: 2,
            instances: 3,
            base_instance: 4,
        });
        let mut read = tape.drain();
        for wanted in [12, far] {
            assert!(
                matches!(read.next(), Some(Op::SetBuffer { stage: 1, index: 30, buffer, offset })
                if buffer == id(16) && offset == wanted)
            );
            assert!(
                matches!(read.next(), Some(Op::SetBufferOffset { stage: 2, index: 4, offset })
                if offset == wanted)
            );
            let Some(Op::DrawIndexed(d)) = read.next() else {
                panic!("a draw")
            };
            assert_eq!(
                (d.buffer, d.offset, d.count, d.instances),
                (id(64), wanted, 36, 7)
            );
            assert_eq!(
                (d.base_vertex, d.base_instance, d.primitive, d.index_type),
                (-3, 9, 3, 1)
            );
        }
        assert!(
            matches!(read.next(), Some(Op::SetTexture { stage: 2, index: u32::MAX, texture })
            if texture == id(32))
        );
        assert!(matches!(read.next(), Some(Op::SetCullMode(2))));
        assert!(matches!(
            read.next(),
            Some(Op::Draw {
                primitive: 4,
                first: 1,
                count: 2,
                instances: 3,
                base_instance: 4
            })
        ));
        assert!(read.next().is_none());
    }

    #[test]
    fn a_dropped_tape_drops_what_nobody_read() {
        let owned = Arc::new(());
        let mut tape = Tape::with_room();
        for _ in 0..3 {
            let owned = Arc::clone(&owned);
            tape.push(Op::Call(Box::new(move |_| drop(owned))));
        }
        drop(tape.drain().next());
        assert_eq!(Arc::strong_count(&owned), 1);
        let held = Arc::clone(&owned);
        tape.push(Op::Call(Box::new(move |_| drop(held))));
        drop(tape);
        assert_eq!(Arc::strong_count(&owned), 1);
    }
}
