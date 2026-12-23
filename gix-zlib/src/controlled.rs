//! Implementations for [`Decompress`](crate::Decompress).

use gix_error::{ErrorExt, ResourceExhaustionKind, message};
use gix_error::{Result, resource_exhaustion};
use zlib_rs::InflateError;

use crate::Status;

/// Reusable streaming decoder with caller-supplied input and output windows.
pub struct Decompress(zlib_rs::Inflate);

impl Default for Decompress {
    fn default() -> Self {
        Self(zlib_rs::Inflate::new(
            true,
            zlib_rs::InflateConfig::default().window_bits as u8,
        ))
    }
}

impl Decompress {
    /// The amount of bytes consumed from the input so far.
    pub fn total_in(&self) -> u64 {
        self.0.total_in()
    }

    /// The amount of decompressed bytes that have been written to the output thus far.
    pub fn total_out(&self) -> u64 {
        self.0.total_out()
    }

    /// Reset the state to allow handling a new stream.
    pub fn reset(&mut self) {
        self.0.reset(true);
    }

    /// Consume part of a stream without flushing or retaining caller buffers.
    pub fn decompress(&mut self, input: &[u8], output: &mut [u8]) -> Result<Status> {
        let status = self
            .0
            .decompress(input, output, zlib_rs::InflateFlush::NoFlush)
            .map_err(|err| match err {
                InflateError::NeedDict { .. } => {
                    gix_error::validation("Decompressing this input requires a dictionary").raise_erased()
                }
                InflateError::StreamError => message("stream error").raise_erased(),
                InflateError::DataError => gix_error::corruption("Invalid input data").raise_erased(),
                InflateError::MemError => {
                    resource_exhaustion(ResourceExhaustionKind::AllocationFailure, "Not enough memory").raise_erased()
                }
            })?;
        match status {
            zlib_rs::Status::Ok => Ok(Status::Ok),
            zlib_rs::Status::BufError => Ok(Status::BufError),
            zlib_rs::Status::StreamEnd => Ok(Status::StreamEnd),
        }
    }

    /// Decode one complete stream with request-local checks between at most 32 KiB
    /// of input and output work. Reject truncated streams and incorrect output sizes.
    ///
    /// This operation uses the resumable zlib-rs backend, as Sirocco requires a contiguous output prefix.
    /// On error the destination is incomplete and must not be published.
    pub fn once_controlled(
        &mut self,
        input: &[u8],
        out: &mut [u8],
        check: &dyn Fn() -> Result<()>,
    ) -> Result<(Status, usize, usize)> {
        let decoder = self;
        decoder.reset();
        let (mut read, mut written) = (0, 0);
        loop {
            check()?;
            let end = input.len().min(read + 32 * 1024);
            let out_end = out.len().min(written + 32 * 1024);
            // Once the promised output is full, consume the trailer with one byte
            // of scratch so an oversized stream cannot masquerade as a complete one.
            let mut extra = [0];
            let destination = if written == out.len() {
                &mut extra[..]
            } else {
                &mut out[written..out_end]
            };
            let before_in = decoder.total_in();
            let before_out = decoder.total_out();
            let status = decoder.decompress(&input[read..end], destination)?;
            let consumed = (decoder.total_in() - before_in) as usize;
            let produced = (decoder.total_out() - before_out) as usize;
            read += consumed;
            if written == out.len() && produced != 0 {
                return Err(gix_error::corruption("Zlib output exceeds the declared size").into());
            }
            written += produced;
            check()?;
            if status == Status::StreamEnd {
                if written != out.len() {
                    return Err(gix_error::corruption("Zlib output is shorter than the declared size").into());
                }
                return Ok((status, read, written));
            }
            if consumed == 0 && produced == 0 {
                return Err(gix_error::corruption("Truncated zlib stream made no progress").into());
            }
        }
    }
}
