use gix_diff::blob::InternedInput;
use gix_diff::blob::byte_input::OwnedByteInput;
use gix_diff::blob::control::{BYTE_CHUNK, Cancelled, Check, Checkpoint, Stage, try_line_ranges};
#[cfg(test)]
use gix_diff::blob::sources::byte_lines;
use gix_hash::ObjectId;

fn poll(check: &mut Check<'_>, stage: Stage, processed: usize) -> Result<(), Cancelled> {
    check(Checkpoint { stage, processed })
}

fn equal(left: &[u8], right: &[u8], check: &mut Check<'_>) -> Result<bool, Cancelled> {
    if left.len() != right.len() {
        return Ok(false);
    }
    for (n, (left, right)) in left.chunks(BYTE_CHUNK).zip(right.chunks(BYTE_CHUNK)).enumerate() {
        let same = left == right;
        poll(check, Stage::Equal, n * BYTE_CHUNK + left.len())?;
        if !same {
            return Ok(false);
        }
    }
    Ok(true)
}

fn extend<T: Copy>(out: &mut Vec<T>, src: &[T], check: &mut Check<'_>) -> Result<(), Cancelled> {
    gix_diff::blob::control::try_reserve(out, src.len(), check)?;
    for (n, chunk) in src.chunks(1024).enumerate() {
        out.extend_from_slice(chunk);
        poll(check, Stage::Copy, n * 1024 + chunk.len())?;
    }
    Ok(())
}

const HISTORY_TOKEN_BUDGET_BYTES: usize = 64 * 1024 * 1024;
// Bound optional historical owners as well as logical byte weight. Current
// required inputs retain their separate credit; this never truncates attribution.
const HISTORY_TOKEN_BUDGET_COUNT: usize = 1024;
const LINE_WEIGHT_OVERHEAD_BYTES: usize = 64;

pub(super) struct PreparedView<'a> {
    pub input: &'a InternedInput<Vec<u8>>,
    pub trimmed: (usize, usize),
    prefix: usize,
    suffix: usize,
}

impl PreparedView<'_> {
    /// Myers removes the common prefix and then the common suffix. A pure
    /// insertion/deletion or a one-line substitution needs no search. Require
    /// both sides to be immovable under the line sliders, including at a
    /// trimmed EOF. Repeated context must still use the full postprocessor.
    pub fn fixed_edit(&self, (old, new): (usize, usize)) -> Option<gix_diff::blob::Hunk> {
        let start = self.prefix;
        let old_end = self.input.before.len() - self.suffix;
        let new_end = self.input.after.len() - self.suffix;
        if old.checked_sub(old_end)? != new.checked_sub(new_end)? || old.max(new) >= i32::MAX as usize {
            return None;
        }
        let before = &self.input.before[..old];
        let after = &self.input.after[..new];
        match (old_end - start, new_end - start) {
            (0, 0) => return None,
            (0, _) | (_, 0) => {}
            (1, 1) if before[start] != after[start] => {}
            _ => return None,
        }
        let fixed = |lines: &[gix_diff::blob::Token], end| {
            start == end
                || ((start == 0 || lines[start - 1] != lines[end - 1])
                    && (end == lines.len() || lines[start] != lines[end]))
        };
        (fixed(before, old_end) && fixed(after, new_end)).then_some(gix_diff::blob::Hunk {
            before: start as u32..old_end as u32,
            after: start as u32..new_end as u32,
        })
    }
}

/// Query-local preparation retaining complete byte-identical lines for reuse.
/// The diff view separately matches Git's zero-context common-tail trimming.
#[derive(Default)]
pub(super) struct PreparedInput {
    parent_id: Option<ObjectId>,
    // A cold child was interned alone, so its distinct owner count and
    // weight are exact. A linear advance has no such proof.
    child: Option<(ObjectId, usize, usize)>,
    shared_prefix: usize,
    input: OwnedByteInput,
    offsets: Vec<usize>,
    spare_offsets: Vec<usize>,
    retained_bytes: usize,
    reuse_runs: bool,
    reused_run_lines: usize,
    current_input_credit: bool,
    current_pair_weight: usize,
    resets: usize,
    credited_pairs: usize,
}

