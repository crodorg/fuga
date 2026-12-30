use super::*;

fn item(id: &str) -> QueuedItem {
    QueuedItem {
        source_scheme: "local",
        uri: id.into(),
        display: ItemDisplay {
            title: id.into(),
            artist: None,
            album: None,
            art_uri: None,
            art_uri_full: None,
            duration: None,
            sort_hint: None,
            track_no: None,
            year_hint: None,
        },
    }
}

fn auto_queue(n: usize) -> Queue {
    let mut q = Queue::new();
    let items: Vec<_> = (0..n).map(|i| item(&format!("t{i}"))).collect();
    q.replace_auto(items, 0);
    q
}

#[test]
fn push_manual_into_empty_lands_at_zero() {
    let mut q = Queue::new();
    q.push_manual(item("new"));
    assert_eq!(q.items.len(), 1);
    assert_eq!(q.items[0].uri, "new");
    assert_eq!(q.manual_count(), 1);
}

#[test]
fn push_manual_while_playing_lands_after_current() {
    let mut q = auto_queue(10);
    q.set_current(5);
    q.push_manual(item("new"));
    // current should still point at the same track (was t5, now at idx 6
    // because new was inserted at idx 6 ... wait, inserted AT idx 6, so
    // current at 5 isn't bumped, "new" is at 6, t5..t9 shift to 6..11).
    // But current was 5, t5 is still at idx 5. new is at idx 6.
    assert_eq!(q.current, Some(5));
    assert_eq!(q.items[5].uri, "t5");
    assert_eq!(q.items[6].uri, "new");
    assert_eq!(q.items[7].uri, "t6");
}

#[test]
fn push_manual_twice_appends_in_order() {
    let mut q = auto_queue(10);
    q.set_current(5);
    q.push_manual(item("a"));
    q.push_manual(item("b"));
    assert_eq!(q.items[5].uri, "t5"); // current
    assert_eq!(q.items[6].uri, "a"); // first queued
    assert_eq!(q.items[7].uri, "b"); // second queued — AFTER a, not between t5 and a
    assert_eq!(q.items[8].uri, "t6");
}

#[test]
fn advance_resets_manual_cursor() {
    let mut q = auto_queue(10);
    q.set_current(5);
    q.push_manual(item("a")); // at idx 6
    let _ = q.advance(); // now playing idx 6 = "a"
    q.push_manual(item("b")); // should land at idx 7, after current ("a")
    assert_eq!(q.current, Some(6));
    assert_eq!(q.items[6].uri, "a");
    assert_eq!(q.items[7].uri, "b");
}

#[test]
fn set_current_resets_manual_cursor() {
    let mut q = auto_queue(10);
    q.set_current(5);
    q.push_manual(item("a")); // idx 6
    q.set_current(2);
    q.push_manual(item("b")); // should land at idx 3 (after new current), not 7
    assert_eq!(q.current, Some(2));
    assert_eq!(q.items[3].uri, "b");
}

#[test]
fn push_appends_and_grows_len() {
    let mut q = Queue::new();
    q.push(item("a"));
    q.push(item("b"));
    assert_eq!(q.len(), 2);
    assert_eq!(q.items()[1].uri, "b");
    assert_eq!(q.manual_count(), 0); // push is not manual
}

#[test]
fn manual_count_accessor_tracks_manual_pushes() {
    // manual_count() counts unplayed manual items.
    let mut q = Queue::new();
    assert_eq!(q.manual_count(), 0);
    q.push_manual(item("m0"));
    q.push_manual(item("m1"));
    assert_eq!(q.manual_count(), 2);
}

#[test]
fn replace_auto_puts_pending_manual_after_chosen() {
    // Was `replace_auto_offset_accounts_for_manual_prefix`: it pinned m0
    // BEFORE the new current, so m0 never played. Pending manual items
    // now play right after the chosen track.
    let mut q = Queue::new();
    q.push_manual(item("m0"));
    q.replace_auto(vec![item("a0"), item("a1"), item("a2")], 1);
    assert_eq!(uris(&q), ["a0", "a1", "m0", "a2"]);
    assert_eq!(q.current().map(|i| i.uri.as_str()), Some("a1"));
    assert_eq!(q.manual_count(), 1);
}

