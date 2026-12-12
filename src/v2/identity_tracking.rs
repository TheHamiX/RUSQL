//! Statement-scoped mutation receipts. Recording is inert for legacy callers;
//! v2 uses executor-established removals instead of matching duplicate values.
use std::{cell::RefCell, collections::HashSet};

type Removal = (String, HashSet<usize>);
thread_local! {
    static REMOVALS: RefCell<Option<Vec<Removal>>> = const { RefCell::new(None) };
}

pub(crate) fn removed(table: &str, positions: &HashSet<usize>) {
    REMOVALS.with(|slot| {
        if let Some(events) = slot.borrow_mut().as_mut() {
            events.push((table.to_ascii_lowercase(), positions.clone()));
        }
    });
}

pub(super) fn capture<T>(action: impl FnOnce() -> T) -> (T, Vec<Removal>) {
    struct Restore(Option<Vec<Removal>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            REMOVALS.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(REMOVALS.with(|slot| slot.replace(Some(Vec::new()))));
    let result = action();
    let events = REMOVALS.with(|slot| slot.borrow_mut().take().unwrap_or_default());
    (result, events)
}