impl PreparedInput {
    pub(super) fn retain_backings(&self, check: &mut Check<'_>) -> Result<(), Cancelled> {
        gix_diff::blob::control::retain_vec(&self.offsets, check)?;
        gix_diff::blob::control::retain_vec(&self.spare_offsets, check)?;
        self.input.retain_backings(check)
    }
    pub(super) fn clear_with_control(&mut self, check: &mut Check<'_>) {
        self.invalidate();
        self.input.clear_with_control(check);
    }
    pub(super) fn with_current_input_credit(mut self) -> Self {
        self.current_input_credit = true;
        self
    }

    pub(super) fn with_unchanged_runs(mut self) -> Self {
        self.reuse_runs = true;
        self
    }

    #[cfg(test)]
    pub(super) fn reused_run_lines(&self) -> usize {
        self.reused_run_lines
    }

    #[cfg(test)]
    pub(super) fn resets(&self) -> usize {
        self.resets
    }

    #[cfg(test)]
    pub(super) fn credited_pairs(&self) -> usize {
        self.credited_pairs
    }

    pub(super) fn invalidate(&mut self) {
        self.parent_id = None;
        self.child = None;
        self.shared_prefix = 0;
    }

    #[cfg(test)]
    pub(super) fn prepare(
        &mut self,
        parent_id: ObjectId,
        parent: &[u8],
        suspect_id: ObjectId,
        suspect: &[u8],
    ) -> (&InternedInput<Vec<u8>>, (usize, usize)) {
        let view = self
            .try_prepare(parent_id, parent, suspect_id, suspect, &mut |_| Ok(()))
            .expect("uncontrolled check never fails");
        (view.input, view.trimmed)
    }

    pub(super) fn try_prepare(
        &mut self,
        parent_id: ObjectId,
        parent: &[u8],
        suspect_id: ObjectId,
        suspect: &[u8],
        check: &mut Check<'_>,
    ) -> Result<PreparedView<'_>, Cancelled> {
        self.reused_run_lines = 0;
        // Bound history retention, allowing the current pair's actual input on
        // top of this budget. A merge, rename or traversal jump may miss reuse.
        // Both views are complete, even when the previous diff trimmed its tail.
        // Consume the hints before fallible work; only a finished pair may restore them.
        let linear = self.parent_id == Some(suspect_id);
        let mut child = self.child.filter(|(id, _, _)| *id == suspect_id && !linear);
        // A sibling may credit only distinct owners proven to belong to the
        // child, never bytes or tokens that belonged solely to its old parent.
        let (current_count, weight) = child.map_or(
            (
                self.input.before.len() + self.input.after.len(),
                self.current_pair_weight,
            ),
            |(_, count, bytes)| (count, bytes),
        );
        let current_weight = if self.current_input_credit { weight } else { 0 };
        let old_prefix = self.shared_prefix;
        self.invalidate();
        if (linear || child.is_some())
            && self.retained_bytes > HISTORY_TOKEN_BUDGET_BYTES
            && self.retained_bytes.saturating_sub(current_weight) <= HISTORY_TOKEN_BUDGET_BYTES
        {
            self.credited_pairs += 1;
        }
        let mut reusable = old_prefix;
        if !(linear || child.is_some())
            || self.retained_bytes.saturating_sub(current_weight) > HISTORY_TOKEN_BUDGET_BYTES
            || self.input.interner.num_tokens() as usize > HISTORY_TOKEN_BUDGET_COUNT + current_count
        {
            reusable = 0;
            self.resets += 1;
            self.clear_with_control(check);
            self.retained_bytes = 0;
            self.offsets.clear();
            gix_diff::blob::control::try_push(&mut self.offsets, 0, check)?;
            let mut position = 0;
            for range in try_line_ranges(suspect, check)? {
                let line = &suspect[range];
                let token = self.try_intern(line, check)?;
                gix_diff::blob::control::try_push(self.input.sequences_mut().1, token, check)?;
                position += line.len();
                gix_diff::blob::control::try_push(&mut self.offsets, position, check)?;
            }
            child = Some((
                suspect_id,
                self.input.interner.num_tokens() as usize,
                self.retained_bytes,
            ));
        } else if linear {
            // The last parent is the current suspect in a linear traversal.
            let (before, after) = self.input.sequences_mut();
            std::mem::swap(before, after);
            child = Some((suspect_id, 0, 0));
        } else {
            // Another parent of the same child. Keep the token orientation;
            // the child's offsets are in the previous pair's spare buffer.
            std::mem::swap(&mut self.offsets, &mut self.spare_offsets);
        }

