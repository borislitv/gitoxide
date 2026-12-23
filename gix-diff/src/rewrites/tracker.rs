//! Rename and copy detection following Git's `diffcore-rename.c`.
//!
//! Exact matches precede a unique-basename pass and a globally ranked, four-candidates-per-destination
//! similarity matrix. Only leaf entries participate; tree diffs infer directory renames from
//! the resulting file matches. Git's merge-specific directory heuristics and break detection
//! are not part of this tracker.

use gix_error::{ErrorExt, Result, message};
use std::{collections::HashMap, ops::Range};

use bstr::{BStr, ByteSlice};
use gix_error::ResultExt;
use gix_object::tree::{EntryKind, EntryMode};

use crate::{
    Rewrites,
    blob::{
        ResourceKind,
        control::{self, BYTE_CHUNK, Check, Checkpoint, Stage},
    },
    rewrites::{
        CopySource, Outcome, Similarity, Tracker,
        similarity::{MAX_SCORE, Signature},
        tracker::visit::SourceKind,
        work::Work,
    },
    tree::visit::Action,
};

/// Input traversal information that can affect ambiguous rename identities.
#[derive(Default, Debug, Clone, Copy)]
pub struct Context<'a> {
    /// Consider these destination paths in their given order, before any unlisted paths.
    /// An empty list preserves path ordering. Merge callers can supply their deferred
    /// three-tree traversal order without changing ordinary diff matching.
    pub destination_order: &'a [&'a BStr],
}

/// Optional merge information for the basename and similarity phases of rename detection.
pub trait RenameHints {
    /// Guess destination directories from the exact `(source, destination)` file pairs.
    /// A guess can disambiguate a basename shared by multiple sources or destinations.
    fn basename_destination_dirs<'path>(
        &self,
        exact: &[(&'path BStr, &'path BStr)],
    ) -> HashMap<&'path BStr, &'path BStr>;

    /// Given the `(source, destination)` pairs found by exact and basename matching,
    /// set `keep` to false in any `(source, keep)` candidate to skip it in the similarity matrix.
    fn filter_inexact_sources(&self, matched: &[(&BStr, &BStr)], remaining: &mut [(&BStr, bool)]);
}

/// The kind of a change.
#[derive(Debug, Copy, Clone, Ord, PartialOrd, PartialEq, Eq)]
pub enum ChangeKind {
    /// The change represents the *deletion* of an item.
    Deletion,
    /// The change represents the *modification* of an item.
    Modification,
    /// The change represents the *addition* of an item.
    Addition,
}

/// A trait providing all functionality to abstract over the concept of a change, as seen by the [`Tracker`].
pub trait Change: Clone {
    /// Return the hash of the object behind this change for identification.
    ///
    /// Note that this is the id of the object as stored in `git`, i.e. it must have gone through workspace
    /// conversions. `None` means the hash is unavailable, and never establishes identity.
    /// Such blobs can still match by similarity if their worktree content is available through the diff platform.
    /// Implementations should return `None` for null IDs; the tracker also guards against `Some(null)`.
    /// Modifications return the previous id, as copies originate from the source state.
    fn id(&self) -> Option<&gix_hash::oid>;
    /// Return the kind of this change.
    fn kind(&self) -> ChangeKind;
    /// Return the entry mode, using the previous mode for modifications.
    fn entry_mode(&self) -> EntryMode;
}

/// A set of tracked items allows to figure out their relations by figuring out their similarity.
pub(crate) struct Item<T> {
    /// The underlying raw change
    change: T,
    /// That slice into the backing for paths.
    path: Range<usize>,
    /// If true, this item was already emitted, i.e. seen by the caller.
    emitted: bool,
}

impl<T: Change> Item<T> {
    fn location<'a>(&self, backing: &'a [u8]) -> &'a BStr {
        backing[self.path.clone()].as_ref()
    }
    fn entry_mode_compatible(&self, other: EntryMode) -> bool {
        use EntryKind::*;
        matches!(
            (other.kind(), self.change.entry_mode().kind()),
            (Blob | BlobExecutable, Blob | BlobExecutable) | (Link, Link) | (Commit, Commit)
        )
    }
}

/// A module with types used in the user-callback in [Tracker::emit()](crate::rewrites::Tracker::emit()).
pub mod visit {
    use bstr::BStr;
    use gix_object::tree::EntryMode;

    use crate::rewrites::Similarity;

    /// The source of a rewrite, rename or copy.
    #[derive(Debug, Clone, PartialEq, PartialOrd)]
    pub struct Source<'a, T> {
        /// The kind of entry.
        pub entry_mode: EntryMode,
        /// The hash of the state of the source as seen in the object database, or `None` if unavailable.
        pub id: Option<gix_hash::ObjectId>,
        /// Further specify what kind of source this is.
        pub kind: SourceKind,
        /// The repository-relative location of this entry.
        pub location: &'a BStr,
        /// The change that was registered as source.
        pub change: &'a T,
        /// The byte-span score of an inexact match, including binary files.
        /// `None` denotes an exact identity match.
        pub similarity: Option<Similarity>,
    }

    /// Further identify the kind of [Source].
    #[derive(Debug, Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
    pub enum SourceKind {
        /// This is the source of an entry that was renamed, as `source` was renamed to `destination`.
        Rename,
        /// This is the source of a copy, as `source` was copied into `destination`.
        Copy,
    }

    /// A change along with a location.
    #[derive(Debug, Clone)]
    pub struct Destination<'a, T: Clone> {
        /// The change at the given `location`.
        pub change: T,
        /// The repository-relative location of this destination.
        pub location: &'a BStr,
    }
}

