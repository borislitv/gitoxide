use gix_error::Result;
use std::{collections::BTreeMap, num::NonZeroU32};

use gix_diff::blob::control::{BYTE_CHUNK, Check, Checkpoint, Stage};
use gix_diff::{blob::TokenSource, tree::Visit};
use gix_error::{ErrorExt, OptionExt, ResultExt, bail, message};
use gix_hash::ObjectId;
use gix_object::{
    FindExt,
    bstr::{BStr, BString},
    tree::EntryMode,
};
use gix_revision::{Graph, graph::LazyCommit};
use smallvec::SmallVec;

use crate::native::{
    COMPLETED_VERSION, CompletedAttribution, CompletedIdentity, CompletedUse, NativeOrigin, PreviousOrigin,
};

#[path = "segments.rs"]
pub mod segments;

fn poll(check: &mut Check<'_>, stage: Stage, processed: usize) -> Result {
    check(Checkpoint { stage, processed }).map_err(|err| err.raise())
}

// Only the nested paths of completed rows are immutable. Always mark the
// current outer allocation, including after relocation. The final census
// after sorting/coalescing enumerates every surviving owner again.
fn retain_rows<T>(
    rows: &Vec<T>,
    pinned: Option<&mut usize>,
    path: impl Fn(&T) -> Option<&BString>,
    stage: Stage,
    check: &mut Check<'_>,
) -> Result {
    gix_diff::blob::control::retain_vec(rows, check).map_err(|e| e.raise())?;
    let start = pinned.as_deref().copied().unwrap_or(0);
    for chunk in rows[start..].chunks(32) {
        for row in chunk {
            if let Some(path) = path(row)
                && path.capacity() != 0
            {
                let address = path.as_ptr() as usize;
                let mark = if pinned.is_some() {
                    Stage::RetainPinned { address }
                } else {
                    Stage::Retain { address }
                };
                poll(check, mark, 0)?;
            }
        }
        poll(check, stage, chunk.len())?;
    }
    if let Some(count) = pinned {
        *count = rows.len();
    }
    Ok(())
}

fn retain_entries(entries: &Vec<BlameEntry>, pinned: Option<&mut usize>, check: &mut Check<'_>) -> Result {
    retain_rows(
        entries,
        pinned,
        |e| e.source_file_name.as_ref(),
        Stage::Attribution,
        check,
    )
}

/// A controlled result pinned to all its conservative per-job capacity charges.
/// Output cannot be detached from its admission owner.
pub struct AdmittedOutcome {
    outcome: Outcome,
    native_trace: Option<Vec<crate::native::NativeOrigin>>,
    mapping_statistics: crate::memo::MappingStatistics,
    completed_identity: Option<CompletedIdentity>,
    completed_use: CompletedUse,
    segment_lines: Option<u32>,
    _allocations: gix_diff::blob::control::Allocations,
}

impl AdmittedOutcome {
    /// Borrow output while its backing-capacity charges remain live.
    pub fn outcome(&self) -> &Outcome {
        &self.outcome
    }
    /// Native origin groups, available only from the opt-in traced entrypoint.
    pub fn native_trace(&self) -> Option<&[crate::native::NativeOrigin]> {
        self.native_trace.as_deref()
    }
    /// Actual raw mapping work, independently of optional memo hooks. Unchanged
    /// edges bypassing raw mapping are not counted as computations.
    pub fn mapping_statistics(&self) -> crate::memo::MappingStatistics {
        self.mapping_statistics
    }

    /// Export identity together with the requested byte path and [`Self::native_trace`].
    /// Only the completed-attribution entrypoint emits this identity.
    pub fn completed_identity(&self) -> Option<CompletedIdentity> {
        self.completed_identity
    }

    /// Whether attribution (not just a raw comparison) actually used a seed.
    pub fn completed_use(&self) -> CompletedUse {
        self.completed_use
    }

    /// Release output's nested ownership in checked batches before an executor
    /// acknowledges stop (including cancellation during serialization). Errors
    /// cannot skip cleanup; capacity charges remain pinned until this owner drops.
    pub fn clear_with_control(&mut self, check: &mut Check<'_>) {
        gix_diff::blob::control::clear_with(&mut self.outcome.entries, check);
        if let Some(path) = self.outcome.blame_path.as_mut() {
            gix_diff::blob::control::clear_with(path, check);
        }
        self.outcome.blob.clear();
        // Free even the now-empty Vec backings before releasing their charges.
        drop(std::mem::take(&mut self.outcome));
        if let Some(mut trace) = self.native_trace.take() {
            gix_diff::blob::control::clear_with(&mut trace, check);
        }
        self.completed_identity = None;
        self._allocations.clear_with_control(check);
    }
}

impl Drop for AdmittedOutcome {
    fn drop(&mut self) {
        self.clear_with_control(&mut |_| Ok(()));
    }
}

/// Production entrypoint with explicit per-job allocation ownership. The
/// provider must implement bounded, controlled header and object reads. Charges
/// follow conservative live backing capacity, not logical cache weights or a
/// cumulative commit/allocation count. Output keeps its own charges alive.
#[expect(clippy::too_many_arguments)]
pub fn file_with_allocations(
    odb: impl gix_object::Find + gix_object::FindHeader,
    start: Start,
    cache: Option<gix_commitgraph::Graph>,
    resource_cache: &mut gix_diff::blob::Platform,
    file_path: &BStr,
    options: Options,
    tuning: crate::Tuning,
    allocator: std::sync::Arc<dyn gix_diff::blob::control::Allocator>,
    check: &mut Check<'_>,
) -> Result<AdmittedOutcome> {
    file_admitted(
        odb,
        start,
        cache,
        resource_cache,
        file_path,
        options,
        tuning,
        allocator,
        check,
        false,
        None,
        None,
        None,
    )
}

/// Like [`file_with_allocations`], with admitted native origin provenance.
/// Requires immutable whole-file Myers blame, no cutoff, and default whole-file
/// rename detection without line move/copy heuristics. Other profiles fail before work.
#[expect(clippy::too_many_arguments)]
pub fn file_with_allocations_and_trace(
    odb: impl gix_object::Find + gix_object::FindHeader,
    start: Start,
    cache: Option<gix_commitgraph::Graph>,
    resource_cache: &mut gix_diff::blob::Platform,
    file_path: &BStr,
    options: Options,
    tuning: crate::Tuning,
    allocator: std::sync::Arc<dyn gix_diff::blob::control::Allocator>,
    check: &mut Check<'_>,
) -> Result<AdmittedOutcome> {
    validate_native_profile(&start, &options)?;
    file_admitted(
        odb,
        start,
        cache,
        resource_cache,
        file_path,
        options,
        tuning,
        allocator,
        check,
        true,
        None,
        None,
        None,
    )
}

/// Traced native-profile blame with request-local completed mapping reuse.
/// Memory-only memo callbacks and separate complete-edge batching must obey
/// [`crate::memo`] ownership, producer identity and boundedness contracts.
#[expect(clippy::too_many_arguments)]
pub fn file_with_allocations_trace_and_memo(
    odb: impl gix_object::Find + gix_object::FindHeader,
    start: Start,
    cache: Option<gix_commitgraph::Graph>,
    resource_cache: &mut gix_diff::blob::Platform,
    file_path: &BStr,
    options: Options,
    tuning: crate::Tuning,
    allocator: std::sync::Arc<dyn gix_diff::blob::control::Allocator>,
    check: &mut Check<'_>,
    memo: crate::memo::MappingRequest<'_>,
) -> Result<AdmittedOutcome> {
    validate_native_profile(&start, &options)?;
    file_admitted(
        odb,
        start,
        cache,
        resource_cache,
        file_path,
        options,
        tuning,
        allocator,
        check,
        true,
        Some(memo),
        None,
        None,
    )
}

/// Traced native-profile blame with self-admitted immutable raw blob owners.
///
/// `raw_blobs` replaces only raw comparison acquisition, not graph, initial blob,
/// output or provenance reads through `odb`. It must resolve the same physical
/// source and retain verified backing, capacity and cache pins. Missing/error
/// results are terminal; there is no `Find` fallback. The optional `memo` uses
/// exactly the same completed-mapping contract as the other traced entrypoint.
///
/// Caller-backed bytes are not charged again to `allocator`. The caller must
/// additionally admit shared wrapper/control-block metadata through complete
/// destruction, not refund it from inside a still-allocated final `Arc` payload.
/// See [`gix_diff::blob::raw::RawBlob`]. Source holds belong to actual job lifetime,
/// not to byte-integrity witnesses or waiting tickets. The platform is cleared
/// between source scopes, on errors and on unwind, without callback re-entry.
#[expect(clippy::too_many_arguments)]
pub fn file_with_allocations_trace_and_raw_blobs(
    odb: impl gix_object::Find + gix_object::FindHeader,
    start: Start,
    cache: Option<gix_commitgraph::Graph>,
    resource_cache: &mut gix_diff::blob::Platform,
    file_path: &BStr,
    options: Options,
    tuning: crate::Tuning,
    allocator: std::sync::Arc<dyn gix_diff::blob::control::Allocator>,
    check: &mut Check<'_>,
    raw_blobs: &mut gix_diff::blob::raw::Lookup<'_>,
    memo: Option<crate::memo::MappingRequest<'_>>,
) -> Result<AdmittedOutcome> {
    validate_native_profile(&start, &options)?;
    file_admitted(
        odb,
        start,
        cache,
        resource_cache,
        file_path,
        options,
        tuning,
        allocator,
        check,
        true,
        memo,
        Some(raw_blobs),
        None,
    )
}

/// Run controlled native-profile blame with an optional completed attribution boundary.
///
/// A miss continues the ordinary walk. A hit does not open the base's parents or replay
/// `previous` resolution for either the suffix or the graft. The new result owns an admitted
/// native trace; it does not retain the seed borrow. `scope` and the seed must obey the source,
/// authentication and admission contract of [`CompletedAttribution`]. `raw_blobs` and `memo`
/// obey the same contracts as in [`file_with_allocations_trace_and_raw_blobs`].
///
/// Whole-file immutable Myers/default renames only, with debug path tracking off. To guarantee
/// no pre-base reads, reuse currently requires a single-parent suffix and a projection-safe base
/// (or an exact request for the base itself). There is no limit on the number of seed origins or
/// surviving ranges beyond the ordinary controlled engine's limits and the supplied allocator.
#[expect(clippy::too_many_arguments)]
pub fn file_with_allocations_and_completed_attribution(
    odb: impl gix_object::Find + gix_object::FindHeader,
    start: Start,
    cache: Option<gix_commitgraph::Graph>,
    resource_cache: &mut gix_diff::blob::Platform,
    file_path: &BStr,
    options: Options,
    tuning: crate::Tuning,
    allocator: std::sync::Arc<dyn gix_diff::blob::control::Allocator>,
    check: &mut Check<'_>,
    scope: [u8; 32],
    seed: Option<CompletedAttribution<'_>>,
    raw_blobs: Option<&mut gix_diff::blob::raw::Lookup<'_>>,
    memo: Option<crate::memo::MappingRequest<'_>>,
) -> Result<AdmittedOutcome> {
    validate_native_profile(&start, &options)?;
    if options.debug_track_path {
        return Err(message("completed attribution does not support debug path tracking").into());
    }
    file_admitted(
        odb,
        start,
        cache,
        resource_cache,
        file_path,
        options,
        tuning,
        allocator,
        check,
        false,
        memo,
        raw_blobs,
        Some(Completion {
            scope,
            usage: if seed.is_some() {
                CompletedUse::Miss
            } else {
                CompletedUse::NotRequested
            },
            seed,
            identity: None,
            links: Vec::new(),
            segment: None,
        }),
    )
}

struct Completion<'a> {
    scope: [u8; 32],
    seed: Option<CompletedAttribution<'a>>,
    identity: Option<CompletedIdentity>,
    usage: CompletedUse,
    links: Vec<TraceLink<'a>>,
    segment: Option<segments::Stop>,
}

fn validate_native_profile(start: &Start, options: &Options) -> Result {
    let renames = options
        .rewrites
        .is_some_and(|r| r.copies.is_none() && r.percentage == Some(0.5) && r.limit == 1000 && !r.track_empty);
    if !matches!(start, Start::Commit(_))
        || !matches!(options.ranges, crate::BlameRanges::WholeFile)
        || options.since.is_some()
        || options.diff_algorithm != gix_diff::blob::Algorithm::Myers
        || !renames
    {
        return Err(message("native origin trace requires the immutable whole-file Myers/root rename profile").into());
    }
    Ok(())
}

// Drop and arena cleanup must run to completion. Keep delivering their
// events, but never lose a one-shot stop at the next fallible checkpoint.
fn latch_stop<'a>(
    check: &'a mut Check<'_>,
    stopped: &'a mut bool,
) -> impl FnMut(Checkpoint) -> std::result::Result<(), gix_diff::blob::control::Cancelled> + 'a {
    move |event| {
        *stopped |= check(event).is_err();
        if *stopped {
            Err(gix_diff::blob::control::Cancelled)
        } else {
            Ok(())
        }
    }
}

