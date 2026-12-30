use crate::types::ItemDisplay;

#[derive(Debug, Clone)]
pub struct QueuedItem {
    pub source_scheme: &'static str,
    pub uri: String,
    pub display: ItemDisplay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatMode {
    Off,
    Track,
    All,
}

impl RepeatMode {
    pub fn cycle(self) -> Self {
        match self {
            RepeatMode::Off => RepeatMode::All,
            RepeatMode::All => RepeatMode::Track,
            RepeatMode::Track => RepeatMode::Off,
        }
    }
    pub fn icon(self) -> &'static str {
        // Monochrome ASCII glyphs so the theme color carries through. Avoid
        // colorful emojis that override the foreground.
        match self {
            RepeatMode::Off => "",
            RepeatMode::All => "↻",
            RepeatMode::Track => "↻1",
        }
    }
}

#[derive(Debug, Default)]
pub struct Queue {
    items: Vec<QueuedItem>,
    /// Parallel to `items`: true for a user-pinned item queued via `a`
    /// ("play next"). An unplayed manual item (index > current) survives
    /// `replace_auto`; a played one (index <= current) is dropped there.
    manual: Vec<bool>,
    current: Option<usize>,
    /// Set when the playing row is removed (`current` becomes None): the
    /// index of the item that followed it, so the next advance resumes there
    /// instead of restarting at 0. Cleared whenever `current` is set again.
    resume: Option<usize>,
}