/// Lifecycle
impl<T: Change> Tracker<T> {
    /// Release request-owned tracker scratch. Controlled tree changes are
    /// scalar metadata; arbitrary user `Change` destructors remain uncontrolled.
    pub fn clear_with_control(&mut self, check: &mut Check<'_>) {
        control::clear_with(&mut self.items, check);
        self.path_backing.clear();
        let _ = check(Checkpoint {
            stage: Stage::Cleanup,
            processed: 0,
        });
    }
    /// Controlled insertion. The service supplies scalar tree changes, not
    /// arbitrary user `Change` callbacks. Path backing and item growth are
    /// admitted before allocation; paths are copied in bounded chunks.
    pub fn push_change_with_control(&mut self, change: T, location: &BStr, check: &mut Check<'_>) -> Result<Option<T>> {
        let kind = change.kind();
        if (self.rewrites.copies.is_none() && kind == ChangeKind::Modification) || change.entry_mode().is_tree() {
            return Ok(Some(change));
        }
        if location.len() > 65536 {
            return Err(message("controlled rename path exceeds 64 KiB metadata limit").into());
        }
        let start = self.path_backing.len();
        control::try_reserve(&mut self.path_backing, location.len(), check).map_err(|e| e.raise())?;
        control::try_reserve(&mut self.items, 1, check).map_err(|e| e.raise())?;
        for chunk in location.chunks(BYTE_CHUNK) {
            self.path_backing.extend_from_slice(chunk);
            Work(Some(check)).tick(self.path_backing.len())?;
        }
        self.items.push(Item {
            change,
            path: start..self.path_backing.len(),
            emitted: false,
        });
        Ok(None)
    }

    /// Create a new instance with `rewrites` configuration.
    pub fn new(rewrites: Rewrites) -> Self {
        Tracker {
            items: vec![],
            path_backing: vec![],
            rewrites,
        }
    }
}

/// build state and find matches.
impl<T: Change> Tracker<T> {
    /// We may refuse the push if that information isn't needed for what we have to track.
    pub fn try_push_change(&mut self, change: T, location: &BStr) -> Option<T> {
        let change_kind = change.kind();
        if let (None, ChangeKind::Modification) = (self.rewrites.copies, change_kind) {
            return Some(change);
        }

        if change.entry_mode().is_tree() {
            return Some(change);
        }

        let start = self.path_backing.len();
        self.path_backing.extend_from_slice(location);
        let path = start..self.path_backing.len();

        self.items.push(Item {
            path,
            change,
            emitted: false,
        });
        None
    }

    /// Can only be called once effectively as it alters its own state to assure each item is only emitted once.
    ///
    /// `cb(destination, source)` is called for each item, either with `Some(source)` if it's
    /// the destination of a copy or rename, or with `None` for source if no relation to other
    /// items in the tracked set exist, which is like saying 'no rename or rewrite or copy' happened.
    /// Tree entries are returned by [`Self::try_push_change()`] for the caller to handle.
    ///
    /// `objects` provides blob data for similarity checks. Worktree resources are converted to their Git form
    /// using the filters in `diff_cache`. Similarity uses Git's byte-span fingerprints, including for binary files;
    /// external diff commands, text conversions and the display-oriented large-file threshold are ignored.
    ///
    /// `diff_cache` supplies attributes, worktree roots, filters and reusable buffers. Fingerprints are cached for
    /// this operation. Line diffs are not computed; use the blob diff APIs if line statistics are needed.
    ///
    /// `push_source_tree(push_fn: push(change, location))` is a function that is called when the entire tree of the source
    /// should be added as modifications by calling `push` repeatedly to use for perfect copy tracking. Note that `push`
    /// will panic if `change` is not a modification, and it's valid to not call `push` at all.
    ///
    /// `context` supplies input traversal information for rename matching. Use [`Context::default()`]
    /// to retain ordinary path ordering.
    ///
    /// `hints` lets merge callers disambiguate basenames and filter similarity candidates. Pass `None`
    /// for ordinary diffs. Filtered sources are emitted as deletions. Copy tracking bypasses the hints.
    ///
    /// If loading a candidate for similarity scoring fails, `on_error(path, change, error)` receives
    /// its repository-relative path, the original change and the cause. Return `Ok(())` to skip the
    /// candidate for all further comparisons and emission, or `Err(error)` to abort before emission.
    #[expect(clippy::too_many_arguments)]
    pub fn emit<PushSourceTreeFn, E>(
        &mut self,
        cb: impl FnMut(visit::Destination<'_, T>, Option<visit::Source<'_, T>>) -> Action,
        diff_cache: &mut crate::blob::Platform,
        objects: &impl gix_object::FindObjectOrHeader,
        mut push_source_tree: PushSourceTreeFn,
        context: Context<'_>,
        hints: Option<&dyn RenameHints>,
        on_error: impl FnMut(&BStr, &T, gix_error::Error) -> Result<()>,
    ) -> Result<Outcome>
    where
        PushSourceTreeFn: FnMut(&mut dyn FnMut(T, &BStr)) -> std::result::Result<(), E>,
        E: std::error::Error + Send + Sync + 'static,
    {
        self.emit_inner(
            cb,
            diff_cache,
            objects,
            |tracker, _| {
                let mut sources: std::collections::HashSet<_> = tracker
                    .items
                    .iter()
                    .filter(|item| item.change.kind() != ChangeKind::Addition)
                    .map(|item| {
                        (
                            item.location(&tracker.path_backing).to_vec(),
                            item.change.id().filter(|id| !id.is_null()).map(ToOwned::to_owned),
                            item.change.entry_mode(),
                        )
                    })
                    .collect();
                push_source_tree(&mut |change, location| {
                    assert_eq!(
                        change.kind(),
                        ChangeKind::Modification,
                        "copy sources must be modifications"
                    );
                    if sources.insert((
                        location.to_vec(),
                        change.id().filter(|id| !id.is_null()).map(ToOwned::to_owned),
                        change.entry_mode(),
                    )) && tracker.try_push_change(change, location).is_none()
                    {
                        tracker.items.last_mut().expect("just pushed").emitted = true;
                    }
                })
                .or_raise(|| {
                    message("Could not obtain exhaustive item set to use as possible sources for copy detection")
                })
            },
            context,
            hints,
            on_error,
            &mut Work::default(),
        )
    }