        let common = try_common_prefix(parent, suspect, check)?;
        let mut prefix_lines = self.offsets.partition_point(|&end| end <= common) - 1;
        // An unterminated final line is not shared if the other side appends
        // bytes to it, even when the entire shorter file is a byte prefix.
        if prefix_lines == self.input.after.len()
            && prefix_lines != 0
            && common < parent.len()
            && suspect.last() != Some(&b'\n')
        {
            prefix_lines -= 1;
        }
        let prefix_bytes = self.offsets[prefix_lines];
        let common_tail = try_common_suffix(parent, suspect, check)?;
        let suffix_bytes = common_tail
            .min(parent.len() - prefix_bytes)
            .min(suspect.len() - prefix_bytes);
        let suffix_begin = suspect.len() - suffix_bytes;
        let mut suffix_line = self
            .offsets
            .partition_point(|&start| start < suffix_begin)
            .min(self.input.after.len());
        let mut parent_suffix = parent.len() - (suspect.len() - self.offsets[suffix_line]);
        // The matching suffix can begin in the middle of the parent's line.
        // After skipping that first line, every remaining boundary is shared.
        if suffix_line < self.input.after.len() && parent_suffix != 0 && parent[parent_suffix - 1] != b'\n' {
            suffix_line += 1;
            parent_suffix = parent.len() - (suspect.len() - self.offsets[suffix_line]);
        }

        let (before, after) = self.input.sequences_mut();
        // In either orientation the scratch vectors still contain the last
        // pair's exact common prefix. Keep only the intersection of both proofs.
        let keep = reusable.min(prefix_lines);
        before.truncate(keep);
        extend(before, &after[keep..prefix_lines], check)?;
        let kept_offsets = (keep + 1).min(self.spare_offsets.len());
        self.spare_offsets.truncate(kept_offsets);
        extend(
            &mut self.spare_offsets,
            &self.offsets[kept_offsets..prefix_lines + 1],
            check,
        )?;
        let mut position = prefix_bytes;
        let mut nearby = prefix_lines;
        while position < parent_suffix {
            let len = try_line_len(&parent[position..parent_suffix], check)?;
            let line = &parent[position..position + len];
            // Small separated edits need not re-intern the unchanged lines
            // between them. This is only a lookup hint: reuse requires exact
            // byte equality, and the complete diff still chooses attribution.
            let end = (nearby + 8).min(suffix_line);
            let mut found = None;
            for (offset, &token) in self.input.after[nearby..end].iter().enumerate() {
                if equal(self.input.interner[token].as_slice(), line, check)? {
                    found = Some(offset);
                    break;
                }
            }
            let token = if let Some(offset) = found {
                let first = nearby + offset;
                if self.reuse_runs {
                    // Confirm a whole byte-identical run in the immutable
                    // source, then reuse only complete upstream line tokens.
                    let source_start = self.offsets[first];
                    let matched = try_common_prefix(
                        &parent[position..parent_suffix],
                        &suspect[source_start..self.offsets[suffix_line]],
                        check,
                    )?;
                    let mut end = self.offsets.partition_point(|&end| end <= source_start + matched) - 1;
                    if end == self.input.after.len()
                        && position + matched < parent_suffix
                        && suspect.last() != Some(&b'\n')
                    {
                        end -= 1;
                    }
                    let (before, after) = self.input.sequences_mut();
                    extend(before, &after[first..end], check)?;
                    let ends = &self.offsets[first + 1..=end];
                    gix_diff::blob::control::try_reserve(&mut self.spare_offsets, ends.len(), check)?;
                    for chunk in ends.chunks(1024) {
                        self.spare_offsets
                            .extend(chunk.iter().map(|&end| position + (end - source_start)));
                        poll(check, Stage::Copy, self.spare_offsets.len())?;
                    }
                    position += self.offsets[end] - source_start;
                    self.reused_run_lines += end - first;
                    nearby = end;
                    // The exact byte comparison and complete source boundaries
                    // above validate the whole run. Discover the next line only
                    // at its end, without scanning or materializing skipped lines.
                    continue;
                }
                nearby = first + 1;
                self.input.after[nearby - 1]
            } else {
                self.try_intern(line, check)?
            };
            gix_diff::blob::control::try_push(self.input.sequences_mut().0, token, check)?;
            position += line.len();
            gix_diff::blob::control::try_push(&mut self.spare_offsets, position, check)?;
        }
        let (before, after) = self.input.sequences_mut();
        extend(before, &after[suffix_line..], check)?;
        let suspect_suffix = self.offsets[suffix_line];
        let ends = &self.offsets[suffix_line + 1..];
        gix_diff::blob::control::try_reserve(&mut self.spare_offsets, ends.len(), check)?;
        for chunk in ends.chunks(1024) {
            self.spare_offsets
                .extend(chunk.iter().map(|&end| parent_suffix + (end - suspect_suffix)));
            poll(check, Stage::Copy, self.spare_offsets.len())?;
        }
        std::mem::swap(&mut self.offsets, &mut self.spare_offsets);
        // The current pair is already required for diffing. Its conservative
        // line-data/entry weight must not force history eviction on every edge
        // when a single input exceeds the historical-retention budget. Recheck
        // the remaining history at the next edge, before interning its parent.
        self.current_pair_weight = parent.len().saturating_add(suspect.len()).saturating_add(
            self.input
                .before
                .len()
                .saturating_add(self.input.after.len())
                .saturating_mul(LINE_WEIGHT_OVERHEAD_BYTES),
        );

