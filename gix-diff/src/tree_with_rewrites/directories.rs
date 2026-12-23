use std::ops::Range;

use bstr::{BStr, ByteSlice};
use gix_error::{ErrorExt, Result};

use super::{Action, ChangeRef};
use crate::{
    blob::control::{self, BYTE_CHUNK},
    rewrites::{tracker::visit, work::Work},
    tree::visit::Change,
};

/// Buffers directory changes to infer directory renames from finalized file renames.
///
/// Inference runs after file matching and does not influence it. Only finalized file renames contribute,
/// not copies; directory object identity and similarity are not compared.
///
/// # Algorithm
///
/// 1. **Collect candidates.** Use [`push()`](Self::push) to buffer directory changes, including metadata
///    for modifications already emitted to the visitor. [`index_paths()`](Self::index_paths)
///    builds a path-sorted index for binary search, preserving the changes' insertion order for emission.
/// 2. **Count votes.** For each file rename, [`record_rename()`](Self::record_rename) looks up the source
///    and destination's immediate parent directories. If the source directory was deleted, increment
///    that directory pair's count by one, including existing destinations and the repository root.
///    Then ascend both paths together, but only if the current directory names match, and repeat.
///    Stop at the root, a mismatching name, or a source that wasn't deleted; do not skip missing
///    candidates to search higher ancestors. File names need not match.
///
///    For example, `old/sub/a` renamed to `new/sub/b` votes for `old/sub -> new/sub` and, because `sub`
///    matches, `old -> new`, provided both source directories were deleted. In contrast, `old/left/a` renamed to
///    `new/right/a` votes only for `old/left -> new/right`: differing directory names prevent ascent.
///
/// 3. **Choose destinations.** In [`emit()`](Self::emit), each source independently chooses the
///    destination with the highest vote count, provided it is the unique maximum. No absolute majority
///    is required. A tie, no votes, or a winner without directory metadata leaves the source unpaired.
///    Multiple sources may choose the same destination; there is no global one-to-one matching.
/// 4. **Emit changes.** Walk the buffered changes in insertion order. Replace each paired deletion with
///    a [`ChangeRef::Rewrite`] using the source and destination directory metadata, with `copy: false`
///    and no similarity score. Suppress the selected destinations' additions, since the rewrites
///    represent them, and emit all remaining additions and deletions unchanged. Modifications were
///    already emitted and are not repeated. Stop if the visitor requests cancellation.
#[derive(Default)]
pub(super) struct Directories {
    /// Directory changes with their ranges in `path_backing`, in insertion order.
    changes: Vec<(Change, Range<usize>)>,
    /// All directory paths, stored together to avoid allocating for each change.
    path_backing: Vec<u8>,
    /// Indices into `changes`, sorted by path for binary search without reordering emission.
    paths: Vec<usize>,
    /// One vote per supporting rename. Every changed parent except the repository
    /// root has a directory index. Keep votes flat so allocations are admissible.
    votes: Vec<(usize, Option<usize>)>,
}

impl Directories {
    pub fn push(&mut self, change: Change, location: &BStr, work: &mut Work<'_, '_>) -> Result {
        let start = self.path_backing.len();
        work.reserve(&mut self.path_backing, location.len())?;
        if let Some(check) = work.0.as_deref_mut() {
            for chunk in location.chunks(BYTE_CHUNK) {
                self.path_backing.extend_from_slice(chunk);
                check(control::Checkpoint {
                    stage: control::Stage::Copy,
                    processed: self.path_backing.len(),
                })
                .map_err(|e| e.raise())?;
            }
        } else {
            self.path_backing.extend_from_slice(location);
        }
        work.push(&mut self.changes, (change, start..self.path_backing.len()))
    }

    pub fn index_paths(&mut self, work: &mut Work<'_, '_>) -> Result {
        self.paths = work.collect(0..self.changes.len())?;
        work.sort_paths(&mut self.paths, |&idx| &self.path_backing[self.changes[idx].1.clone()])
    }

    fn find(&self, path: &BStr, deletion: bool) -> Option<usize> {
        let index = self
            .paths
            .binary_search_by(|&index| self.path_backing[self.changes[index].1.clone()].as_bstr().cmp(path))
            .ok()?;
        let index = self.paths[index];
        (matches!(self.changes[index].0, Change::Deletion { .. }) == deletion).then_some(index)
    }

