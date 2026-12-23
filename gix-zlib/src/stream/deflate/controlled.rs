//! Request-controlled zlib-rs encoder.

use crate::Compression;
use gix_error::{ErrorExt, ResourceExhaustionKind, ResultExt, message};
use gix_error::{Result, resource_exhaustion};
use std::io::Write as _;
use zlib_rs::DeflateError;

const BUF_SIZE: usize = 4096 * 8;

/// Hold all state needed for compressing data.
pub struct Compress(zlib_rs::Deflate);

impl Compress {
    /// Compress a complete stream with bounded input/output work between checks.
    /// The caller's sink must enforce its own I/O deadline and memory admission.
    /// No successful result is returned until the zlib trailer has been written.
    pub fn write_all_controlled(
        &mut self,
        input: &[u8],
        output: &mut impl std::io::Write,
        check: &dyn Fn() -> Result,
    ) -> Result {
        self.0.reset();
        let mut output = crate::stream::ControlledWrite::new(output, check);
        let mut position = 0;
        let mut buffer = [0; BUF_SIZE];
        loop {
            check()?;
            let end = input.len().min(position + BUF_SIZE);
            let flush = if end == input.len() {
                zlib_rs::DeflateFlush::Finish
            } else {
                zlib_rs::DeflateFlush::NoFlush
            };
            let before_in = self.0.total_in();
            let before_out = self.0.total_out();
            let status = self
                .0
                .compress(&input[position..end], &mut buffer, flush)
                .map_err(|err| match err {
                    DeflateError::StreamError => message("stream error").raise_erased(),
                    DeflateError::DataError => {
                        gix_error::corruption("The input is not a valid deflate stream.").raise_erased()
                    }
                    DeflateError::MemError => {
                        resource_exhaustion(ResourceExhaustionKind::AllocationFailure, "Not enough memory")
                            .raise_erased()
                    }
                })?;
            let consumed = (self.0.total_in() - before_in) as usize;
            let produced = (self.0.total_out() - before_out) as usize;
            position += consumed;
            check()?;
            output
                .write_all(&buffer[..produced])
                .or_raise(|| message("Could not write compressed stream"))?;
            check()?;
            if status == zlib_rs::Status::StreamEnd {
                if position != input.len() {
                    return Err(message("Deflate stopped before consuming input").into());
                }
                return Ok(());
            }
            if consumed == 0 && produced == 0 {
                return Err(message("Deflate made no progress").into());
            }
        }
    }

    /// Create a new instance compressing with `level` - this allocates so should be done with care.
    pub fn new(level: Compression) -> Self {
        let config = zlib_rs::DeflateConfig::new(level.level());
        let header = true;
        let inner = zlib_rs::Deflate::new(config.level, header, config.window_bits as u8);
        Self(inner)
    }
}
