//! Help overlay content: groups the active keymap into titled sections, one
//! row per action with all of its keys joined in a stable order. Pure data so
//! the grouping is unit-testable apart from the renderer in `ui.rs`.

use crossterm::event::KeyCode;

use crate::keys::{Action, KeyChord, Keymap};

/// One help row: joined keys, action label, optional dim description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpRow {
    pub keys: String,
    pub label: String,
    pub descr: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpSection {
    pub title: &'static str,
    pub rows: Vec<HelpRow>,
}

const SECTIONS: [&str; 6] = ["Navigation", "Playback", "Queue", "Library", "View", "Tabs"];

/// Section index into `SECTIONS`, or `None` for actions hidden from help.
fn section_of(a: &Action) -> Option<usize> {
    Some(match a {
        Action::Down
        | Action::Up
        | Action::PageDown
        | Action::PageUp
        | Action::Top
        | Action::Bottom
        | Action::Activate
        | Action::Back
        | Action::JumpRoots
        | Action::FollowPlaying
        | Action::FilterInPage
        | Action::FocusSearch => 0,
        Action::PlayPause
        | Action::NextTrack
        | Action::PrevTrack
        | Action::Stop
        | Action::SeekRelative(_)
        | Action::VolumeUp
        | Action::VolumeDown
        | Action::ToggleShuffle
        | Action::CycleRepeat
        | Action::OpenDevicePicker => 1,
        Action::Enqueue
        | Action::ClearQueue
        | Action::RemoveFromQueue
        | Action::MoveQueueItemUp
        | Action::MoveQueueItemDown
        | Action::UndoQueue => 2,
        Action::ToggleLike
        | Action::TogglePinHovered
        | Action::OpenActionMenu
        | Action::DownloadHovered
        | Action::Refresh
        | Action::OpenSortModal
        | Action::CycleSource => 3,
        Action::ToggleThumb
        | Action::ToggleHelp
        | Action::ToggleLyrics
        | Action::ExpandHoveredArt
        | Action::ToggleArtSize
        | Action::FocusCommand
        | Action::Quit => 4,
        Action::NextTab | Action::PrevTab | Action::TabByIndex(_) => 5,
        _ => return None,
    })
}

/// Human label for an action. `None` hides it from help (not key-bound, or
/// rendered specially, like source jumps).
pub fn action_label(a: &Action) -> Option<String> {
    Some(
        match a {
            Action::Quit => "quit",
            Action::Down => "down",
            Action::Up => "up",
            Action::PageDown => "page down",
            Action::PageUp => "page up",
            Action::Top => "top",
            Action::Bottom => "bottom",
            Action::NextTab => "next tab",
            Action::PrevTab => "prev tab",
            // Mode-driven tab list: slot N differs per mode, so call them by number.
            Action::TabByIndex(_) => "jump to tab N",
            Action::Activate => "activate / play",
            Action::Enqueue => "add to queue",
            Action::Back => "back",
            Action::JumpRoots => "jump to library roots",
            Action::PlayPause => "play / pause",
            Action::NextTrack => "next track",
            Action::PrevTrack => "prev track",
            Action::Stop => "stop",
            Action::Refresh => "refresh view",
            Action::ToggleThumb => "toggle thumb mode",
            Action::CycleSource => "cycle source mode",
            Action::VolumeUp => "volume up",
            Action::VolumeDown => "volume down",
            Action::FocusSearch => "search",
            Action::FocusCommand => "command bar",
            Action::ToggleHelp => "toggle help",
            Action::ToggleLyrics => "toggle lyrics",
            Action::ToggleLike => "toggle like",
            Action::OpenDevicePicker => "Spotify devices",
            Action::SeekRelative(s) if *s < 0 => return Some(format!("seek {s}s")),
            Action::SeekRelative(s) => return Some(format!("seek +{s}s")),
            Action::ToggleShuffle => "shuffle",
            Action::CycleRepeat => "repeat",
            Action::OpenSortModal => "sort",
            Action::FollowPlaying => "follow playing",
            Action::ClearQueue => "clear queue",
            Action::RemoveFromQueue => "remove row",
            Action::MoveQueueItemUp => "move row up",
            Action::MoveQueueItemDown => "move row down",
            Action::UndoQueue => "undo queue change",
            Action::ExpandHoveredArt => "view art",
            Action::ToggleArtSize => "art size",
            Action::OpenActionMenu => "action menu",
            Action::TogglePinHovered => "pin row",
            Action::FilterInPage => "filter list",
            Action::DownloadHovered => "download YouTube",
            Action::SourceJump(_)
            | Action::Play
            | Action::Pause
            | Action::SetVolume(_)
            | Action::TransferToSelectedDevice
            | Action::SeekToPermille(_)
            | Action::ApplySelectedSort
            | Action::None => return None,
        }
        .to_string(),
    )
}

pub fn chord_label(c: &KeyChord) -> String {
    let base = match c.code {
        KeyCode::Char(' ') => "Space".into(),
        KeyCode::Char(ch) => ch.to_string(),
        KeyCode::Enter => "Enter".into(),
        KeyCode::Esc => "Esc".into(),
        KeyCode::Tab => "Tab".into(),
        KeyCode::BackTab => "S-Tab".into(),
        other => format!("{other:?}"),
    };
    let mut out = String::new();
    if c.ctrl {
        out.push_str("C-");
    }
    if c.alt {
        out.push_str("A-");
    }
    out.push_str(&base);
    out
}