    /// Match and emit controlled raw-object rewrites. The exhaustive-source
    /// callback is fallible at each pushed entry, unlike the legacy callback.
    /// It must propagate that failure immediately and control its tree traversal.
    pub fn emit_with_control<PushSourceTreeFn, E>(
        &mut self,
        cb: impl FnMut(visit::Destination<'_, T>, Option<visit::Source<'_, T>>) -> Action,
        diff_cache: &mut crate::blob::Platform,
        objects: &impl gix_object::FindObjectOrHeader,
        mut push_source_tree: PushSourceTreeFn,
        check: &mut Check<'_>,
    ) -> Result<Outcome>
    where
        PushSourceTreeFn: FnMut(&mut dyn FnMut(T, &BStr) -> Result) -> std::result::Result<(), E>,
        E: std::error::Error + Send + Sync + 'static,
    {
        diff_cache.validate_controlled_raw()?;
        let result = self.emit_inner(
            cb,
            diff_cache,
            objects,
            |tracker, work| {
                push_source_tree(&mut |change, location| {
                    assert_eq!(
                        change.kind(),
                        ChangeKind::Modification,
                        "copy sources must be modifications"
                    );
                    let check = work.0.as_deref_mut().expect("controlled source scan");
                    if tracker.push_change_with_control(change, location, check)?.is_none() {
                        tracker.items.last_mut().expect("just pushed").emitted = true;
                    }
                    Ok(())
                })
                .or_raise(|| message("Could not obtain exhaustive sources for copy detection"))?;
                tracker.deduplicate_sources(work)
            },
            Context::default(),
            None,
            |_, _, err| Err(err),
            &mut Work(Some(check)),
        );
        self.clear_with_control(check);
        diff_cache.clear_controlled_raw(check);
        result
    }

    // Exhaustive sources are synthetic modifications. Keep real changes and
    // only one synthetic source per (path, id, mode) absent from the real set.
    fn deduplicate_sources(&mut self, work: &mut Work<'_, '_>) -> Result {
        let backing = &self.path_backing;
        let key = |item: &Item<T>| {
            (
                item.location(backing),
                item.change.id().filter(|id| !id.is_null()).map(ToOwned::to_owned),
                item.change.entry_mode(),
            )
        };
        work.sort_by(&mut self.items, |a, b| {
            key(a).cmp(&key(b)).then_with(|| a.emitted.cmp(&b.emitted))
        })?;
        let mut previous = None;
        work.retain(&mut self.items, |item| {
            if item.change.kind() == ChangeKind::Addition {
                return true;
            }
            let current = key(item);
            let keep = !item.emitted || previous != Some(current);
            previous = Some(current);
            keep
        })
    }