#[expect(clippy::too_many_arguments)]
fn file_admitted(
    odb: impl gix_object::Find + gix_object::FindHeader,
    start: Start,
    cache: Option<gix_commitgraph::Graph>,
    resource_cache: &mut gix_diff::blob::Platform,
    file_path: &BStr,
    options: Options,
    tuning: crate::Tuning,
    allocator: std::sync::Arc<dyn gix_diff::blob::control::Allocator>,
    check: &mut Check<'_>,
    trace: bool,
    memo: Option<crate::memo::MappingRequest<'_>>,
    mut raw_blobs: Option<&mut gix_diff::blob::raw::Lookup<'_>>,
    completion: Option<Completion<'_>>,
) -> Result<AdmittedOutcome> {
    let mut allocations = gix_diff::blob::control::Allocations::new(allocator).map_err(|e| e.raise())?;
    // The walk can hand off owned trace links. Drop them before their arena
    // even if the subsequent segment check or a callback unwinds.
    let mut completion = completion;
    let trace_rewrites = options.rewrites;
    // Only the completed-attribution walk emits path pins during traversal.
    // The ordinary trace phase has its own, non-overlapping pinned scope.
    let appending = std::cell::Cell::new(completion.is_some());
    // The final Output poll also covers retirement of the last scratch owner.
    let mut stopped = false;
    let check: &mut Check<'_> = &mut latch_stop(check, &mut stopped);
    let mut controlled = |event: Checkpoint| {
        match event.stage {
            Stage::Backing { old, new } => return allocations.allocated(old, new, event.processed),
            Stage::RetainBegin => return allocations.begin_retention(),
            Stage::Retain { address } => {
                allocations.retain(address);
                return Ok(());
            }
            Stage::RetainEnd if appending.get() => return allocations.end_append_only_retention(check),
            Stage::RetainEnd => return allocations.end_retention(check),
            Stage::RetainPinned { address } => return allocations.pin(address, check),
            Stage::BackingOwned { address } => return allocations.own(address, check),
            Stage::BackingFreed { address } => {
                allocations.freed(address);
                return Ok(());
            }
            Stage::RetainScopeBegin => return allocations.begin_pinned_scope(check),
            Stage::RetainScopeEnd => {
                allocations.end_pinned_scope();
                return Ok(());
            }
            _ => {}
        }
        check(event)?;
        if event.stage == Stage::Allocate {
            allocations.admit(event.processed)?;
        }
        Ok(())
    };
    let result = file_controlled(
        &odb,
        start,
        cache,
        resource_cache,
        file_path,
        options,
        tuning,
        &mut controlled,
        memo,
        &mut raw_blobs,
        completion.as_mut(),
    );
    appending.set(false);
    let mapping_statistics = result.as_ref().map(|(_, stats)| *stats).unwrap_or_default();
    let result = result.map(|(outcome, _)| outcome);
    let result = result.and_then(|mut outcome| {
        let trace_result = if completion
            .as_ref()
            .and_then(|c| c.segment.as_ref())
            .is_some_and(|stop| !stop.reached)
        {
            Err(segments::declined())
        } else if trace {
            build_native_trace(
                &odb,
                &outcome,
                resource_cache,
                file_path,
                trace_rewrites,
                &mut controlled,
            )
            .map(Some)
        } else if let Some(completion) = completion.as_mut() {
            build_completed_trace(
                &outcome,
                file_path,
                std::mem::take(&mut completion.links),
                &mut controlled,
            )
            .map(Some)
        } else {
            Ok(None)
        };
        let native_trace = match trace_result {
            Ok(rows) => rows,
            Err(error) => {
                gix_diff::blob::control::clear_with(&mut outcome.entries, &mut controlled);
                if let Some(path) = outcome.blame_path.as_mut() {
                    gix_diff::blob::control::clear_with(path, &mut controlled);
                }
                return Err(error);
            }
        };
        Ok((outcome, native_trace))
    });
    resource_cache.clear_controlled_raw(&mut controlled);
    let result = result.and_then(|(mut outcome, mut native_trace)| {
        let retained = (|| {
            poll(&mut controlled, Stage::RetainBegin, 0)?;
            retain_outcome(&outcome, &mut controlled)?;
            if let Some(rows) = &native_trace {
                retain_native_trace(rows, &mut controlled)?;
            }
            poll(&mut controlled, Stage::RetainEnd, 0)?;
            poll(&mut controlled, Stage::Output, outcome.entries.len())
        })();
        if let Err(error) = retained {
            gix_diff::blob::control::clear_with(&mut outcome.entries, &mut controlled);
            if let Some(path) = outcome.blame_path.as_mut() {
                gix_diff::blob::control::clear_with(path, &mut controlled);
            }
            if let Some(rows) = native_trace.as_mut() {
                gix_diff::blob::control::clear_with(rows, &mut controlled);
            }
            return Err(error);
        }
        Ok((outcome, native_trace))
    });
    match result {
        Ok((outcome, native_trace)) => Ok(AdmittedOutcome {
            outcome,
            native_trace,
            mapping_statistics,
            completed_identity: completion.as_ref().and_then(|c| c.identity),
            completed_use: completion.as_ref().map_or(CompletedUse::NotRequested, |c| c.usage),
            segment_lines: completion.as_ref().and_then(|c| c.segment.as_ref().map(|s| s.lines)),
            _allocations: allocations,
        }),
        Err(error) => {
            if let Some(mut pending) = completion {
                gix_diff::blob::control::clear_with(&mut pending.links, check);
            }
            allocations.clear_with_control(check);
            Err(error)
        }
    }
}

fn retain_outcome(outcome: &Outcome, check: &mut Check<'_>) -> Result {
    retain_entries(&outcome.entries, None, check)?;
    gix_diff::blob::control::retain_vec(&outcome.blob, check).map_err(|e| e.raise())?;
    if let Some(paths) = &outcome.blame_path {
        gix_diff::blob::control::retain_vec(paths, check).map_err(|e| e.raise())?;
        for path in paths {
            poll(
                check,
                Stage::Retain {
                    address: path.source_file_path.as_ptr() as usize,
                },
                0,
            )?;
            if let Some(previous) = &path.previous_source_file_path {
                poll(
                    check,
                    Stage::Retain {
                        address: previous.as_ptr() as usize,
                    },
                    0,
                )?;
            }
        }
    }
    Ok(())
}

fn retain_native_trace(rows: &Vec<crate::native::NativeOrigin>, check: &mut Check<'_>) -> Result {
    gix_diff::blob::control::retain_vec(rows, check).map_err(|e| e.raise())?;
    for chunk in rows.chunks(32) {
        for row in chunk {
            poll(
                check,
                Stage::Retain {
                    address: row.source_file_name.as_ptr() as usize,
                },
                0,
            )?;
            if let Some(previous) = &row.previous {
                poll(
                    check,
                    Stage::Retain {
                        address: previous.source_file_name.as_ptr() as usize,
                    },
                    0,
                )?;
            }
        }
        poll(check, Stage::Output, chunk.len())?;
    }
    Ok(())
}

fn build_native_trace(
    odb: &(impl gix_object::Find + gix_object::FindHeader),
    outcome: &Outcome,
    platform: &mut gix_diff::blob::Platform,
    file_path: &BStr,
    rewrites: Option<gix_diff::Rewrites>,
    check: &mut Check<'_>,
) -> Result<Vec<crate::native::NativeOrigin>> {
    let shared = std::cell::RefCell::new(check);
    let objects = super::bounded::Objects {
        inner: odb,
        check: &shared,
    };
    let mut forward = |e| (**shared.borrow_mut())(e);
    let check: &mut Check<'_> = &mut forward;
    let mut rows = VecOwner::new(Vec::new(), &shared);
    let result = (|| -> Result {
        poll(check, Stage::OriginTrace, 0)?;
        // First refund destroyed traversal scratch with an ordinary, complete
        // census. Immutable outcome owners remain borrowed for this entire scope.
        poll(check, Stage::RetainBegin, 0)?;
        retain_outcome(outcome, check)?;
        platform.retain_controlled_backings(check).map_err(|e| e.raise())?;
        poll(check, Stage::RetainEnd, 0)?;
        retain_outcome(outcome, &mut |mut event| {
            if let Stage::Retain { address } = event.stage {
                event.stage = Stage::RetainPinned { address };
            }
            check(event)
        })?;
        poll(check, Stage::RetainScopeBegin, 0)?;
        for (index, entry) in outcome.entries.iter().enumerate() {
            let path = entry
                .source_file_name
                .as_ref()
                .map_or(file_path, |path| BStr::new(path.as_slice()));
            let previous = native_previous(&objects, entry.commit_id, path, platform, rewrites, check)?;
            let source_end = entry
                .start_in_source_file
                .checked_add(entry.len.get())
                .ok_or_else(|| message("source range overflow").raise())?;
            let final_end = entry
                .start_in_blamed_file
                .checked_add(entry.len.get())
                .ok_or_else(|| message("final range overflow").raise())?;
            let row = crate::native::NativeOrigin {
                commit_id: entry.commit_id,
                source_file_name: try_copy_bytes(path, check)?.into(),
                previous,
                boundary: false,
                source_range: entry.start_in_source_file..source_end,
                final_range: entry.start_in_blamed_file..final_end,
                group_id: u32::try_from(index).map_err(|_| message("native group identity overflow").raise())?,
                group_count: entry.len.get(),
            };
            gix_diff::blob::control::try_push(&mut rows, row, check).map_err(|e| e.raise())?;
            // Only the newly owned immutable paths need marking. Old rows stay
            // owned even if their mutable outer Vec relocates; pin no scratch root.
            let row = &rows[index];
            poll(
                check,
                Stage::RetainPinned {
                    address: row.source_file_name.as_ptr() as usize,
                },
                0,
            )?;
            if let Some(previous) = &row.previous {
                poll(
                    check,
                    Stage::RetainPinned {
                        address: previous.source_file_name.as_ptr() as usize,
                    },
                    0,
                )?;
            }
            poll(check, Stage::OriginTrace, rows.len())?;
            // The previous-origin resolver's scratch has been destroyed. Preserve
            // immutable roots while refunding only dead scratch. The mutable rows
            // Vec and platform are enumerated normally, never lifetime-exempted.
            poll(check, Stage::RetainBegin, 0)?;
            gix_diff::blob::control::retain_vec(&rows, check).map_err(|e| e.raise())?;
            platform.retain_controlled_backings(check).map_err(|e| e.raise())?;
            poll(check, Stage::RetainEnd, 0)?;
        }
        Ok(())
    })();
    // End protection on every success/error path before the caller's final
    // complete census or ordered owner destruction. Ending never refunds roots.
    let release = poll(check, Stage::RetainScopeEnd, 0);
    result.and(release)?;
    Ok(rows.take())
}

fn native_previous(
    odb: &(impl gix_object::Find + gix_object::FindHeader),
    commit_id: ObjectId,
    path: &BStr,
    platform: &mut gix_diff::blob::Platform,
    rewrites: Option<gix_diff::Rewrites>,
    check: &mut Check<'_>,
) -> Result<Option<crate::native::PreviousOrigin>> {
    let (mut buf, mut lhs, mut rhs) = (Vec::new(), Vec::new(), Vec::new());
    let mut history = History::Controlled(None);
    let parents = history.parents(odb, &commit_id, &mut buf, &mut lhs, check)?;
    let mut stats = Statistics::default();
    let mut state = gix_diff::tree::State::default();
    // Git discovers all parent origins before diffing and sets previous to the
    // first eligible origin in parent order, even if no line matches that parent.
    // This replays the same controlled origin finder, not a first-parent guess.
    for (parent, _) in parents {
        let found = tree_diff_at_file_path(
            odb,
            path,
            commit_id,
            parent,
            &mut history,
            &mut stats,
            &mut state,
            platform,
            &mut buf,
            &mut lhs,
            &mut rhs,
            rewrites,
            check,
        )?;
        let source_file_name = match found {
            Some(TreeDiffChange::Modification { .. }) => try_copy_bytes(path, check)?.into(),
            Some(TreeDiffChange::Rewrite { source_location, .. }) => source_location,
            None => return Err(message("a completed native origin still has an unchanged parent").into()),
            _ => continue,
        };
        return Ok(Some(crate::native::PreviousOrigin {
            commit_id: parent,
            source_file_name,
        }));
    }
    Ok(None)
}

fn try_copy_bytes(data: &[u8], check: &mut Check<'_>) -> Result<Vec<u8>> {
    gix_diff::blob::control::try_copy_bytes(data, check).map_err(|e| e.raise())
}

struct TraceLink<'a> {
    final_start: u32,
    previous: TracePrevious<'a>,
}

enum TracePrevious<'a> {
    Local(PreviousOrigin),
    Seed(&'a PreviousOrigin),
}

fn copy_previous(previous: &PreviousOrigin, check: &mut Check<'_>) -> Result<PreviousOrigin> {
    Ok(PreviousOrigin {
        commit_id: previous.commit_id,
        source_file_name: try_copy_bytes(&previous.source_file_name, check)?.into(),
    })
}

fn retain_trace_links(links: &Vec<TraceLink<'_>>, pinned: Option<&mut usize>, check: &mut Check<'_>) -> Result {
    retain_rows(
        links,
        pinned,
        |link| match &link.previous {
            TracePrevious::Local(previous) => Some(&previous.source_file_name),
            TracePrevious::Seed(_) => None,
        },
        Stage::OriginTrace,
        check,
    )
}

// Use the same parent-order selection as native_previous, but consume the
// traversal's already-discovered origins. Exact transfers cannot finalize rows.
fn previous_from_changes(
    changes: &[Option<TreeDiffChange>],
    parents: &ParentIds,
    current_path: &BStr,
    check: &mut Check<'_>,
) -> Result<std::result::Result<Option<PreviousOrigin>, ()>> {
    for (change, (parent, _)) in changes.iter().zip(parents) {
        poll(check, Stage::OriginTrace, 1)?;
        let path: &[u8] = match change {
            Some(TreeDiffChange::Modification { .. }) => current_path,
            Some(TreeDiffChange::Rewrite { source_location, .. }) => source_location,
            None => return Ok(Err(())),
            _ => continue,
        };
        return Ok(Ok(Some(PreviousOrigin {
            commit_id: *parent,
            source_file_name: try_copy_bytes(path, check)?.into(),
        })));
    }
    Ok(Ok(None))
}

fn build_completed_trace(
    outcome: &Outcome,
    file_path: &BStr,
    links: Vec<TraceLink<'_>>,
    check: &mut Check<'_>,
) -> Result<Vec<NativeOrigin>> {
    let shared = std::cell::RefCell::new(check);
    let mut forward = |event| (**shared.borrow_mut())(event);
    let check: &mut Check<'_> = &mut forward;
    let mut links = VecOwner::new(links, &shared);
    let mut rows = VecOwner::new(Vec::new(), &shared);
    // The walk and platform scratch are gone. Keep only the admitted output
    // and its sidecar; the borrowed seed stays charged to its original owner.
    poll(check, Stage::RetainBegin, 0)?;
    retain_outcome(outcome, check)?;
    retain_trace_links(&links, None, check)?;
    poll(check, Stage::RetainEnd, 0)?;
    gix_diff::blob::control::try_sort_by(&mut links, |a, b, _| Ok(a.final_start.cmp(&b.final_start)), check)
        .map_err(|e| e.raise())?;
    let mut links = links.take_iter().peekable();
    for (index, entry) in outcome.entries.iter().enumerate() {
        poll(check, Stage::OriginTrace, index)?;
        let start = entry.start_in_blamed_file;
        // The normal coalescer can absorb several original fragments. The first
        // fragment's provenance applies to the whole group (same commit/path).
        while links.peek().is_some_and(|link| link.final_start < start) {
            links.next();
            poll(check, Stage::OriginTrace, index)?;
        }
        let previous = if links.peek().is_some_and(|link| link.final_start == start) {
            Some(match links.next().expect("peeked").previous {
                TracePrevious::Local(previous) => previous,
                TracePrevious::Seed(previous) => copy_previous(previous, check)?,
            })
        } else {
            None
        };
        let row = NativeOrigin {
            commit_id: entry.commit_id,
            source_file_name: try_copy_bytes(
                entry
                    .source_file_name
                    .as_ref()
                    .map_or(file_path.as_ref(), |path| path.as_slice()),
                check,
            )?
            .into(),
            previous,
            boundary: false,
            source_range: entry.start_in_source_file..entry.start_in_source_file + entry.len.get(),
            final_range: start..start + entry.len.get(),
            group_id: index as u32,
            group_count: entry.len.get(),
        };
        gix_diff::blob::control::try_push(&mut rows, row, check).map_err(|e| e.raise())?;
    }
    Ok(rows.take())
}

fn verify_complete_entries(entries: &[BlameEntry], lines: u32, check: &mut Check<'_>) -> Result {
    let mut end = 0u32;
    for entry in entries {
        poll(check, Stage::Output, end as usize)?;
        if entry.start_in_blamed_file != end || entry.start_in_source_file.checked_add(entry.len.get()).is_none() {
            return Err(message("invalid completed attribution coverage").into());
        }
        end = end
            .checked_add(entry.len.get())
            .ok_or_else(|| message("final range overflow").raise())?;
    }
    if end != lines {
        return Err(message("incomplete blame cannot produce completed attribution").into());
    }
    Ok(())
}