    pub fn change<'a>(
        &mut self,
        dest: visit::Destination<'a, Change>,
        source: Option<visit::Source<'a, Change>>,
        work: &mut Work<'_, '_>,
    ) -> Result<ChangeRef<'a>> {
        let Some(source) = source else {
            return Ok(ChangeRef::from_tree_change(&dest.change, dest.location));
        };
        let copy = source.kind == visit::SourceKind::Copy;
        if !copy {
            self.record_rename(source.location, dest.location, work)?;
        }
        Ok(ChangeRef::Rewrite {
            source_location: source.location,
            source_entry_mode: source.entry_mode,
            source_id: match source.change {
                Change::Modification { previous_oid, .. } => *previous_oid,
                change => change.oid().to_owned(),
            },
            source_relation: source.change.relation(),
            entry_mode: dest.change.entry_mode(),
            id: dest.change.oid().to_owned(),
            relation: dest.change.relation(),
            similarity: source.similarity,
            location: dest.location,
            copy,
        })
    }

    fn record_rename(&mut self, source_path: &BStr, dest_path: &BStr, work: &mut Work<'_, '_>) -> Result {
        let (Some((mut source, _)), Some((mut dest, _))) = (split_parent(source_path), split_parent(dest_path)) else {
            return Ok(());
        };
        while let Some(source_index) = self.find(source, true) {
            let dest_index = self.find(dest, false);
            work.push(&mut self.votes, (source_index, dest_index))?;
            work.tick(self.votes.len())?;

            // Like Git, infer ancestors only while their relative directory suffixes agree.
            let (Some((source_parent, source_name)), Some((dest_parent, dest_name))) =
                (split_parent(source), split_parent(dest))
            else {
                break;
            };
            if source_name != dest_name {
                break;
            }
            (source, dest) = (source_parent, dest_parent);
        }
        Ok(())
    }

    pub fn emit(&mut self, mut visit: impl FnMut(ChangeRef<'_>) -> Action, work: &mut Work<'_, '_>) -> Result {
        work.sort_by(&mut self.votes, Ord::cmp)?;
        let slots = if self.votes.is_empty() { 0 } else { self.changes.len() };
        let mut renames = work.collect(std::iter::repeat_n(None, slots))?;
        let mut destinations = work.collect(std::iter::repeat_n(false, slots))?;
        let mut pos = 0;
        while let Some(&(source, _)) = self.votes.get(pos) {
            let (mut max, mut winner) = (0, None);
            while let Some(&(src, dest)) = self.votes.get(pos)
                && src == source
            {
                let start = pos;
                while self.votes.get(pos) == Some(&(source, dest)) {
                    pos += 1;
                    work.tick(pos)?;
                }
                let count = pos - start;
                if count >= max {
                    winner = if count == max { None } else { dest };
                    max = count;
                }
            }
            if let Some(dest) = winner {
                renames[source] = Some(dest);
                destinations[dest] = true;
            }
        }

        for (index, (change, location)) in self.changes.iter().enumerate() {
            work.tick(index + 1)?;
            if destinations.get(index) == Some(&true) || matches!(change, Change::Modification { .. }) {
                continue;
            }
            let change = match renames.get(index).copied().flatten() {
                Some(dest) => {
                    let (dest, dest_location) = &self.changes[dest];
                    ChangeRef::Rewrite {
                        source_location: self.path_backing[location.clone()].as_bstr(),
                        source_entry_mode: change.entry_mode(),
                        source_relation: change.relation(),
                        source_id: change.oid().to_owned(),
                        similarity: None,
                        entry_mode: dest.entry_mode(),
                        id: dest.oid().to_owned(),
                        location: self.path_backing[dest_location.clone()].as_bstr(),
                        relation: dest.relation(),
                        copy: false,
                    }
                }
                None => ChangeRef::from_tree_change(change, self.path_backing[location.clone()].as_bstr()),
            };
            if visit(change).is_break() {
                break;
            }
        }
        Ok(())
    }
}

fn split_parent(path: &BStr) -> Option<(&BStr, &BStr)> {
    if path.is_empty() {
        return None;
    }
    Some(match path.rfind_byte(b'/') {
        Some(slash) => (path[..slash].as_bstr(), path[slash + 1..].as_bstr()),
        None => (b"".as_bstr(), path),
    })
}