/// Stable key order within one action: configured keys first (plain before
/// modified, then by label), the hardcoded arrow / page keys last.
fn key_order(c: &KeyChord) -> (bool, bool, String) {
    let builtin = matches!(
        c.code,
        KeyCode::Up
            | KeyCode::Down
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::PageUp
            | KeyCode::PageDown
    );
    (builtin, c.ctrl || c.alt, chord_label(c))
}

/// Join tab-jump keys: digits 1..=N in order collapse to a range `1–N`.
fn tab_keys(mut chords: Vec<(u8, KeyChord)>) -> String {
    chords.sort_by_key(|(i, c)| (*i, key_order(c)));
    let labels: Vec<String> = chords.iter().map(|(_, c)| chord_label(c)).collect();
    let digits = labels.len() > 1
        && labels
            .iter()
            .enumerate()
            .all(|(i, l)| *l == (i + 1).to_string());
    if digits {
        format!("1–{}", labels.len())
    } else {
        labels.join(", ")
    }
}

/// Group the keymap into help sections; leader chords come last.
pub fn help_sections(km: &Keymap) -> Vec<HelpSection> {
    // (section, action, keys) — grouped by action equality.
    let mut groups: Vec<(usize, Action, Vec<KeyChord>)> = Vec::new();
    let mut tabs: Vec<(u8, KeyChord)> = Vec::new();
    for (c, a) in &km.bindings {
        let Some(sec) = section_of(a) else { continue };
        if let Action::TabByIndex(i) = a {
            tabs.push((*i, *c));
            continue;
        }
        match groups.iter_mut().find(|(_, ga, _)| ga == a) {
            Some(g) => g.2.push(*c),
            None => groups.push((sec, a.clone(), vec![*c])),
        }
    }
    let mut out: Vec<HelpSection> = Vec::new();
    for (si, title) in SECTIONS.iter().enumerate() {
        let mut rows: Vec<HelpRow> = groups
            .iter_mut()
            .filter(|(s, _, _)| *s == si)
            .filter_map(|(_, a, keys)| {
                keys.sort_by_key(key_order);
                let label = action_label(a)?;
                let keys = keys.iter().map(chord_label).collect::<Vec<_>>().join(", ");
                Some(HelpRow {
                    keys,
                    label,
                    descr: None,
                })
            })
            .collect();
        rows.sort_by(|a, b| a.label.cmp(&b.label));
        if si == 5 && !tabs.is_empty() {
            rows.push(HelpRow {
                keys: tab_keys(std::mem::take(&mut tabs)),
                label: "jump to tab N".into(),
                descr: None,
            });
        }
        if !rows.is_empty() {
            out.push(HelpSection { title, rows });
        }
    }
    let mut leaders: Vec<HelpRow> = Vec::new();
    for (lc, lm) in &km.leaders {
        let lk = chord_label(lc);
        for (sub, label, action) in &lm.entries {
            let descr = match action {
                Action::SourceJump(s) => format!("jump → {s}"),
                _ => action_label(action).unwrap_or_else(|| label.clone()),
            };
            leaders.push(HelpRow {
                keys: format!("{lk} {}", chord_label(sub)),
                label: label.clone(),
                descr: Some(descr),
            });
        }
    }
    leaders.sort_by(|a, b| a.keys.cmp(&b.keys));
    if !leaders.is_empty() {
        out.push(HelpSection {
            title: "Leader chords",
            rows: leaders,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::KeyBindings;

    fn default_sections() -> Vec<HelpSection> {
        let mut kb = KeyBindings::default();
        kb.merge_defaults();
        help_sections(&Keymap::from_config(&kb))
    }

    fn row<'a>(secs: &'a [HelpSection], title: &str, label: &str) -> &'a HelpRow {
        secs.iter()
            .find(|s| s.title == title)
            .and_then(|s| s.rows.iter().find(|r| r.label == label))
            .unwrap_or_else(|| panic!("no {title}/{label}"))
    }

    #[test]
    fn sections_in_fixed_order() {
        let titles: Vec<&str> = default_sections().iter().map(|s| s.title).collect();
        assert_eq!(
            titles,
            [
                "Navigation",
                "Playback",
                "Queue",
                "Library",
                "View",
                "Tabs",
                "Leader chords"
            ]
        );
    }

    #[test]
    fn aliases_join_on_one_line_in_stable_order() {
        let secs = default_sections();
        assert_eq!(
            row(&secs, "Navigation", "activate / play").keys,
            "Enter, l, Right"
        );
        assert_eq!(row(&secs, "Navigation", "back").keys, "Esc, h, Left");
        assert_eq!(row(&secs, "Navigation", "down").keys, "j, Down");
        assert_eq!(row(&secs, "Tabs", "next tab").keys, "Tab, C-n");
        // Stable across rebuilds (keys come from a HashMap).
        assert_eq!(secs, default_sections());
    }

    #[test]
    fn tab_digits_collapse_and_seek_label_derives() {
        let secs = default_sections();
        assert_eq!(row(&secs, "Tabs", "jump to tab N").keys, "1–9");
        let tabs = secs.iter().find(|s| s.title == "Tabs").unwrap();
        assert_eq!(tabs.rows.len(), 3);
        assert_eq!(row(&secs, "Playback", "seek -10s").keys, "H");
        assert_eq!(row(&secs, "Playback", "seek +10s").keys, "L");
    }

    #[test]
    fn leader_rows_carry_descr() {
        let secs = default_sections();
        let r = row(&secs, "Leader chords", "Spotify");
        assert_eq!(r.keys, "g s");
        assert_eq!(r.descr.as_deref(), Some("jump → spotify"));
    }
}