fn raw_line_count(bytes: &[u8], check: &mut Check<'_>) -> Result<u32> {
    let mut count = 0;
    for chunk in bytes.chunks(BYTE_CHUNK) {
        count += chunk.iter().filter(|&&byte| byte == b'\n').count() as u32;
        poll(check, Stage::Attribution, chunk.len())?;
    }
    Ok(count + u32::from(bytes.last().is_some_and(|&byte| byte != b'\n')))
}

fn source_path_valid(path: &[u8], check: &mut Check<'_>) -> Result<bool> {
    if path.is_empty() || path.len() > super::bounded::METADATA_LIMIT {
        return Ok(false);
    }
    let mut component_empty = true;
    for chunk in path.chunks(BYTE_CHUNK) {
        for &byte in chunk {
            if byte == 0 || (byte == b'/' && component_empty) {
                return Ok(false);
            }
            component_empty = byte == b'/';
        }
        poll(check, Stage::OriginTrace, chunk.len())?;
    }
    Ok(!component_empty)
}

fn seed_rows_valid(seed: CompletedAttribution<'_>, check: &mut Check<'_>) -> Result<bool> {
    if seed.identity.lines as usize > super::bounded::OBJECT_LIMIT
        || seed.origins.len() > seed.identity.lines as usize
        || !source_path_valid(seed.path, check)?
    {
        return Ok(false);
    }
    let kind = seed.identity.commit.kind();
    let mut end = 0;
    for (index, row) in seed.origins.iter().enumerate() {
        poll(check, Stage::OriginTrace, index)?;
        if row.boundary
            || row.commit_id.kind() != kind
            || row.commit_id.is_null()
            || row.group_id as usize != index
            || row.group_count == 0
            || row.final_range.start != end
            || row.final_range.start.checked_add(row.group_count) != Some(row.final_range.end)
            || row.source_range.start.checked_add(row.group_count) != Some(row.source_range.end)
            || row.source_range.end as usize > super::bounded::OBJECT_LIMIT
            || row.final_range.end > seed.identity.lines
            || !source_path_valid(&row.source_file_name, check)?
        {
            return Ok(false);
        }
        if row.commit_id == seed.identity.commit
            && (row.source_range != row.final_range
                || !gix_diff::blob::control::try_cmp_bytes(&row.source_file_name, seed.path, check)
                    .map_err(|e| e.raise())?
                    .is_eq())
        {
            return Ok(false);
        }
        if let Some(previous) = &row.previous
            && (previous.commit_id.kind() != kind
                || previous.commit_id.is_null()
                || !source_path_valid(&previous.source_file_name, check)?)
        {
            return Ok(false);
        }
        end = row.final_range.end;
    }
    Ok(end == seed.identity.lines)
}

fn seed_ranges_valid(hunks: &[UnblamedHunk], lines: u32, check: &mut Check<'_>) -> Result<bool> {
    for hunk in hunks {
        poll(check, Stage::Attribution, 1)?;
        let source = &hunk.suspects[0].1;
        if source.end > lines || source.is_empty() || source.len() != hunk.range_in_blamed_file.len() {
            return Ok(false);
        }
    }
    Ok(true)
}

fn graft_completed<'a>(
    seed: CompletedAttribution<'a>,
    hunks: &[UnblamedHunk],
    file_path: &BStr,
    out: &mut Vec<BlameEntry>,
    links: &mut Vec<TraceLink<'a>>,
    check: &mut Check<'_>,
) -> Result<u32> {
    let mut count = 0;
    for hunk in hunks {
        let source = &hunk.suspects[0].1;
        let mut final_start = hunk.range_in_blamed_file.start;
        let mut base_start = source.start;
        let first = seed.origins.partition_point(|row| row.final_range.end <= base_start);
        for row in &seed.origins[first..] {
            poll(check, Stage::Attribution, count as usize)?;
            if base_start == source.end {
                break;
            }
            let end = source.end.min(row.final_range.end);
            let len = NonZeroU32::new(end - base_start).expect("validated nonempty intersection");
            let path = if hunk.source_file_name.is_some()
                || !gix_diff::blob::control::try_cmp_bytes(&row.source_file_name, file_path, check)
                    .map_err(|e| e.raise())?
                    .is_eq()
            {
                Some(try_copy_bytes(&row.source_file_name, check)?.into())
            } else {
                None
            };
            gix_diff::blob::control::try_push(
                out,
                BlameEntry {
                    start_in_blamed_file: final_start,
                    start_in_source_file: row.source_range.start + (base_start - row.final_range.start),
                    len,
                    commit_id: row.commit_id,
                    source_file_name: path,
                },
                check,
            )
            .map_err(|e| e.raise())?;
            if let Some(previous) = &row.previous {
                gix_diff::blob::control::try_push(
                    links,
                    TraceLink {
                        final_start,
                        previous: TracePrevious::Seed(previous),
                    },
                    check,
                )
                .map_err(|e| e.raise())?;
            }
            final_start += len.get();
            count += len.get();
            base_start = end;
        }
    }
    Ok(count)
}

use super::bounded::{PreparedOwner, VecOwner};
use super::{Change, UnblamedHunk, prepared::PreparedInput};
#[cfg(test)]
use super::{process_changes, process_changes_indexed};
use crate::{
    BlameEntry, Options, Outcome, PreviousRevision, Statistics,
    types::{BlamePathEntry, Start},
};

/// Commit metadata retained in the revision graph by [`file()`].
#[derive(Default)]
pub struct CommitMetadata {
    root_tree_id: Option<ObjectId>,
    commit_time: Option<gix_date::SecondsSinceUnixEpoch>,
    parents: Option<SmallVec<[ObjectId; 1]>>,
}

/// Produce a list of consecutive [`BlameEntry`] instances to indicate in which commits the ranges of the file
/// at `suspect:<file_path>` originated in.
///
/// ## Parameters
///
/// * `odb`
///    - Access to database objects, also for used for diffing.
///    - Should have an object cache for good diff performance.
/// * `start`
///    - Where to start the blame. Can be either a commit or contents of a worktree file that contains
///      untracked changes.
/// * `graph`
///    - Looks up commits, using its optional on-disk commit-graph when available. Reuse it across calls
///      to retain decoded commit metadata. It must describe the same history as `odb`.
/// * `resource_cache`
///    - Used for diffing trees.
/// * `file_path`
///    - A *slash-separated* worktree-relative path to the file to blame.
/// * `options`
///    - An instance of [`Options`].
///
/// ## Errors
///
/// Comparisons between historical blobs require both diff resources to exist and be text. If the
/// configured pipeline produces missing or binary resources, blame returns an error instead of
/// treating them as empty. Text-converted resources are also rejected because blame ranges and
/// returned content use the original blobs, whose line numbers may differ from converted text.
///
/// ## The algorithm
///
/// *For brevity, `HEAD` denotes the starting point of the blame operation. It could be any commit, or even commits that
/// represent the worktree state.
///
/// We begin with one or more *Unblamed Hunks* and a single suspect, usually the `HEAD` commit as the commit containing the
/// *Blamed File*, so that it contains the entire file, with the first commit being a candidate for the entire *Blamed File*.
/// We traverse the commit graph starting at the first suspect, and see if there have been changes to `file_path`.
/// If so, we have found a *Source File* and a *Suspect* commit, and have hunks that represent these changes.
/// Now the *Unblamed Hunk* is split at the boundaries of each matching change, creating a new *Unblamed Hunk* on each side,
/// along with a [`BlameEntry`] to represent the match.
/// This is repeated until there are no non-empty *Unblamed Hunk*s left.
///
/// At a high level, what we want to do is the following:
///
/// - get the commit
/// - walk through its parents
///   - for each parent, do a diff and mark lines that don’t have a suspect yet (this is the term
///     used in `libgit2`), but that have been changed in this commit
///
/// The algorithm in `libgit2` works by going through parents and keeping a linked list of blame
/// suspects. It can be visualized as follows:
///
/// <---------------------------------------->
/// <---------------><----------------------->
/// <---><----------><----------------------->
/// <---><----------><-------><-----><------->
/// <---><---><-----><-------><-----><------->
/// <---><---><-----><-------><-----><-><-><->
pub fn file(
    odb: impl gix_object::Find + gix_object::FindHeader,
    start: Start,
    graph: &mut Graph<'_, '_, CommitMetadata>,
    resource_cache: &mut gix_diff::blob::Platform,
    file_path: &BStr,
    options: Options,
) -> Result<Outcome> {
    file_cached(
        &odb,
        start,
        graph,
        resource_cache,
        file_path,
        options,
        crate::Tuning::default(),
    )
}

/// Like [`file`], with immutable request-local optimization choices and a request-local graph.
pub fn file_with_tuning(
    odb: impl gix_object::Find + gix_object::FindHeader,
    start: Start,
    cache: Option<gix_commitgraph::Graph>,
    resource_cache: &mut gix_diff::blob::Platform,
    file_path: &BStr,
    options: Options,
    tuning: crate::Tuning,
) -> Result<Outcome> {
    let mut graph = Graph::new(&odb, cache.as_ref());
    file_cached(&odb, start, &mut graph, resource_cache, file_path, options, tuning)
}

fn file_cached(
    odb: &(impl gix_object::Find + gix_object::FindHeader),
    start: Start,
    graph: &mut Graph<'_, '_, CommitMetadata>,
    resource_cache: &mut gix_diff::blob::Platform,
    file_path: &BStr,
    options: Options,
    tuning: crate::Tuning,
) -> Result<Outcome> {
    file_impl(
        odb,
        start,
        &mut History::Cached(graph),
        resource_cache,
        file_path,
        options,
        tuning,
        &mut |_| Ok(()),
        &mut crate::memo::State::new(None, tuning),
        &mut None,
        None,
    )
}

/// Blame with a borrowed request-local fallible work check. Adapters can check
/// both an atomic cancellation flag and an absolute monotonic deadline. Errors
/// discard the entire outcome. Providers and configured conversion pipelines
/// must also be bounded: this callback cannot interrupt arbitrary provider code.
#[expect(clippy::too_many_arguments)]
pub fn file_with_control(
    odb: impl gix_object::Find + gix_object::FindHeader,
    start: Start,
    cache: Option<gix_commitgraph::Graph>,
    resource_cache: &mut gix_diff::blob::Platform,
    file_path: &BStr,
    options: Options,
    tuning: crate::Tuning,
    check: &mut Check<'_>,
) -> Result<Outcome> {
    let mut stopped = false;
    let (outcome, _) = file_controlled(
        odb,
        start,
        cache,
        resource_cache,
        file_path,
        options,
        tuning,
        &mut latch_stop(check, &mut stopped),
        None,
        &mut None,
        None,
    )?;
    // Unlike the admitted path, there is no final output census after cleanup.
    if stopped {
        return Err(gix_diff::blob::control::Cancelled.raise());
    }
    Ok(outcome)
}

#[expect(clippy::too_many_arguments)]
fn file_controlled(
    odb: impl gix_object::Find + gix_object::FindHeader,
    start: Start,
    cache: Option<gix_commitgraph::Graph>,
    resource_cache: &mut gix_diff::blob::Platform,
    file_path: &BStr,
    options: Options,
    tuning: crate::Tuning,
    check: &mut Check<'_>,
    memo: Option<crate::memo::MappingRequest<'_>>,
    raw_blobs: &mut Option<&mut gix_diff::blob::raw::Lookup<'_>>,
    completion: Option<&mut Completion<'_>>,
) -> Result<(Outcome, crate::memo::MappingStatistics)> {
    resource_cache.validate_controlled_raw()?;
    if let Start::Contents { contents, .. } = &start
        && contents.len() > super::bounded::OBJECT_LIMIT
    {
        return Err(message("controlled blame contents exceed 128 MiB limit").into());
    }
    if file_path.len() > super::bounded::METADATA_LIMIT {
        return Err(message("controlled blame path exceeds 64 KiB metadata limit").into());
    }
    let resource_owner = super::bounded::UnwindResources(resource_cache);
    // A borrowed platform can have been populated by another request/provider.
    // Its OID-only byte keys are not source membership or admission authority.
    let mut stopped = false;
    resource_owner.0.clear_controlled_raw(&mut |event| {
        let result = check(event);
        stopped |= result.is_err();
        result
    });
    if stopped {
        return Err(gix_diff::blob::control::Cancelled.raise());
    }
    let shared = std::cell::RefCell::new(check);
    let objects = super::bounded::Objects {
        inner: odb,
        check: &shared,
    };
    let mut memo = crate::memo::State::new(memo, tuning);
    let result = file_impl(
        objects,
        start,
        &mut History::Controlled(cache.as_ref()),
        &mut *resource_owner.0,
        file_path,
        options,
        tuning,
        &mut |event| (**shared.borrow_mut())(event),
        &mut memo,
        raw_blobs,
        completion,
    );
    resource_owner
        .0
        .clear_controlled_raw(&mut |event| (**shared.borrow_mut())(event));
    let statistics = memo.statistics;
    // The wire slot is scratch, not an output owner. Drop it before any later
    // provenance/final-output census can refund its charge.
    drop(memo);
    result.map(|outcome| (outcome, statistics))
}