fn uris(q: &Queue) -> Vec<&str> {
    q.items().iter().map(|i| i.uri.as_str()).collect()
}

#[test]
fn queued_item_survives_activation_until_played() {
    // The old bug: `a` while current sat in the auto region inserted
    // without growing the manual prefix, so the next activation's
    // truncate deleted it.
    let mut q = auto_queue(10);
    q.set_current(5);
    q.push_manual(item("m"));
    q.replace_auto(vec![item("b0"), item("b1"), item("b2")], 0);
    assert_eq!(uris(&q), ["b0", "m", "b1", "b2"]);
    assert_eq!(
        q.advance_with(RepeatMode::Off).map(|i| i.uri.as_str()),
        Some("m")
    );
    // Once played, the next activation drops it.
    q.replace_auto(vec![item("c0"), item("c1")], 0);
    assert_eq!(uris(&q), ["c0", "c1"]);
    assert_eq!(q.manual_count(), 0);
}

#[test]
fn played_manual_items_do_not_linger() {
    let mut q = Queue::new();
    q.push_manual(item("m0"));
    q.push_manual(item("m1"));
    let _ = q.advance(); // m0
    q.replace_auto(vec![item("a0")], 0);
    // m0 was played and drops; m1 is still pending.
    assert_eq!(uris(&q), ["a0", "m1"]);
}

#[test]
fn push_manual_after_advancing_onto_manual_is_fifo() {
    let mut q = auto_queue(5);
    q.set_current(0);
    q.push_manual(item("a"));
    q.push_manual(item("b"));
    let _ = q.advance(); // a
    q.push_manual(item("c")); // after b, not between a and b
    assert_eq!(uris(&q), ["t0", "a", "b", "c", "t1", "t2", "t3", "t4"]);
}

#[test]
fn replace_auto_empty_keeps_pending_manual() {
    let mut q = auto_queue(3);
    q.set_current(0);
    q.push_manual(item("m"));
    q.replace_auto(Vec::new(), 0);
    assert_eq!(uris(&q), ["m"]);
    assert_eq!(q.current_index(), None);
    assert_eq!(q.advance().map(|i| i.uri.as_str()), Some("m"));
}

#[test]
fn advance_with_no_repeat_advances_one() {
    let mut q = auto_queue(3);
    q.set_current(0);
    let nxt = q.advance_with(RepeatMode::Off).map(|i| i.uri.clone());
    assert_eq!(nxt.as_deref(), Some("t1"));
    assert_eq!(q.current_index(), Some(1));
}

#[test]
fn advance_with_repeat_off_falls_off_end() {
    let mut q = auto_queue(2);
    q.set_current(1); // last
    assert!(q.advance_with(RepeatMode::Off).is_none());
    assert_eq!(q.current_index(), Some(1)); // unchanged
}

#[test]
fn advance_with_repeat_all_wraps_to_start() {
    let mut q = auto_queue(3);
    q.set_current(2); // last
    let nxt = q.advance_with(RepeatMode::All).map(|i| i.uri.clone());
    assert_eq!(nxt.as_deref(), Some("t0"));
    assert_eq!(q.current_index(), Some(0));
}

#[test]
fn advance_with_repeat_track_stays_put() {
    let mut q = auto_queue(3);
    q.set_current(1);
    let nxt = q.advance_with(RepeatMode::Track).map(|i| i.uri.clone());
    assert_eq!(nxt.as_deref(), Some("t1"));
    assert_eq!(q.current_index(), Some(1));
}

#[test]
fn advance_with_empty_returns_none() {
    let mut q = Queue::new();
    assert!(q.advance_with(RepeatMode::All).is_none());
    assert!(q.advance_with(RepeatMode::Track).is_none());
}

#[test]
fn back_moves_to_previous() {
    let mut q = auto_queue(3);
    q.set_current(2);
    let prev = q.back(RepeatMode::Off).map(|i| i.uri.clone());
    assert_eq!(prev.as_deref(), Some("t1"));
    assert_eq!(q.current_index(), Some(1));
}

