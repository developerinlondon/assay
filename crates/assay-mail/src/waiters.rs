//! Blocking `SendMessage` waits: one wake-up handle per task, and caps on
//! how many waits one caller and the whole process may hold at once.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

pub const PER_CALLER: usize = 4;
pub const GLOBAL: usize = 256;

#[derive(Default)]
pub struct TaskWaiters {
    inner: Mutex<State>,
}

#[derive(Default)]
struct State {
    tasks: HashMap<String, (Arc<Notify>, usize)>,
    callers: HashMap<String, usize>,
    total: usize,
}

/// A held wait slot; releases its counts when dropped.
pub struct Slot<'a> {
    owner: &'a TaskWaiters,
    task: String,
    caller: String,
    pub notify: Arc<Notify>,
}

impl TaskWaiters {
    /// A wait slot for `caller` on `task`, or `None` when the caller or the
    /// process already holds the most waits allowed.
    pub fn acquire(&self, caller: &str, task: &str) -> Option<Slot<'_>> {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let held = s.callers.get(caller).copied().unwrap_or(0);
        if held >= PER_CALLER || s.total >= GLOBAL {
            return None;
        }
        *s.callers.entry(caller.to_string()).or_default() += 1;
        s.total += 1;
        let entry = s
            .tasks
            .entry(task.to_string())
            .or_insert_with(|| (Arc::new(Notify::new()), 0));
        entry.1 += 1;
        let notify = entry.0.clone();
        Some(Slot {
            owner: self,
            task: task.to_string(),
            caller: caller.to_string(),
            notify,
        })
    }

    /// Wake everyone waiting on `task`; a task nobody waits on costs nothing.
    pub fn wake(&self, task: &str) {
        let s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((notify, _)) = s.tasks.get(task) {
            notify.notify_waiters();
        }
    }

    fn release(&self, caller: &str, task: &str) {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        s.total = s.total.saturating_sub(1);
        if let Some(n) = s.callers.get_mut(caller) {
            *n -= 1;
            if *n == 0 {
                s.callers.remove(caller);
            }
        }
        if let Some(entry) = s.tasks.get_mut(task) {
            entry.1 -= 1;
            if entry.1 == 0 {
                s.tasks.remove(task);
            }
        }
    }

    pub fn held_by(&self, caller: &str) -> usize {
        let s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        s.callers.get(caller).copied().unwrap_or(0)
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.owner.release(&self.caller, &self.task);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_caller_holds_at_most_four_waits_and_slots_free_on_drop() {
        let w = TaskWaiters::default();
        let held: Vec<_> = (0..PER_CALLER)
            .map(|i| w.acquire("a", &format!("t{i}")).unwrap())
            .collect();
        assert!(w.acquire("a", "t9").is_none());
        assert!(
            w.acquire("b", "t9").is_some(),
            "another caller is unaffected"
        );
        drop(held);
        assert_eq!(w.held_by("a"), 0);
        assert!(w.acquire("a", "t9").is_some());
    }

    #[test]
    fn the_process_cap_applies_across_callers() {
        let w = TaskWaiters::default();
        let held: Vec<_> = (0..GLOBAL)
            .map(|i| w.acquire(&format!("c{i}"), "t").unwrap())
            .collect();
        assert!(w.acquire("fresh", "t").is_none());
        drop(held);
    }
}
