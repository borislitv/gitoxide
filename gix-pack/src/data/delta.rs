use gix_error::{ErrorExt, OptionExt, Result, bail};

use crate::data::decode::decoded_size;

fn corrupt(message: &'static str) -> gix_error::Message {
    gix_error::message!("Corrupt delta data: {message}").corrupted()
}

/// Given the decompressed pack delta `d`, decode a size in bytes (either the base object size or the result object size)
/// Equivalent to [this canonical git function](https://github.com/git/git/blob/311531c9de557d25ac087c1637818bd2aad6eb3a/delta.h#L89)
pub fn decode_header_size(d: &[u8]) -> Result<(u64, usize)> {
    let mut shift = 0;
    let mut size = 0u64;
    let mut consumed = 0;
    for cmd in d.iter() {
        if shift >= u64::BITS {
            bail!(corrupt("delta header size uses more bits than fit into u64"));
        }
        consumed += 1;
        let component = 1u64
            .checked_shl(shift)
            .and_then(|factor| factor.checked_mul(u64::from(*cmd) & 0x7f))
            .ok_or_raise(|| corrupt("delta header size overflows u64"))?;
        size = size
            .checked_add(component)
            .ok_or_raise(|| corrupt("delta header size overflows u64"))?;
        shift += 7;
        if *cmd & 0x80 == 0 {
            return Ok((size, consumed));
        }
    }
    Err(corrupt("delta header size is truncated").raise())
}

pub(crate) fn instructions(delta: &[u8], base_size: usize) -> Result<(usize, &[u8])> {
    let (declared_base_size, base_header_len) = decode_header_size(delta)?;
    if declared_base_size != base_size as u64 {
        bail!(corrupt("delta base size does not match base object size"));
    }
    let (result_size, result_header_len) = decode_header_size(&delta[base_header_len..])?;

    Ok((
        decoded_size(result_size)?,
        &delta[base_header_len + result_header_len..],
    ))
}

pub(crate) fn apply(base: &[u8], target: &mut [u8], data: &[u8]) -> Result {
    apply_controlled(base, target, data, || Ok(()))
}

/// Reconstruct a complete, inflated delta into caller-owned admitted storage.
///
/// `data` includes both delta size headers. Neither the base nor target is
/// allocated or grown by this function. Header sizes must match their exact
/// buffers, every instruction is checked, and copying polls `check` at most every
/// 32 KiB. This is also suitable for immutable range-backed pack stores which do
/// not have a contiguous mapping of the complete pack file.
pub fn reconstruct_controlled(base: &[u8], target: &mut [u8], data: &[u8], check: &dyn Fn() -> Result) -> Result {
    check()?;
    let commands = checked_commands(data, base.len(), target.len())?;
    apply_controlled(base, target, commands, check)
}

/// Reconstruct into pre-admitted append-only storage without zero-filling it first.
/// The sink must append the entire chunk or fail. Its output remains unverified:
/// discard partial bytes on any error, including a failed final cancellation check.
pub fn reconstruct_into_controlled(
    base: &[u8],
    target_len: usize,
    data: &[u8],
    check: &dyn Fn() -> Result,
    write: impl FnMut(&[u8]) -> Result,
) -> Result {
    check()?;
    let commands = checked_commands(data, base.len(), target_len)?;
    apply_chunks(base, target_len, commands, check, write)
}

fn checked_commands(data: &[u8], base_len: usize, target_len: usize) -> Result<&[u8]> {
    let (result_size, commands) = instructions(data, base_len)?;
    if result_size != target_len {
        bail!(corrupt("delta size headers disagree with admitted buffers"));
    }
    Ok(commands)
}

pub(crate) fn apply_controlled(base: &[u8], mut target: &mut [u8], data: &[u8], check: impl Fn() -> Result) -> Result {
    apply_chunks(base, target.len(), data, check, |bytes| {
        let (out, rest) = std::mem::take(&mut target).split_at_mut(bytes.len());
        out.copy_from_slice(bytes);
        target = rest;
        Ok(())
    })
}

pub(crate) fn apply_to_vec_controlled(
    base: &[u8],
    target: &mut Vec<u8>,
    data: &[u8],
    result_size: usize,
    check: &dyn Fn() -> Result,
) -> Result {
    debug_assert!(
        target.capacity() >= result_size,
        "the decoder reserves the checked result size first"
    );
    target.clear();
    apply_chunks(base, result_size, data, check, |bytes| {
        target.extend_from_slice(bytes);
        Ok(())
    })
}

