//! Single-line text editor shared by the `/` filter, the `:` command bar and
//! the search box. Holds the buffer, a cursor counted in chars (never bytes,
//! so multi-byte text stays safe) and an in-memory input history.
//!
//! Keys follow readline: C-a/C-e home/end, C-b/C-f char moves, A-b/A-f word
//! moves, C-w/C-u/C-k kills. Any other Ctrl/Alt chord is swallowed so it
//! never types its bare letter into the buffer.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::Span;

/// Max entries kept per input history.
const HISTORY_CAP: usize = 50;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineEdit {
    buf: String,
    /// Cursor position as a char index in `0..=char_count`.
    cursor: usize,
    history: Vec<String>,
    /// Index into `history` while the user walks it; `None` = editing a draft.
    hist_pos: Option<usize>,
    /// The text that was in the buffer when the history walk started.
    draft: String,
}

impl LineEdit {
    pub fn new() -> Self {
        Self::default()
    }

    /// Buffer seeded with `s`, cursor at the end.
    pub fn with_text(s: &str) -> Self {
        let mut e = Self::new();
        e.set_text(s);
        e
    }

    pub fn as_str(&self) -> &str {
        &self.buf
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Cursor position in chars.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    fn char_count(&self) -> usize {
        self.buf.chars().count()
    }

    /// Byte offset of char index `i` (clamped to the end of the buffer).
    fn byte_at(&self, i: usize) -> usize {
        self.buf
            .char_indices()
            .nth(i)
            .map(|(b, _)| b)
            .unwrap_or(self.buf.len())
    }

    fn char_at(&self, i: usize) -> Option<char> {
        self.buf.chars().nth(i)
    }

    /// Replace the buffer; cursor goes to the end. History is kept.
    pub fn set_text(&mut self, s: &str) {
        self.buf = s.to_string();
        self.cursor = self.char_count();
    }

    /// Empty the buffer and end any history walk. History is kept.
    pub fn clear(&mut self) {
        self.buf.clear();
        self.cursor = 0;
        self.hist_pos = None;
    }

    /// Return the text and clear the buffer.
    pub fn take(&mut self) -> String {
        let s = std::mem::take(&mut self.buf);
        self.clear();
        s
    }

    pub fn insert_char(&mut self, c: char) {
        let b = self.byte_at(self.cursor);
        self.buf.insert(b, c);
        self.cursor += 1;
    }

    /// Insert pasted text at the cursor. Newlines and other control chars
    /// are dropped: every input is a single line.
    pub fn insert_str(&mut self, s: &str) {
        for c in s.chars().filter(|c| !c.is_control()) {
            self.insert_char(c);
        }
    }

    /// Delete chars in `from..to` (char indices); cursor lands on `from`.
    fn delete_range(&mut self, from: usize, to: usize) -> bool {
        if from >= to {
            return false;
        }
        let (a, b) = (self.byte_at(from), self.byte_at(to));
        self.buf.replace_range(a..b, "");
        self.cursor = from;
        true
    }

    pub fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.delete_range(self.cursor - 1, self.cursor)
    }

    pub fn delete(&mut self) -> bool {
        if self.cursor >= self.char_count() {
            return false;
        }
        self.delete_range(self.cursor, self.cursor + 1)
    }

    /// C-w: delete back to the previous whitespace boundary (readline's
    /// unix-word-rubout).
    pub fn delete_word_back(&mut self) -> bool {
        let mut i = self.cursor;
        while i > 0 && self.char_at(i - 1).is_some_and(char::is_whitespace) {
            i -= 1;
        }
        while i > 0 && self.char_at(i - 1).is_some_and(|c| !c.is_whitespace()) {
            i -= 1;
        }
        self.delete_range(i, self.cursor)
    }

    pub fn kill_to_start(&mut self) -> bool {
        self.delete_range(0, self.cursor)
    }

    pub fn kill_to_end(&mut self) -> bool {
        let n = self.char_count();
        self.delete_range(self.cursor, n)
    }