#[expect(clippy::too_many_arguments)]
fn file_impl<'seed>(
    odb: impl gix_object::Find + gix_object::FindHeader,
    start: Start,
    history: &mut History<'_, '_, '_>,
    resource_cache: &mut gix_diff::blob::Platform,
    file_path: &BStr,
    options: Options,
    tuning: crate::Tuning,
    check: &mut Check<'_>,
    memo: &mut crate::memo::State<'_>,
    raw_blobs: &mut Option<&mut gix_diff::blob::raw::Lookup<'_>>,
    mut completion: Option<&mut Completion<'seed>>,
) -> Result<Outcome> {
    let shared = std::cell::RefCell::new(check);
    let mut forwarding = |event| (**shared.borrow_mut())(event);
    let check: &mut Check<'_> = &mut forwarding;
    poll(check, Stage::Preprocess, 0)?;
    let raw = matches!(history, History::Controlled(_));
    let _span = if raw {
        None
    } else {
        Some(gix_trace::coarse!("gix_blame::file()", ?file_path, ?start))
    };

    let mut stats = Statistics::default();
    let (mut buf, mut buf2, mut buf3) = (Vec::new(), Vec::new(), Vec::new());

    let InitialState {
        blamed_file_blob,
        hunks_to_blame,
        out,
        first_suspect,
        snapshot,
    } = initial_state(
        &odb, start, history, file_path, &options, &mut buf, &mut buf2, &mut stats, check,
    )?;
    let mut hunks_to_blame = VecOwner::new(hunks_to_blame, &shared);
    let mut out = VecOwner::new(out, &shared);
    let mut links: VecOwner<'_, '_, '_, TraceLink<'seed>> = VecOwner::new(Vec::new(), &shared);
    let mut linear_suffix = true;
    let mut projectable = true;
    if let Some(completion) = completion.as_mut() {
        let (commit, blob, lines) = snapshot.expect("completed attribution requires a commit");
        completion.identity = Some(CompletedIdentity {
            version: COMPLETED_VERSION,
            scope: completion.scope,
            commit,
            blob,
            lines,
            tuning,
            projectable: true,
        });
    }

    if hunks_to_blame.is_empty() {
        gix_diff::blob::control::try_sort_by(
            &mut out,
            |a, b, _| Ok(a.start_in_blamed_file.cmp(&b.start_in_blamed_file)),
            check,
        )
        .map_err(|e| e.raise())?;
        return Ok(Outcome {
            entries: try_coalesce_blame_entries(out.take(), file_path, check)?,
            blob: blamed_file_blob,
            statistics: stats,
            blame_path: None,
            previous_revisions: BTreeMap::new(),
        });
    }

    let mut queue = super::bounded::Queue::default();

    if let Some(first_suspect) = first_suspect {
        queue.insert(history.time(&odb, &first_suspect, &mut buf)?, first_suspect, check)?;
    }

    let mut diff_state = gix_diff::tree::State::default();
    let mut previous_revisions = BTreeMap::new();
    // Concurrent/deferred origins can visit different paths in the same commit.
    // A first-parent blob is reusable only for the complete origin identity.
    let mut previous_entry: Option<(ObjectId, (ObjectId, EntryMode), BString)> = None;
    let mut blame_path = VecOwner::new(Vec::<BlamePathEntry>::new(), &shared);

    // Object IDs identify raw immutable bytes, not a path-dependent worktree or
    // text-conversion result. Only the raw object pipeline can reuse by ID.
    let prepared = (tuning.reuse_line_tokens
        && resource_cache.filter_mode == gix_diff::blob::pipeline::Mode::ToGit
        && resource_cache.filter.roots.old_root.is_none()
        && resource_cache.filter.roots.new_root.is_none())
    .then(|| {
        let prepared = PreparedInput::default();
        let prepared = if tuning.retain_current_input_tokens {
            prepared.with_current_input_credit()
        } else {
            prepared
        };
        if tuning.reuse_unchanged_runs {
            prepared.with_unchanged_runs()
        } else {
            prepared
        }
    });
    let mut prepared = PreparedOwner {
        data: prepared,
        shared: &shared,
    };
    let bounded_resource_cache = prepared.is_some() || tuning.bounded_resource_cache;
    let index_changes = tuning.index_changes;
    let mut pinned_entries = completion.as_ref().map(|_| 0);
    let mut pinned_links = completion.as_ref().map(|_| 0);
    // Seeds, segment boundaries and cutoffs can consume a frontier before we
    // examine its parents. Keep their owner IDs materialized throughout.
    let can_forward = raw
        && options.since.is_none()
        && completion
            .as_ref()
            .is_none_or(|c| c.seed.is_none() && c.segment.is_none());
    let mut forwarded = None;
    'outer: while let Some((queued_time, suspect)) = queue.pop() {
        let mut inline = can_forward;
        if raw {
            // No prior iteration's temporary owner is alive here. Enumerate the
            // complete persistent root set; never infer ownership from progress.
            diff_state.release_traversal_queue();
            poll(check, Stage::RetainBegin, 0)?;
            for buffer in [
                &buf,
                &buf2,
                &buf3,
                &blamed_file_blob,
                &diff_state.buf1,
                &diff_state.buf2,
            ] {
                gix_diff::blob::control::retain_vec(buffer, check).map_err(|e| e.raise())?;
            }
            queue.retain_backing(check)?;
            memo.retain(check).map_err(|e| e.raise())?;
            if let Some((_, _, path)) = &previous_entry {
                poll(
                    check,
                    Stage::Retain {
                        address: path.as_ptr() as usize,
                    },
                    0,
                )?;
            }
            resource_cache
                .retain_controlled_backings(check)
                .map_err(|e| e.raise())?;
            if let Some(input) = prepared.as_ref() {
                input.retain_backings(check).map_err(|e| e.raise())?;
            }
            gix_diff::blob::control::retain_vec(&hunks_to_blame, check).map_err(|e| e.raise())?;
            if forwarded.is_none() {
                for chunk in hunks_to_blame.chunks(32) {
                    for hunk in chunk {
                        if hunk.suspects.spilled() {
                            inline = false;
                            poll(
                                check,
                                Stage::Retain {
                                    address: hunk.suspects.as_ptr() as usize,
                                },
                                0,
                            )?;
                        }
                        if let Some(path) = &hunk.source_file_name {
                            inline = false;
                            poll(
                                check,
                                Stage::Retain {
                                    address: path.as_ptr() as usize,
                                },
                                0,
                            )?;
                        }
                    }
                    poll(check, Stage::Attribution, chunk.len())?;
                }
            }
            retain_entries(&out, pinned_entries.as_mut(), check)?;
            retain_trace_links(&links, pinned_links.as_mut(), check)?;
            gix_diff::blob::control::retain_vec(&blame_path, check).map_err(|e| e.raise())?;
            for path in blame_path.iter() {
                poll(
                    check,
                    Stage::Retain {
                        address: path.source_file_path.as_ptr() as usize,
                    },
                    0,
                )?;
                if let Some(previous) = &path.previous_source_file_path {
                    poll(
                        check,
                        Stage::Retain {
                            address: previous.as_ptr() as usize,
                        },
                        0,
                    )?;
                }
            }
            poll(check, Stage::RetainEnd, 0)?;
        } else if prepared.is_some() {
            // A final merge may leave the caller's platform holding many parent
            // blobs. Even on the last iteration keep only the current resources.
            resource_cache.retain_current_resources();
        } else if bounded_resource_cache {
            resource_cache.clear_resource_cache_keep_allocation();
        }
        // A final modification may already have queued its parent. There is
        // no further commit work to charge once all ranges are attributed.
        if hunks_to_blame.is_empty() {
            break;
        }
        if raw {
            poll(check, Stage::Commit, stats.commits_traversed)?;
        }
        poll(check, Stage::Graph, stats.commits_traversed)?;
        stats.commits_traversed += 1;
        let (first_hunk_for_suspect, all_current) = if let Some(owner) = forwarded {
            // Exact same-path transfers preserve the whole proven inline
            // frontier. Stale queue entries cannot own any of these ranges.
            if owner != suspect {
                continue 'outer;
            }
            (&hunks_to_blame[0], true)
        } else {
            let mut first = None;
            for hunk in hunks_to_blame.iter() {
                poll(check, Stage::Attribution, 1)?;
                if hunk.has_suspect(&suspect) {
                    first = Some(hunk);
                    break;
                }
            }
            let Some(first) = first else {
                continue 'outer;
            };
            let all = all_hunks_for_origin(
                &hunks_to_blame,
                suspect,
                file_path.as_ref(),
                first.source_file_name.as_ref().map(|path| path.as_slice()),
                check,
            )?;
            (first, all)
        };
        let current_file_path: BString = try_copy_bytes(
            first_hunk_for_suspect
                .source_file_name
                .as_ref()
                .map_or(file_path.as_ref(), |p| p.as_slice()),
            check,
        )?
        .into();

        if let Some(stop) = completion.as_mut().and_then(|c| c.segment.as_mut()) {
            if !all_current || first_hunk_for_suspect.source_file_name.is_some() {
                return Err(segments::declined());
            }
            if suspect == stop.endpoint.commit {
                let entry = find_path_entry_and_mode_in_commit(
                    &odb, &suspect, file_path, history, &mut buf, &mut buf2, &mut stats, check,
                )?;
                if !entry.is_some_and(|(id, mode)| id == stop.endpoint.blob && mode.is_blob()) {
                    return Err(segments::declined());
                }
                let lines = raw_line_count(odb.find_blob(&stop.endpoint.blob, &mut buf)?.data, check)?;
                if !seed_ranges_valid(&hunks_to_blame, lines, check)? {
                    return Err(segments::declined());
                }
                stop.reached = true;
                stop.lines = lines;
                // Internal placeholder only. The segment API never exposes this
                // as a native origin or lets it enter a completed outcome.
                try_unblamed_to_out_is_done(&mut hunks_to_blame, &mut out, suspect, check)?;
                break 'outer;
            }
        }

        // A single-parent suffix cannot have observed any side ancestry (even
        // the commit times of other merge parents). Require a unique origin for
        // the *entire* live frontier, not merely for the selected hunk.
        if linear_suffix
            && all_current
            && let Some(completion) = completion.as_mut()
            && let Some(seed) = completion.seed
            && seed.identity.commit == suspect
            && seed.identity.version == COMPLETED_VERSION
            && seed.identity.scope == completion.scope
            && seed.identity.tuning == tuning
            && (seed.identity.projectable || first_suspect == Some(suspect))
            && gix_diff::blob::control::try_cmp_bytes(seed.path, &current_file_path, check)
                .map_err(|e| e.raise())?
                .is_eq()
            && seed_rows_valid(seed, check)?
        {
            let base_blob = if first_suspect == Some(suspect) {
                snapshot.map(|(_, blob, _)| blob)
            } else {
                find_path_entry_in_commit(
                    &odb,
                    &suspect,
                    current_file_path.as_ref(),
                    history,
                    &mut buf,
                    &mut buf2,
                    &mut stats,
                    check,
                )?
            };
            if base_blob == Some(seed.identity.blob) {
                let lines = if first_suspect == Some(suspect) {
                    snapshot.expect("commit snapshot").2
                } else {
                    raw_line_count(odb.find_blob(&seed.identity.blob, &mut buf)?.data, check)?
                };
                if lines == seed.identity.lines && seed_ranges_valid(&hunks_to_blame, lines, check)? {
                    let lines = graft_completed(seed, &hunks_to_blame, file_path, &mut out, &mut links, check)?;
                    completion.usage = CompletedUse::Hit { lines };
                    projectable = seed.identity.projectable;
                    gix_diff::blob::control::clear_with(&mut *hunks_to_blame, check);
                    break 'outer;
                }
            }
        }

        let mut deferred = VecOwner::new(Vec::new(), &shared);
        let mut another_origin = false;
        if !all_current {
            let mut selected = VecOwner::new(Vec::new(), &shared);
            for hunk in hunks_to_blame.take_iter() {
                let same = hunk.has_suspect(&suspect)
                    && gix_diff::blob::control::try_cmp_bytes(
                        hunk.source_file_name
                            .as_ref()
                            .map_or(file_path.as_ref(), |p| p.as_slice()),
                        &current_file_path,
                        check,
                    )
                    .map_err(|e| e.raise())?
                    .is_eq();
                if same {
                    gix_diff::blob::control::try_push(&mut selected, hunk, check).map_err(|e| e.raise())?;
                } else {
                    another_origin |= hunk.has_suspect(&suspect);
                    gix_diff::blob::control::try_push(&mut deferred, hunk, check).map_err(|e| e.raise())?;
                }
            }
            *hunks_to_blame = selected.take();
        }
        'origin: {
            // Only the reusable graph tolerates an unreadable parent's timestamp when queuing it.
            // Demand a valid time once its hunks actually reach the front of the queue.
            let commit_time = if raw {
                queued_time
            } else {
                history.time(&odb, &suspect, &mut buf)?
            };
            if another_origin {
                queue.insert(commit_time, suspect, check)?;
            }

            if let Some(since) = options.since
                && commit_time < since.seconds
            {
                try_unblamed_to_out_is_done(&mut hunks_to_blame, &mut out, suspect, check)?;
                break 'origin;
            }

            let mut entry = match previous_entry.take() {
                Some((id, entry, path))
                    if id == suspect
                        && gix_diff::blob::control::try_cmp_bytes(&path, &current_file_path, check)
                            .map_err(|e| e.raise())?
                            .is_eq() =>
                {
                    Some(entry)
                }
                _ => None,
            };
            let parent_ids = history.parents(&odb, &suspect, &mut buf, &mut buf2, check)?;
            let bounded_segment = completion.as_ref().is_some_and(|c| c.segment.is_some());
            if bounded_segment && parent_ids.len() != 1 {
                return Err(segments::declined());
            }
            linear_suffix &= parent_ids.len() <= 1;

            if parent_ids.is_empty() {
                materialize_transfer(&mut forwarded, &mut hunks_to_blame, check)?;
                if try_unblamed_to_out_is_done(&mut hunks_to_blame, &mut out, suspect, check)?
                    && deferred.is_empty()
                    && options.debug_track_path
                {
                    let blame_path_entry = BlamePathEntry {
                        source_file_path: try_copy_bytes(&current_file_path, check)?.into(),
                        previous_source_file_path: None,
                        commit_id: suspect,
                        blob_id: entry.map_or_else(|| suspect.kind().null(), |(id, _)| id),
                        previous_blob_id: suspect.kind().null(),
                        parent_index: 0,
                    };
                    gix_diff::blob::control::try_push(&mut blame_path, blame_path_entry, check)
                        .map_err(|e| e.raise())?;
                }
                break 'origin;
            }

            if entry.is_none() {
                entry = find_path_entry_and_mode_in_commit(
                    &odb,
                    &suspect,
                    current_file_path.as_ref(),
                    history,
                    &mut buf,
                    &mut buf2,
                    &mut stats,
                    check,
                )?;
            }

            let Some((entry_id, current_mode)) = entry else {
                break 'origin;
            };

            // This block asserts that, for every `UnblamedHunk`, all lines in the *Blamed File* are
            // identical to the corresponding lines in the *Source File*.
            #[cfg(debug_assertions)]
            {
                let source_blob = odb.find_blob(&entry_id, &mut buf)?.data;
                let owned = super::bounded::ByteOwner {
                    data: gix_diff::blob::byte_input::ByteInput::try_new(source_blob, &blamed_file_blob, check)
                        .map_err(|err| err.raise())?,
                    shared: &shared,
                };
                let input = owned.data.as_input();

                let stored = forwarded.map_or(suspect, |_| hunks_to_blame[0].suspects[0].0);
                for hunk in hunks_to_blame.iter() {
                    if let Some(range_in_suspect) = hunk.get_range(&stored) {
                        let range_in_blamed_file = hunk.range_in_blamed_file.clone();

                        let source = &input.before[range_in_suspect.start as usize..range_in_suspect.end as usize];
                        let blamed =
                            &input.after[range_in_blamed_file.start as usize..range_in_blamed_file.end as usize];
                        assert_eq!(source.len(), blamed.len());
                        for (n, (source, blamed)) in source.chunks(1024).zip(blamed.chunks(1024)).enumerate() {
                            assert_eq!(source, blamed);
                            poll(check, Stage::Equal, n * 1024 + source.len())?;
                        }
                    }
                }
            }

            if bounded_segment && !current_mode.is_blob() {
                return Err(segments::declined());
            }
            for (pid, (parent_id, parent_commit_time)) in parent_ids.iter().enumerate() {
                poll(check, Stage::Graph, pid)?;
                let parent_entry = find_path_entry_and_mode_in_commit(
                    &odb,
                    parent_id,
                    current_file_path.as_ref(),
                    history,
                    &mut buf,
                    &mut buf2,
                    &mut stats,
                    check,
                )?;
                if bounded_segment && !parent_entry.is_some_and(|(_, mode)| mode.is_blob()) {
                    return Err(segments::declined());
                }
                if let Some((parent_entry_id, parent_mode)) = parent_entry {
                    if entry_id == parent_entry_id && same_file_type(parent_mode, current_mode) {
                        previous_entry = Some((*parent_id, (parent_entry_id, parent_mode), current_file_path));
                        if inline && all_current {
                            forwarded = Some(*parent_id);
                        } else {
                            try_pass_blame_from_to(suspect, *parent_id, &mut hunks_to_blame, check)?;
                        }
                        queue.insert(*parent_commit_time, *parent_id, check)?;
                        break 'origin;
                    }
                    if pid == 0 {
                        previous_entry = Some((
                            *parent_id,
                            (parent_entry_id, parent_mode),
                            try_copy_bytes(&current_file_path, check)?.into(),
                        ));
                    }
                }
            }

            // A whole-file commit starts with one ordered range. Exact
            // transfers (even at merges) and single-parent projections preserve
            // order. Never assume monotonicity after competing parents.
            let linear = inline
                && all_current
                && projectable
                && parent_ids.len() == 1
                && snapshot.is_some()
                && matches!(options.ranges, crate::BlameRanges::WholeFile)
                && index_changes
                && !options.debug_track_path
                && previous_entry
                    .as_ref()
                    .is_some_and(|(_, (_, mode), _)| same_file_type(*mode, current_mode));
            if !linear {
                materialize_transfer(&mut forwarded, &mut hunks_to_blame, check)?;
            }
            let more_than_one_parent = parent_ids.len() > 1;
            let mut modifications = VecOwner::new(Vec::new(), &shared);
            for (index, (parent_id, parent_commit_time)) in parent_ids.iter().enumerate() {
                poll(check, Stage::Graph, index)?;
                // The exact-parent pass resolved both ends of this path. A
                // same-type modification already wins before rename detection.
                // Keep discovery for additions, type changes and other parents.
                let changes_for_file_path = if raw
                    && !more_than_one_parent
                    && let Some((_, (previous_id, mode), _)) = &previous_entry
                    && same_file_type(*mode, current_mode)
                {
                    Some(TreeDiffChange::Modification {
                        previous_id: *previous_id,
                        id: entry_id,
                    })
                } else {
                    tree_diff_at_file_path(
                        &odb,
                        current_file_path.as_ref(),
                        suspect,
                        *parent_id,
                        history,
                        &mut stats,
                        &mut diff_state,
                        resource_cache,
                        &mut buf,
                        &mut buf2,
                        &mut buf3,
                        options.rewrites,
                        check,
                    )?
                };
                if let Some(TreeDiffChange::Rewrite {
                    source_location,
                    source_id,
                    ..
                }) = &changes_for_file_path
                    && raw
                    && *source_id == entry_id
                {
                    for hunk in hunks_to_blame.iter_mut() {
                        hunk.pass_blame(suspect, *parent_id);
                        hunk.source_file_name = Some(try_copy_bytes(source_location, check)?.into());
                    }
                    queue.insert(*parent_commit_time, *parent_id, check)?;
                    break 'origin;
                }
                gix_diff::blob::control::try_push(&mut modifications, changes_for_file_path, check)
                    .map_err(|e| e.raise())?;
            }
            // Exact transfers above choose a single parent independently of
            // the requested coordinates. General merge processing below may
            // create competing suspects or make traversal order significant.
            projectable &= !more_than_one_parent;
            let mut previous_revision = None;
            let previous = if completion.is_some() {
                previous_from_changes(&modifications, &parent_ids, current_file_path.as_ref(), check)?
            } else {
                Ok(None)
            };
            for (index, ((parent_id, parent_commit_time), changes_for_file_path)) in
                parent_ids.iter().zip(modifications.take_iter()).enumerate()
            {
                poll(check, Stage::Graph, index)?;
                queue.insert(*parent_commit_time, *parent_id, check)?;
                let Some(modification) = changes_for_file_path else {
                    if more_than_one_parent {
                        // None of the changes affected the file we’re currently blaming.
                        // Copy blame to parent.
                        for unblamed_hunk in hunks_to_blame.iter_mut() {
                            super::admit_hunk(unblamed_hunk, check).map_err(|e| e.raise())?;
                            if unblamed_hunk.suspects.len() >= 128 {
                                return Err(gix_diff::blob::control::Cancelled.raise());
                            }
                            if unblamed_hunk.suspects.len() == unblamed_hunk.suspects.capacity() {
                                gix_diff::blob::control::admit_bytes(
                                    (unblamed_hunk.suspects.len() + 1)
                                        * std::mem::size_of::<(ObjectId, std::ops::Range<u32>)>(),
                                    check,
                                )
                                .map_err(|e| e.raise())?;
                                unblamed_hunk
                                    .suspects
                                    .try_reserve_exact(1)
                                    .map_err(|_| message("suspect allocation failed").raise())?;
                                super::bounded::allocated_smallvec(0, &unblamed_hunk.suspects, check)
                                    .map_err(|e| e.raise())?;
                            }
                            unblamed_hunk.clone_blame(suspect, *parent_id);
                            poll(check, Stage::Attribution, index)?;
                        }
                    } else {
                        try_pass_blame_from_to(suspect, *parent_id, &mut hunks_to_blame, check)?;
                    }
                    continue;
                };

                match modification {
                    TreeDiffChange::Addition { id } => {
                        if more_than_one_parent {
                            // Do nothing under the assumption that this always (or almost always)
                            // implies that the file comes from a different parent, compared to which
                            // it was modified, not added.
                        } else if try_unblamed_to_out_is_done(&mut hunks_to_blame, &mut out, suspect, check)? {
                            if options.debug_track_path {
                                let blame_path_entry = BlamePathEntry {
                                    source_file_path: try_copy_bytes(&current_file_path, check)?.into(),
                                    previous_source_file_path: None,
                                    commit_id: suspect,
                                    blob_id: id,
                                    previous_blob_id: suspect.kind().null(),
                                    parent_index: index,
                                };
                                gix_diff::blob::control::try_push(&mut blame_path, blame_path_entry, check)
                                    .map_err(|e| e.raise())?;
                            }

                            break 'origin;
                        }
                    }
                    TreeDiffChange::Deletion => {
                        unreachable!("We already found file_path in suspect^{{tree}}, so it can't be deleted")
                    }
                    TreeDiffChange::Modification { previous_id, id } => {
                        previous_revision.get_or_insert((*parent_id, None));
                        let changes = blob_changes(
                            &odb,
                            resource_cache,
                            id,
                            previous_id,
                            current_file_path.as_ref(),
                            current_file_path.as_ref(),
                            options.diff_algorithm,
                            &mut stats,
                            &mut prepared,
                            check,
                            raw,
                            memo,
                            raw_blobs,
                        )?;
                        if linear {
                            let mut pending = VecOwner::new(Vec::new(), &shared);
                            project_linear(
                                &hunks_to_blame,
                                &changes,
                                *parent_id,
                                &mut pending,
                                |destination, source, check| {
                                    let entry = BlameEntry::new(destination, source, suspect, None);
                                    finalize_entry(entry, &previous, &mut out, &mut links, check)
                                },
                                check,
                            )?;
                            // This retirement is still part of the live walk, not
                            // Drop cleanup: a one-shot cancellation must propagate.
                            while !hunks_to_blame.is_empty() {
                                let left = hunks_to_blame.len().saturating_sub(32);
                                hunks_to_blame.truncate(left);
                                poll(check, Stage::Cleanup, left)?;
                            }
                            *hunks_to_blame = pending.take();
                            forwarded = Some(*parent_id);
                            break 'origin;
                        }
                        *hunks_to_blame = attribute_changes(
                            hunks_to_blame.take(),
                            changes,
                            suspect,
                            *parent_id,
                            None,
                            index_changes,
                            check,
                        )?;
                        if options.debug_track_path && has_parent(&hunks_to_blame, parent_id, check)? {
                            let blame_path_entry = BlamePathEntry {
                                source_file_path: try_copy_bytes(&current_file_path, check)?.into(),
                                previous_source_file_path: Some(try_copy_bytes(&current_file_path, check)?.into()),
                                commit_id: suspect,
                                blob_id: id,
                                previous_blob_id: previous_id,
                                parent_index: index,
                            };
                            gix_diff::blob::control::try_push(&mut blame_path, blame_path_entry, check)
                                .map_err(|e| e.raise())?;
                        }
                    }
                    TreeDiffChange::Rewrite {
                        source_location,
                        source_id,
                        id,
                    } => {
                        let changes = blob_changes(
                            &odb,
                            resource_cache,
                            id,
                            source_id,
                            current_file_path.as_ref(),
                            source_location.as_ref(),
                            options.diff_algorithm,
                            &mut stats,
                            &mut prepared,
                            check,
                            raw,
                            memo,
                            raw_blobs,
                        )?;
                        *hunks_to_blame = attribute_changes(
                            hunks_to_blame.take(),
                            changes,
                            suspect,
                            *parent_id,
                            Some(source_location.as_ref()),
                            index_changes,
                            check,
                        )?;

                        if options.debug_track_path && has_parent(&hunks_to_blame, parent_id, check)? {
                            let blame_path_entry = BlamePathEntry {
                                source_file_path: try_copy_bytes(&current_file_path, check)?.into(),
                                previous_source_file_path: Some(try_copy_bytes(&source_location, check)?.into()),
                                commit_id: suspect,
                                blob_id: id,
                                previous_blob_id: source_id,
                                parent_index: index,
                            };
                            gix_diff::blob::control::try_push(&mut blame_path, blame_path_entry, check)
                                .map_err(|e| e.raise())?;
                        }
                        previous_revision.get_or_insert((*parent_id, Some(source_location)));
                    }
                }
            }

            let out_start = out.len();
            let mut pending = VecOwner::new(Vec::new(), &shared);
            for mut unblamed_hunk in hunks_to_blame.take_iter() {
                poll(check, Stage::Attribution, pending.len())?;
                super::admit_hunk(&unblamed_hunk, check).map_err(|e| e.raise())?;
                if unblamed_hunk.suspects.len() == 1
                    && let Some(entry) =
                        BlameEntry::try_from_unblamed_hunk(&unblamed_hunk, suspect, check).map_err(|e| e.raise())?
                {
                    // At this point, we have copied blame for every hunk to a parent. Hunks
                    // that have only `suspect` left in `suspects` have not passed blame to any
                    // parent, and so they can be converted to a `BlameEntry` and moved to
                    // `out`.
                    finalize_entry(entry, &previous, &mut out, &mut links, check)?;
                    continue;
                }
                unblamed_hunk.remove_blame(suspect);
                gix_diff::blob::control::try_push(&mut pending, unblamed_hunk, check).map_err(|e| e.raise())?;
            }
            // The reusable API owns a revision index. Controlled jobs keep provenance in their
            // admitted trace instead, without retaining an uncharged map across commit censuses.
            if !raw
                && out.len() > out_start
                && let Some((commit_id, path)) = previous_revision
            {
                previous_revisions.insert(
                    (suspect, out[out_start].source_file_name.clone()),
                    PreviousRevision {
                        commit_id,
                        path: path.unwrap_or(current_file_path),
                    },
                );
            }
            *hunks_to_blame = pending.take();
        }
        gix_diff::blob::control::try_reserve(&mut hunks_to_blame, deferred.len(), check).map_err(|e| e.raise())?;
        for hunk in deferred.take_iter() {
            hunks_to_blame.push(hunk);
        }
    }

    debug_assert_eq!(
        *hunks_to_blame,
        vec![],
        "only if there is no portion of the file left we have completed the blame"
    );

    // I don’t know yet whether it would make sense to use a data structure instead that preserves
    // order on insertion.
    gix_diff::blob::control::try_sort_by(
        &mut out,
        |a, b, _| Ok(a.start_in_blamed_file.cmp(&b.start_in_blamed_file)),
        check,
    )
    .map_err(|e| e.raise())?;
    *out = try_coalesce_blame_entries(out.take(), file_path, check)?;
    if let Some(completion) = completion {
        let identity = completion.identity.as_mut().expect("commit snapshot");
        verify_complete_entries(&out, identity.lines, check)?;
        identity.projectable = projectable;
        completion.links = links.take();
    }
    Ok(Outcome {
        entries: out.take(),
        blob: blamed_file_blob,
        statistics: stats,
        blame_path: options.debug_track_path.then(|| blame_path.take()),
        previous_revisions,
    })
}

