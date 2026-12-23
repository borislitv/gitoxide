use gix_odb::pack;

use crate::fixture_path;

fn pack_at(at: &str) -> pack::data::File {
    pack::data::File::at(fixture_path(at).as_path(), gix_hash::Kind::Sha1).expect("valid pack file")
}

#[test]
fn unresolved_delta_base_is_not_found() {
    use gix_error::{ErrorExt, message};

    let base_id = gix_hash::ObjectId::empty_blob(gix_hash::Kind::Sha1);
    let err = pack::data::decode::DeltaBaseUnresolved(base_id).and_raise(message("Could not decode object"));
    insta::assert_debug_snapshot!(gix_testtools::redact_debug_snapshot(&(err), &[]), "an unresolved delta base is a missing object", @"
    Could not decode object

    Caused by:
        0: A delta chain could not be followed as the ref base with id Oid(1) could not be found
    ");
    assert!(err.is_not_found(), "an unresolved delta base is a missing object");
    assert!(
        err.probable_cause().is::<pack::data::decode::DeltaBaseUnresolved>(),
        "the missing delta base, not its classification marker or outer context, is the probable cause"
    );
    assert_eq!(
        err.downcast_any_ref::<pack::data::decode::DeltaBaseUnresolved>()
            .expect("the missing delta base is retained")
            .0,
        base_id,
        "the decode failure retains the missing object ID"
    );
}

mod method {

    use gix_utils::progress;

    use crate::{SMALL_PACK, data::file::pack_at, pack_from_memory_at};

    #[test]
    fn checksum() {
        let p = pack_at(SMALL_PACK);
        assert_eq!(p.checksum(), "0f3ea84cd1bba10c2a03d736a460635082833e59");
    }

    #[test]
    fn verify_checksum() -> gix_testtools::TestResult {
        let p = pack_at(SMALL_PACK);
        assert_eq!(p.verify_checksum(&mut progress::Discard, &|| false)?, p.checksum());
        Ok(())
    }

    #[test]
    fn interrupted_checksum_preserves_cancellation_and_io_source() {
        let p = pack_at(SMALL_PACK);
        let cancelled = std::cell::Cell::new(true);
        let err = p
            .verify_checksum(&mut progress::Discard, &|| cancelled.get())
            .expect_err("the caller cancels hashing the pack");
        assert!(err.is_cancelled(), "verification preserves the hashing cancellation");
        assert!(
            !err.is_retryable(),
            "verification must not reclassify cancellation as retryable"
        );
        assert_eq!(
            err.downcast_any_ref::<std::io::Error>().map(std::io::Error::kind),
            Some(std::io::ErrorKind::Interrupted),
            "the original hashing I/O interruption survives"
        );
    }

    #[test]
    fn verify_checksum_from_memory() -> gix_testtools::TestResult {
        let p = pack_from_memory_at(SMALL_PACK);
        assert_eq!(p.verify_checksum(&mut progress::Discard, &|| false)?, p.checksum());
        Ok(())
    }

    #[test]
    fn iter() -> gix_testtools::TestResult {
        let pack = pack_at(SMALL_PACK);
        let it = pack.streaming_iter()?;
        assert_eq!(it.count(), pack.num_objects() as usize);
        Ok(())
    }
}

/// All hardcoded offsets are obtained via `git pack-verify --verbose  tests/fixtures/packs/pack-a2bf8e71d8c18879e499335762dd95119d93d9f1.idx`
mod decode_entry {
    use bstr::ByteSlice;
    use gix_error::Result;
    use gix_pack::{
        cache::{self, DecodeEntry},
        data::{self, DecodeLimits, File, decode::entry::ResolvedBase},
    };

    use crate::{SMALL_PACK, data::file::pack_at, fixture_path, fixup};

    const BLOB_DELTA_OFFSET: u64 = 3569;

    fn content_of(path: &str) -> Vec<u8> {
        fixup(std::fs::read(fixture_path(path)).expect("valid fixture"))
    }

    #[test]
    fn cache_keys_are_stable_only_for_the_open_pack() -> gix_testtools::TestResult {
        #[derive(Default)]
        struct RecordKey(Option<cache::Id>);

        impl cache::DecodeEntry for RecordKey {
            fn put(&mut self, pack_id: cache::Id, _offset: u64, _data: &[u8], _kind: gix_object::Kind, _size: usize) {
                assert_eq!(self.0, Some(pack_id), "cache reads and writes use the same key");
            }

            fn get(
                &mut self,
                pack_id: cache::Id,
                _offset: u64,
                _out: &mut Vec<u8>,
            ) -> Option<(gix_object::Kind, usize)> {
                self.0 = Some(pack_id);
                None
            }
        }

        let key = |pack: &gix_pack::data::File| -> gix_testtools::TestResult<cache::Id> {
            let mut cache = RecordKey::default();
            pack.decode_entry(
                pack.entry(BLOB_DELTA_OFFSET)?,
                &mut Vec::new(),
                &mut Default::default(),
                &|_, _| Ok(None),
                &mut cache,
            )?;
            Ok(cache.0.expect("the fixture delta was looked up in the cache"))
        };

        let pack = pack_at(SMALL_PACK);
        let pack_id = pack.id;
        let first = key(&pack)?;
        assert_eq!(key(&pack)?, first, "one open pack reuses its cache entries");
        drop(pack);

        let reopened = pack_at(SMALL_PACK);
        assert_eq!(
            reopened.id, pack_id,
            "the public location ID still identifies the same path"
        );
        assert_ne!(
            key(&reopened)?,
            first,
            "reopening a pack cannot reuse a stale cache key"
        );
        Ok(())
    }

    #[test]
    fn commit() {
        let buf = decode_entry_at_offset(1968);
        assert_eq!(buf.len(), 187);
        assert_eq!(
            buf.capacity(),
            187,
            "for undeltified objects, there is no change in allocation or resizing"
        );
    }

    #[test]
    fn blob_ofs_delta_two_links() {
        let buf = decode_entry_at_offset(3033);
        assert_eq!(buf.len(), 173, "buffer length is the actual object size");
        assert!(
            buf.capacity() >= 2381,
            "the buffer retains the entire workspace for reuse"
        );
        assert_eq!(
            buf.as_bstr(),
            content_of("objects/b8aa61be84b78d7fcff788e8d844406cc97132bf.txt").as_bstr()
        );
    }

    #[test]
    fn decoding_a_delta_caches_its_full_and_intermediate_bases() -> gix_error::TestResult {
        #[derive(Default)]
        struct RecordHits {
            inner: cache::lru::StaticLinkedList<8>,
            hits: Vec<u64>,
        }

        impl DecodeEntry for RecordHits {
            fn put(&mut self, pack_id: cache::Id, offset: u64, data: &[u8], kind: gix_object::Kind, size: usize) {
                self.inner.put(pack_id, offset, data, kind, size);
            }

            fn get(&mut self, pack_id: cache::Id, offset: u64, out: &mut Vec<u8>) -> Option<(gix_object::Kind, usize)> {
                self.inner.get(pack_id, offset, out).inspect(|_| self.hits.push(offset))
            }
        }

        let pack = pack_at(SMALL_PACK);
        let decode = |offset, cache: &mut dyn DecodeEntry| -> Result<_> {
            let mut buf = Vec::new();
            let outcome = pack.decode_entry(
                pack.entry(offset)?,
                &mut buf,
                &mut Default::default(),
                &|_, _| Ok(None),
                cache,
            )?;
            Ok((buf, outcome))
        };

        let mut cache = RecordHits::default();
        let (_, outcome) = decode(3033, &mut cache)?;
        assert_eq!(outcome.num_deltas, 2, "the first lookup reconstructs the whole chain");

        for (offset, cached_base, deltas) in [(3009, 3009, 0), (BLOB_DELTA_OFFSET, 2392, 1)] {
            let (expected, mut expected_outcome) = decode(offset, &mut cache::Never)?;
            expected_outcome.num_deltas = deltas;
            let (data, outcome) = decode(offset, &mut cache)?;
            assert_eq!(data, expected, "a cached base preserves the reconstructed bytes");
            assert_eq!(
                outcome, expected_outcome,
                "the cache only changes how many deltas are applied"
            );
            assert_eq!(
                cache.hits.pop(),
                Some(pack.entry(cached_base)?.data_offset),
                "the decoded base is reused"
            );
        }
        Ok(())
    }

    #[test]
    fn blob_ofs_delta_single_link() {
        let buf = decode_entry_at_offset(BLOB_DELTA_OFFSET);
        assert_eq!(buf.len(), 1163, "buffer length is the actual object size");
        assert!(
            buf.capacity() >= 2398,
            "the buffer retains the entire workspace for reuse"
        );
        assert_eq!(
            buf.as_bstr(),
            content_of("objects/f139391424a8c623adadf2388caec73e5e90865b.txt").as_bstr()
        );
    }

    #[test]
    fn workspace_budget_and_reuse() -> gix_error::TestResult {
        for (offset, required) in [(1968, 187), (3033, 2381), (BLOB_DELTA_OFFSET, 2398)] {
            let mut out = Vec::new();
            let mut inflate = gix_zlib::Inflate::default();
            let pack = pack_at(SMALL_PACK).with_decode_limits(DecodeLimits {
                max_decode_workspace_bytes: Some(required - 1),
                ..Default::default()
            });
            let err = pack
                .decode_entry(
                    pack.entry(offset)?,
                    &mut out,
                    &mut inflate,
                    &|_, _| Ok(None),
                    &mut cache::Never,
                )
                .expect_err("a budget below the required workspace must fail");
            assert_eq!(
                err.dominant_class(),
                Some(gix_error::Class::ResourceExhaustion(
                    gix_error::ResourceExhaustionKind::AllocationLimit
                )),
                "workspace exhaustion is a configured limit"
            );
            assert!(
                out.capacity() < required as usize,
                "the full workspace was never reserved"
            );

            let pack = pack.with_decode_limits(DecodeLimits {
                max_decode_workspace_bytes: Some(required),
                ..Default::default()
            });
            let mut decode = |out: &mut Vec<u8>| {
                pack.decode_entry(
                    pack.entry(offset)?,
                    out,
                    &mut inflate,
                    &|_, _| Ok(None),
                    &mut cache::Never,
                )
            };
            let outcome = decode(&mut out)?;
            let expected = out.clone();
            let (ptr, capacity) = (out.as_ptr(), out.capacity());
            assert_eq!(
                decode(&mut out)?,
                outcome,
                "reusing the arena doesn't change the outcome"
            );
            assert_eq!(out, expected, "reusing the arena doesn't change the decoded bytes");
            assert_eq!(
                (out.as_ptr(), out.capacity()),
                (ptr, capacity),
                "the caller's arena is reused"
            );
        }
        Ok(())
    }

    #[test]
    fn intermediate_cache_reuses_a_shared_base_without_changing_sibling_bytes() -> gix_testtools::TestResult {
        // Native verify-pack identifies offsets 3033 and 3094 as two-link
        // siblings whose shared, one-link base is at offset 3009.
        for retain_intermediates in [false, true] {
            let pack = pack_at(SMALL_PACK);
            let mut lru = cache::lru::MemoryCappedHashmap::new(16 * 1024);
            let mut never = cache::Never;
            let cache: &mut dyn DecodeEntry = if retain_intermediates { &mut lru } else { &mut never };
            let mut buffer = Vec::new();
            let mut inflate = Default::default();
            for (offset, expected_id, expected_deltas) in [
                (3033, "b8aa61be84b78d7fcff788e8d844406cc97132bf", 2),
                (
                    3094,
                    "56e9f55deff1ffc20cf0cc66b866cba6b6886577",
                    if retain_intermediates { 1 } else { 2 },
                ),
            ] {
                let outcome =
                    pack.decode_entry(pack.entry(offset)?, &mut buffer, &mut inflate, &|_, _| Ok(None), cache)?;
                assert_eq!(
                    gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Blob, &buffer)?,
                    gix_hash::ObjectId::from_hex(expected_id.as_bytes())?,
                    "cached bases must preserve the object identity reported by native verify-pack"
                );
                assert_eq!(
                    outcome.num_deltas, expected_deltas,
                    "the second sibling must reuse the decoded shared base only in the enabled mode"
                );
                assert_eq!(outcome.kind, gix_object::Kind::Blob);
            }
        }
        Ok(())
    }

    /// A caller-provided base for this one pack. Changing the file's limits invalidates
    /// upstream LRU keys, so pre-seed the base bytes independently of that cache.
    struct SeededBase {
        offset: u64,
        data: Vec<u8>,
        compressed: usize,
        append: bool,
        stored: bool,
    }

    impl DecodeEntry for SeededBase {
        fn append_output(&self) -> bool {
            self.append
        }

        fn get_borrowed(&mut self, _: cache::Id, offset: u64) -> Option<(gix_object::Kind, &[u8], usize)> {
            (offset == self.offset).then_some((gix_object::Kind::Blob, &self.data, self.compressed))
        }

        fn get(&mut self, _: cache::Id, _: u64, _: &mut Vec<u8>) -> Option<(gix_object::Kind, usize)> {
            None
        }

        fn put(&mut self, _: cache::Id, _: u64, _: &[u8], _: gix_object::Kind, _: usize) {
            self.stored = true;
        }
    }

    fn seed(pack: &data::File<impl gix_pack::FileData>, append: bool) -> gix_testtools::TestResult<SeededBase> {
        let entry = pack.entry(3009)?;
        let offset = entry.data_offset;
        let mut data = Vec::new();
        let outcome = pack.decode_entry(
            entry,
            &mut data,
            &mut Default::default(),
            &|_, _| Ok(None),
            &mut cache::Never,
        )?;
        Ok(SeededBase {
            offset,
            data,
            compressed: outcome.compressed_size,
            append,
            stored: false,
        })
    }

    #[test]
    fn borrowed_cached_base_avoids_a_second_full_object_buffer() -> gix_testtools::TestResult {
        // Native verify-pack identifies the one-link base at 3009 and its
        // siblings at 3033 and 3094. Native cat-file reports an 847-byte base.
        // A 1024-byte cap fits either base or result,
        // but not the original decoder's two full-size working buffers.
        for (borrow_cached_base, append_output, limit) in [
            (false, false, 1024),
            (true, false, 0),
            (true, false, 846),
            (true, false, 847),
            (true, false, 1024),
            (true, true, 0),
            (true, true, 846),
            (true, true, 847),
            (true, true, 1024),
        ] {
            for (offset, expected_id) in [
                (3033, "b8aa61be84b78d7fcff788e8d844406cc97132bf"),
                (3094, "56e9f55deff1ffc20cf0cc66b866cba6b6886577"),
            ] {
                let pack = pack_at(SMALL_PACK);
                let base = seed(&pack, append_output)?;
                let mut inflate = Default::default();
                assert_eq!(
                    gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Blob, &base.data)?,
                    gix_hash::ObjectId::from_hex(b"e0dc2c78d3bd3d14d20906ad7905a32f0f0918a8")?,
                    "the unlimited decode must seed the native shared base"
                );

                assert_eq!(base.data.len(), 847, "the seeded base has the native expanded size");
                let mut cache: Box<dyn DecodeEntry> = if borrow_cached_base {
                    Box::new(base)
                } else {
                    Box::new(cache::Never)
                };
                let pack = pack.with_decode_limits(DecodeLimits {
                    max_decode_workspace_bytes: Some(limit as u64),
                    ..Default::default()
                });
                let mut buffer = Vec::new();
                let result = pack.decode_entry(
                    pack.entry(offset)?,
                    &mut buffer,
                    &mut inflate,
                    &|_, _| Ok(None),
                    &mut cache,
                );
                if !borrow_cached_base || limit < 847 {
                    let err = result.expect_err("the decoder enforces both base-size and working-buffer caps");
                    assert_eq!(
                        err.classify().find_map(|classification| match classification.class() {
                            gix_error::Class::ResourceExhaustion(kind) => Some(kind),
                            _ => None,
                        }),
                        Some(gix_error::ResourceExhaustionKind::AllocationLimit)
                    );
                    continue;
                }
                let outcome = result?;
                assert_eq!(outcome.num_deltas, 1, "the cached base cuts both sibling chains short");
                assert_eq!(outcome.kind, gix_object::Kind::Blob);
                assert!(
                    buffer.capacity() <= limit,
                    "the decoder respects the configured allocation cap"
                );
                assert_eq!(
                    gix_object::compute_hash(gix_hash::Kind::Sha1, outcome.kind, &buffer)?,
                    gix_hash::ObjectId::from_hex(expected_id.as_bytes())?,
                    "borrowing the base must retain the native object identity"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn borrowed_cached_base_rejects_corruption_before_caching_the_result() -> gix_testtools::TestResult {
        let native = pack_at(SMALL_PACK);
        let entry = native.entry(3033)?;
        let mut original_delta = vec![0; entry.decompressed_size as usize];
        native.decompress_entry(&entry, &mut Default::default(), &mut original_delta)?;

        for (scenario, append_output) in [
            "short-stream",
            "long-stream",
            "wrong-base",
            "truncated-copy",
            "combined-cap",
            "missing-base-size",
            "missing-result-size",
        ]
        .into_iter()
        .flat_map(|scenario| [false, true].map(move |append_output| (scenario, append_output)))
        {
            let mut delta = original_delta.clone();
            let mut declared_size = delta.len() as u64;
            let mut limit = 1024;
            let expected_message = match scenario {
                "short-stream" => {
                    declared_size += 1;
                    "decompressed size does not match entry header"
                }
                "long-stream" => {
                    declared_size -= 1;
                    "decompressed size does not match entry header"
                }
                "wrong-base" => {
                    delta[0] ^= 1;
                    "delta base size does not match base object size"
                }
                "truncated-copy" => {
                    delta.pop();
                    declared_size -= 1;
                    "delta copy instruction is truncated"
                }
                "combined-cap" => {
                    // The native base is 847 bytes. Declaring an equally large
                    // result fits individually, but result + instructions do not.
                    delta.copy_within(..2, 2);
                    limit = 847;
                    "Decode workspace size exceeds the configured limit"
                }
                "missing-base-size" => {
                    delta.clear();
                    declared_size = 0;
                    "delta header size is truncated"
                }
                "missing-result-size" => {
                    delta.truncate(2);
                    declared_size = 2;
                    "delta header size is truncated"
                }
                _ => unreachable!("all scenarios are enumerated above"),
            };
            let damaged = pack_with_replaced_sibling_delta(&delta, declared_size)?;
            let mut cache = seed(&damaged, append_output)?;
            let mut inflate = Default::default();
            let damaged = damaged.with_decode_limits(DecodeLimits {
                max_decode_workspace_bytes: Some(limit as u64),
                ..Default::default()
            });
            let mut result = vec![0xa5; limit];
            let err = damaged
                .decode_entry(
                    damaged.entry(3033)?,
                    &mut result,
                    &mut inflate,
                    &|_, _| Ok(None),
                    &mut cache,
                )
                .expect_err("malformed deltas must not produce a cached object");
            assert!(err.to_string().contains(expected_message), "{scenario}: {err}");
            assert!(
                result.capacity() <= limit,
                "{scenario}: no allocation may bypass the cap"
            );
            if scenario == "combined-cap" {
                assert!(err.classify().any(|classification| classification.class()
                    == gix_error::Class::ResourceExhaustion(gix_error::ResourceExhaustionKind::AllocationLimit)));
            } else {
                assert!(
                    err.is_corrupted(),
                    "{scenario}: the malformed delta remains classified as corruption"
                );
            }

            assert!(
                !cache.stored,
                "{scenario}: a malformed result must never reach the cache"
            );
            let clean = data::File::from_data(
                std::fs::read(fixture_path(SMALL_PACK))?,
                "borrowed-base-validation.pack".into(),
                gix_hash::Kind::Sha1,
            )?
            .with_decode_limits(DecodeLimits {
                max_decode_workspace_bytes: Some(1024),
                ..Default::default()
            });
            let outcome = clean.decode_entry(
                clean.entry(3033)?,
                &mut result,
                &mut inflate,
                &|_, _| Ok(None),
                &mut cache,
            )?;
            assert!(cache.stored, "a valid result is stored");
            assert_eq!(
                outcome.num_deltas, 1,
                "{scenario}: the cached base is still usable after failure"
            );
            assert_eq!(
                gix_object::compute_hash(gix_hash::Kind::Sha1, outcome.kind, &result)?,
                gix_hash::ObjectId::from_hex(b"b8aa61be84b78d7fcff788e8d844406cc97132bf")?,
                "{scenario}: the same cache remains usable for a valid native object"
            );
        }
        Ok(())
    }

    #[test]
    fn reused_buffers_preserve_native_siblings_and_weighted_lru_boundaries() -> gix_testtools::TestResult {
        let base_id = "e0dc2c78d3bd3d14d20906ad7905a32f0f0918a8";
        let left_id = "b8aa61be84b78d7fcff788e8d844406cc97132bf";
        let right_id = "56e9f55deff1ffc20cf0cc66b866cba6b6886577";
        // Native expanded sizes are base=847, left=173 and right=302.
        // Base + right + two key weights fit at 1151 bytes, but not 1150.
        for limit in [1150, 1151] {
            let pack = pack_at(SMALL_PACK);
            let mut cache = cache::lru::MemoryCappedHashmap::new(limit);
            // Every miss now caches intermediates. At 1150 bytes the right sibling
            // evicts the base again; decoding the left sibling has to rebuild it.
            let deltas = if limit == 1150 { [2, 1, 2] } else { [1, 1, 1] };
            let mut buffer = Vec::new();
            let mut inflate = Default::default();
            for (offset, expected_id, expected_deltas) in [
                (3009, base_id, 1),
                (3033, left_id, 1),
                (3094, right_id, 1),
                (3033, left_id, deltas[0]),
                (3094, right_id, deltas[1]),
                (3033, left_id, deltas[2]),
            ] {
                let outcome = pack.decode_entry(
                    pack.entry(offset)?,
                    &mut buffer,
                    &mut inflate,
                    &|_, _| Ok(None),
                    &mut cache,
                )?;
                assert_eq!(outcome.kind, gix_object::Kind::Blob);
                assert_eq!(
                    outcome.num_deltas, expected_deltas,
                    "buffer reuse must preserve weighted-LRU residency at the key-plus-data boundary"
                );
                assert_eq!(
                    gix_object::compute_hash(gix_hash::Kind::Sha1, outcome.kind, &buffer)?,
                    gix_hash::ObjectId::from_hex(expected_id.as_bytes())?,
                    "eviction and buffer reuse must retain the native sibling object identities"
                );
            }
        }
        Ok(())
    }

    fn pack_with_replaced_sibling_delta(
        delta: &[u8],
        declared_size: u64,
    ) -> gix_testtools::TestResult<data::File<Vec<u8>>> {
        use std::io::Write;

        let native = pack_at(SMALL_PACK);
        let entry = native.entry(3033)?;
        let mut original = vec![0; entry.decompressed_size as usize];
        let compressed_size = native.decompress_entry(&entry, &mut Default::default(), &mut original)?;
        let mut replacement = Vec::new();
        entry.header.write_to(declared_size, &mut replacement)?;
        let mut deflate = gix_zlib::stream::deflate::Write::new(replacement, gix_zlib::Compression::BEST_SPEED);
        deflate.write_all(delta)?;
        deflate.flush()?;
        let mut bytes = std::fs::read(fixture_path(SMALL_PACK))?;
        bytes.splice(3033..entry.data_offset as usize + compressed_size, deflate.into_inner());
        Ok(data::File::from_data(
            bytes,
            "borrowed-base-validation.pack".into(),
            gix_hash::Kind::Sha1,
        )?)
    }

    fn decode_entry_at_offset(offset: u64) -> Vec<u8> {
        fn resolve_with_panic(_oid: &gix_hash::oid, _out: &mut Vec<u8>) -> Result<Option<ResolvedBase>> {
            panic!("should not want to resolve an id here")
        }

        let p = pack_at(SMALL_PACK);
        let entry = p.entry(offset).expect("valid object type");
        let decode = |pack: &File, out: &mut Vec<u8>| {
            pack.decode_entry(
                entry.clone(),
                out,
                &mut Default::default(),
                &resolve_with_panic,
                &mut cache::Never,
            )
            .expect("valid offset provides valid entry")
        };
        let mut unlimited = Vec::new();
        let unlimited_outcome = decode(&p, &mut unlimited);
        let mut limited = Vec::new();
        let limited_outcome = decode(
            &p.with_decode_limits(DecodeLimits {
                max_entry_bytes: Some(4096),
                max_decode_workspace_bytes: Some(4096),
            }),
            &mut limited,
        );
        assert_eq!(unlimited, limited, "applicable limits preserve valid object bytes");
        assert_eq!(
            unlimited_outcome, limited_outcome,
            "applicable limits preserve the decode outcome"
        );
        limited
    }
}

/// All hardcoded offsets are obtained via `git pack-verify --verbose  tests/fixtures/packs/pack-a2bf8e71d8c18879e499335762dd95119d93d9f1.idx`
mod resolve_header {
    use gix_error::Result;

    use crate::{SMALL_PACK, data::file::pack_at};

    #[test]
    fn commit() {
        let out = resolve_header_at_offset(1968);
        assert_eq!(out.kind, gix_object::Kind::Commit);
        assert_eq!(out.object_size, 187);
        assert_eq!(out.num_deltas, 0);
    }

    #[test]
    fn blob_ofs_delta_two_links() {
        let out = resolve_header_at_offset(3033);
        assert_eq!(out.kind, gix_object::Kind::Blob);
        assert_eq!(out.object_size, 173);
        assert_eq!(out.num_deltas, 2);
    }

    #[test]
    fn blob_ofs_delta_single_link() {
        let out = resolve_header_at_offset(3569);
        assert_eq!(out.kind, gix_object::Kind::Blob);
        assert_eq!(out.object_size, 1163);
        assert_eq!(out.num_deltas, 1);
    }

    #[test]
    fn tree() {
        let out = resolve_header_at_offset(2097);
        assert_eq!(out.kind, gix_object::Kind::Tree);
        assert_eq!(out.object_size, 34);
        assert_eq!(out.num_deltas, 0);
    }

    fn resolve_header_at_offset(offset: u64) -> gix_pack::data::decode::header::Outcome {
        fn resolve_with_panic(_oid: &gix_hash::oid) -> Result<Option<gix_pack::data::decode::header::ResolvedBase>> {
            panic!("should not want to resolve an id here")
        }

        let p = pack_at(SMALL_PACK);
        let entry = p.entry(offset).expect("valid object type");
        p.decode_header(entry, &mut Default::default(), &resolve_with_panic)
            .expect("valid offset provides valid entry")
    }
}

mod decompress_entry {
    use gix_object::bstr::ByteSlice;

    use crate::{SMALL_PACK, data::file::pack_at};

    #[test]
    fn commit() {
        let buf = decompress_entry_at_offset(1968);
        assert_eq!(buf.as_bstr(), b"tree e90926b07092bccb7bf7da445fae6ffdfacf3eae\nauthor Sebastian Thiel <byronimo@gmail.com> 1286529993 +0200\ncommitter Sebastian Thiel <byronimo@gmail.com> 1286529993 +0200\n\nInitial commit\n".as_bstr());
        assert_eq!(buf.len(), 187);
    }

    #[test]
    fn blob() {
        let buf = decompress_entry_at_offset(2142);
        assert_eq!(
            buf.as_bstr(),
            b"GitPython is a python library used to interact with Git repositories.\n\nHi there\n\nHello Other\n"
                .as_bstr()
        );
        assert_eq!(buf.len(), 93);
    }

    #[test]
    fn blob_with_two_chain_links() {
        let buf = decompress_entry_at_offset(3033);
        assert_eq!(buf.len(), 6, "it decompresses delta objects, but won't resolve them");
    }

    #[test]
    fn tree() {
        let buf = decompress_entry_at_offset(2097);
        assert_eq!(buf[..13].as_bstr(), b"100644 README".as_bstr());
        assert_eq!(buf.len(), 34);
        assert_eq!(
            buf.capacity(),
            34,
            "capacity must be controlled by the caller to be big enough"
        );
    }

    #[test]
    fn decompress_into_caller_provided_buffer() {
        let p = pack_at(SMALL_PACK);
        let entry = p.entry(1968).expect("valid object type");
        let mut buf = vec![0; entry.decompressed_size as usize];

        p.decompress_entry(&entry, &mut Default::default(), &mut buf)
            .expect("the caller provided enough space for the decompressed object");

        assert_eq!(
            buf.len(),
            187,
            "the buffer is larger than the alloc limit and that's alright"
        );
    }

    #[test]
    fn caller_provided_buffer_must_be_large_enough() {
        let p = pack_at(SMALL_PACK);
        let entry = p.entry(1968).expect("valid object type");
        let mut buf = vec![0; entry.decompressed_size as usize - 1];

        let err = p
            .decompress_entry(&entry, &mut Default::default(), &mut buf)
            .expect_err("an undersized caller-provided buffer is invalid input");
        insta::assert_debug_snapshot!(err, "caller provided buffer must be large enough", @"Output buffer is too small for the decompressed entry");
        assert!(err.is_validation());
    }

    fn decompress_entry_at_offset(offset: u64) -> Vec<u8> {
        let p = pack_at(SMALL_PACK);
        let entry = p.entry(offset).expect("valid object type");

        let size = entry.decompressed_size as usize;
        let mut buf = vec![0; size];
        p.decompress_entry(&entry, &mut Default::default(), &mut buf)
            .expect("valid offset");

        buf.resize(entry.decompressed_size as usize, 0);
        buf
    }
}
