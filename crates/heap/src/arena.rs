//! Bump-allocated `R_alloc` arena with nested `vmaxget`/`vmaxset` watermarks.

use std::{alloc::Layout, ptr::NonNull};

/// Covers every C scalar type, matching GNU R's `R_alloc` alignment.
pub const ALIGN: usize = 16;
const CHUNK_SIZE: usize = 64 * 1024;

#[derive(Default)]
pub struct Arena {
    chunks: Vec<Chunk>,
    offset: usize,
    /// One released standard chunk, kept so allocate/reset loops avoid repeated allocator calls.
    spare: Option<Chunk>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Watermark {
    chunks: usize,
    offset: usize,
}

struct Chunk {
    memory: NonNull<u8>,
    size: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ArenaExhausted {
    pub bytes: usize,
}

impl Arena {
    pub fn watermark(&self) -> Watermark {
        Watermark {
            chunks: self.chunks.len(),
            offset: self.offset,
        }
    }

    /// Encodes a watermark as the pointer `vmaxget` returns. Offsets stay below 2^32 because a
    /// chunk larger than the standard size is always full.
    pub fn encode(watermark: Watermark) -> usize {
        (watermark.chunks << 32) | watermark.offset
    }

    pub fn decode(encoded: usize) -> Watermark {
        Watermark {
            chunks: encoded >> 32,
            offset: encoded & 0xFFFF_FFFF,
        }
    }

    /// Ignores a watermark above the current top, matching GNU R's `vmaxset`.
    pub fn reset(&mut self, watermark: Watermark) {
        if watermark.chunks > self.chunks.len()
            || (watermark.chunks == self.chunks.len() && watermark.offset > self.offset)
        {
            return;
        }
        while self.chunks.len() > watermark.chunks {
            if let Some(chunk) = self.chunks.pop()
                && chunk.size == CHUNK_SIZE
                && self.spare.is_none()
            {
                self.spare = Some(chunk);
            }
        }
        self.offset = if watermark.chunks == 0 {
            0
        } else {
            watermark.offset
        };
    }

    pub fn allocate(&mut self, bytes: usize) -> Result<NonNull<u8>, ArenaExhausted> {
        let rounded = (bytes
            .checked_add(ALIGN - 1)
            .ok_or(ArenaExhausted { bytes })?
            & !(ALIGN - 1))
            .max(ALIGN);
        if rounded > CHUNK_SIZE / 4 {
            let chunk = Chunk::new(rounded).ok_or(ArenaExhausted { bytes })?;
            let memory = chunk.memory;
            self.chunks.push(chunk);
            self.offset = rounded;
            return Ok(memory);
        }
        let fits = self
            .chunks
            .last()
            .is_some_and(|chunk| chunk.size == CHUNK_SIZE && self.offset + rounded <= chunk.size);
        if !fits {
            let chunk = self
                .spare
                .take()
                .or_else(|| Chunk::new(CHUNK_SIZE))
                .ok_or(ArenaExhausted { bytes })?;
            self.chunks.push(chunk);
            self.offset = 0;
        }
        let chunk = self.chunks.last().ok_or(ArenaExhausted { bytes })?;
        // SAFETY: `offset + rounded <= chunk.size` was checked or freshly allocated above.
        let memory = unsafe { NonNull::new_unchecked(chunk.memory.as_ptr().add(self.offset)) };
        self.offset += rounded;
        Ok(memory)
    }

    pub fn allocated(&self) -> usize {
        match self.chunks.split_last() {
            Some((_, rest)) => rest.iter().map(|chunk| chunk.size).sum::<usize>() + self.offset,
            None => 0,
        }
    }
}

impl Chunk {
    fn new(size: usize) -> Option<Chunk> {
        let layout = Layout::from_size_align(size, ALIGN).ok()?;
        // SAFETY: `size >= ALIGN > 0`.
        let memory = NonNull::new(unsafe { std::alloc::alloc(layout) })?;
        Some(Chunk { memory, size })
    }
}

impl Drop for Chunk {
    fn drop(&mut self) {
        // SAFETY: allocated in `Chunk::new` with this layout.
        unsafe {
            std::alloc::dealloc(
                self.memory.as_ptr(),
                Layout::from_size_align_unchecked(self.size, ALIGN),
            )
        }
    }
}
