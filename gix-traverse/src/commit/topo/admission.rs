use std::{mem::size_of, sync::Arc};

use gix_error::{OptionExt, Result, ResultExt, bail, message, validation};
use gix_hash::ObjectId;
use gix_revwalk::PriorityQueue;

use super::{Commit, CommitIdx};

/// Cooperative accounting for the finite controlled topological traversal.
/// The owner must retain each reservation until its matching release.
pub trait Budget: Send + Sync {
    /// Check cancellation and the original absolute deadline.
    fn check(&self) -> Result;
    /// Admit backing bytes before any controlled traversal allocation.
    fn reserve(&self, bytes: usize) -> Result;
    /// Release a reservation after all backing allocations were destroyed.
    fn release(&self, bytes: usize);
}

/// Preflight bounds from an exhaustive physical commit inventory, not timestamps.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Complete reachable commit count, including all parents of retained tips.
    pub commits: usize,
    /// Sum of all physical parent edges in that inventory.
    pub edges: usize,
    /// Fixed caller-bounded Find buffer capacity. Find must never grow it.
    pub buffer_bytes: usize,
}

pub(in crate::commit) struct State {
    budget: Arc<dyn Budget>,
    pub(super) limits: Limits,
    bytes: usize,
}

impl State {
    pub(super) fn new(budget: Arc<dyn Budget>, limits: Limits) -> Result<Self> {
        budget.check()?;
        if limits.commits == 0
            || limits.commits > 1_000_000
            || limits.edges > 10_000_000
            || limits.buffer_bytes == 0
            || limits.buffer_bytes > 128 * 1024 * 1024
        {
            bail!(validation("invalid controlled topological traversal limits"));
        }
        let bytes = allocation_bound(limits).ok_or_raise(|| validation("topological allocation overflow"))?;
        budget.reserve(bytes)?;
        Ok(Self { budget, limits, bytes })
    }

    pub(super) fn check(&self) -> Result {
        self.budget.check()
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.budget.release(self.bytes);
    }
}

impl<Find, Predicate> crate::commit::Topo<Find, Predicate> {
    pub(super) fn check_admission(&self) -> Result {
        self.admission.as_deref().map_or(Ok(()), State::check)
    }

    pub(super) fn reserve_admitted(&mut self) -> Result {
        let Some(admission) = &self.admission else {
            return Ok(());
        };
        admission.check()?;
        let limits = admission.limits;
        self.commits
            .try_reserve_exact(limits.commits)
            .or_raise(|| message("could not allocate admitted commits"))?;
        // HashTable::entry may reserve a slot before we can reject a vacant entry at the limit.
        self.commit_idx_by_id
            .try_reserve(limits.commits + 1, |_| {
                unreachable!("a new walk has no commits to rehash")
            })
            .map_err(|_| message("could not allocate admitted commit index"))?;
        self.parents_pool
            .try_reserve_exact(limits.edges)
            .or_raise(|| message("could not allocate admitted parent edges"))?;
        self.explore_queue
            .try_reserve_exact(limits.commits)
            .or_raise(|| message("could not allocate admitted exploration queue"))?;
        self.indegree_queue
            .try_reserve_exact(limits.commits)
            .or_raise(|| message("could not allocate admitted indegree queue"))?;
        self.topo_queue.try_reserve_exact(limits.commits)?;
        self.buf
            .try_reserve_exact(limits.buffer_bytes)
            .or_raise(|| message("could not allocate admitted commit buffer"))?;
        admission.check()
    }
}

fn allocation_bound(limits: Limits) -> Option<usize> {
    // One dense commit array and one hash index with a control byte per bucket.
    let buckets = limits
        .commits
        .checked_add(1)?
        .checked_mul(2)?
        .checked_next_power_of_two()?;
    let index = buckets.checked_mul(size_of::<CommitIdx>() + 1)?;
    let commits = limits.commits.checked_mul(size_of::<Commit>())?;
    let walks = PriorityQueue::<u64, CommitIdx>::bytes_for_capacity(limits.commits)?.checked_mul(2)?;
    let topo = PriorityQueue::<i64, CommitIdx>::bytes_for_capacity(limits.commits)?
        .max(limits.commits.checked_mul(size_of::<(i64, CommitIdx)>())?);
    // Each physical edge is cached once. Both temporary indices and returned parent ids can
    // spill from SmallVec; allow for power-of-two growth and overlap with the old allocation.
    let edges = limits
        .edges
        .checked_mul(size_of::<CommitIdx>() + 3 * (size_of::<CommitIdx>() + size_of::<ObjectId>()))?;
    index
        .checked_add(commits)?
        .checked_add(walks)?
        .checked_add(topo)?
        .checked_add(edges)?
        .checked_add(limits.buffer_bytes)?
        // Bounded root indices, initial stable sort, hash-table padding and shared state.
        .checked_add(64 * 1024)
}
