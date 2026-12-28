//! Compression contexts, which are costly to make and thus kept.

use std::cell::RefCell;
use std::io;

use zstd::bulk;

/// A compression context, and the buffer it compresses into.
pub struct Compressor {
    context: bulk::Compressor<'static>,
    output: Vec<u8>,
}

impl Compressor {
    pub fn new(level: i32) -> io::Result<Compressor> {
        Ok(Compressor {
            context: bulk::Compressor::new(level)?,
            output: Vec::new(),
        })
    }

    pub fn compress(&mut self, raw: &[u8]) -> io::Result<&[u8]> {
        self.output.clear();
        self.output
            .reserve(zstd::zstd_safe::compress_bound(raw.len()));
        self.context.compress_to_buffer(raw, &mut self.output)?;
        Ok(&self.output)
    }
}

/// Decompress to a vector with room for `capacity` bytes, which has to be enough.
pub fn decompress(zstd: &[u8], capacity: usize) -> io::Result<Vec<u8>> {
    thread_local! {
        static CONTEXT: RefCell<Option<bulk::Decompressor<'static>>> = const { RefCell::new(None) };
    }
    let mut raw = Vec::with_capacity(capacity);
    CONTEXT.with_borrow_mut(|context| {
        let context = match context {
            Some(context) => context,
            None => context.insert(bulk::Decompressor::new()?),
        };
        context.decompress_to_buffer(zstd, &mut raw)
    })?;
    Ok(raw)
}