    #[expect(clippy::too_many_arguments)]
    fn emit_inner(
        &mut self,
        mut cb: impl FnMut(visit::Destination<'_, T>, Option<visit::Source<'_, T>>) -> Action,
        diff_cache: &mut crate::blob::Platform,
        objects: &impl gix_object::FindObjectOrHeader,
        collect_sources: impl FnOnce(&mut Self, &mut Work<'_, '_>) -> Result,
        context: Context<'_>,
        hints: Option<&dyn RenameHints>,
        mut on_error: impl FnMut(&BStr, &T, gix_error::Error) -> Result<()>,
        work: &mut Work<'_, '_>,
    ) -> Result<Outcome> {
        let mut out = Outcome {
            options: self.rewrites,
            ..Default::default()
        };
        let mut has_destinations = false;
        for (idx, item) in self.items.iter().enumerate() {
            work.tick(idx + 1)?;
            if item.change.kind() == ChangeKind::Addition {
                has_destinations = true;
                break;
            }
        }
        if has_destinations {
            if self
                .rewrites
                .copies
                .is_some_and(|copies| copies.source == CopySource::FromSetOfModifiedFilesAndAllSources)
            {
                collect_sources(self, work)?;
            }
            self.sort_items_by_id_and_location(work)?;
            let pairs = self.find_file_renames(&mut out, diff_cache, objects, context, hints, &mut on_error, work)?;
            if self.emit_pairs(&pairs, &mut cb, work)?.is_break() {
                if work.0.is_none() {
                    self.items.clear();
                    self.path_backing.clear();
                }
                return Ok(out);
            }
        }

        work.retain(&mut self.items, |item| !item.emitted)?;
        work.sort_paths(&mut self.items, |item| item.location(&self.path_backing))?;
        for (idx, item) in self.items.drain(..).enumerate() {
            work.tick(idx + 1)?;
            if cb(
                visit::Destination {
                    location: item.location(&self.path_backing),
                    change: item.change,
                },
                None,
            )
            .is_break()
            {
                break;
            }
        }
        self.path_backing.clear();
        Ok(out)
    }
}

impl<T: Change> Tracker<T> {
    /// Sort `items` primarily by their id, so identity-based lookups can be found quickly by
    /// partitioning (see `exact_source`). Same-id items are then ordered by location, change-kind,
    /// and entry-mode - a total order over each item's matching inputs - so that
    /// matching is deterministic and independent of the order in which changes were pushed, which
    /// the parallel dirwalk and index-traversal threads leave nondeterministic
    /// (see <https://github.com/GitoxideLabs/gitoxide/issues/1832>). Items that compare equal
    /// have the same matching inputs.
    fn sort_items_by_id_and_location(&mut self, work: &mut Work<'_, '_>) -> Result {
        work.sort_by(&mut self.items, |a, b| {
            a.change
                .id()
                .cmp(&b.change.id())
                .then_with(|| a.location(&self.path_backing).cmp(b.location(&self.path_backing)))
                .then_with(|| a.change.kind().cmp(&b.change.kind()))
                .then_with(|| a.change.entry_mode().cmp(&b.change.entry_mode()))
        })
    }

    fn path_order(&self, indices: &mut [usize], work: &mut Work<'_, '_>) -> Result {
        work.sort_paths(indices, |&idx| self.items[idx].location(&self.path_backing))
    }

    fn track_item(&self, item: &Item<T>) -> bool {
        self.rewrites.track_empty
            || item
                .change
                .id()
                .is_none_or(|id| id != gix_hash::ObjectId::empty_blob(id.kind()))
    }

    fn exact_source(
        &self,
        sources_by_id: &[usize],
        dst: usize,
        used: &[bool],
        copies: bool,
        all_sources_used: bool,
        work: &mut Work<'_, '_>,
    ) -> Result<Option<usize>> {
        let item = &self.items[dst];
        let Some(object_id) = item.change.id().filter(|id| !id.is_null()) else {
            return Ok(None);
        };
        let start = sources_by_id.partition_point(|&idx| self.items[idx].change.id() < Some(object_id));
        let end = sources_by_id.partition_point(|&idx| self.items[idx].change.id() <= Some(object_id));
        let mut best = None;
        let mut checked = 0;
        work.poll(Stage::RenameCandidate, 0)?;
        for (idx, &src) in sources_by_id[start..end].iter().enumerate() {
            let candidate = &self.items[src];
            work.poll(Stage::RenameCandidate, idx + 1)?;
            if (used[src] && !copies) || !candidate.entry_mode_compatible(item.change.entry_mode()) {
                continue;
            }
            let score = u8::from(!used[src])
                + u8::from(
                    filename(candidate.location(&self.path_backing)) == filename(item.location(&self.path_backing)),
                );
            if best.is_none_or(|(_, best_score)| score > best_score) {
                best = Some((src, score));
                if score == if all_sources_used { 1 } else { 2 } {
                    break;
                }
            }
            checked += 1;
            if checked == 100 {
                break;
            }
        }
        Ok(best.map(|(src, _)| src))
    }