fn finalize_entry(
    entry: BlameEntry,
    previous: &std::result::Result<Option<PreviousOrigin>, ()>,
    out: &mut Vec<BlameEntry>,
    links: &mut Vec<TraceLink<'_>>,
    check: &mut Check<'_>,
) -> Result {
    if let Some(previous) = previous
        .as_ref()
        .map_err(|_| message("a completed native origin still has an unchanged parent").raise())?
    {
        let previous = copy_previous(previous, check)?;
        gix_diff::blob::control::try_push(
            links,
            TraceLink {
                final_start: entry.start_in_blamed_file,
                previous: TracePrevious::Local(previous),
            },
            check,
        )
        .map_err(|e| e.raise())?;
    }
    gix_diff::blob::control::try_push(out, entry, check).map_err(|e| e.raise())
}

// Intersect two ordered partitions once. Only the live frontier has gaps;
// the diff covers the entire child (including any trimmed common tail).
// Emit final fragments directly, without first building multi-owner hunks.
fn project_linear(
    live: &[UnblamedHunk],
    changes: &[Change],
    parent: ObjectId,
    pending: &mut Vec<UnblamedHunk>,
    mut finish: impl FnMut(std::ops::Range<u32>, std::ops::Range<u32>, &mut Check<'_>) -> Result,
    check: &mut Check<'_>,
) -> Result {
    let mut next = 0;
    let mut parent_start = 0;
    for (index, change) in changes.iter().enumerate() {
        poll(check, Stage::Attribution, index)?;
        let (child, parent_len, unchanged) = match change {
            Change::Unchanged(range) => (range, range.end - range.start, true),
            Change::AddedOrReplaced(range, deleted) => (range, *deleted, false),
            Change::Deleted(_, deleted) => {
                parent_start += deleted;
                continue;
            }
        };
        while let Some(hunk) = live.get(next) {
            let source = &hunk.suspects[0].1;
            if source.start >= child.end {
                break;
            }
            let start = source.start.max(child.start);
            let end = source.end.min(child.end);
            let dest = hunk.range_in_blamed_file.start + (start - source.start);
            let destination = dest..dest + (end - start);
            if unchanged {
                let from = parent_start + (start - child.start);
                let mut retained = UnblamedHunk::new(destination, parent);
                retained.suspects[0].1 = from..from + (end - start);
                gix_diff::blob::control::try_push(pending, retained, check).map_err(|e| e.raise())?;
            } else {
                finish(destination, start..end, check)?;
            }
            if source.end > child.end {
                break;
            }
            next += 1;
            if next.is_multiple_of(32) {
                poll(check, Stage::Attribution, next)?;
            }
        }
        parent_start += parent_len;
        if next == live.len() {
            return Ok(());
        }
    }
    bail!("incomplete linear blame mapping")
}

fn has_parent(hunks: &[UnblamedHunk], parent: &ObjectId, check: &mut Check<'_>) -> Result<bool> {
    for hunk in hunks {
        poll(check, Stage::Attribution, 1)?;
        if hunk.has_suspect(parent) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A conservative proof for retaining the existing hunk Vec. Multiple suspects
/// always use the general partition, even if the current suspect is among them.
/// No timestamp, cached path, first-parent or traversal-shape inference is used.
fn all_hunks_for_origin(
    hunks: &[UnblamedHunk],
    suspect: ObjectId,
    default_path: &[u8],
    selected_path: Option<&[u8]>,
    check: &mut Check<'_>,
) -> Result<bool> {
    // One fixed-width ObjectId comparison per hunk. Weight each by its complete
    // representation and check within 4 KiB of fixed-ID work. Explicit paths
    // retain their independent variable-byte comparison checks.
    const ID_WEIGHT: usize = std::mem::size_of::<ObjectId>();
    const HUNKS_PER_POLL: usize = BYTE_CHUNK / ID_WEIGHT;
    poll(check, Stage::Attribution, 0)?;
    let mut processed = 0;
    for chunk in hunks.chunks(HUNKS_PER_POLL) {
        for hunk in chunk {
            processed += ID_WEIGHT;
            if hunk.suspects.len() != 1 || hunk.suspects[0].0 != suspect {
                poll(check, Stage::Attribution, processed)?;
                return Ok(false);
            }
            if hunk.source_file_name.is_none() && selected_path.is_none() {
                // Both refer to this call's exact original raw path; no bytes
                // need to be re-compared for each unrenamed hunk.
                continue;
            }
            if !gix_diff::blob::control::try_cmp_bytes(
                hunk.source_file_name
                    .as_ref()
                    .map_or(default_path, |path| path.as_slice()),
                selected_path.unwrap_or(default_path),
                check,
            )
            .map_err(|error| error.raise())?
            .is_eq()
            {
                poll(check, Stage::Attribution, processed)?;
                return Ok(false);
            }
        }
        poll(check, Stage::Attribution, processed)?;
    }
    Ok(true)
}

fn materialize_transfer(owner: &mut Option<ObjectId>, hunks: &mut [UnblamedHunk], check: &mut Check<'_>) -> Result {
    if let Some(to) = owner.take() {
        try_pass_blame_from_to(hunks[0].suspects[0].0, to, hunks, check)?;
    }
    Ok(())
}

/// Pass ownership of each unblamed hunk of `from` to `to`.
///
/// This happens when `from` didn't actually change anything in the blamed file.
fn try_pass_blame_from_to(from: ObjectId, to: ObjectId, hunks: &mut [UnblamedHunk], check: &mut Check<'_>) -> Result {
    for (n, hunk) in hunks.iter_mut().enumerate() {
        hunk.pass_blame(from, to);
        poll(check, Stage::Attribution, n + 1)?;
    }
    Ok(())
}

/// Convert each of the unblamed hunk in `hunks_to_blame` into a [`BlameEntry`], consuming them in the process.
///
/// Return `true` if we are done because `hunks_to_blame` is empty.
fn try_unblamed_to_out_is_done(
    hunks: &mut Vec<UnblamedHunk>,
    out: &mut Vec<BlameEntry>,
    suspect: ObjectId,
    check: &mut Check<'_>,
) -> Result<bool> {
    let shared = std::cell::RefCell::new(check);
    let mut forward = |e| (**shared.borrow_mut())(e);
    let check: &mut Check<'_> = &mut forward;
    let mut pending = VecOwner::new(Vec::new(), &shared);
    let mut owned = VecOwner::new(std::mem::take(hunks), &shared);
    for (n, hunk) in owned.take_iter().enumerate() {
        super::admit_hunk(&hunk, check).map_err(|e| e.raise())?;
        if let Some(entry) = BlameEntry::try_from_unblamed_hunk(&hunk, suspect, check).map_err(|e| e.raise())? {
            gix_diff::blob::control::try_push(out, entry, check).map_err(|e| e.raise())?;
        } else {
            gix_diff::blob::control::try_push(&mut pending, hunk, check).map_err(|e| e.raise())?;
        }
        poll(check, Stage::Attribution, n + 1)?;
    }
    *hunks = pending.take();
    Ok(hunks.is_empty())
}

/// This function merges adjacent blame entries. It merges entries that are adjacent both in the
/// blamed file and in the source file that introduced them. This follows `git`’s
/// behaviour. `libgit2`, as of 2024-09-19, only checks whether two entries are adjacent in the
/// blamed file which can result in different blames in certain edge cases. See [the commit][1]
/// that introduced the extra check into `git` for context. See [this commit][2] for a way to test
/// for this behaviour in `git`.
///
/// [1]: https://github.com/git/git/commit/c2ebaa27d63bfb7c50cbbdaba90aee4efdd45d0a
/// [2]: https://github.com/git/git/commit/6dbf0c7bebd1c71c44d786ebac0f2b3f226a0131
fn try_coalesce_blame_entries(
    lines_blamed: Vec<BlameEntry>,
    file_path: &BStr,
    check: &mut Check<'_>,
) -> Result<Vec<BlameEntry>> {
    let shared = std::cell::RefCell::new(check);
    let mut forward = |e| (**shared.borrow_mut())(e);
    let check: &mut Check<'_> = &mut forward;
    let mut input = VecOwner::new(lines_blamed, &shared);
    let mut acc = VecOwner::<BlameEntry>::new(Vec::new(), &shared);
    for entry in input.take_iter() {
        poll(check, Stage::Output, acc.len())?;
        if let Some(previous) = acc.last_mut()
            && previous.commit_id == entry.commit_id
            && gix_diff::blob::control::try_cmp_bytes(
                previous
                    .source_file_name
                    .as_ref()
                    .map_or(file_path.as_ref(), |p| p.as_slice()),
                entry
                    .source_file_name
                    .as_ref()
                    .map_or(file_path.as_ref(), |p| p.as_slice()),
                check,
            )
            .map_err(|e| e.raise())?
            .is_eq()
            && previous.range_in_blamed_file().end == entry.range_in_blamed_file().start
            && previous.range_in_source_file().end == entry.range_in_source_file().start
        {
            previous.len = NonZeroU32::new(previous.len.get() + entry.len.get()).expect("nonempty hunks");
            continue;
        }
        gix_diff::blob::control::try_push(&mut acc, entry, check).map_err(|e| e.raise())?;
    }
    Ok(acc.take())
}

/// The union of [`gix_diff::tree::recorder::Change`] and [`gix_diff::tree_with_rewrites::Change`],
/// keeping only the blame-relevant information.
enum TreeDiffChange {
    Addition {
        id: ObjectId,
    },
    Deletion,
    Modification {
        previous_id: ObjectId,
        id: ObjectId,
    },
    Rewrite {
        source_location: BString,
        source_id: ObjectId,
        id: ObjectId,
    },
}

// Git treats a type change as an addition for origin discovery. Executable
// bits do not affect attribution, and a gitlink never names a file to diff.
fn same_file_type(before: EntryMode, after: EntryMode) -> bool {
    (before.is_blob() && after.is_blob()) || (before.is_link() && after.is_link())
}

impl From<gix_diff::tree::recorder::Change> for TreeDiffChange {
    fn from(value: gix_diff::tree::recorder::Change) -> Self {
        use gix_diff::tree::recorder::Change;

        match value {
            Change::Addition { oid, .. } => Self::Addition { id: oid },
            Change::Deletion { .. } => Self::Deletion,
            Change::Modification {
                previous_entry_mode,
                entry_mode,
                oid,
                ..
            } if !same_file_type(previous_entry_mode, entry_mode) => Self::Addition { id: oid },
            Change::Modification { previous_oid, oid, .. } => Self::Modification {
                previous_id: previous_oid,
                id: oid,
            },
        }
    }
}

impl From<gix_diff::tree_with_rewrites::Change> for TreeDiffChange {
    fn from(value: gix_diff::tree_with_rewrites::Change) -> Self {
        use gix_diff::tree_with_rewrites::Change;

        match value {
            Change::Addition { id, .. } => Self::Addition { id },
            Change::Deletion { .. } => Self::Deletion,
            Change::Modification {
                previous_entry_mode,
                entry_mode,
                id,
                ..
            } if !same_file_type(previous_entry_mode, entry_mode) => Self::Addition { id },
            Change::Modification { previous_id, id, .. } => Self::Modification { previous_id, id },
            Change::Rewrite {
                source_entry_mode,
                entry_mode,
                id,
                ..
            } if !same_file_type(source_entry_mode, entry_mode) => Self::Addition { id },
            Change::Rewrite {
                source_location,
                source_id,
                id,
                ..
            } => Self::Rewrite {
                source_location,
                source_id,
                id,
            },
        }
    }
}

#[expect(clippy::too_many_arguments)]
fn tree_diff_at_file_path(
    odb: impl gix_object::Find + gix_object::FindHeader,
    file_path: &BStr,
    id: ObjectId,
    parent_id: ObjectId,
    history: &mut History<'_, '_, '_>,
    stats: &mut Statistics,
    state: &mut gix_diff::tree::State,
    resource_cache: &mut gix_diff::blob::Platform,
    commit_buf: &mut Vec<u8>,
    lhs_tree_buf: &mut Vec<u8>,
    rhs_tree_buf: &mut Vec<u8>,
    rewrites: Option<gix_diff::Rewrites>,
    check: &mut Check<'_>,
) -> Result<Option<TreeDiffChange>> {
    let raw = matches!(history, History::Controlled(_));
    let parent_tree_id = history.tree_id(&odb, &parent_id, commit_buf)?;

    let parent_tree_iter = odb
        .find_tree_iter(&parent_tree_id, lhs_tree_buf)
        .or_raise(|| message("Could not find existing iterator over a tree"))?;
    stats.trees_decoded += 1;

    let tree_id = history.tree_id(&odb, &id, commit_buf)?;

    let tree_iter = odb
        .find_tree_iter(&tree_id, rhs_tree_buf)
        .or_raise(|| message("Could not find existing iterator over a tree"))?;
    stats.trees_decoded += 1;

    let result = if raw {
        let change = tree_diff_controlled_at_file_path(
            &odb,
            file_path,
            state,
            resource_cache,
            parent_tree_iter,
            tree_iter,
            None,
            check,
        )?;
        stats.trees_diffed += 1;
        change
    } else {
        tree_diff_without_rewrites_at_file_path(&odb, file_path, stats, state, parent_tree_iter, tree_iter, check)?
    };

    // Here, we follow git’s behaviour. We return when we’ve found a `Modification`. We try a
    // second time with rename tracking when the change is either an `Addition` or a `Deletion`
    // because those can turn out to have been a `Rewrite`.
    // TODO(perf): renames are usually rare enough to not care about the work duplication done here.
    //             But in theory, a rename tracker could be used by us, on demand, and we could stuff the
    //             changes in there and have it find renames, without repeating the diff.
    if matches!(result, Some(TreeDiffChange::Modification { .. })) {
        return Ok(result);
    }
    let Some(rewrites) = rewrites else {
        return Ok(result);
    };

    let result = if raw {
        let change = tree_diff_controlled_at_file_path(
            &odb,
            file_path,
            state,
            resource_cache,
            parent_tree_iter,
            tree_iter,
            Some(rewrites),
            check,
        )?;
        stats.trees_diffed_with_rewrites += 1;
        change
    } else {
        tree_diff_with_rewrites_at_file_path(
            &odb,
            file_path,
            stats,
            state,
            resource_cache,
            parent_tree_iter,
            tree_iter,
            rewrites,
            check,
        )?
    };

    Ok(result)
}

#[expect(clippy::too_many_arguments)]
fn tree_diff_controlled_at_file_path(
    odb: &impl gix_object::FindObjectOrHeader,
    file_path: &BStr,
    state: &mut gix_diff::tree::State,
    resource_cache: &mut gix_diff::blob::Platform,
    lhs: gix_object::TreeRefIter<'_>,
    rhs: gix_object::TreeRefIter<'_>,
    rewrites: Option<gix_diff::Rewrites>,
    check: &mut Check<'_>,
) -> Result<Option<TreeDiffChange>> {
    let shared = std::cell::RefCell::new(check);
    let mut found = None;
    let result = gix_diff::tree_with_rewrites::diff_with_control(
        lhs,
        rhs,
        resource_cache,
        state,
        odb,
        |change| {
            if gix_diff::blob::control::try_cmp_bytes(change.location(), file_path, &mut |e| (**shared.borrow_mut())(e))
                .map_err(|e| e.raise())?
                .is_eq()
            {
                use gix_diff::tree_with_rewrites::ChangeRef;
                found = Some(match change {
                    ChangeRef::Addition { id, .. } => TreeDiffChange::Addition { id },
                    ChangeRef::Deletion { .. } => TreeDiffChange::Deletion,
                    ChangeRef::Modification {
                        previous_entry_mode,
                        entry_mode,
                        id,
                        ..
                    } if !same_file_type(previous_entry_mode, entry_mode) => TreeDiffChange::Addition { id },
                    ChangeRef::Modification { previous_id, id, .. } => TreeDiffChange::Modification { previous_id, id },
                    ChangeRef::Rewrite {
                        source_entry_mode,
                        entry_mode,
                        id,
                        ..
                    } if !same_file_type(source_entry_mode, entry_mode) => TreeDiffChange::Addition { id },
                    ChangeRef::Rewrite {
                        source_location,
                        source_id,
                        id,
                        ..
                    } => TreeDiffChange::Rewrite {
                        source_location: try_copy_bytes(source_location, &mut |e| (**shared.borrow_mut())(e))?.into(),
                        source_id,
                        id,
                    },
                });
                Ok(std::ops::ControlFlow::Break(()))
            } else {
                Ok(std::ops::ControlFlow::Continue(()))
            }
        },
        gix_diff::tree_with_rewrites::Options {
            location: Some(gix_diff::tree::recorder::Location::Path),
            rewrites,
        },
        &mut |e| (**shared.borrow_mut())(e),
    );
    match result {
        Ok(_) | Err(gix_diff::tree::Error::Cancelled) => Ok(found),
        Err(error) => Err(error.raise()),
    }
}

fn tree_diff_without_rewrites_at_file_path(
    odb: impl gix_object::Find + gix_object::FindHeader,
    file_path: &BStr,
    stats: &mut Statistics,
    state: &mut gix_diff::tree::State,
    parent_tree_iter: gix_object::TreeRefIter<'_>,
    tree_iter: gix_object::TreeRefIter<'_>,
    check: &mut Check<'_>,
) -> Result<Option<TreeDiffChange>> {
    struct FindChangeToPath<'a, 'control> {
        inner: gix_diff::tree::Recorder,
        interesting_path: BString,
        change: Option<gix_diff::tree::recorder::Change>,
        check: &'a mut Check<'control>,
    }

    impl<'a, 'control> FindChangeToPath<'a, 'control> {
        fn new(interesting_path: BString, check: &'a mut Check<'control>) -> Self {
            let inner =
                gix_diff::tree::Recorder::default().track_location(Some(gix_diff::tree::recorder::Location::Path));

            FindChangeToPath {
                inner,
                interesting_path,
                change: None,
                check,
            }
        }
    }

    impl Visit for FindChangeToPath<'_, '_> {
        fn check(&mut self) -> std::result::Result<(), gix_diff::tree::Error> {
            poll(self.check, Stage::Graph, 0).map_err(Into::into)
        }
        fn pop_front_tracked_path_and_set_current(&mut self) {
            self.inner.pop_front_tracked_path_and_set_current();
        }

        fn push_back_tracked_path_component(&mut self, component: &BStr) {
            self.inner.push_back_tracked_path_component(component);
        }

        fn push_path_component(&mut self, component: &BStr) {
            self.inner.push_path_component(component);
        }

        fn pop_path_component(&mut self) {
            self.inner.pop_path_component();
        }

        fn visit(&mut self, change: gix_diff::tree::visit::Change) -> gix_diff::tree::visit::Action {
            use gix_diff::tree::visit::Change::*;

            if self.inner.path() == self.interesting_path {
                self.change = Some(match change {
                    Deletion {
                        entry_mode,
                        oid,
                        relation,
                    } => gix_diff::tree::recorder::Change::Deletion {
                        entry_mode,
                        oid,
                        path: self.inner.path_clone(),
                        relation,
                    },
                    Addition {
                        entry_mode,
                        oid,
                        relation,
                    } => gix_diff::tree::recorder::Change::Addition {
                        entry_mode,
                        oid,
                        path: self.inner.path_clone(),
                        relation,
                    },
                    Modification {
                        previous_entry_mode,
                        previous_oid,
                        entry_mode,
                        oid,
                    } => gix_diff::tree::recorder::Change::Modification {
                        previous_entry_mode,
                        previous_oid,
                        entry_mode,
                        oid,
                        path: self.inner.path_clone(),
                    },
                });

                std::ops::ControlFlow::Break(())
            } else {
                std::ops::ControlFlow::Continue(())
            }
        }
    }

    let mut recorder = FindChangeToPath::new(file_path.into(), check);
    let result = gix_diff::tree(parent_tree_iter, tree_iter, state, &odb, &mut recorder);
    stats.trees_diffed += 1;

    match result {
        Ok(_) | Err(gix_diff::tree::Error::Cancelled) => Ok(recorder.change.map(Into::into)),
        Err(error) => Err(error.raise()),
    }
}

#[expect(clippy::too_many_arguments)]
fn tree_diff_with_rewrites_at_file_path(
    odb: impl gix_object::Find + gix_object::FindHeader,
    file_path: &BStr,
    stats: &mut Statistics,
    state: &mut gix_diff::tree::State,
    resource_cache: &mut gix_diff::blob::Platform,
    parent_tree_iter: gix_object::TreeRefIter<'_>,
    tree_iter: gix_object::TreeRefIter<'_>,
    rewrites: gix_diff::Rewrites,
    check: &mut Check<'_>,
) -> Result<Option<TreeDiffChange>> {
    let mut change: Option<gix_diff::tree_with_rewrites::Change> = None;

    let options: gix_diff::tree_with_rewrites::Options = gix_diff::tree_with_rewrites::Options {
        location: Some(gix_diff::tree::recorder::Location::Path),
        rewrites: Some(rewrites),
    };
    let result = gix_diff::tree_with_rewrites(
        parent_tree_iter,
        tree_iter,
        resource_cache,
        state,
        &odb,
        |change_ref| {
            poll(check, Stage::Graph, 0)?;
            if change_ref.location() == file_path {
                change = Some(change_ref.into_owned());
                Ok(std::ops::ControlFlow::Break(()))
            } else {
                Ok(std::ops::ControlFlow::Continue(()))
            }
        },
        options,
    );
    stats.trees_diffed_with_rewrites += 1;

    match result {
        Ok(_) | Err(gix_diff::tree::Error::Cancelled) => Ok(change.map(Into::into)),
        Err(error) => Err(error.raise()),
    }
}

#[expect(clippy::too_many_arguments)]
fn blob_changes(
    odb: impl gix_object::Find + gix_object::FindHeader,
    resource_cache: &mut gix_diff::blob::Platform,
    oid: ObjectId,
    previous_oid: ObjectId,
    file_path: &BStr,
    previous_file_path: &BStr,
    diff_algorithm: gix_diff::blob::Algorithm,
    stats: &mut Statistics,
    prepared: &mut Option<PreparedInput>,
    check: &mut Check<'_>,
    raw: bool,
    memo: &mut crate::memo::State<'_>,
    raw_blobs: &mut Option<&mut gix_diff::blob::raw::Lookup<'_>>,
) -> Result<Vec<Change>> {
    use gix_diff::blob::platform::prepare_diff::{Operation, TextChange};

    poll(check, Stage::Preprocess, 0)?;
    if raw {
        // In reverse history the previous source is the next target. Select it
        // first so source acquisition protects it instead of the stale target.
        for (blob_id, path, side) in [
            (oid, file_path, gix_diff::blob::ResourceKind::NewOrDestination),
            (
                previous_oid,
                previous_file_path,
                gix_diff::blob::ResourceKind::OldOrSource,
            ),
        ] {
            if let Some(lookup) = raw_blobs.as_deref_mut() {
                resource_cache.set_resource_controlled_raw_with_owner(
                    blob_id,
                    gix_object::tree::EntryKind::Blob,
                    path,
                    side,
                    &odb,
                    lookup,
                    check,
                )?;
            } else {
                resource_cache.set_resource_controlled_raw(
                    blob_id,
                    gix_object::tree::EntryKind::Blob,
                    path,
                    side,
                    &odb,
                    check,
                )?;
            }
        }
    } else {
        resource_cache.set_resource(
            Some(previous_oid),
            // TODO(blame): add a test to show of symlink blaming works.
            gix_object::tree::EntryKind::Blob,
            previous_file_path,
            gix_diff::blob::ResourceKind::OldOrSource,
            &odb,
        )?;

        resource_cache.set_resource(
            Some(oid),
            gix_object::tree::EntryKind::Blob,
            file_path,
            gix_diff::blob::ResourceKind::NewOrDestination,
            &odb,
        )?;
    }

    if raw {
        let (old_data, new_data) = resource_cache.controlled_raw_buffers()?;
        let key = memo.key(previous_oid, oid, diff_algorithm);
        if let Some(changes) = memo
            .load(key.as_ref(), old_data, new_data, check)
            .map_err(|e| e.raise())?
        {
            if let Some(prepared) = prepared.as_mut() {
                prepared.invalidate();
            }
            memo.finish(key.as_ref(), old_data, new_data, &changes, true, check)
                .map_err(|e| e.raise())?;
            return Ok(changes);
        }
        memo.computed();
        let changes = diff_bytes(
            previous_oid,
            old_data,
            oid,
            new_data,
            diff_algorithm,
            stats,
            prepared,
            true,
            check,
        )?;
        memo.finish(key.as_ref(), old_data, new_data, &changes, false, check)
            .map_err(|e| e.raise())?;
        return Ok(changes);
    }
    let outcome = resource_cache.prepare_diff()?;
    let pair = match outcome.operation {
        Operation::InternalDiff {
            change: TextChange::Modification(pair),
            ..
        }
        | Operation::ExternalCommand {
            change: TextChange::Modification(pair),
            ..
        } => pair,
        Operation::SourceOrDestinationIsBinary => {
            bail!(message!(
                "Cannot blame \"{file_path}\" against \"{previous_file_path}\": a diff resource is binary; force text diffing to blame its original bytes"
            ).validation());
        }
        Operation::InternalDiff { .. } | Operation::ExternalCommand { .. } | Operation::NeitherExists => {
            bail!(message!(
                "Cannot blame \"{file_path}\" against \"{previous_file_path}\": both diff resources must exist; check the configured worktree roots"
            ).validation());
        }
    };

    // shortcut: reject text conversion until blame ranges and output use converted content too.
    if pair.before().is_derived() || pair.after().is_derived() {
        bail!(message!(
            "Cannot blame \"{file_path}\" against \"{previous_file_path}\": a diff resource uses text conversion, which can change line numbers; disable text conversion"
        ).validation());
    }

    diff_bytes(
        previous_oid,
        pair.before().as_slice(),
        oid,
        pair.after().as_slice(),
        diff_algorithm,
        stats,
        prepared,
        diff_algorithm == gix_diff::blob::Algorithm::Histogram,
        check,
    )
}

// Native raw blame and upstream Histogram use Git's zero-context common-tail trim.
// A reusable token dictionary retains full lines even when the diff sees a prefix.
#[expect(clippy::too_many_arguments)]
fn diff_bytes(
    previous_oid: ObjectId,
    old_data: &[u8],
    oid: ObjectId,
    new_data: &[u8],
    algorithm: gix_diff::blob::Algorithm,
    stats: &mut Statistics,
    prepared: &mut Option<PreparedInput>,
    trim_tail: bool,
    check: &mut Check<'_>,
) -> Result<Vec<Change>> {
    if let Some(prepared) = prepared {
        let view = prepared
            .try_prepare(previous_oid, old_data, oid, new_data, check)
            .map_err(|err| err.raise())?;
        let input = view.input;
        let limits = if trim_tail {
            view.trimmed
        } else {
            (input.before.len(), input.after.len())
        };
        if algorithm == gix_diff::blob::Algorithm::Myers
            && let Some(hunk) = view.fixed_edit(limits)
        {
            return changes_from_hunks([hunk], input.after.len(), stats, check);
        }
        try_changes_from_input(input, limits, input.after.len(), algorithm, stats, check)
    } else {
        try_blob_changes_from_data(old_data, new_data, algorithm, stats, trim_tail, check)
    }
}

fn attribute_changes(
    hunks: Vec<UnblamedHunk>,
    changes: Vec<Change>,
    suspect: ObjectId,
    parent: ObjectId,
    rename_source: Option<&BStr>,
    indexed: bool,
    check: &mut Check<'_>,
) -> Result<Vec<UnblamedHunk>> {
    let hunks = if indexed {
        super::try_process_changes_indexed(hunks, changes, suspect, parent, rename_source, check)
            .map_err(|err| err.raise())?
            .0
    } else {
        super::try_process_changes(hunks, changes, suspect, parent, rename_source, check).map_err(|err| err.raise())?
    };
    Ok(hunks)
}

#[cfg(test)]
fn blob_changes_from_data(
    old_data: &[u8],
    new_data: &[u8],
    diff_algorithm: gix_diff::blob::Algorithm,
    stats: &mut Statistics,
) -> Vec<Change> {
    try_blob_changes_from_data(
        old_data,
        new_data,
        diff_algorithm,
        stats,
        diff_algorithm == gix_diff::blob::Algorithm::Histogram,
        &mut |_| Ok(()),
    )
    .expect("uncontrolled check never fails")
}

fn try_blob_changes_from_data(
    old_data: &[u8],
    new_data: &[u8],
    algorithm: gix_diff::blob::Algorithm,
    stats: &mut Statistics,
    trim_tail: bool,
    check: &mut Check<'_>,
) -> Result<Vec<Change>> {
    let trimmed = if trim_tail {
        super::prepared::try_common_tail_to_trim(old_data, new_data, check).map_err(|e| e.raise())?
    } else {
        0
    };
    let old_data = &old_data[..old_data.len() - trimmed];
    let (new_data, tail) = new_data.split_at(new_data.len() - trimmed);
    let tail_lines = raw_line_count(tail, check)? as usize;
    gix_diff::blob::byte_input::ByteInput::with(old_data, new_data, check, |input, check| {
        Ok(try_changes_from_input(
            input,
            (input.before.len(), input.after.len()),
            input.after.len() + tail_lines,
            algorithm,
            stats,
            check,
        ))
    })
    .map_err(|err| err.raise())?
}

fn try_changes_from_input<T: AsRef<[u8]>>(
    input: &gix_diff::blob::InternedInput<T>,
    (before_lines, after_lines): (usize, usize),
    total_after_lines: usize,
    diff_algorithm: gix_diff::blob::Algorithm,
    stats: &mut Statistics,
    check: &mut Check<'_>,
) -> Result<Vec<Change>> {
    use gix_diff::blob::Diff;

    let before = &input.before[..before_lines];
    let after = &input.after[..after_lines];
    let diff = Diff::try_compute_with(diff_algorithm, before, after, input.interner.num_tokens(), check)
        .and_then(|diff| diff.try_postprocess_lines_with(before, after, &input.interner, check))
        .map_err(|err| err.raise())?;

    let hunks = diff.try_hunks(check).map_err(|err| err.raise())?;
    changes_from_hunks(hunks, total_after_lines, stats, check)
}

fn changes_from_hunks(
    hunks: impl IntoIterator<Item = gix_diff::blob::Hunk>,
    total_after_lines: usize,
    stats: &mut Statistics,
    check: &mut Check<'_>,
) -> Result<Vec<Change>> {
    let mut last_seen_after_end = 0;
    let mut changes = Vec::new();
    for gix_diff::blob::Hunk { before, after } in hunks {
        poll(check, Stage::Output, changes.len())?;

        // This checks for unchanged hunks.
        if after.start > last_seen_after_end {
            gix_diff::blob::control::try_push(&mut changes, Change::Unchanged(last_seen_after_end..after.start), check)
                .map_err(|e| e.raise())?;
        }

        match (!before.is_empty(), !after.is_empty()) {
            (_, true) => {
                gix_diff::blob::control::try_push(
                    &mut changes,
                    Change::AddedOrReplaced(after.start..after.end, before.end - before.start),
                    check,
                )
                .map_err(|e| e.raise())?;
            }
            (true, false) => {
                gix_diff::blob::control::try_push(
                    &mut changes,
                    Change::Deleted(after.start, before.end - before.start),
                    check,
                )
                .map_err(|e| e.raise())?;
            }
            (false, false) => unreachable!("BUG: imara-diff provided a non-change"),
        }

        last_seen_after_end = after.end;
    }

    // The native-compatible diff view excludes only a shared complete tail.
    // Attribution and subsequent token reuse must still cover the whole file.
    if total_after_lines > last_seen_after_end as usize {
        gix_diff::blob::control::try_push(
            &mut changes,
            Change::Unchanged(last_seen_after_end..total_after_lines as u32),
            check,
        )
        .map_err(|e| e.raise())?;
    }

    stats.blobs_diffed += 1;
    Ok(changes)
}

#[expect(clippy::too_many_arguments)]
fn find_path_entry_in_commit(
    odb: &impl gix_object::Find,
    commit: &gix_hash::oid,
    file_path: &BStr,
    history: &mut History<'_, '_, '_>,
    buf: &mut Vec<u8>,
    buf2: &mut Vec<u8>,
    stats: &mut Statistics,
    check: &mut Check<'_>,
) -> Result<Option<ObjectId>> {
    Ok(find_path_entry_and_mode_in_commit(odb, commit, file_path, history, buf, buf2, stats, check)?.map(|(id, _)| id))
}

#[expect(clippy::too_many_arguments)]
fn find_path_entry_and_mode_in_commit(
    odb: &impl gix_object::Find,
    commit: &gix_hash::oid,
    file_path: &BStr,
    history: &mut History<'_, '_, '_>,
    buf: &mut Vec<u8>,
    buf2: &mut Vec<u8>,
    stats: &mut Statistics,
    check: &mut Check<'_>,
) -> Result<Option<(ObjectId, gix_object::tree::EntryMode)>> {
    let mut tree_id = history.tree_id(odb, commit, buf)?;
    let mut parts = file_path.split(|b| *b == b'/').peekable();
    while let Some(component) = parts.next() {
        poll(check, Stage::Graph, 0)?;
        let tree = odb.find_tree_iter(&tree_id, buf2)?;
        stats.trees_decoded += 1;
        let mut found = None;
        for (index, entry) in tree.enumerate() {
            let entry = entry?;
            // Bound short-name comparisons to one byte chunk between polls.
            // Longer names keep the chunked, interruptible comparator.
            if index % 32 == 0 || entry.filename.len() > BYTE_CHUNK / 32 {
                poll(check, Stage::Graph, index + 1)?;
            }
            if entry.filename.len() != component.len() {
                continue;
            }
            let matches = if component.len() <= BYTE_CHUNK / 32 {
                entry.filename == component
            } else {
                gix_diff::blob::control::try_cmp_bytes(entry.filename, component, check)
                    .map_err(|e| e.raise())?
                    .is_eq()
            };
            if matches {
                found = Some((entry.oid.to_owned(), entry.mode));
                break;
            }
        }
        let Some((id, mode)) = found else {
            return Ok(None);
        };
        if parts.peek().is_none() {
            return Ok(mode.is_blob_or_symlink().then_some((id, mode)));
        }
        if !mode.is_tree() {
            return Ok(None);
        }
        tree_id = id;
    }
    Ok(None)
}

type ParentIds = SmallVec<[(gix_hash::ObjectId, i64); 2]>;

// A reusable graph owns its metadata and scratch buffers. Controlled calls must instead use
// the admitted object provider and explicitly retained scratch, even when a commit-graph exists.
enum History<'a, 'find, 'graph> {
    Cached(&'a mut Graph<'find, 'graph, CommitMetadata>),
    Controlled(Option<&'a gix_commitgraph::Graph>),
}

impl History<'_, '_, '_> {
    fn tree_id(&mut self, odb: &impl gix_object::Find, id: &gix_hash::oid, buf: &mut Vec<u8>) -> Result<ObjectId> {
        match self {
            Self::Cached(graph) => commit_field(
                graph,
                id,
                |metadata| &mut metadata.root_tree_id,
                |commit| {
                    commit
                        .tree_id()
                        .or_raise(|| message!("Could not decode the root tree of commit {id}"))
                },
            ),
            Self::Controlled(cache) => match cache.and_then(|cache| cache.commit_by_id(id)) {
                Some(commit) => Ok(commit.root_tree_id().into()),
                None => odb.find_commit_iter(id, buf)?.tree_id(),
            },
        }
    }

    #[allow(
        clippy::redundant_closure_for_method_calls,
        reason = "the method item cannot satisfy the callback's higher-ranked lifetimes"
    )]
    fn time(&mut self, odb: &impl gix_object::Find, id: &gix_hash::oid, buf: &mut Vec<u8>) -> Result<i64> {
        match self {
            Self::Cached(graph) => commit_field(
                graph,
                id,
                |metadata| &mut metadata.commit_time,
                |commit| commit.committer_timestamp(),
            ),
            Self::Controlled(cache) => match cache.and_then(|cache| cache.commit_by_id(id)) {
                Some(commit) => Ok(commit.committer_timestamp() as i64),
                None => Ok(odb.find_commit_iter(id, buf)?.committer()?.seconds()),
            },
        }
    }

    fn parents(
        &mut self,
        odb: &impl gix_object::Find,
        id: &gix_hash::oid,
        buf: &mut Vec<u8>,
        parent_buf: &mut Vec<u8>,
        check: &mut Check<'_>,
    ) -> Result<ParentIds> {
        let cache = match self {
            Self::Cached(graph) => {
                let ids = commit_field(
                    graph,
                    id,
                    |metadata| &mut metadata.parents,
                    |commit| commit.iter_parents().collect::<Result<_>>(),
                )?;
                return Ok(ids
                    .into_iter()
                    .map(|parent| (parent, self.time(odb, &parent, parent_buf).unwrap_or_default()))
                    .collect());
            }
            Self::Controlled(cache) => *cache,
        };

        let mut parents = ParentIds::new();
        let mut push = |parent: ObjectId, time| -> Result {
            if parents.len() == 128 {
                return Err(gix_diff::blob::control::Cancelled.raise());
            }
            poll(check, Stage::Graph, parents.len())?;
            if parents.len() == parents.capacity() {
                let capacity = 2 * parents.len();
                gix_diff::blob::control::admit_bytes(capacity * std::mem::size_of::<(ObjectId, i64)>(), check)
                    .map_err(|e| e.raise())?;
                parents
                    .try_reserve_exact(capacity - parents.len())
                    .map_err(|_| message("parent allocation failed").raise())?;
                super::bounded::allocated_smallvec(0, &parents, check).map_err(|e| e.raise())?;
            }
            parents.push((parent, time));
            Ok(())
        };
        if let Some(cache) = cache
            && let Some(commit) = cache.commit_by_id(id)
        {
            for position in commit.iter_parents() {
                let parent = cache.commit_at(
                    position.or_raise(|| message("Failed to get parent from commitgraph during traversal"))?,
                );
                push(parent.id().to_owned(), parent.committer_timestamp() as i64)?;
            }
        } else {
            for parent in odb.find_commit_iter(id, buf)?.parent_ids() {
                push(parent, self.time(odb, &parent, parent_buf)?)?;
            }
        }
        Ok(parents)
    }
}

fn commit_field<T: Clone>(
    graph: &mut Graph<'_, '_, CommitMetadata>,
    commit_id: &gix_hash::oid,
    field: fn(&mut CommitMetadata) -> &mut Option<T>,
    decode: impl FnOnce(&LazyCommit<'_, '_>) -> Result<T>,
) -> Result<T> {
    if let Some(value) = graph.get_mut(commit_id).and_then(|metadata| field(metadata).clone()) {
        return Ok(value);
    }
    let value = decode(&graph.lookup(commit_id)?)?;
    match graph.get_mut(commit_id) {
        Some(metadata) => *field(metadata) = Some(value.clone()),
        None => {
            let mut metadata = CommitMetadata::default();
            *field(&mut metadata) = Some(value.clone());
            graph.insert(commit_id.to_owned(), metadata);
        }
    }
    Ok(value)
}

/// Return an iterator over tokens for use in diffing. These are usually lines, but it's important
/// to unify them so the later access shows the right thing.
pub(crate) fn tokens_for_diffing(data: &[u8]) -> impl TokenSource<Token = &[u8]> {
    gix_diff::blob::sources::byte_lines(data)
}

/// The blame input after resolving [`Start`] and before traversing commit history.
struct InitialState {
    /// The final file contents whose lines are being attributed.
    blamed_file_blob: Vec<u8>,
    /// Requested ranges that still need attribution through commit traversal.
    hunks_to_blame: Vec<UnblamedHunk>,
    /// Entries already resolved while comparing worktree contents to the first suspect.
    out: Vec<BlameEntry>,
    /// The first commit to traverse, or `None` if no history traversal is needed.
    first_suspect: Option<ObjectId>,
    /// Physical starting file, present for immutable commit requests.
    snapshot: Option<(ObjectId, ObjectId, u32)>,
}

fn initial_hunks(options: &Options, lines: u32, suspect: ObjectId, check: &mut Check<'_>) -> Result<Vec<UnblamedHunk>> {
    let shared = std::cell::RefCell::new(check);
    let mut forward = |e| (**shared.borrow_mut())(e);
    let check: &mut Check<'_> = &mut forward;
    let mut out = VecOwner::new(Vec::new(), &shared);
    let whole = 0..lines;
    let ranges = match &options.ranges {
        crate::BlameRanges::WholeFile => std::slice::from_ref(&whole),
        crate::BlameRanges::PartialFile(ranges) => ranges,
    };
    for range in ranges {
        poll(check, Stage::Attribution, out.len())?;
        let range = if range.end < lines {
            range.clone()
        } else if range.start < lines {
            range.start..lines
        } else {
            continue;
        };
        gix_diff::blob::control::try_push(&mut out, UnblamedHunk::new(range, suspect), check).map_err(|e| e.raise())?;
    }
    Ok(out.take())
}

#[expect(clippy::too_many_arguments)]
fn initial_state(
    odb: &impl gix_object::Find,
    start: Start<'_>,
    history: &mut History<'_, '_, '_>,
    file_path: &BStr,
    options: &Options,
    buf: &mut Vec<u8>,
    buf2: &mut Vec<u8>,
    stats: &mut Statistics,
    check: &mut Check<'_>,
) -> Result<InitialState> {
    let shared = std::cell::RefCell::new(check);
    let mut forward = |e| (**shared.borrow_mut())(e);
    let check: &mut Check<'_> = &mut forward;
    match start {
        Start::Commit(suspect) => {
            let blamed_file_entry_id = find_path_entry_in_commit(
                &odb, &suspect, file_path, history, buf, buf2, stats, check,
            )?
            .ok_or_raise(|| {
                message!("The file to blame at \"{file_path}\" wasn't found in the first commit at {suspect}")
                    .not_found()
            })?;
            let blob = odb
                .find_blob(&blamed_file_entry_id, buf)
                .or_raise(|| message("Could not find existing blob or commit"))?
                .data;
            let blamed_file_blob = try_copy_bytes(blob, check)?;
            let num_lines_in_blamed = gix_diff::blob::control::try_line_ranges(&blamed_file_blob, check)
                .map_err(|err| err.raise())?
                .len() as u32;

            // Binary or otherwise empty?
            if num_lines_in_blamed == 0 {
                return Ok(InitialState {
                    blamed_file_blob,
                    hunks_to_blame: Vec::new(),
                    out: Vec::new(),
                    first_suspect: None,
                    snapshot: Some((suspect, blamed_file_entry_id, num_lines_in_blamed)),
                });
            }

            let hunks_to_blame = initial_hunks(options, num_lines_in_blamed, suspect, check)?;

            Ok(InitialState {
                blamed_file_blob,
                hunks_to_blame,
                out: Vec::new(),
                first_suspect: Some(suspect),
                snapshot: Some((suspect, blamed_file_entry_id, num_lines_in_blamed)),
            })
        }
        Start::Contents {
            first_suspect,
            contents,
        } => {
            let null_id = first_suspect.kind().null();
            let blamed_file_blob = match contents {
                std::borrow::Cow::Owned(data) => {
                    gix_diff::blob::control::admit_bytes(data.capacity(), check).map_err(|e| e.raise())?;
                    gix_diff::blob::control::allocated(0, data.as_ptr() as usize, data.capacity(), check)
                        .map_err(|e| e.raise())?;
                    data
                }
                std::borrow::Cow::Borrowed(data) => try_copy_bytes(data, check)?,
            };
            let num_lines_in_blamed = gix_diff::blob::control::try_line_ranges(&blamed_file_blob, check)
                .map_err(|err| err.raise())?
                .len() as u32;

            if num_lines_in_blamed == 0 {
                return Ok(InitialState {
                    blamed_file_blob,
                    hunks_to_blame: Vec::new(),
                    out: Vec::new(),
                    first_suspect: None,
                    snapshot: None,
                });
            }

            let mut hunks_to_blame =
                VecOwner::new(initial_hunks(options, num_lines_in_blamed, null_id, check)?, &shared);

            let mut out = VecOwner::new(Vec::new(), &shared);

            let Some(first_suspect_entry_id) =
                find_path_entry_in_commit(odb, &first_suspect, file_path, history, buf, buf2, stats, check)?
            else {
                // File does not exist in the starting commit. Treat the requested
                // ranges as entirely "not committed yet".
                for hunk in hunks_to_blame.iter() {
                    poll(check, Stage::Attribution, out.len())?;
                    if let Some(entry) =
                        BlameEntry::try_from_unblamed_hunk(hunk, null_id, check).map_err(|e| e.raise())?
                    {
                        gix_diff::blob::control::try_push(&mut out, entry, check).map_err(|e| e.raise())?;
                    }
                }

                return Ok(InitialState {
                    blamed_file_blob,
                    hunks_to_blame: Vec::new(),
                    out: out.take(),
                    first_suspect: None,
                    snapshot: None,
                });
            };

            let first_suspect_blob = odb
                .find_blob(&first_suspect_entry_id, buf)
                .or_raise(|| message("Could not find existing blob or commit"))?
                .data;

            let changes = try_blob_changes_from_data(
                first_suspect_blob,
                &blamed_file_blob,
                options.diff_algorithm,
                stats,
                options.diff_algorithm == gix_diff::blob::Algorithm::Histogram,
                check,
            )?;
            *hunks_to_blame =
                super::try_process_changes(hunks_to_blame.take(), changes, null_id, first_suspect, None, check)
                    .map_err(|err| err.raise())?;

            try_unblamed_to_out_is_done(&mut hunks_to_blame, &mut out, null_id, check)?;

            let mut remains = false;
            for hunk in hunks_to_blame.iter() {
                poll(check, Stage::Attribution, 1)?;
                if hunk.has_suspect(&first_suspect) {
                    remains = true;
                    break;
                }
            }
            let first_suspect = remains.then_some(first_suspect);

            Ok(InitialState {
                blamed_file_blob,
                hunks_to_blame: hunks_to_blame.take(),
                out: out.take(),
                first_suspect,
                snapshot: None,
            })
        }
    }
}

#[cfg(test)]
mod indexed_change_tests {
    use super::*;

    #[test]
    fn indexed_attribution_matches_every_short_diff_and_source_range() {
        let suspect = ObjectId::from_bytes_or_panic(&[0; 20]);
        let parent = ObjectId::from_bytes_or_panic(&[1; 20]);
        let unrelated = ObjectId::from_bytes_or_panic(&[2; 20]);
        let inputs: Vec<Vec<u8>> = (0..=4)
            .flat_map(|len| {
                (0..1 << len).map(move |bits| {
                    (0..len)
                        .flat_map(|bit| if bits & (1 << bit) == 0 { *b"a\n" } else { *b"b\n" })
                        .collect()
                })
            })
            .collect();
        for before in &inputs {
            for after in &inputs {
                for algorithm in [
                    gix_diff::blob::Algorithm::Myers,
                    gix_diff::blob::Algorithm::MyersMinimal,
                    gix_diff::blob::Algorithm::Histogram,
                ] {
                    let changes = blob_changes_from_data(before, after, algorithm, &mut Statistics::default());
                    for start in 0..after.len() as u32 / 2 {
                        for end in start + 1..=after.len() as u32 / 2 {
                            let make_hunks = || {
                                vec![UnblamedHunk {
                                    range_in_blamed_file: 0..end - start,
                                    suspects: [(suspect, start..end), (unrelated, 7..7 + end - start)]
                                        .into_iter()
                                        .collect(),
                                    source_file_name: Some("previous.txt".into()),
                                }]
                            };
                            let expected = process_changes(make_hunks(), changes.clone(), suspect, parent, None);
                            let (actual, _) = process_changes_indexed(make_hunks(), changes.clone(), suspect, parent);
                            assert_eq!(
                                actual, expected,
                                "complete ownership/source positions differ for {before:?} -> {after:?}, {start}..{end}, {algorithm:?}"
                            );
                        }
                    }
                }
            }
        }
    }
}