        let trimmed = try_trim_bytes(parent, common_tail, check)?;
        let parent_lines = self.offsets.partition_point(|&end| end <= parent.len() - trimmed) - 1;
        let suspect_lines = self
            .spare_offsets
            .partition_point(|&end| end <= suspect.len() - trimmed)
            - 1;
        self.parent_id = Some(parent_id);
        self.child = child;
        self.shared_prefix = prefix_lines;
        Ok(PreparedView {
            input: &self.input,
            trimmed: (parent_lines, suspect_lines),
            prefix: prefix_lines,
            suffix: self.input.after.len() - suffix_line,
        })
    }

    fn try_intern(&mut self, line: &[u8], check: &mut Check<'_>) -> Result<gix_diff::blob::Token, Cancelled> {
        let previous_count = self.input.interner.num_tokens();
        let token = match self.input.try_intern(line, check) {
            Ok(token) => token,
            Err(error) => {
                self.retained_bytes = 0;
                return Err(error);
            }
        };
        if token.0 == previous_count {
            // Account for owned line data, its Vec, allocator and table entry.
            self.retained_bytes = self
                .retained_bytes
                .saturating_add(line.len().saturating_add(LINE_WEIGHT_OVERHEAD_BYTES));
        }
        Ok(token)
    }
}

pub(super) fn try_common_tail_to_trim(before: &[u8], after: &[u8], check: &mut Check<'_>) -> Result<usize, Cancelled> {
    if before.len().min(after.len()) < 1024 {
        return Ok(0);
    }
    let common = try_common_suffix(before, after, check)?;
    try_trim_bytes(before, common, check)
}

fn try_trim_bytes(parent: &[u8], common_tail: usize, check: &mut Check<'_>) -> Result<usize, Cancelled> {
    // Git's xdi_diff() removes equal 1024-byte tail blocks, then recovers
    // through the first LF. Using a longest common suffix instead changes
    // occurrence counts and slider EOF context, and can change blame.
    let matched = common_tail / 1024 * 1024;
    let tail = &parent[parent.len() - matched..];
    let mut recovered = matched;
    for (n, chunk) in tail.chunks(BYTE_CHUNK).enumerate() {
        let found = chunk.iter().position(|&b| b == b'\n');
        poll(check, Stage::Common, n * BYTE_CHUNK + chunk.len())?;
        if let Some(offset) = found {
            recovered = n * BYTE_CHUNK + offset + 1;
            break;
        }
    }
    Ok(matched - recovered)
}

fn try_line_len(bytes: &[u8], check: &mut Check<'_>) -> Result<usize, Cancelled> {
    for (n, chunk) in bytes.chunks(BYTE_CHUNK).enumerate() {
        if let Some(offset) = chunk.iter().position(|&byte| byte == b'\n') {
            let end = n * BYTE_CHUNK + offset + 1;
            poll(check, Stage::Tokenize, end)?;
            return Ok(end);
        }
        poll(check, Stage::Tokenize, n * BYTE_CHUNK + chunk.len())?;
    }
    Ok(bytes.len())
}

