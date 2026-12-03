//! Per-pass call counts: how many times each render / compute pass is begun,
//! and the draws (with their instances) and dispatches (with their
//! workgroups) recorded in it. For a stats panel: how many transparent
//! draws a frame takes, how many opaque material dispatches, which passes
//! run more than once.
//!
//! Off by default. While off, a draw or dispatch costs one flag check; while
//! on, a table update. Passes are keyed by their descriptor's label
//! (`"render (unlabeled)"` / `"compute (unlabeled)"` without one). The
//! totals only grow; a reader takes the difference between two reads, over
//! the frames counted between them ([`end_frame`], called once per frame by
//! the renderer).
//!
//! The counts are per thread: read them on the thread that renders.

use std::cell::{Cell, RefCell};

/// Running totals for one pass label.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PassCounts {
    /// Times a pass with this label was begun.
    pub passes: u64,
    /// Draw calls (direct and indirect).
    pub draws: u64,
    /// Instances those draws asked for (indirect draws count as one).
    pub instances: u64,
    /// Dispatch calls (direct and indirect).
    pub dispatches: u64,
    /// Workgroups those dispatches asked for (indirect ones count as one).
    pub workgroups: u64,
}

thread_local! {
    static ENABLED: Cell<bool> = const { Cell::new(false) };
    static FRAMES: Cell<u64> = const { Cell::new(0) };
    static TABLE: RefCell<Vec<(String, PassCounts)>> = const { RefCell::new(Vec::new()) };
}

/// Starts or stops counting. Totals are kept either way.
pub fn set_enabled(on: bool) {
    ENABLED.with(|c| c.set(on));
}

/// Whether counting is on.
pub fn enabled() -> bool {
    ENABLED.with(|c| c.get())
}

/// One frame is done (the renderer calls it at the end of `render()`).
/// Counted only while counting is on.
pub fn end_frame() {
    if enabled() {
        FRAMES.with(|c| c.set(c.get() + 1));
    }
}

/// The frames counted so far and each label's totals, in first-seen order.
pub fn totals() -> (u64, Vec<(String, PassCounts)>) {
    let frames = FRAMES.with(|c| c.get());
    let table = TABLE.with(|t| t.borrow().clone());
    (frames, table)
}

/// Forgets every total.
pub fn clear() {
    FRAMES.with(|c| c.set(0));
    TABLE.with(|t| t.borrow_mut().clear());
}

/// A pass began: its slot in the table (`None` while counting is off).
pub(crate) fn begin_pass(label: impl FnOnce() -> Option<String>, compute: bool) -> Option<usize> {
    if !enabled() {
        return None;
    }
    let label = label().filter(|l| !l.is_empty()).unwrap_or_else(|| {
        if compute {
            "compute (unlabeled)".to_string()
        } else {
            "render (unlabeled)".to_string()
        }
    });
    TABLE.with(|t| {
        let mut table = t.borrow_mut();
        let slot = match table.iter().position(|(name, _)| *name == label) {
            Some(slot) => slot,
            None => {
                table.push((label, PassCounts::default()));
                table.len() - 1
            }
        };
        table[slot].1.passes += 1;
        Some(slot)
    })
}

fn bump(slot: Option<usize>, f: impl FnOnce(&mut PassCounts)) {
    let Some(slot) = slot else {
        return;
    };
    if !enabled() {
        return;
    }
    TABLE.with(|t| {
        if let Some(entry) = t.borrow_mut().get_mut(slot) {
            f(&mut entry.1);
        }
    });
}

pub(crate) fn count_draw(slot: Option<usize>, instances: u32) {
    bump(slot, |c| {
        c.draws += 1;
        c.instances += u64::from(instances);
    });
}

pub(crate) fn count_dispatch(slot: Option<usize>, workgroups: u64) {
    bump(slot, |c| {
        c.dispatches += 1;
        c.workgroups += workgroups;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_only_while_enabled_and_by_label() {
        clear();
        set_enabled(false);
        assert_eq!(begin_pass(|| Some("a".into()), false), None);
        set_enabled(true);
        let a = begin_pass(|| Some("a".into()), false);
        count_draw(a, 3);
        count_draw(a, 1);
        let c = begin_pass(|| None, true);
        count_dispatch(c, 64);
        let a2 = begin_pass(|| Some("a".into()), false);
        assert_eq!(a, a2);
        end_frame();
        let (frames, table) = totals();
        assert_eq!(frames, 1);
        assert_eq!(table[0].0, "a");
        assert_eq!(
            table[0].1,
            PassCounts {
                passes: 2,
                draws: 2,
                instances: 4,
                ..Default::default()
            }
        );
        assert_eq!(table[1].0, "compute (unlabeled)");
        assert_eq!(table[1].1.dispatches, 1);
        assert_eq!(table[1].1.workgroups, 64);
        set_enabled(false);
        count_draw(a, 5);
        end_frame();
        assert_eq!(totals().1[0].1.draws, 2);
        assert_eq!(totals().0, 1);
        clear();
    }
}