    #[expect(clippy::too_many_arguments)]
    fn find_file_renames(
        &mut self,
        out: &mut Outcome,
        diff_cache: &mut crate::blob::Platform,
        objects: &impl gix_object::FindObjectOrHeader,
        context: Context<'_>,
        hints: Option<&dyn RenameHints>,
        on_error: &mut impl FnMut(&BStr, &T, gix_error::Error) -> Result<()>,
        work: &mut Work<'_, '_>,
    ) -> Result<Vec<Candidate>> {
        let copies = self.rewrites.copies.is_some();
        let mut sources = Vec::new();
        let mut destinations = Vec::new();
        let mut used = Vec::new();
        work.reserve(&mut used, self.items.len())?;
        let mut unused_sources = 0;
        for (idx, item) in self.items.iter().enumerate() {
            work.tick(idx + 1)?;
            let kind = item.change.kind();
            used.push(item.emitted || kind == ChangeKind::Modification);
            if !self.track_item(item) {
                continue;
            }
            match kind {
                ChangeKind::Deletion if !item.emitted || copies => {
                    work.push(&mut sources, idx)?;
                    unused_sources += usize::from(!used[idx]);
                }
                ChangeKind::Modification if copies => work.push(&mut sources, idx)?,
                ChangeKind::Addition if !item.emitted => work.push(&mut destinations, idx)?,
                _ => {}
            }
        }
        self.path_order(&mut destinations, work)?;
        if !context.destination_order.is_empty() {
            let order: std::collections::HashMap<_, _> = context
                .destination_order
                .iter()
                .enumerate()
                .map(|(order, &path)| (path, order))
                .collect();
            destinations.sort_by_key(|&idx| {
                order
                    .get(self.items[idx].location(&self.path_backing))
                    .copied()
                    .unwrap_or(usize::MAX)
            });
        }
        let mut matches = work.collect(std::iter::repeat_n(None, self.items.len()))?;
        for &dst in &destinations {
            work.tick(dst + 1)?;
            if let Some(src) = self.exact_source(&sources, dst, &used, copies, unused_sources == 0, work)? {
                matches[dst] = Some(Candidate {
                    src,
                    dst,
                    score: MAX_SCORE,
                    name_score: false,
                    exact: true,
                    eligible: true,
                });
                if !used[src] {
                    unused_sources -= 1;
                    used[src] = true;
                }
            }
        }
        let rename_score = minimum_score(self.rewrites.percentage);
        let copy_score = self
            .rewrites
            .copies
            .map_or(MAX_SCORE, |copies| minimum_score(copies.percentage));
        if rename_score < MAX_SCORE || copy_score < MAX_SCORE {
            self.path_order(&mut sources, work)?;
            let mut signatures = work.collect((0..self.items.len()).map(|_| SimilarityData::default()))?;
            let mut span_indices = Vec::new();
            let result = (|| -> Result {
                if !copies {
                    work.retain(&mut sources, |&src| !used[src])?;
                    // Git reserves basename pairs at a stricter threshold before checking the matrix limit.
                    let location = |idx: usize| self.items[idx].location(&self.path_backing);
                    let source_names = self.unique_basenames(&sources, |_| true, work)?;
                    let destination_names = self.unique_basenames(&destinations, |dst| matches[dst].is_none(), work)?;
                    let basename_score = rename_score + (MAX_SCORE - rename_score) / 2;
                    let mut directory_guesses = None;
                    for &src in &sources {
                        work.tick(src + 1)?;
                        let (parent, name) = split_parent(location(src));
                        let Some(destination) = destination_names.get(name) else {
                            continue;
                        };
                        let dst = match destination {
                            Some(dst) if source_names.get(name) == Some(Some(src)) => Some(dst),
                            _ => hints.and_then(|hints| {
                                let (guesses, by_path) = directory_guesses.get_or_insert_with(|| {
                                    let exact: Vec<_> = destinations
                                        .iter()
                                        .filter_map(|&dst| matches[dst].filter(|pair| pair.exact))
                                        .map(|pair| (location(pair.src), location(pair.dst)))
                                        .collect();
                                    let guesses = hints.basename_destination_dirs(&exact);
                                    let by_path: HashMap<_, _> = destinations
                                        .iter()
                                        .copied()
                                        .filter(|&dst| matches[dst].is_none() && !guesses.is_empty())
                                        .map(|dst| (location(dst), dst))
                                        .collect();
                                    (guesses, by_path)
                                });
                                let &directory = guesses.get(parent)?;
                                let mut guessed_path = directory.to_owned();
                                guessed_path.push(b'/');
                                guessed_path.extend_from_slice(name);
                                by_path.get(guessed_path.as_bstr()).copied()
                            }),
                        };
                        if let Some(dst) = dst
                            && matches[dst].is_none()
                            && let Some(score) = self.estimate_similarity(
                                src,
                                dst,
                                basename_score,
                                &mut signatures,
                                &mut span_indices,
                                work,
                                on_error,
                                out,
                                diff_cache,
                                objects,
                            )?
                            && score >= basename_score
                        {
                            matches[dst] = Some(Candidate {
                                src,
                                dst,
                                score,
                                name_score: true,
                                exact: false,
                                eligible: true,
                            });
                            used[src] = true;
                        }
                    }
                    work.retain(&mut sources, |&src| !used[src])?;
                    if let Some(hints) = hints.filter(|_| !sources.is_empty()) {
                        let matched: Vec<_> = matches
                            .iter()
                            .flatten()
                            .map(|pair| (location(pair.src), location(pair.dst)))
                            .collect();
                        let mut remaining: Vec<_> = sources.iter().map(|&src| (location(src), true)).collect();
                        hints.filter_inexact_sources(&matched, &mut remaining);
                        let mut keep = remaining.into_iter().map(|(_, keep)| keep);
                        sources.retain(|_| keep.next().expect("each remaining source has a keep flag"));
                    }
                }
                work.retain(&mut sources, |&src| {
                    if used[src] {
                        copy_score < MAX_SCORE
                    } else {
                        rename_score < MAX_SCORE
                    }
                })?;
                let mut destinations = work.collect(destinations.iter().copied())?;
                work.retain(&mut destinations, |&dst| matches[dst].is_none())?;
                let mut limited = self.rewrites.limit != 0
                    && limit_is_exceeded(sources.len(), destinations.len(), self.rewrites.limit);
                if limited {
                    let permutations = sources.len().saturating_mul(destinations.len());
                    if copies {
                        out.num_similarity_checks_skipped_for_copy_tracking_due_to_limit = permutations;
                        if self
                            .rewrites
                            .copies
                            .is_some_and(|copies| copies.source == CopySource::FromSetOfModifiedFilesAndAllSources)
                        {
                            let mut modified = work.collect(sources.iter().copied())?;
                            work.retain(&mut modified, |&src| {
                                !(self.items[src].emitted && self.items[src].change.kind() == ChangeKind::Modification)
                            })?;
                            if !limit_is_exceeded(modified.len(), destinations.len(), self.rewrites.limit) {
                                sources = modified;
                                limited = false;
                            }
                        }
                    } else {
                        out.num_similarity_checks_skipped_for_rename_tracking_due_to_limit = permutations;
                    }
                }
                if !limited {
                    let mut matrix = Vec::new();
                    work.reserve(&mut matrix, destinations.len().saturating_mul(sources.len().min(4)))?;
                    for &dst in &destinations {
                        work.poll(Stage::RenameCandidate, 0)?;
                        let mut best = [None; 4];
                        for (idx, &src) in sources.iter().enumerate() {
                            work.poll(Stage::RenameCandidate, idx + 1)?;
                            let threshold = if used[src] {
                                copy_score
                            } else if copies {
                                rename_score.min(copy_score)
                            } else {
                                rename_score
                            };
                            let score = self.estimate_similarity(
                                src,
                                dst,
                                threshold,
                                &mut signatures,
                                &mut span_indices,
                                work,
                                on_error,
                                out,
                                diff_cache,
                                objects,
                            )?;
                            // Git inserts even rejected (zero-score) and below-threshold comparisons. They affect
                            // which slots later candidates replace, and thus the stable ordering of equal scores.
                            let candidate = Candidate {
                                src,
                                dst,
                                score: score.unwrap_or_default(),
                                exact: false,
                                eligible: score.is_some_and(|score| score >= threshold),
                                name_score: filename(self.items[src].location(&self.path_backing))
                                    == filename(self.items[dst].location(&self.path_backing)),
                            };
                            let mut worst = 0;
                            for idx in 1..best.len() {
                                if candidate_rank(best[idx]) < candidate_rank(best[worst]) {
                                    worst = idx;
                                }
                            }
                            if candidate_rank(Some(candidate)) > candidate_rank(best[worst]) {
                                best[worst] = Some(candidate);
                            }
                        }
                        matrix.extend(best.into_iter().flatten().filter(|candidate| candidate.eligible));
                    }
                    work.sort_by(&mut matrix, |a, b| {
                        (b.score, b.name_score).cmp(&(a.score, a.name_score))
                    })?;
                    for candidate in &matrix {
                        work.tick(candidate.dst + 1)?;
                        if candidate.score >= rename_score && !used[candidate.src] && matches[candidate.dst].is_none() {
                            matches[candidate.dst] = Some(*candidate);
                            used[candidate.src] = true;
                        }
                    }
                    if copies {
                        for candidate in matrix {
                            work.tick(candidate.dst + 1)?;
                            if candidate.score >= copy_score
                                && (used[candidate.src] || candidate.score >= rename_score)
                                && matches[candidate.dst].is_none()
                            {
                                matches[candidate.dst] = Some(candidate);
                                used[candidate.src] = true;
                            }
                        }
                    }
                }
                Ok(())
            })();
            if let Some(check) = work.0.as_deref_mut() {
                // All controlled load errors abort. Release even a partial set
                // of signatures in bounded batches before propagating a stop.
                control::clear_with(&mut signatures, check);
            } else {
                for (item, data) in self.items.iter_mut().zip(signatures) {
                    item.emitted |= data.failed;
                }
            }
            result?;
        }
        let mut pairs = Vec::new();
        for dst in destinations {
            work.tick(dst + 1)?;
            if let Some(pair) = matches[dst] {
                work.push(&mut pairs, pair)?;
            }
        }
        Ok(pairs)
    }

