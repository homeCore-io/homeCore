//! The rule list shared by the engine, the scheduler, the API and the file
//! watcher, with a count of edits so the engine can tell when its index of
//! the rules is out of date.

use hc_types::rule::Rule;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

/// A list of rules behind a lock. Every write counts as an edit, whatever it
/// changed, when its guard is dropped.
#[derive(Debug, Default)]
pub struct RuleSet {
    rules: RwLock<Vec<Rule>>,
    edits: AtomicU64,
}

impl RuleSet {
    pub fn new(rules: Vec<Rule>) -> Self {
        Self {
            rules: RwLock::new(rules),
            edits: AtomicU64::new(0),
        }
    }

    pub async fn read(&self) -> RwLockReadGuard<'_, Vec<Rule>> {
        self.rules.read().await
    }

    pub async fn write(&self) -> RuleSetWriteGuard<'_> {
        RuleSetWriteGuard {
            guard: self.rules.write().await,
            edits: &self.edits,
        }
    }

    pub fn blocking_read(&self) -> RwLockReadGuard<'_, Vec<Rule>> {
        self.rules.blocking_read()
    }

    pub fn try_read(&self) -> Result<RwLockReadGuard<'_, Vec<Rule>>, tokio::sync::TryLockError> {
        self.rules.try_read()
    }

    /// How many writes there have been. Read it before reading the rules: a
    /// write that lands in between then shows as a newer count next time.
    pub fn edits(&self) -> u64 {
        self.edits.load(Ordering::Acquire)
    }
}

/// Write access to the rules; counts an edit when dropped, before the lock
/// is released: a reader that sees the new count then waits for the new rules.
pub struct RuleSetWriteGuard<'a> {
    guard: RwLockWriteGuard<'a, Vec<Rule>>,
    edits: &'a AtomicU64,
}

impl Deref for RuleSetWriteGuard<'_> {
    type Target = Vec<Rule>;
    fn deref(&self) -> &Vec<Rule> {
        &self.guard
    }
}

impl DerefMut for RuleSetWriteGuard<'_> {
    fn deref_mut(&mut self) -> &mut Vec<Rule> {
        &mut self.guard
    }
}

impl Drop for RuleSetWriteGuard<'_> {
    fn drop(&mut self) {
        self.edits.fetch_add(1, Ordering::AcqRel);
    }
}
