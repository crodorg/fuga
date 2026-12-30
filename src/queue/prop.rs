use super::*;
use proptest::prelude::*;

fn item(id: &str) -> QueuedItem {
    QueuedItem {
        source_scheme: "local",
        uri: id.into(),
        display: ItemDisplay {
            title: id.into(),
            ..Default::default()
        },
    }
}

#[derive(Debug, Clone)]
enum Op {
    Push,
    PushManual,
    ReplaceAuto(u8, u8),
    SetCurrent(u8),
    Advance,
    AdvanceWith(u8),
    Back(u8),
    ShuffleUpcoming,
    Remove(u8),
    Clear,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        Just(Op::Push),
        Just(Op::PushManual),
        (0u8..8, 0u8..8).prop_map(|(n, o)| Op::ReplaceAuto(n, o)),
        (0u8..16).prop_map(Op::SetCurrent),
        Just(Op::Advance),
        (0u8..3).prop_map(Op::AdvanceWith),
        (0u8..3).prop_map(Op::Back),
        Just(Op::ShuffleUpcoming),
        (0u8..16).prop_map(Op::Remove),
        Just(Op::Clear),
    ]
}

fn repeat_of(n: u8) -> RepeatMode {
    match n % 3 {
        0 => RepeatMode::Off,
        1 => RepeatMode::Track,
        _ => RepeatMode::All,
    }
}

/// Structural invariants that must hold after *every* operation, whatever
/// the sequence of calls.
fn assert_invariants(q: &Queue) {
    let len = q.len();
    assert_eq!(len, q.items().len(), "len() disagrees with items()");
    assert_eq!(q.manual.len(), len, "manual flags out of step with items");
    if let Some(r) = q.resume {
        assert!(r <= len, "resume hint {r} past end (len {len})");
        assert!(q.current.is_none(), "resume hint set while current is set");
    }
    if let Some(c) = q.current_index() {
        assert!(c < len, "current index {c} out of bounds (len {len})");
    }
    assert!(
        q.manual_count() <= len,
        "manual_count {} exceeds len {len}",
        q.manual_count()
    );
    assert_eq!(
        q.current().is_some(),
        q.current_index().is_some(),
        "current() and current_index() disagree on presence"
    );
    if let Some(c) = q.current_index() {
        assert_eq!(
            q.current().map(|it| it.uri.as_str()),
            q.items().get(c).map(|it| it.uri.as_str()),
            "current() is not the item at current_index()"
        );
    }
    assert_eq!(q.is_empty(), len == 0);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(3000))]

    /// No sequence of queue operations may panic or leave the queue in a
    /// state that violates its structural invariants.
    #[test]
    fn queue_invariants_hold_under_random_ops(
        ops in proptest::collection::vec(op(), 0..50)
    ) {
        let mut q = Queue::new();
        let mut n = 0usize;
        assert_invariants(&q);
        for o in ops {
            match o {
                Op::Push => { n += 1; q.push(item(&format!("p{n}"))); }
                Op::PushManual => { n += 1; q.push_manual(item(&format!("m{n}"))); }
                Op::ReplaceAuto(k, off) => {
                    let items: Vec<_> =
                        (0..k as usize).map(|i| item(&format!("a{i}"))).collect();
                    q.replace_auto(items, off as usize);
                }
                Op::SetCurrent(i) => q.set_current(i as usize),
                Op::Advance => { let _ = q.advance(); }
                Op::AdvanceWith(r) => { let _ = q.advance_with(repeat_of(r)); }
                Op::Back(r) => { let _ = q.back(repeat_of(r)); }
                Op::ShuffleUpcoming => q.shuffle_upcoming(),
                Op::Remove(i) => { let _ = q.remove(i as usize); }
                Op::Clear => q.clear(),
            }
            assert_invariants(&q);
        }
    }

    /// clear() yields a fully empty queue regardless of prior state.
    #[test]
    fn clear_always_empties(ops in proptest::collection::vec(op(), 0..30)) {
        let mut q = Queue::new();
        let mut n = 0usize;
        for o in ops {
            match o {
                Op::Push | Op::PushManual => { n += 1; q.push(item(&format!("x{n}"))); }
                Op::ReplaceAuto(k, off) => {
                    let items: Vec<_> =
                        (0..k as usize).map(|i| item(&format!("a{i}"))).collect();
                    q.replace_auto(items, off as usize);
                }
                _ => {}
            }
        }
        q.clear();
        prop_assert_eq!(q.len(), 0);
        prop_assert!(q.is_empty());
        prop_assert_eq!(q.current_index(), None);
        prop_assert_eq!(q.manual_count(), 0);
    }
}