fn apply_chunks(
    base: &[u8],
    mut remaining: usize,
    data: &[u8],
    check: impl Fn() -> Result,
    mut write: impl FnMut(&[u8]) -> Result,
) -> Result {
    fn next_byte(data: &[u8], i: &mut usize) -> Result<u8> {
        let byte = *data
            .get(*i)
            .ok_or_raise(|| corrupt("delta copy instruction is truncated"))?;
        *i += 1;
        Ok(byte)
    }

    let mut i = 0;
    while let Some(cmd) = data.get(i) {
        check()?;
        i += 1;
        let bytes = match cmd {
            cmd if cmd & 0b1000_0000 != 0 => {
                let (mut ofs, mut size): (u32, u32) = (0, 0);
                if cmd & 0b0000_0001 != 0 {
                    ofs = u32::from(next_byte(data, &mut i)?);
                }
                if cmd & 0b0000_0010 != 0 {
                    ofs |= u32::from(next_byte(data, &mut i)?) << 8;
                }
                if cmd & 0b0000_0100 != 0 {
                    ofs |= u32::from(next_byte(data, &mut i)?) << 16;
                }
                if cmd & 0b0000_1000 != 0 {
                    ofs |= u32::from(next_byte(data, &mut i)?) << 24;
                }
                if cmd & 0b0001_0000 != 0 {
                    size = u32::from(next_byte(data, &mut i)?);
                }
                if cmd & 0b0010_0000 != 0 {
                    size |= u32::from(next_byte(data, &mut i)?) << 8;
                }
                if cmd & 0b0100_0000 != 0 {
                    size |= u32::from(next_byte(data, &mut i)?) << 16;
                }
                if size == 0 {
                    size = 0x10000; // 65536
                }
                let ofs = ofs as usize;
                let end = ofs
                    .checked_add(size as usize)
                    .ok_or_raise(|| corrupt("delta copy range overflows"))?;
                base.get(ofs..end)
                    .ok_or_raise(|| corrupt("delta copy range exceeds base object size"))?
            }
            0 => {
                bail!(corrupt("delta command 0 is reserved and invalid"));
            }
            size => {
                let end = i
                    .checked_add(*size as usize)
                    .ok_or_raise(|| corrupt("delta insert range overflows"))?;
                let bytes = data
                    .get(i..end)
                    .ok_or_raise(|| corrupt("delta insert data is truncated"))?;
                i = end;
                bytes
            }
        };
        remaining = remaining
            .checked_sub(bytes.len())
            .ok_or_raise(|| corrupt("delta instructions produced more bytes than promised"))?;
        for chunk in bytes.chunks(32 * 1024) {
            check()?;
            write(chunk)?;
        }
    }
    debug_assert_eq!(
        i,
        data.len(),
        "delta instructions were not consumed completely, should be impossible"
    );
    if remaining != 0 {
        bail!(corrupt("delta instructions produced fewer bytes than promised"));
    }

    check()
}

#[cfg(test)]
mod tests {
    #[test]
    fn appending_and_slice_outputs_share_strict_instruction_validation() -> gix_error::TestResult {
        let mut output = vec![0xa5; 32];
        let allocation = output.as_ptr();
        super::apply_to_vec_controlled(b"0123456789", &mut output, b"\x90\x03\x02XY\x91\x07\x03", 8, &|| Ok(()))?;
        assert_eq!(
            output, b"012XY789",
            "copy and insert chunks produce the complete expected bytes"
        );
        assert_eq!(
            output.as_ptr(),
            allocation,
            "appending uses the already reserved output allocation"
        );
        super::apply_to_vec_controlled(b"0123456789", &mut output, b"", 0, &|| Ok(()))?;
        assert!(
            output.is_empty(),
            "an empty result cannot expose an earlier object's bytes"
        );

        for (data, size, message) in [
            (b"\0".as_slice(), 1, "delta command 0 is reserved and invalid"),
            (b"\x91\0".as_slice(), 1, "delta copy instruction is truncated"),
            (
                b"\x91\x14\x02".as_slice(),
                2,
                "delta copy range exceeds base object size",
            ),
            (b"\x03a".as_slice(), 3, "delta insert data is truncated"),
            (
                b"\x01x".as_slice(),
                2,
                "delta instructions produced fewer bytes than promised",
            ),
            (
                b"\x02xy".as_slice(),
                1,
                "delta instructions produced more bytes than promised",
            ),
        ] {
            let mut target = vec![0xa5; size];
            for err in [
                super::apply(b"0123456789", &mut target, data)
                    .expect_err("the slice writer rejects invalid instructions"),
                super::apply_to_vec_controlled(b"0123456789", &mut output, data, size, &|| Ok(()))
                    .expect_err("the appending writer rejects the same invalid instructions"),
            ] {
                assert!(err.is_corrupted(), "invalid instructions remain corruption");
                assert!(err.to_string().contains(message), "{message}: {err}");
            }
        }
        Ok(())
    }

    #[test]
    fn reconstruction_propagates_sink_failure_and_checks_size_before_writing() {
        let data = b"\x04\x06\x90\x04\x02xy";
        let mut bytes = Vec::new();
        let err = super::reconstruct_into_controlled(b"base", 6, data, &|| Ok(()), |chunk| {
            if !bytes.is_empty() {
                return Err(gix_error::message("sink full").into());
            }
            bytes.extend_from_slice(chunk);
            Ok(())
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "sink full");
        assert_eq!(bytes, b"base");
        assert!(
            super::reconstruct_into_controlled(b"base", 7, data, &|| Ok(()), |_| panic!("size not checked"))
                .unwrap_err()
                .is_corrupted()
        );
    }

    #[test]
    fn final_check_can_reject_a_fully_appended_result() {
        let appended = std::cell::Cell::new(0);
        let result = super::reconstruct_into_controlled(
            b"abcd",
            4,
            b"\x04\x04\x90\x04",
            &|| {
                if appended.get() == 4 {
                    return Err(gix_error::cancelled("stop").into());
                }
                Ok(())
            },
            |chunk| {
                appended.set(appended.get() + chunk.len());
                Ok(())
            },
        );
        assert!(result.unwrap_err().is_cancelled());
        assert_eq!(appended.get(), 4);
    }

    #[test]
    fn instructions_cannot_exceed_the_declared_result_size() {
        let mut error_snapshots = Vec::new();
        for instructions in [b"\x90\x02".as_slice(), b"\x02ab".as_slice()] {
            let err = super::apply(b"ab", &mut [0], instructions)
                .expect_err("neither copying nor inserting may truncate the result");
            error_snapshots.push(gix_testtools::redact_debug_snapshot(&err, &[]));
        }
        insta::assert_debug_snapshot!(error_snapshots, "instructions cannot exceed the declared result size", @"
        [
            Corrupt delta data: delta instructions produced more bytes than promised,
            Corrupt delta data: delta instructions produced more bytes than promised,
        ]
        ");
    }
}