    fn unique_basenames(
        &self,
        indices: &[usize],
        include: impl Fn(usize) -> bool,
        work: &mut Work<'_, '_>,
    ) -> Result<Basenames<'_>> {
        let mut names = if work.0.is_some() {
            Basenames::Sorted(Vec::new())
        } else {
            Basenames::Hashed(HashMap::new())
        };
        for &idx in indices {
            work.tick(idx + 1)?;
            if !include(idx) {
                continue;
            }
            let name = filename(self.items[idx].location(&self.path_backing));
            match &mut names {
                Basenames::Sorted(entries) => work.push(entries, (name, idx))?,
                Basenames::Hashed(entries) => {
                    entries
                        .entry(name)
                        .and_modify(|index| *index = None)
                        .or_insert(Some(idx));
                }
            }
        }
        if let Basenames::Sorted(entries) = &mut names {
            work.sort_paths(entries, |entry| entry.0)?;
        }
        Ok(names)
    }

    #[expect(clippy::too_many_arguments)]
    fn estimate_similarity(
        &self,
        src: usize,
        dst: usize,
        minimum_score: u16,
        signatures: &mut [SimilarityData],
        span_indices: &mut Vec<u32>,
        work: &mut Work<'_, '_>,
        on_error: &mut impl FnMut(&BStr, &T, gix_error::Error) -> Result<()>,
        out: &mut Outcome,
        diff_cache: &mut crate::blob::Platform,
        objects: &impl gix_object::FindObjectOrHeader,
    ) -> Result<Option<u16>> {
        if !self.items[src].change.entry_mode().is_blob() || !self.items[dst].change.entry_mode().is_blob() {
            return Ok(None);
        }
        out.num_similarity_checks += 1;
        let mut load = |idx: usize, kind, need_signature, cached: &mut SimilarityData| -> Result<()> {
            if cached.failed || cached.signature.is_some() {
                return Ok(());
            }
            let item = &self.items[idx];
            let path = item.location(&self.path_backing);
            let result = cached.load(
                &item.change,
                path,
                kind,
                need_signature,
                diff_cache,
                objects,
                span_indices,
                work,
            );
            if let Err(err) = result {
                on_error(path, &item.change, err)?;
                cached.failed = true;
            }
            Ok(())
        };
        let pair = [(src, ResourceKind::OldOrSource), (dst, ResourceKind::NewOrDestination)];
        for (idx, kind) in pair {
            load(idx, kind, false, &mut signatures[idx])?;
            if signatures[idx].failed {
                return Ok(None);
            }
        }
        let (Some(source_size), Some(destination_size)) = (signatures[src].size, signatures[dst].size) else {
            return Ok(None);
        };
        if (source_size == 0 || destination_size == 0) && !self.rewrites.track_empty {
            return Ok(None);
        }
        let max_size = source_size.max(destination_size) as u128;
        let delta = source_size.abs_diff(destination_size) as u128;
        if max_size * u128::from(MAX_SCORE - minimum_score) < delta * u128::from(MAX_SCORE) {
            return Ok(None);
        }
        for (idx, kind) in pair {
            load(idx, kind, true, &mut signatures[idx])?;
        }
        let (Some(source), Some(destination)) = (
            signatures[src].signature.as_ref().and_then(Option::as_ref),
            signatures[dst].signature.as_ref().and_then(Option::as_ref),
        ) else {
            return Ok(None);
        };
        Ok(Some(if source.size() == 0 && destination.size() == 0 {
            MAX_SCORE
        } else {
            source.try_similarity(destination, work)?
        }))
    }

    fn emit_pairs(
        &mut self,
        pairs: &[Candidate],
        cb: &mut impl FnMut(visit::Destination<'_, T>, Option<visit::Source<'_, T>>) -> Action,
        work: &mut Work<'_, '_>,
    ) -> Result<Action> {
        if pairs.is_empty() {
            return Ok(Action::Continue(()));
        }
        // Git labels the last destination of a removed source a rename, and earlier uses copies.
        let mut last_destination = work.collect(std::iter::repeat_n(None, self.items.len()))?;
        for pair in pairs {
            work.tick(pair.dst + 1)?;
            if !self.items[pair.src].emitted && pair.score >= minimum_score(self.rewrites.percentage) {
                last_destination[pair.src] = Some(pair.dst);
            }
        }
        for pair in pairs {
            work.tick(pair.dst + 1)?;
            let kind = if self.items[pair.src].change.kind() == ChangeKind::Deletion
                && last_destination[pair.src] == Some(pair.dst)
            {
                SourceKind::Rename
            } else {
                SourceKind::Copy
            };
            let similarity = (!pair.exact).then_some(Similarity(pair.score));
            if self.emit_pair(pair.src, pair.dst, kind, similarity, cb).is_break() {
                return Ok(Action::Break(()));
            }
        }
        Ok(Action::Continue(()))
    }

    fn emit_pair(
        &mut self,
        src: usize,
        dst: usize,
        kind: SourceKind,
        similarity: Option<Similarity>,
        cb: &mut impl FnMut(visit::Destination<'_, T>, Option<visit::Source<'_, T>>) -> Action,
    ) -> Action {
        let source = &self.items[src];
        let destination = &self.items[dst];
        let action = cb(
            visit::Destination {
                change: destination.change.clone(),
                location: destination.location(&self.path_backing),
            },
            Some(visit::Source {
                entry_mode: source.change.entry_mode(),
                id: source.change.id().filter(|id| !id.is_null()).map(ToOwned::to_owned),
                kind,
                location: source.location(&self.path_backing),
                change: &source.change,
                similarity,
            }),
        );
        self.items[dst].emitted = true;
        if self.items[src].change.kind() == ChangeKind::Deletion {
            self.items[src].emitted = true;
        }
        action
    }
}

