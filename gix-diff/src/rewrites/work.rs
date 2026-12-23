use std::cmp::Ordering;

use gix_error::{ErrorExt, Result};

use crate::blob::control::{self, Check, Checkpoint, Stage};

/// Shared scratch policy for the file and directory matchers. Uncontrolled
/// callers retain the standard library's collection and stable sort paths.
#[derive(Default)]
pub(crate) struct Work<'a, 'b>(pub Option<&'a mut Check<'b>>);

impl Work<'_, '_> {
    pub fn poll(&mut self, stage: Stage, processed: usize) -> Result {
        if let Some(check) = self.0.as_deref_mut() {
            check(Checkpoint { stage, processed }).map_err(|e| e.raise())?;
        }
        Ok(())
    }

    pub fn tick(&mut self, processed: usize) -> Result {
        self.poll(Stage::Rename, processed)
    }

    pub fn reserve<T>(&mut self, items: &mut Vec<T>, additional: usize) -> Result {
        if let Some(check) = self.0.as_deref_mut() {
            control::try_reserve(items, additional, check).map_err(|e| e.raise())?;
        } else {
            items.reserve(additional);
        }
        Ok(())
    }

    pub fn push<T>(&mut self, items: &mut Vec<T>, value: T) -> Result {
        if let Some(check) = self.0.as_deref_mut() {
            control::try_push(items, value, check).map_err(|e| e.raise())?;
        } else {
            items.push(value);
        }
        Ok(())
    }

    pub fn collect<T>(&mut self, iter: impl Iterator<Item = T>) -> Result<Vec<T>> {
        if self.0.is_none() {
            return Ok(iter.collect());
        }
        let mut items = Vec::new();
        self.reserve(&mut items, iter.size_hint().0)?;
        for item in iter {
            self.push(&mut items, item)?;
            if items.len().is_multiple_of(256) {
                self.tick(items.len())?;
            }
        }
        Ok(items)
    }

    pub fn retain<T>(&mut self, items: &mut Vec<T>, mut keep: impl FnMut(&T) -> bool) -> Result {
        if self.0.is_none() {
            items.retain(keep);
            return Ok(());
        }
        let mut retained = 0;
        for idx in 0..items.len() {
            if keep(&items[idx]) {
                items.swap(retained, idx);
                retained += 1;
            }
            self.tick(idx + 1)?;
        }
        items.truncate(retained);
        Ok(())
    }

    pub fn sort_by<T>(&mut self, items: &mut [T], mut cmp: impl FnMut(&T, &T) -> Ordering) -> Result {
        if let Some(check) = self.0.as_deref_mut() {
            control::try_sort_by(items, |a, b, _| Ok(cmp(a, b)), check).map_err(|e| e.raise())?;
        } else {
            items.sort_by(cmp);
        }
        Ok(())
    }

    pub fn sort_paths<'a, T>(&mut self, items: &mut [T], path: impl Fn(&T) -> &'a [u8]) -> Result {
        if let Some(check) = self.0.as_deref_mut() {
            control::try_sort_by(items, |a, b, check| control::try_cmp_bytes(path(a), path(b), check), check)
                .map_err(|e| e.raise())?;
        } else {
            items.sort_by(|a, b| path(a).cmp(path(b)));
        }
        Ok(())
    }
}