#[test]
fn advance_is_linear_and_repeat_off_ends() {
    // Shuffle no longer picks at random in advance: the order is the
    // play order, so repeat Off ends after the last item.
    let mut q = auto_queue(3);
    q.set_current(0);
    assert_eq!(
        q.advance_with(RepeatMode::Off).map(|i| i.uri.as_str()),
        Some("t1")
    );
    assert_eq!(
        q.advance_with(RepeatMode::Off).map(|i| i.uri.as_str()),
        Some("t2")
    );
    assert!(q.advance_with(RepeatMode::Off).is_none());
}

#[test]
fn shuffle_upcoming_keeps_history_current_and_manual() {
    let mut q = auto_queue(40);
    q.set_current(3);
    q.push_manual(item("m"));
    q.shuffle_upcoming();
    assert_eq!(&uris(&q)[..5], ["t0", "t1", "t2", "t3", "m"]);
    assert_eq!(q.current().map(|i| i.uri.as_str()), Some("t3"));
    let mut rest: Vec<&str> = uris(&q)[5..].to_vec();
    rest.sort();
    let mut want: Vec<String> = (4..40).map(|i| format!("t{i}")).collect();
    want.sort();
    assert_eq!(rest, want);
}

#[test]
fn shuffle_in_place_is_a_permutation() {
    let mut v: Vec<u32> = (0..50).collect();
    shuffle_in_place(&mut v);
    v.sort();
    assert_eq!(v, (0..50).collect::<Vec<_>>());
}

#[test]
fn back_at_start_repeat_all_wraps_to_last() {
    let mut q = auto_queue(3);
    q.set_current(0);
    assert_eq!(q.back(RepeatMode::All).map(|i| i.uri.as_str()), Some("t2"));
    assert_eq!(q.current_index(), Some(2));
}

#[test]
fn back_at_start_returns_none() {
    let mut q = auto_queue(3);
    q.set_current(0);
    assert!(q.back(RepeatMode::Off).is_none());
    assert_eq!(q.current_index(), Some(0)); // unchanged
}

#[test]
fn remove_before_current_shifts_current_down() {
    let mut q = auto_queue(4);
    q.set_current(2); // t2
    assert!(q.remove(0)); // drop t0
    assert_eq!(q.current_index(), Some(1));
    assert_eq!(q.current().map(|i| i.uri.as_str()), Some("t2"));
}

#[test]
fn remove_current_clears_current() {
    let mut q = auto_queue(4);
    q.set_current(2);
    assert!(q.remove(2));
    assert_eq!(q.current_index(), None);
    assert_eq!(q.len(), 3);
}

#[test]
fn remove_current_then_advance_plays_follower() {
    let mut q = auto_queue(4);
    q.set_current(2);
    assert!(q.remove(2)); // drop t2
    assert_eq!(q.advance().map(|i| i.uri.as_str()), Some("t3"));
}

#[test]
fn remove_current_then_back_plays_predecessor() {
    let mut q = auto_queue(4);
    q.set_current(2);
    assert!(q.remove(2));
    assert_eq!(q.back(RepeatMode::Off).map(|i| i.uri.as_str()), Some("t1"));
}

#[test]
fn remove_last_current_then_advance_repeat_all_wraps() {
    let mut q = auto_queue(3);
    q.set_current(2);
    assert!(q.remove(2));
    assert!(q.advance_with(RepeatMode::Off).is_none());
    assert_eq!(
        q.advance_with(RepeatMode::All).map(|i| i.uri.as_str()),
        Some("t0")
    );
}

#[test]
fn remove_before_resume_hint_shifts_it() {
    let mut q = auto_queue(5);
    q.set_current(2);
    assert!(q.remove(2)); // resume -> t3 at idx 2
    assert!(q.remove(0)); // t3 now at idx 1
    assert_eq!(q.advance().map(|i| i.uri.as_str()), Some("t3"));
}

#[test]
fn remove_after_current_keeps_current() {
    let mut q = auto_queue(4);
    q.set_current(1);
    assert!(q.remove(3));
    assert_eq!(q.current_index(), Some(1));
    assert_eq!(q.current().map(|i| i.uri.as_str()), Some("t1"));
}

#[test]
fn remove_out_of_bounds_is_false() {
    let mut q = auto_queue(2);
    assert!(!q.remove(5));
    assert_eq!(q.len(), 2);
}