    pub fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.char_count());
    }

    pub fn home(&mut self) {
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.cursor = self.char_count();
    }

    /// A-b: back to the start of the previous alphanumeric word.
    pub fn word_left(&mut self) {
        let mut i = self.cursor;
        while i > 0 && self.char_at(i - 1).is_some_and(|c| !c.is_alphanumeric()) {
            i -= 1;
        }
        while i > 0 && self.char_at(i - 1).is_some_and(char::is_alphanumeric) {
            i -= 1;
        }
        self.cursor = i;
    }

    /// A-f: forward to the end of the next alphanumeric word.
    pub fn word_right(&mut self) {
        let n = self.char_count();
        let mut i = self.cursor;
        while i < n && self.char_at(i).is_some_and(|c| !c.is_alphanumeric()) {
            i += 1;
        }
        while i < n && self.char_at(i).is_some_and(char::is_alphanumeric) {
            i += 1;
        }
        self.cursor = i;
    }

    /// Apply one editing key. Returns true when the buffer TEXT changed
    /// (cursor-only moves return false). Enter, Esc, Up and Down are the
    /// caller's job; every key that reaches here is consumed, and Ctrl/Alt
    /// chords that are not editing commands never insert text.
    pub fn handle_key(&mut self, ev: &KeyEvent) -> bool {
        let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
        let alt = ev.modifiers.contains(KeyModifiers::ALT);
        match ev.code {
            KeyCode::Char(c) if ctrl && !alt => match c.to_ascii_lowercase() {
                'a' => self.home(),
                'e' => self.end(),
                'b' => self.left(),
                'f' => self.right(),
                'h' => return self.backspace(),
                'w' => return self.delete_word_back(),
                'u' => return self.kill_to_start(),
                'k' => return self.kill_to_end(),
                _ => {}
            },
            KeyCode::Char(c) if alt && !ctrl => match c.to_ascii_lowercase() {
                'b' => self.word_left(),
                'f' => self.word_right(),
                _ => {}
            },
            KeyCode::Char(_) if ctrl || alt => {}
            KeyCode::Char(c) => {
                self.insert_char(c);
                return true;
            }
            KeyCode::Backspace if ctrl || alt => return self.delete_word_back(),
            KeyCode::Backspace => return self.backspace(),
            KeyCode::Delete => return self.delete(),
            KeyCode::Left if ctrl || alt => self.word_left(),
            KeyCode::Right if ctrl || alt => self.word_right(),
            KeyCode::Left => self.left(),
            KeyCode::Right => self.right(),
            KeyCode::Home => self.home(),
            KeyCode::End => self.end(),
            _ => {}
        }
        false
    }

    /// Record the current text in the history (skips empty text and a
    /// repeat of the newest entry) and end any history walk.
    pub fn remember(&mut self) {
        self.hist_pos = None;
        let s = self.buf.trim();
        if s.is_empty() || self.history.last().is_some_and(|l| l == s) {
            return;
        }
        self.history.push(s.to_string());
        if self.history.len() > HISTORY_CAP {
            self.history.remove(0);
        }
    }

    /// Up: step to the previous (older) history entry.
    pub fn history_prev(&mut self) {
        let pos = match self.hist_pos {
            _ if self.history.is_empty() => return,
            None => {
                self.draft = self.buf.clone();
                self.history.len() - 1
            }
            Some(i) => i.saturating_sub(1),
        };
        self.hist_pos = Some(pos);
        let s = self.history[pos].clone();
        self.set_text(&s);
    }

    /// Down: step to the next (newer) entry; past the newest, restore the draft.
    pub fn history_next(&mut self) {
        let Some(i) = self.hist_pos else { return };
        if i + 1 < self.history.len() {
            self.hist_pos = Some(i + 1);
            let s = self.history[i + 1].clone();
            self.set_text(&s);
        } else {
            self.hist_pos = None;
            let d = std::mem::take(&mut self.draft);
            self.set_text(&d);
        }
    }

    /// Spans for rendering with the cursor cell reversed. At the end of the
    /// buffer the cursor is a reversed blank cell.
    pub fn spans(&self, style: Style) -> Vec<Span<'static>> {
        let b = self.byte_at(self.cursor);
        let (before, rest) = self.buf.split_at(b);
        let mut it = rest.chars();
        let cur = it.next().map(String::from).unwrap_or_else(|| " ".into());
        vec![
            Span::styled(before.to_string(), style),
            Span::styled(cur, style.add_modifier(Modifier::REVERSED)),
            Span::styled(it.as_str().to_string(), style),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, m: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, m)
    }
    fn ch(c: char) -> KeyEvent {
        key(KeyCode::Char(c), KeyModifiers::NONE)
    }
    fn ctrl(c: char) -> KeyEvent {
        key(KeyCode::Char(c), KeyModifiers::CONTROL)
    }
    fn alt(c: char) -> KeyEvent {
        key(KeyCode::Char(c), KeyModifiers::ALT)
    }
    fn typed(s: &str) -> LineEdit {
        let mut e = LineEdit::new();
        for c in s.chars() {
            assert!(e.handle_key(&ch(c)));
        }
        e
    }

    #[test]
    fn insert_at_cursor() {
        let mut e = typed("ac");
        e.handle_key(&key(KeyCode::Left, KeyModifiers::NONE));
        e.handle_key(&ch('b'));
        assert_eq!(e.as_str(), "abc");
        assert_eq!(e.cursor(), 2);
    }

    #[test]
    fn shift_char_inserts() {
        let mut e = LineEdit::new();
        assert!(e.handle_key(&key(KeyCode::Char('A'), KeyModifiers::SHIFT)));
        assert_eq!(e.as_str(), "A");
    }

    #[test]
    fn backspace_and_delete() {
        let mut e = typed("abc");
        assert!(e.handle_key(&key(KeyCode::Backspace, KeyModifiers::NONE)));
        assert_eq!(e.as_str(), "ab");
        e.home();
        assert!(!e.backspace());
        assert!(e.handle_key(&key(KeyCode::Delete, KeyModifiers::NONE)));
        assert_eq!(e.as_str(), "b");
        e.end();
        assert!(!e.delete());
        assert_eq!(e.as_str(), "b");
    }

    #[test]
    fn moves_clamp() {
        let mut e = typed("ab");
        e.handle_key(&key(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(e.cursor(), 2);
        e.handle_key(&key(KeyCode::Home, KeyModifiers::NONE));
        assert_eq!(e.cursor(), 0);
        e.handle_key(&key(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(e.cursor(), 0);
        e.handle_key(&key(KeyCode::End, KeyModifiers::NONE));
        assert_eq!(e.cursor(), 2);
    }

    #[test]
    fn readline_chords_move() {
        let mut e = typed("abc");
        assert!(!e.handle_key(&ctrl('a')));
        assert_eq!(e.cursor(), 0);
        e.handle_key(&ctrl('f'));
        assert_eq!(e.cursor(), 1);
        e.handle_key(&ctrl('e'));
        assert_eq!(e.cursor(), 3);
        e.handle_key(&ctrl('b'));
        assert_eq!(e.cursor(), 2);
        assert_eq!(e.as_str(), "abc");
    }

    #[test]
    fn ctrl_w_deletes_word_back() {
        let mut e = typed("foo bar  ");
        assert!(e.handle_key(&ctrl('w')));
        assert_eq!(e.as_str(), "foo ");
        assert!(e.handle_key(&ctrl('w')));
        assert_eq!(e.as_str(), "");
        assert!(!e.handle_key(&ctrl('w')));
    }

    #[test]
    fn ctrl_w_mid_buffer() {
        let mut e = typed("one two three");
        e.word_left(); // before "three"
        assert!(e.handle_key(&ctrl('w')));
        assert_eq!(e.as_str(), "one three");
        assert_eq!(e.cursor(), 4);
    }

    #[test]
    fn ctrl_u_and_ctrl_k() {
        let mut e = typed("hello world");
        e.word_left();
        assert!(e.handle_key(&ctrl('k')));
        assert_eq!(e.as_str(), "hello ");
        e.left();
        assert!(e.handle_key(&ctrl('u')));
        assert_eq!(e.as_str(), " ");
        assert_eq!(e.cursor(), 0);
        assert!(!e.handle_key(&ctrl('u')));
    }

    #[test]
    fn alt_word_moves() {
        let mut e = typed("foo-bar baz");
        e.handle_key(&alt('b'));
        assert_eq!(e.cursor(), 8);
        e.handle_key(&alt('b'));
        assert_eq!(e.cursor(), 4);
        e.handle_key(&alt('b'));
        assert_eq!(e.cursor(), 0);
        e.handle_key(&alt('f'));
        assert_eq!(e.cursor(), 3);
        e.handle_key(&alt('f'));
        assert_eq!(e.cursor(), 7);
        e.handle_key(&key(KeyCode::Right, KeyModifiers::CONTROL));
        assert_eq!(e.cursor(), 11);
    }

    #[test]
    fn unbound_chords_do_not_insert() {
        let mut e = typed("x");
        for k in [ctrl('z'), ctrl('p'), alt('x'), alt('w')] {
            assert!(!e.handle_key(&k));
        }
        let both = key(
            KeyCode::Char('q'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        assert!(!e.handle_key(&both));
        assert!(!e.handle_key(&key(KeyCode::Tab, KeyModifiers::NONE)));
        assert_eq!(e.as_str(), "x");
    }

    #[test]
    fn utf8_cursor_counts_chars() {
        let mut e = typed("héllo wörld");
        assert_eq!(e.cursor(), 11);
        e.handle_key(&alt('b'));
        assert_eq!(e.cursor(), 6);
        e.backspace();
        assert_eq!(e.as_str(), "héllowörld");
        e.home();
        e.right();
        e.delete();
        assert_eq!(e.as_str(), "hllowörld");
        e.insert_char('日');
        e.insert_char('本');
        assert_eq!(e.as_str(), "h日本llowörld");
        assert_eq!(e.cursor(), 3);
        assert!(e.handle_key(&ctrl('w')));
        assert_eq!(e.as_str(), "llowörld");
        e.end();
        e.handle_key(&key(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(e.as_str(), "llowörl");
    }

    #[test]
    fn emoji_and_kill() {
        let mut e = LineEdit::with_text("a🎵b");
        assert_eq!(e.cursor(), 3);
        e.left();
        e.handle_key(&ctrl('k'));
        assert_eq!(e.as_str(), "a🎵");
        e.handle_key(&ctrl('h'));
        assert_eq!(e.as_str(), "a");
    }

    #[test]
    fn paste_strips_newlines() {
        let mut e = typed("ab");
        e.left();
        e.insert_str("x\r\ny\tz\n");
        assert_eq!(e.as_str(), "axyzb");
        assert_eq!(e.cursor(), 4);
    }

    #[test]
    fn take_clears_and_keeps_history() {
        let mut e = typed("q");
        e.remember();
        assert_eq!(e.take(), "q");
        assert!(e.is_empty());
        assert_eq!(e.cursor(), 0);
        e.history_prev();
        assert_eq!(e.as_str(), "q");
    }

    #[test]
    fn history_walk_restores_draft() {
        let mut e = LineEdit::new();
        for s in ["one", "two", "three"] {
            e.set_text(s);
            e.remember();
        }
        e.set_text("dra");
        e.history_prev();
        assert_eq!(e.as_str(), "three");
        assert_eq!(e.cursor(), 5);
        e.history_prev();
        e.history_prev();
        e.history_prev(); // clamps at the oldest
        assert_eq!(e.as_str(), "one");
        e.history_next();
        assert_eq!(e.as_str(), "two");
        e.history_next();
        e.history_next();
        assert_eq!(e.as_str(), "dra");
        e.history_next(); // no-op outside a walk
        assert_eq!(e.as_str(), "dra");
    }

    #[test]
    fn history_skips_dupes_and_empty_and_caps() {
        let mut e = LineEdit::new();
        e.history_prev(); // empty history: no-op
        assert!(e.is_empty());
        for s in ["a", "a", "  ", "b", "a"] {
            e.set_text(s);
            e.remember();
        }
        assert_eq!(e.history, vec!["a", "b", "a"]);
        for i in 0..60 {
            e.set_text(&i.to_string());
            e.remember();
        }
        assert_eq!(e.history.len(), HISTORY_CAP);
        assert_eq!(e.history[0], "10");
        assert_eq!(e.history.last().unwrap(), "59");
    }

    #[test]
    fn spans_reverse_cursor_cell() {
        let mut e = LineEdit::with_text("aé");
        let s = e.spans(Style::default());
        assert_eq!(s[0].content, "aé");
        assert_eq!(s[1].content, " ");
        assert!(s[1].style.add_modifier.contains(Modifier::REVERSED));
        e.left();
        let s = e.spans(Style::default());
        assert_eq!(s[0].content, "a");
        assert_eq!(s[1].content, "é");
        assert_eq!(s[2].content, "");
    }
}