impl Queue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append a single item. Used by IPC `:play <uri>` and similar one-shots.
    /// Does NOT mark it as manual — manual = explicit `a` action only.
    pub fn push(&mut self, item: QueuedItem) {
        self.items.push(item);
        self.manual.push(false);
    }

    /// Index the next forward step plays (before any repeat wrap).
    fn next_index(&self) -> usize {
        self.current.map_or(self.resume.unwrap_or(0), |i| i + 1)
    }

    /// Insert a user-pinned item directly after the currently-playing track
    /// (Spotify "play next" semantics). Pending manual items right after
    /// current form a FIFO: a new one lands after them, so the second queued
    /// track plays after the first. When nothing is playing, the item lands
    /// at the slot the next advance plays.
    pub fn push_manual(&mut self, item: QueuedItem) {
        let mut pos = self.next_index().min(self.items.len());
        while pos < self.items.len() && self.manual[pos] {
            pos += 1;
        }
        self.items.insert(pos, item);
        self.manual.insert(pos, true);
        // Bump `current` / `resume` if the insert pushed them down. A
        // `resume` equal to `pos` stays put: it now names the new item.
        if let Some(c) = self.current.as_mut() {
            if *c >= pos {
                *c += 1;
            }
        }
        if let Some(r) = self.resume.as_mut() {
            if *r > pos {
                *r += 1;
            }
        }
    }

    /// Replace the auto-queue with `items` and make
    /// `items[current_offset_in_items]` current. Unplayed manual items
    /// (after current) survive and play right after the new current track;
    /// played ones and the old auto items are dropped. Resulting layout:
    /// `items[..offset]`, chosen (current), pending manual, `items[offset+1..]`.
    pub fn replace_auto(&mut self, items: Vec<QueuedItem>, current_offset_in_items: usize) {
        let first_pending = self.next_index();
        let old = std::mem::take(&mut self.items);
        let old_manual = std::mem::take(&mut self.manual);
        let pending: Vec<QueuedItem> = old
            .into_iter()
            .zip(old_manual)
            .enumerate()
            .filter(|(i, (_, m))| *m && *i >= first_pending)
            .map(|(_, (it, _))| it)
            .collect();
        self.resume = None;
        if items.is_empty() {
            // Nothing to play: keep the pending manual items queued.
            self.manual = vec![true; pending.len()];
            self.items = pending;
            self.current = None;
            return;
        }
        let chosen = current_offset_in_items.min(items.len() - 1);
        let mut rest = items;
        let tail = rest.split_off(chosen + 1);
        let n_pending = pending.len();
        self.items = rest;
        self.manual = vec![false; self.items.len()];
        self.items.extend(pending);
        self.manual.extend(std::iter::repeat_n(true, n_pending));
        self.manual.extend(std::iter::repeat_n(false, tail.len()));
        self.items.extend(tail);
        self.current = Some(chosen);
    }

    /// Number of unplayed manual items (queued via `a`, not yet reached).
    pub fn manual_count(&self) -> usize {
        let from = self.next_index().min(self.manual.len());
        self.manual[from..].iter().filter(|m| **m).count()
    }

    pub fn items(&self) -> &[QueuedItem] {
        &self.items
    }

    pub fn current_index(&self) -> Option<usize> {
        self.current
    }

    pub fn current(&self) -> Option<&QueuedItem> {
        self.current.and_then(|i| self.items.get(i))
    }

    pub fn set_current(&mut self, idx: usize) {
        if idx < self.items.len() {
            self.current = Some(idx);
            self.resume = None;
        }
    }

    pub fn advance(&mut self) -> Option<&QueuedItem> {
        self.advance_with(RepeatMode::Off)
    }

    /// Advance considering repeat. Always linear: shuffle is applied to the
    /// order itself (at activation and on shuffle toggle), so manual items
    /// and repeat behave the same with shuffle on. `repeat = Track` stays on
    /// current; `repeat = All` wraps around to 0 at the end; `repeat = Off`
    /// falls off the end (returns None).
    pub fn advance_with(&mut self, repeat: RepeatMode) -> Option<&QueuedItem> {
        if self.items.is_empty() {
            return None;
        }
        if matches!(repeat, RepeatMode::Track) {
            if let Some(i) = self.current {
                return self.items.get(i);
            }
        }
        let next = self.next_index();
        let next = if next < self.items.len() {
            next
        } else if matches!(repeat, RepeatMode::All) {
            0
        } else {
            return None;
        };
        self.current = Some(next);
        self.resume = None;
        self.items.get(next)
    }

    /// Step back one item. At the start, `repeat = All` wraps to the last
    /// item; otherwise returns None and leaves current unchanged.
    pub fn back(&mut self, repeat: RepeatMode) -> Option<&QueuedItem> {
        let here = self.current.or(self.resume)?;
        let prev = match here.checked_sub(1) {
            Some(p) => p.min(self.items.len().checked_sub(1)?),
            None if matches!(repeat, RepeatMode::All) => self.items.len().checked_sub(1)?,
            None => return None,
        };
        self.current = Some(prev);
        self.resume = None;
        self.items.get(prev)
    }

    /// Shuffle the not-yet-played auto items after current (or after the
    /// resume point). Current, history and manual items keep their slots, so
    /// "play next" items still play next.
    pub fn shuffle_upcoming(&mut self) {
        let from = self.next_index().min(self.items.len());
        let slots: Vec<usize> = (from..self.items.len())
            .filter(|&i| !self.manual[i])
            .collect();
        let mut order = slots.clone();
        shuffle_in_place(&mut order);
        let mut taken: Vec<Option<QueuedItem>> = std::mem::take(&mut self.items)
            .into_iter()
            .map(Some)
            .collect();
        let picked: Vec<QueuedItem> = order.iter().map(|&i| taken[i].take().unwrap()).collect();
        for (&slot, it) in slots.iter().zip(picked) {
            taken[slot] = Some(it);
        }
        self.items = taken.into_iter().map(|o| o.unwrap()).collect();
    }

    /// Remove the item at `idx`. Adjusts `current`: shifts down if the
    /// removed item sat before current. Removing the playing row clears
    /// `current` (caller stops playback) and records a resume hint so the
    /// next advance plays the item that followed it. Returns true if removed.
    pub fn remove(&mut self, idx: usize) -> bool {
        if idx >= self.items.len() {
            return false;
        }
        self.items.remove(idx);
        self.manual.remove(idx);
        match self.current {
            Some(c) if c == idx => {
                self.current = None;
                self.resume = Some(idx);
            }
            Some(c) if c > idx => self.current = Some(c - 1),
            _ => {}
        }
        if let Some(r) = self.resume.as_mut() {
            if *r > idx {
                *r -= 1;
            }
        }
        true
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.manual.clear();
        self.current = None;
        self.resume = None;
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// True when item `i` was queued with `a` ("play next").
    pub fn is_manual(&self, i: usize) -> bool {
        self.manual.get(i).copied().unwrap_or(false)
    }

    /// Rebuild a queue from a saved session: (item, manual flag) pairs. An
    /// out-of-range `current` becomes `None`.
    pub fn from_saved(entries: Vec<(QueuedItem, bool)>, current: Option<usize>) -> Self {
        let current = current.filter(|&c| c < entries.len());
        let (items, manual) = entries.into_iter().unzip();
        Self {
            items,
            manual,
            current,
            resume: None,
        }
    }

    /// Move the item at `from` to index `to`. `current` follows the playing
    /// item and the item keeps its manual ("play next") flag. Returns false
    /// when either index is out of range.
    pub fn move_item(&mut self, from: usize, to: usize) -> bool {
        let len = self.items.len();
        if from >= len || to >= len {
            return false;
        }
        if from == to {
            return true;
        }
        let item = self.items.remove(from);
        self.items.insert(to, item);
        let flag = self.manual.remove(from);
        self.manual.insert(to, flag);
        let follow = |c: usize| {
            if c == from {
                to
            } else if from < c && c <= to {
                c - 1
            } else if to <= c && c < from {
                c + 1
            } else {
                c
            }
        };
        self.current = self.current.map(follow);
        self.resume = self.resume.map(follow);
        true
    }

    /// Capture the whole queue state for a one-level undo.
    pub fn snapshot(&self) -> QueueSnapshot {
        QueueSnapshot {
            items: self.items.clone(),
            manual: self.manual.clone(),
            current: self.current,
            resume: self.resume,
        }
    }

    /// Restore a state captured by `snapshot`.
    pub fn restore(&mut self, snap: QueueSnapshot) {
        let len = snap.items.len();
        self.items = snap.items;
        self.manual = snap.manual;
        self.manual.resize(len, false);
        self.current = snap.current.filter(|&c| c < len);
        self.resume = snap.resume.filter(|&r| r <= len);
    }
}

/// Saved queue state for undo (see `Queue::snapshot` / `Queue::restore`).
#[derive(Debug, Clone)]
pub struct QueueSnapshot {
    items: Vec<QueuedItem>,
    manual: Vec<bool>,
    current: Option<usize>,
    resume: Option<usize>,
}

/// Fisher-Yates shuffle using wall-clock nanos as a cheap seed source and
/// xorshift64 as the generator — avoids pulling `rand` for one call.
pub fn shuffle_in_place<T>(v: &mut [T]) {
    if v.len() < 2 {
        return;
    }
    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0xDEAD_BEEF)
        | 1;
    for i in (1..v.len()).rev() {
        // xorshift64
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let j = (seed as usize) % (i + 1);
        v.swap(i, j);
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod prop;

#[cfg(test)]
mod move_undo_tests;
