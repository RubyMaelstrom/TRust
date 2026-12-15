//! Frontend session-history stack movement. HTML #traverse-the-history-by-a-delta
//! chooses the destination before mutating history and ignores out-of-range deltas.

mod navigation;
pub use navigation::Metadata;
pub(crate) use navigation::{Cursor, Load, Mode, Restoration, Slot, http_url};

pub(crate) fn entry<'a, T>(back: &'a [T], forward: &'a [T], delta: i32) -> Option<&'a T> {
    let source = if delta > 0 { forward } else { back };
    let steps = delta.unsigned_abs() as usize;
    if steps == 0 {
        return None;
    }
    source.get(source.len().checked_sub(steps)?)
}

/// Commit a traversal after its destination is available. Intermediate entries
/// move to the opposite stack in order; they are never loaded along the way.
pub(crate) fn traverse<T>(
    back: &mut Vec<T>,
    forward: &mut Vec<T>,
    current: Option<T>,
    delta: i32,
) -> Option<T> {
    entry(back, forward, delta)?;
    let (source, destination) = if delta > 0 {
        (forward, back)
    } else {
        (back, forward)
    };
    destination.extend(current);
    for _ in 1..delta.unsigned_abs() {
        destination.push(source.pop().expect("validated history range"));
    }
    source.pop()
}

/// Ordered changes from the joint session history in the page actor. A
/// removed child navigable can contribute several nonadjacent steps.
#[derive(Debug, serde::Deserialize)]
#[serde(untagged)]
pub(crate) enum Change {
    Metadata {
        metadata: Box<Metadata>,
    },
    Update {
        url: String,
        replace: bool,
    },
    Prune {
        prune: Vec<i32>,
    },
    /// A traversal already committed by the page's navigation algorithm.
    /// Sending it back as a command would fire the events a second time.
    Move {
        delta: i32,
    },
}

/// HTML #destroy-a-child-navigable and #get-all-used-history-steps. An
/// offset identifies a transition's destination relative to the current
/// step. On the back stack the entry *before* the transition goes away;
/// on the forward stack the entry *after* it does. Keep the current page
/// and never reach across a different top-level document generation.
pub(crate) fn prune<T>(
    back: &mut Vec<T>,
    forward: &mut Vec<T>,
    offsets: &[i32],
    belongs: impl Fn(&T) -> bool,
) {
    for (stack, start, direction) in [(back, 0_i64, -1_i64), (forward, 1, 1)] {
        let mut offset = start + direction * (stack.len() as i64 - 1);
        stack.retain(|entry| {
            let remove = i32::try_from(offset).is_ok_and(|n| offsets.binary_search(&n).is_ok())
                && belongs(entry);
            offset -= direction;
            !remove
        });
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn discard_nested_history_steps_in_both_directions() {
        let (mut back, mut forward) = (vec![0, 1, 2, 3, 4], vec![9, 8, 7, 6]);
        super::prune(&mut back, &mut forward, &[-4, -2, 0, 1, 3, 4], |n| {
            *n > 0 && *n < 9
        });
        assert_eq!(back, [0, 1, 3]);
        assert_eq!(forward, [9, 7]);
        super::prune(&mut back, &mut forward, &[-2, -1, 0, 1, 2], |_| true);
        assert!(back.is_empty() && forward.is_empty());
    }

    #[test]
    fn delta_traversal_preserves_skipped_entries_and_rejects_invalid_bounds() {
        let (mut back, mut forward) = (vec![0, 1, 2], vec![5, 4]);
        for delta in [0, -4, 3, i32::MIN, i32::MAX] {
            assert_eq!(
                super::traverse(&mut back, &mut forward, Some(3), delta),
                None
            );
            assert_eq!(back, [0, 1, 2]);
            assert_eq!(forward, [5, 4]);
        }
        assert_eq!(
            super::traverse(&mut back, &mut forward, Some(3), -2),
            Some(1)
        );
        assert_eq!(back, [0]);
        assert_eq!(forward, [5, 4, 3, 2]);
        assert_eq!(
            super::traverse(&mut back, &mut forward, Some(1), 3),
            Some(4)
        );
        assert_eq!(back, [0, 1, 2, 3]);
        assert_eq!(forward, [5]);
    }
}