enum Basenames<'a> {
    Hashed(HashMap<&'a BStr, Option<usize>>),
    Sorted(Vec<(&'a BStr, usize)>),
}

impl Basenames<'_> {
    /// Distinguish an absent name from a non-unique one for merge hints.
    fn get(&self, name: &BStr) -> Option<Option<usize>> {
        match self {
            Self::Hashed(names) => names.get(name).copied(),
            Self::Sorted(names) => {
                let idx = names.partition_point(|entry| entry.0 < name);
                let &(found, item) = names.get(idx)?;
                (found == name).then(|| names.get(idx + 1).is_none_or(|entry| entry.0 != name).then_some(item))
            }
        }
    }
}

fn filename(path: &BStr) -> &BStr {
    split_parent(path).1
}

fn split_parent(path: &BStr) -> (&BStr, &BStr) {
    path.rfind_byte(b'/').map_or((b"".as_bstr(), path), |idx| {
        (path[..idx].as_bstr(), path[idx + 1..].as_bstr())
    })
}

fn limit_is_exceeded(num_src: usize, num_dst: usize, limit: usize) -> bool {
    // Saturating both products can hide an exceeded limit; u128 holds them exactly on supported targets.
    let limit = limit as u128;
    (num_src as u128) * (num_dst as u128) > limit * limit
}

fn minimum_score(percentage: Option<f32>) -> u16 {
    (percentage.unwrap_or(1.0).clamp(0.0, 1.0) * f32::from(MAX_SCORE)) as u16
}

#[derive(Default)]
struct SimilarityData {
    failed: bool,
    size: Option<u64>,
    signature: Option<Option<Signature>>,
}

impl SimilarityData {
    #[expect(clippy::too_many_arguments)]
    fn load(
        &mut self,
        change: &impl Change,
        path: &BStr,
        kind: ResourceKind,
        need_signature: bool,
        diff_cache: &mut crate::blob::Platform,
        objects: &impl gix_object::FindObjectOrHeader,
        span_indices: &mut Vec<u32>,
        work: &mut Work<'_, '_>,
    ) -> Result<()> {
        if self.size.is_none() {
            self.size = diff_cache.similarity_size(change.id(), kind, objects)?;
        }
        // Worktree sizes are only comparable after applying clean filters.
        if need_signature || self.size.is_none() {
            let signature = if let Some(check) = work.0.as_deref_mut() {
                let Some(id) = change.id().filter(|id| !id.is_null()) else {
                    self.signature = Some(None);
                    return Ok(());
                };
                diff_cache.set_resource_controlled_raw(
                    id.to_owned(),
                    change.entry_mode().kind(),
                    path,
                    kind,
                    objects,
                    check,
                )?;
                let bytes = diff_cache.controlled_raw_bytes(kind)?;
                Some(Signature::from_raw(bytes, span_indices, work)?)
            } else {
                diff_cache.similarity_signature(change.id(), change.entry_mode().kind(), path, kind, objects)?
            };
            self.size = signature.as_ref().map(|s| s.size() as u64);
            self.signature = Some(signature);
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Candidate {
    src: usize,
    dst: usize,
    score: u16,
    name_score: bool,
    exact: bool,
    /// Rejected and below-threshold comparisons occupy matrix slots without becoming matches.
    eligible: bool,
}

fn candidate_rank(candidate: Option<Candidate>) -> Option<(bool, u16, bool)> {
    candidate.map(|candidate| (candidate.eligible, candidate.score, candidate.name_score))
}

#[cfg(test)]
mod limit_is_exceeded {
    use super::limit_is_exceeded;

    #[test]
    fn overflowing_products_are_compared_without_saturation() {
        for limit in [70_000, usize::MAX / 2] {
            assert!(
                limit_is_exceeded(limit + 1, limit + 1, limit),
                "candidate counts just above the limit must be rejected even when both products overflow usize"
            );
            assert!(
                !limit_is_exceeded(limit, limit, limit),
                "a product equal to the squared limit is allowed"
            );
            assert!(
                !limit_is_exceeded(limit - 1, limit, limit),
                "a product below the squared limit is allowed even when both products overflow usize"
            );
        }
    }

    #[test]
    fn maximum_counts_and_unbalanced_candidates() {
        assert!(
            !limit_is_exceeded(usize::MAX, usize::MAX, usize::MAX),
            "squaring the largest supported count must not overflow the comparison"
        );
        assert!(
            !limit_is_exceeded(0, usize::MAX, 1),
            "without sources there are no comparisons to limit"
        );
        assert!(
            limit_is_exceeded(usize::MAX, 1, 1),
            "the product, not the smaller candidate count, determines whether the limit is exceeded"
        );
    }
}
