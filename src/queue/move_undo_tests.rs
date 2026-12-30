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

/// Two manual items (m0, m1) then three auto items (a0..a2).
fn mixed() -> Queue {
    let mut q = Queue::new();
    q.replace_auto((0..3).map(|i| item(&format!("a{i}"))).collect(), 0);
    q.current = None;
    q.push_manual(item("m0"));
    q.push_manual(item("m1"));
    q
}

fn uris(q: &Queue) -> Vec<&str> {
    q.items().iter().map(|i| i.uri.as_str()).collect()
}

#[test]
fn move_down_and_up_within_region() {
    let mut q = mixed();
    assert_eq!(uris(&q), ["m0", "m1", "a0", "a1", "a2"]);
    assert!(q.move_item(2, 3));
    assert_eq!(uris(&q), ["m0", "m1", "a1", "a0", "a2"]);
    assert!(q.move_item(1, 0));
    assert_eq!(uris(&q), ["m1", "m0", "a1", "a0", "a2"]);
    assert_eq!(q.manual_count(), 2);
}

#[test]
fn move_out_of_range_refused() {
    let mut q = mixed();
    assert!(!q.move_item(5, 0));
    assert!(!q.move_item(0, 5));
    assert_eq!(uris(&q), ["m0", "m1", "a0", "a1", "a2"]);
}

#[test]
fn move_current_follows_item() {
    let mut q = mixed();
    q.set_current(3);
    assert!(q.move_item(3, 4));
    assert_eq!(q.current().unwrap().uri, "a1");
    assert_eq!(q.current_index(), Some(4));
}

#[test]
fn move_other_item_across_current_shifts_current() {
    let mut q = mixed();
    q.set_current(2); // a0
    assert!(q.move_item(4, 0)); // a2 jumps above current
    assert_eq!(q.current().unwrap().uri, "a0");
    assert!(q.move_item(0, 4)); // and back below
    assert_eq!(q.current().unwrap().uri, "a0");
}

#[test]
fn moved_items_keep_their_manual_flag() {
    let mut q = mixed();
    assert!(q.move_item(1, 3)); // m1 below a0, a1
    assert_eq!(uris(&q), ["m0", "a0", "a1", "m1", "a2"]);
    assert_eq!(q.manual_count(), 2);
    assert!(q.move_item(4, 0)); // a2 to the top stays auto
    assert_eq!(uris(&q), ["a2", "m0", "a0", "a1", "m1"]);
    assert_eq!(q.manual_count(), 2);
}

#[test]
fn snapshot_restore_round_trips() {
    let mut q = mixed();
    q.set_current(1);
    let manual_before = q.manual_count();
    let snap = q.snapshot();
    q.clear();
    assert!(q.is_empty());
    q.restore(snap);
    assert_eq!(uris(&q), ["m0", "m1", "a0", "a1", "a2"]);
    assert_eq!(q.current_index(), Some(1));
    assert_eq!(q.manual_count(), manual_before);
}