fn try_common_prefix(left: &[u8], right: &[u8], check: &mut Check<'_>) -> Result<usize, Cancelled> {
    poll(check, Stage::Common, 0)?;
    let mut count = 0;
    for (left, right) in left.chunks(BYTE_CHUNK).zip(right.chunks(BYTE_CHUNK)) {
        let blocks = left
            .as_chunks::<256>()
            .0
            .iter()
            .zip(right.as_chunks::<256>().0)
            .take_while(|(a, b)| a == b)
            .count();
        let prefix = blocks * 256;
        let matched = prefix
            + left[prefix..]
                .iter()
                .zip(&right[prefix..])
                .take_while(|(a, b)| a == b)
                .count();
        count += matched;
        poll(check, Stage::Common, count)?;
        if matched != left.len().min(right.len()) {
            break;
        }
    }
    poll(check, Stage::Common, count)?;
    Ok(count)
}

fn try_common_suffix(left: &[u8], right: &[u8], check: &mut Check<'_>) -> Result<usize, Cancelled> {
    poll(check, Stage::Common, 0)?;
    let mut count = 0;
    for (left, right) in left.rchunks(BYTE_CHUNK).zip(right.rchunks(BYTE_CHUNK)) {
        let blocks = left
            .rchunks_exact(256)
            .zip(right.rchunks_exact(256))
            .take_while(|(a, b)| a == b)
            .count();
        let prefix = blocks * 256;
        let matched = prefix
            + left[..left.len() - prefix]
                .iter()
                .rev()
                .zip(right[..right.len() - prefix].iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
        count += matched;
        poll(check, Stage::Common, count)?;
        if matched != left.len().min(right.len()) {
            break;
        }
    }
    poll(check, Stage::Common, count)?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gix_diff::blob::{Algorithm, Diff};

    fn check(prepared: &mut PreparedInput, parent: &[u8], suspect: &[u8]) -> gix_error::TestResult {
        let parent_id = gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Blob, parent)?;
        let suspect_id = gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Blob, suspect)?;
        let view = prepared
            .try_prepare(parent_id, parent, suspect_id, suspect, &mut |_| Ok(()))
            .unwrap();
        let input = view.input;
        let expected = InternedInput::new(parent, suspect);
        for limits in [view.trimmed, (input.before.len(), input.after.len())] {
            if let Some(hunk) = view.fixed_edit(limits) {
                let before = &input.before[..limits.0];
                let after = &input.after[..limits.1];
                let diff = Diff::try_compute_with(
                    Algorithm::Myers,
                    before,
                    after,
                    input.interner.num_tokens(),
                    &mut |_| Ok(()),
                )
                .unwrap()
                .try_postprocess_lines_with(before, after, &input.interner, &mut |_| Ok(()))
                .unwrap();
                assert_eq!(diff.hunks().collect::<Vec<_>>(), [hunk]);
            }
        }
        assert_eq!(
            input
                .before
                .iter()
                .map(|&token| input.interner[token].as_slice())
                .collect::<Vec<_>>(),
            byte_lines(parent).collect::<Vec<_>>(),
            "parent token boundaries must equal the upstream tokenizer"
        );
        assert_eq!(
            input
                .after
                .iter()
                .map(|&token| input.interner[token].as_slice())
                .collect::<Vec<_>>(),
            byte_lines(suspect).collect::<Vec<_>>(),
            "suspect token boundaries must equal the upstream tokenizer"
        );
        for algorithm in [Algorithm::Myers, Algorithm::MyersMinimal, Algorithm::Histogram] {
            let mut actual = Diff::compute(algorithm, input);
            actual.postprocess_lines(input);
            let mut reference = Diff::compute(algorithm, &expected);
            reference.postprocess_lines(&expected);
            assert_eq!(
                actual.hunks().collect::<Vec<_>>(),
                reference.hunks().collect::<Vec<_>>(),
                "full-input {algorithm:?} diff and sliders must be unchanged"
            );
        }
        let mut expected_offsets = vec![0];
        for line in byte_lines(parent) {
            expected_offsets.push(expected_offsets.last().copied().expect("the zero offset is present") + line.len());
        }
        assert_eq!(
            prepared.offsets, expected_offsets,
            "reused offsets retain complete parent line boundaries"
        );
        Ok(())
    }

    #[test]
    fn all_short_line_endings_and_repeated_lines_match_full_preparation() -> gix_error::TestResult {
        let mut texts = vec![Vec::new()];
        for length in 1..=4 {
            for mut value in 0..3usize.pow(length) {
                let mut text = Vec::new();
                for _ in 0..length {
                    text.push(b"a\n\r"[value % 3]);
                    value /= 3;
                }
                texts.push(text);
            }
        }
        for suspect in &texts {
            for parent in &texts {
                for mut prepared in [
                    PreparedInput::default(),
                    PreparedInput::default().with_unchanged_runs(),
                    PreparedInput::default().with_current_input_credit(),
                    PreparedInput::default()
                        .with_unchanged_runs()
                        .with_current_input_credit(),
                ] {
                    check(&mut prepared, parent, suspect)?;
                    // Traverse the same edge backwards to exercise identity-bound
                    // token reuse, not just the first pair's initialization.
                    check(&mut prepared, suspect, parent)?;
                }
            }
        }
        Ok(())
    }

    #[test]
    fn long_lines_repeated_context_jumps_and_budget_reset_match_full_preparation() -> gix_error::TestResult {
        for mut prepared in [
            PreparedInput::default(),
            PreparedInput::default().with_unchanged_runs(),
            PreparedInput::default().with_current_input_credit(),
            PreparedInput::default()
                .with_unchanged_runs()
                .with_current_input_credit(),
        ] {
            for size in [255, 256, 257, 511, 512, 513, 1023, 1024, 1025, 2047, 2048, 2049] {
                let mut before = vec![b'x'; size];
                before.extend_from_slice(b"\r\na\na\n\xff\nlast");
                let mut after = before.clone();
                after.splice(size / 2..size / 2 + 1, b"\nnew\n".iter().copied());
                check(&mut prepared, &before, &after)?;
                check(&mut prepared, &after, &before)?;
                prepared.retained_bytes = HISTORY_TOKEN_BUDGET_BYTES + prepared.current_pair_weight + 1;
                check(&mut prepared, &before, &after)?;
                check(&mut prepared, b"unrelated\n", b"branch\n")?;
            }
        }
        Ok(())
    }

    #[test]
    fn sibling_and_linear_views_keep_only_proven_prefixes() -> gix_error::TestResult {
        let mut input = PreparedInput::default()
            .with_unchanged_runs()
            .with_current_input_credit();
        let mut child = b"a\r\nb\nc\n\xff\n".to_vec();
        child.extend_from_slice(&b"tail\n".repeat(513));
        child.extend_from_slice(b"unterminated");
        let first = [b"a\r\nb\nc\nother\n".as_slice(), &child[9..]].concat();
        let second = [b"a\r\nshort\n".as_slice(), &child[5..]].concat();
        let third = [second.as_slice(), b"-more"].concat();
        check(&mut input, &first, &child)?;
        check(&mut input, &second, &child)?;
        check(&mut input, &third, &second)?;
        check(&mut input, b"", &second)?;
        check(&mut input, b"empty\n", b"")?;
        assert_eq!(input.resets(), 1);
        input.invalidate();
        check(&mut input, &child, b"empty\n")?;
        assert_eq!(input.resets(), 2);
        let id = |bytes: &[u8]| gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Blob, bytes);
        assert!(
            input
                .try_prepare(id(&first)?, &first, id(b"empty\n")?, b"empty\n", &mut |event| {
                    if event.stage == Stage::Common {
                        Err(Cancelled)
                    } else {
                        Ok(())
                    }
                })
                .is_err()
        );
        check(&mut input, &first, b"empty\n")?;
        assert_eq!(input.resets(), 3, "a cancelled pair cannot seed another view");
        Ok(())
    }

    #[test]
    fn sibling_does_not_credit_evicted_parent_owners() -> gix_error::TestResult {
        use std::io::Write;

        let mut input = PreparedInput::default().with_current_input_credit();
        let id = |bytes: &[u8]| gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Blob, bytes);
        let child = b"child\n";
        let mut distinct = Vec::new();
        for n in 0..=HISTORY_TOKEN_BUDGET_COUNT {
            writeln!(distinct, "{n}")?;
        }
        input.prepare(id(&distinct)?, &distinct, id(child)?, child);
        check(&mut input, b"small\n", child)?;
        assert_eq!(input.input.interner.num_tokens(), 2);
        let large = vec![b'x'; HISTORY_TOKEN_BUDGET_BYTES + 1];
        input.prepare(id(&large)?, &large, id(child)?, child);
        check(&mut input, b"last\n", child)?;
        assert_eq!(input.input.interner.num_tokens(), 2);
        Ok(())
    }

    #[test]
    fn native_tail_view_keeps_complete_inputs_for_the_next_edge() -> gix_error::TestResult {
        let mut parent = b"a\nb\n".to_vec();
        parent.extend(std::iter::repeat_n(b'z', 1019));
        parent.push(b'\n');
        let mut suspect = b"a\nb\nx\n".to_vec();
        suspect.extend_from_slice(&parent);
        let parent_id = gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Blob, &parent)?;
        let suspect_id = gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Blob, &suspect)?;
        let mut prepared = PreparedInput::default();
        let (input, limits) = prepared.prepare(parent_id, &parent, suspect_id, &suspect);
        assert_eq!(limits, (1, 4), "Git recovers the first LF from the matching 1 KiB tail");
        assert_eq!(
            (input.before.len(), input.after.len()),
            (3, 6),
            "reuse retains the full inputs"
        );
        check(&mut prepared, &suspect, &parent)?;
        Ok(())
    }

    #[test]
    fn separated_edits_reuse_complete_runs_without_extending_an_unterminated_line() -> gix_error::TestResult {
        let mut context = Vec::new();
        for index in 0..1024 {
            context.extend_from_slice(format!("same-{index}\r\nrepeat\n").as_bytes());
            context.extend_from_slice(b"\xff\n");
        }
        for terminated in [false, true] {
            let mut suspect = b"new header\n".to_vec();
            suspect.extend_from_slice(&context);
            suspect.extend_from_slice(b"last");
            let mut parent = b"old header\n".to_vec();
            parent.extend_from_slice(&context);
            parent.extend_from_slice(b"last-extended");
            if terminated {
                suspect.push(b'\n');
                parent.push(b'\n');
            }

            let mut prepared = PreparedInput::default().with_unchanged_runs();
            check(&mut prepared, &parent, &suspect)?;
            assert_eq!(
                prepared.reused_run_lines(),
                3072,
                "the separated edit reuses every complete context line, but not the changed final line"
            );
            check(&mut prepared, &suspect, &parent)?;
            assert_eq!(
                prepared.reused_run_lines(),
                3072,
                "reverse traversal reuses the same complete run"
            );
        }
        Ok(())
    }

    #[test]
    fn a_current_file_larger_than_the_history_budget_retains_its_line_tokens() -> gix_error::TestResult {
        let mut shared = vec![b'x'; 64 * 1024 * 1024];
        shared.extend_from_slice(b"\nend\n");
        let mut parent = b"new header\n".to_vec();
        parent.extend_from_slice(&shared);
        let mut older = b"old header\n".to_vec();
        older.extend_from_slice(&shared);
        let id = |bytes: &[u8]| gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Blob, bytes);
        let mut prepared = PreparedInput::default().with_current_input_credit();
        let shared_id = id(&shared)?;
        let parent_id = id(&parent)?;
        let older_id = id(&older)?;
        let (input, _) = prepared.prepare(parent_id, &parent, shared_id, &shared);
        let shared_token = input.before[1];
        let (input, _) = prepared.prepare(older_id, &older, parent_id, &parent);
        assert_eq!(
            input.after[1], shared_token,
            "the immutable current input must not consume the historical retention budget"
        );
        assert_eq!(input.before[1], shared_token);
        assert_eq!((input.before.len(), input.after.len()), (3, 3));
        assert_eq!(input.interner[shared_token].as_slice(), &shared[..shared.len() - 4]);
        assert_eq!(
            prepared.resets(),
            1,
            "the current pair is reused rather than repeatedly cleared"
        );
        assert_eq!(
            prepared.credited_pairs(),
            1,
            "current input credit prevents the second reset"
        );
        let small = b"only\n";
        let root = b"root\n";
        let first = b"first\n";
        let small_id = id(small)?;
        let root_id = id(root)?;
        prepared.prepare(small_id, small, older_id, &older);
        prepared.prepare(root_id, root, small_id, small);
        let (input, _) = prepared.prepare(id(first)?, first, root_id, root);
        assert_eq!(
            input.interner.num_tokens(),
            2,
            "old large-file tokens are evicted after the current pair becomes small"
        );
        assert_eq!(
            prepared.resets(),
            2,
            "input credit cannot retain a past large file indefinitely"
        );
        Ok(())
    }
}
