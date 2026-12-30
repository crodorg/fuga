use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::source::mpd_handle::{self, MpdLink};
use anyhow::{Context, Result};
use crossterm::event::{Event, KeyEventKind, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui_image::protocol::StatefulProtocol;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::time::{self, Interval};
use tokio_util::sync::CancellationToken;

use crate::art_cache::ArtCache;
use crate::config::Config;
use crate::config::Hooks;
use crate::config::TabAlignment;
use crate::dispatch::Dispatcher;
use crate::keys::{Action, KeyChord, Keymap, LeaderMap};
use crate::queue::{Queue, QueuedItem, RepeatMode, shuffle_in_place};
use crate::source::local::LocalSource;
use crate::term_probe::Term;
use crate::theme::Theme;
use crate::types::{
    ArtSize, Category, DeviceEntry, Entry, EntryKind, Item, PlayState, SortAxis, SourceMode,
};
use crate::ui;
use crate::widgets::thumb_list::ThumbRowSpec;

/// Modal state for the Add-to-Playlist picker. Opened from the action
/// menu when the hovered row is a Spotify track. Selecting a row calls
/// `playlist_add_items` and closes the modal.
#[derive(Debug, Clone)]
pub struct PlaylistPicker {
    /// Spotify track URI to add (passed back into playlist_add_items).
    pub track_uri: String,
    /// User-writable playlists in display order.
    pub entries: Vec<Entry>,
    pub sel: usize,
}

/// One panel of a browse-category navigation stack.
#[derive(Clone)]
pub enum LibraryView {
    /// One source's browse result (single-source view).
    Entries {
        scheme: &'static str,
        label: String,
        entries: Vec<Entry>,
    },
    /// A flat list of tracks (e.g., album expansion).
    Tracks { label: String, items: Vec<Item> },
    /// Multi-source merged view rendered as grouped sections. Used by the
    /// History tab (one section per contiguous same-scheme run) and
    /// available to a future "merged" mode.
    Sections {
        label: String,
        sections: Vec<Section>,
    },
}

/// One section in a `LibraryView::Sections` view: scheme + display name +
/// the entries from that source.
#[derive(Clone)]
pub struct Section {
    pub scheme: &'static str,
    pub display_name: String,
    pub entries: Vec<Entry>,
}

/// Per-category breadcrumb + cursor + scroll state. Browse-style categories
/// (Albums, Artists, Playlists, Stations, Radio, SomaFm) each get one of
/// these; Queue / Search keep their own state shape elsewhere on `App`.
pub struct CategoryState {
    pub stack: Vec<LibraryView>,
    pub cursor: usize,
    pub top: usize,
    /// True once the initial root view has been fetched; lets the UI show a
    /// "loading…" placeholder before the first fetch lands.
    pub loaded: bool,
    /// Active sort axis for this tab, persisted across visits. `None` =
    /// source-native order.
    pub sort: Option<SortAxis>,
    /// Parent `(cursor, top)` pairs, in stack order — entry `i` is the
    /// position to restore when popping back to `stack[i]`. Pushed on every
    /// descend, popped on every `back`. Cleared on full refresh / mode
    /// switch where the breadcrumb itself is wiped.
    pub parent_cursors: Vec<(usize, usize)>,
    /// URIs descended into, parallel to descents. Top of vec = URI of the
    /// view currently visible (i.e. the one whose `browse(uri)` produced
    /// `stack.last()`). Empty = at root (the root view was produced by
    /// `fetch_category_root`, not by `browse(uri)`).
    ///
    /// Lets context-sensitive actions ("remove from playlist") know what
    /// container they're inside without re-walking the breadcrumb.
    pub descend_uris: Vec<String>,
    /// Parallel to descents — entry `i` records the tab index the user
    /// was on *before* pushing `stack[i+1]`. `Some(idx)` only when the
    /// descent crossed tabs (e.g. Search → detail in Spotify); `None`
    /// for ordinary in-tab descents. On `back()`, popping a `Some`
    /// restores `active_tab_idx` so back from a cross-tab descent
    /// returns to the originating tab.
    pub origin_tabs: Vec<Option<usize>>,
    /// Monotonic counter bumped on each descend push. Tagged into the
    /// `ViewId` of any streaming task spawned for this category so a
    /// back-then-redescend-same-URI sequence can't route the old
    /// stream's late batches into the new view.
    pub descend_epoch: u64,
    /// True while a streaming browse task is feeding rows into the
    /// current top-of-stack view. Drives the animated `...` indicator
    /// in the view header. Set on descent push; cleared by
    /// `handle_row_batch` when a batch carries `finished == true` or
    /// reports an error.
    pub streaming: bool,
}

impl CategoryState {
    pub fn new() -> Self {
        Self {
            stack: Vec::new(),
            cursor: 0,
            top: 0,
            loaded: false,
            sort: None,
            parent_cursors: Vec::new(),
            descend_uris: Vec::new(),
            origin_tabs: Vec::new(),
            descend_epoch: 0,
            streaming: false,
        }
    }
}

impl Default for CategoryState {
    fn default() -> Self {
        Self::new()
    }
}

/// Identifies a specific browse view by (category, depth, epoch). Streaming
/// browse tasks tag each batch with the `ViewId` it was spawned for; the
/// main loop drops batches whose `ViewId` no longer matches the current
/// view. The epoch is bumped on every descent push so a back-then-redescend
/// sequence — same URI or not — gets a fresh ViewId and the previous
/// stream's late batches are filtered out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewId {
    pub category: Category,
    pub depth: usize,
    pub epoch: u64,
}

/// One pagination page (or stream terminator) from a streaming browse task.
/// `finished = true` signals end-of-stream so the main loop can run any
/// post-load work (auto-sort, status toast clear). `batch` is `Ok(rows)`
/// for a normal page or `Err(_)` for a mid-stream error.
///
/// `is_extend = true` means the batch came from a "load more" activation:
/// the rows are appended to an already-populated view, cursor jumps to the
/// first new row, and the auto-sort/pinning pass is skipped (the existing
/// rows are already in the user's chosen order and re-sorting would lose
/// the cursor position).
#[derive(Debug)]
pub struct RowBatch {
    pub view_id: ViewId,
    pub batch: Result<Vec<Entry>>,
    pub finished: bool,
    pub is_extend: bool,
}

/// Everything a background task delivers to the main loop travels as one of
/// these down a single channel, drained by `App::handle_app_event`. Replaces
/// the former trio of `Arc<Mutex<Option<T>>>` inboxes (toast / lyrics / view
/// poll) plus the bare `()` wake channel and the separate row-batch channel —
/// one typed pipe instead of five ad-hoc delivery paths.
#[derive(Debug)]
pub enum AppEvent {
    /// A background task finished with a user-visible status line.
    Toast(String),
    /// A background lyrics fetch resolved (applied only if it still matches
    /// the playing track).
    Lyrics(crate::lyrics::TrackLyrics),
    /// A Spotify open-view poll produced a fresh `(path, snapshot)`.
    ViewPoll(String, String),
    /// A streaming-browse pagination page.
    Rows(RowBatch),
    /// Results from a spawned `run_search`. Applied only if `generation` still
    /// matches (a newer query supersedes an older in-flight one).
    SearchResults {
        generation: u64,
        groups: Vec<SearchGroup>,
        /// Per-source failures (`scheme: error`), shown in the results pane.
        errors: Vec<String>,
    },
    /// Device list from a spawned `open_device_picker` fetch (`Ok`) or a
    /// pre-formatted error (`Err`). Applied only while the modal is still open.
    Devices(Result<Vec<crate::types::DeviceEntry>, String>),
    /// A spawned play reached the source. Applied only if `generation` is
    /// still the dispatcher's current play generation.
    PlayStarted { generation: u64, item: QueuedItem },
    /// A spawned play failed (resolve or source play). Stale ones are dropped.
    PlayFailed { generation: u64, err: String },
    /// A bare "state changed, redraw" poke with no payload (e.g. an art
    /// fetch completing).
    Wake,
    /// Full-size now-playing art for `uri`. Applied only if `uri` is still
    /// the now-playing track.
    NowPlayingArt {
        uri: String,
        img: Result<Arc<image::DynamicImage>, String>,
    },
    /// Saved-state probe for `uri` (`None` = probe failed). Applied only if
    /// `uri` is still the now-playing track.
    Liked { uri: String, liked: Option<bool> },
    /// A spawned like/unlike finished: `was_liked` is the pre-toggle state.
    LikeToggled {
        uri: String,
        scheme: String,
        was_liked: bool,
        res: Result<(), String>,
    },
    /// A spawned go-to-artist/album resolve. Applied only if the user is
    /// still on the tab and stack depth captured in `origin`.
    Relation {
        origin: (usize, usize),
        kind: String,
        rel_uri: String,
        entries: Result<Vec<Entry>, String>,
    },
}

/// How the now-playing art panel is laid out. Cycled by `e` (and the art
/// mouse click) in the order below.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtLayout {
    /// Big cover anchored bottom-right, protruding up into the body; the
    /// full-width bottom bar sits to its left. The default.
    Expanded,
    /// Cover shrunk to bottom-bar height at bottom-right — no overlay into
    /// the list. Bottom bar still full-width to its left.
    Collapsed,
    /// Now-playing becomes a full-height right column: status block on top,
    /// cover below it. The list is a clean full-height rectangle on the left.
    Sidebar,
}

impl ArtLayout {
    /// Next mode in the `e`-cycle: Expanded → Collapsed → Sidebar → Expanded.
    pub fn next(self) -> Self {
        match self {
            ArtLayout::Expanded => ArtLayout::Collapsed,
            ArtLayout::Collapsed => ArtLayout::Sidebar,
            ArtLayout::Sidebar => ArtLayout::Expanded,
        }
    }

    /// Serialized token for the state file.
    pub fn as_str(self) -> &'static str {
        match self {
            ArtLayout::Expanded => "expanded",
            ArtLayout::Collapsed => "collapsed",
            ArtLayout::Sidebar => "sidebar",
        }
    }

    /// Parse a state-file token; unknown values fall back to Expanded.
    pub fn from_token(s: &str) -> Self {
        match s {
            "collapsed" => ArtLayout::Collapsed,
            "sidebar" => ArtLayout::Sidebar,
            _ => ArtLayout::Expanded,
        }
    }
}

pub struct App {
    /// Configured visible tab list. Index `active_tab_idx` selects the active.
    pub tabs: Vec<Category>,
    /// Per-source-scheme tab override map from `[ui.tabs]`. Consulted on
    /// every `set_mode()` so the bar swaps to the user's mode-specific
    /// list when they hit `t`.
    pub tab_overrides: indexmap::IndexMap<String, Vec<String>>,
    pub active_tab_idx: usize,
    pub tab_alignment: TabAlignment,
    /// Per-browse-category state. Queue / Search keep their own fields.
    pub category_states: HashMap<Category, CategoryState>,

    pub status: Option<String>,
    /// Wall-clock instant the current status toast was set. `on_tick` clears
    /// the toast once it's been visible for ~3s so the top-left cell doesn't
    /// keep stale feedback like "queued: …" forever.
    pub status_set_at: Option<Instant>,
    /// Severity of the current toast: drives its color and timeout.
    pub status_severity: crate::status_log::Severity,
    /// Recent status messages for the `:messages` overlay.
    pub status_log: crate::status_log::StatusLog,
    /// `:messages` overlay open. Shares `help_scroll` with the help overlay.
    pub messages_visible: bool,
    pub dirty: bool,

    pub queue: Queue,
    pub queue_cursor: usize,
    pub queue_top: usize,

    pub dispatcher: Dispatcher,
    pub local: Arc<LocalSource>,
    pub art_cache: Arc<ArtCache>,
    pub term: Term,

    pub protocols: HashMap<String, StatefulProtocol>,
    pub fetching: HashSet<String>,
    /// Sender side of the unified background-event channel. Every background
    /// task (streaming browse, lyrics/download/view-poll, art fetch) clones
    /// this and sends a typed `AppEvent`; the main loop drains the matching
    /// `app_event_rx` via `handle_app_event`.
    pub app_event_tx: UnboundedSender<AppEvent>,
    pub thumb_cells: u16,
    /// `[ui] column_headers`. When true, track-columned lists draw an
    /// `Artist / Song / Album / Time` header bar on the box's top border.
    pub column_headers: bool,
    /// `[ui] wrap_columns`. When true, 2-cell (icon-mode) rows wrap each
    /// column's text across both rows instead of truncating.
    pub wrap_columns: bool,
    /// Vertical-axis size knob for the now-playing art panel, from
    /// `[ui] art_height_pct`. 100 = full available height. Clamped to
    /// [20, 100] at use.
    pub art_height_pct: u16,
    /// Horizontal-axis size knob for the now-playing art panel, from
    /// `[ui] art_width_pct`. 100 = full available width. Clamped to
    /// [15, 100] at use.
    pub art_width_pct: u16,
    /// Modes the `T` key walks through. Built from `[ui] thumb_cycle` plus
    /// the startup mode if it wasn't in the list (so we always start on a
    /// member of the cycle).
    pub thumb_cycle: Vec<crate::term_probe::ThumbMode>,

    pub now_playing_protocol: Option<StatefulProtocol>,
    /// Decoded source image behind `now_playing_protocol`, kept so the panel
    /// can rebuild a *fresh* protocol (new graphics id) when toggling between
    /// full and collapsed size. Reusing one protocol across both sizes leaves
    /// the larger Kitty placement blank on some terminals; a fresh id repaints.
    /// Stored directly (not re-peeked from `art_cache`) to survive LRU
    /// eviction and the Spotify art-uri vs library-uri key mismatch.
    pub now_playing_art: Option<Arc<image::DynamicImage>>,
    pub now_playing_uri: Option<String>,
    /// Count of Spotify tracks that failed to start back-to-back without a
    /// successful play in between. A failed track (librespot Unavailable: a
    /// CDN 530 with no fallback in librespot 0.8.0, a region restriction, or a
    /// load failure after a connection hiccup) auto-skips to the next queue
    /// item; this bounds the skipping so a dead session or an all-unavailable
    /// context halts cleanly instead of stampeding the queue into a rate-limit.
    /// Reset to 0 on any successful Playing / clean EndOfTrack.
    pub consecutive_play_failures: u32,
    /// MPD is unreachable; the supervisor redials in the background. The
    /// bottom bar shows an offline badge while set.
    pub mpd_offline: bool,
    /// Natural pixel dimensions of the now-playing image, captured at
    /// protocol-build time. Used by `compute_art_dims` to shape the panel
    /// to the source aspect (no whitespace letterbox for non-square art).
    pub now_playing_aspect: Option<(u32, u32)>,

    /// Whether the dedicated lyrics view is taking over the body area.
    /// Toggled by `Action::ToggleLyrics` (default `B`).
    pub lyrics_visible: bool,
    /// Lyrics for the currently-playing track, fetched lazily from lrclib the
    /// first time the view is opened (and on track change while it stays open).
    pub lyrics: Option<crate::lyrics::TrackLyrics>,

    pub playback: Option<crate::types::PlaybackStatus>,
    pub master_volume: u8,
    /// Last volume-step instant. OS autorepeat blasts many Press events when
    /// `+`/`-` is held; debounce so each held repeat below 120ms is dropped.
    /// Initial press always fires (None = fire).
    pub last_volume_at: Option<Instant>,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    pub tick_counter: u32,
    /// Last *rendered* playback-position quantum `(whole_secs, bar_eighths,
    /// lyrics_active_line)`. `on_tick` polls elapsed at sub-second precision
    /// but the UI only shows it at these coarse steps, so we mark the screen
    /// dirty only when this tuple changes — see `elapsed_render_quantum`.
    pub last_progress_quantum: Option<(u64, usize, usize)>,
    /// Baseline change-token `(path, snapshot)` for the currently-open
    /// pollable Spotify view (Liked / a playlist). The open-view poller
    /// compares fresh snapshots against this to auto-refresh on external edits.
    pub open_view_snapshot: Option<(String, String)>,
    pub keymap: Keymap,
    pub leader: Option<LeaderMap>,
    /// Chord that opened `leader`; the UI shows it as `g-` while pending.
    pub leader_key: Option<KeyChord>,
    pub leader_deadline: Option<Instant>,
    /// Set by the first `C`; a second `C` before this instant clears the queue.
    pub clear_confirm_deadline: Option<Instant>,
    /// One-level undo for the last queue clear / remove (`u`).
    pub queue_undo: Option<crate::queue::QueueSnapshot>,

    pub search_query: crate::line_edit::LineEdit,
    pub search_input_focused: bool,
    pub search_results: Vec<SearchGroup>,
    pub search_cursor: usize,
    pub search_top: usize,
    /// Bumped on each `run_search` kick so a stale in-flight query's results
    /// (delivered via `AppEvent::SearchResults`) are dropped.
    pub search_generation: u64,
    /// A search is running; the results pane shows "searching…" until the
    /// current generation's results arrive.
    pub search_in_flight: bool,
    /// Source errors from the last search, rendered in the results pane.
    pub search_errors: Vec<String>,

    pub command_buffer: crate::line_edit::LineEdit,
    pub command_input_focused: bool,

    /// Terminal/window focus. Used to pause background view-polling while the
    /// user has tabbed away (long background listening is the dominant idle
    /// case). Defaults true so terminals that don't report focus keep polling.
    pub window_focused: bool,

    /// Open reply-capture window for the deferred probe: scanner + deadline.
    /// While set, reply-frame chars are diverted from the keymap.
    probe_capture: Option<(crate::term_probe::KittyReplyScanner, Instant)>,

    pub theme: Theme,
    /// User-selected palette before per-source accent swap. `set_mode` rebuilds
    /// `theme = base_theme.with_source_accent(mode)` each toggle so the source
    /// palette doesn't accumulate across mode changes.
    pub base_theme: Theme,
    /// Currently active source mode — drives tab list, theme accent, and
    /// per-tab content filtering. Toggled by `t`.
    pub active_source: SourceMode,
    /// Modes the user actually has configured. `t` cycles only through this
    /// list (skip-disabled per design).
    pub available_modes: Vec<SourceMode>,

    pub help_visible: bool,
    pub help_scroll: u16,
    /// Hovered row before `refresh_current_view` reset the cursor:
    /// (category, hovered URI, old cursor). `handle_row_batch` restores it
    /// when the refreshed stream finishes.
    pending_cursor_restore: Option<(Category, Option<String>, usize)>,
    /// Max help scroll for the current popup size; set by the renderer so
    /// the key handler can clamp (k right after G moves at once).
    pub help_max_scroll: std::cell::Cell<u16>,
    /// Scroll offset for plain (unsynced) lyrics; synced lyrics auto-follow.
    pub lyrics_scroll: u16,
    /// Max plain-lyrics scroll, set by the renderer like `help_max_scroll`.
    pub lyrics_max_scroll: std::cell::Cell<u16>,
    /// Spotify Connect device-picker modal state. Open via `d` (default).
    pub device_modal_open: bool,
    pub device_modal_loading: bool,
    pub devices: Vec<DeviceEntry>,
    pub device_modal_sel: usize,
    /// Sort modal state. Open via `o` (default).
    pub sort_modal_open: bool,
    pub sort_modal_sel: usize,
    /// Cached liked state of the current track. Refreshed after track-change
    /// or after the user toggles. None = unknown / source doesn't support saves.
    pub current_liked: Option<bool>,

    pub hooks: Hooks,
    pub last_active_scheme: Option<&'static str>,

    /// Active in-view filter input. `Some(buf)` while the user is typing a
    /// `/` filter; `None` otherwise. Filter UI scaffolding is added in a
    /// follow-up commit — for now this just exists so `Action::FilterInPage`
    /// can flip it without scattering todos around.
    pub filter_input: Option<crate::line_edit::LineEdit>,
    /// Committed filter for the active tab when `/` opened, restored by Esc.
    pub filter_saved: Option<String>,
    /// Committed filter per tab. Empty/missing entry = no filter for that
    /// tab. Cleared by `Esc` on an already-empty input.
    pub filter_active: HashMap<crate::types::Category, String>,
    /// Cached original-row indices for the current browse view, populated
    /// each frame by `render_browse`. Lets activate/enqueue map a filtered
    /// cursor back to its original list position without re-running the
    /// row build.
    pub filtered_browse_indices: Option<Vec<usize>>,

    /// Cached rendered rows for the active list view (browse/queue), reused
    /// across frames so a pure scroll — which changes only cursor/top — does
    /// not rebuild and re-clone every row's strings each frame (the source of
    /// the scroll CPU spike). Keyed by a cheap O(1) content signature
    /// (`row_cache_key`); a mismatch triggers a rebuild. Safe because view rows
    /// are append-only and their display fields are never mutated in place —
    /// album art arrives separately via `art_cache`, keyed by the stable
    /// `art_uri`. Only one list renders per frame, so a single slot suffices.
    pub row_cache: Vec<ThumbRowSpec>,
    /// Signature of the data that produced `row_cache`; `None` forces a
    /// rebuild. See `render_browse` / `render_queue`.
    pub row_cache_key: Option<u64>,

    /// Last-rendered click targets, so mouse events know what they hit.
    /// Populated by `ui::render`; consumed by `handle_mouse`. Stores the
    /// configured-tab-list index that each rect represents.
    pub tab_rects: Vec<(Rect, usize)>,
    pub body_rect: Option<Rect>,
    /// Heights (cells) of the currently-visible rows, in display order
    /// starting from `body_top_at_render`. Per-row variable-height layout
    /// (smart thumbs: rows with art = `thumb_cells`, rows without = 1)
    /// means click-to-row math has to walk this rather than divide by a
    /// single `row_h`.
    pub body_row_heights: Vec<u16>,
    pub body_top_at_render: usize,
    /// Last-rendered progress bar rect (the inner clickable bar, excluding
    /// time labels). Click here → seek to that fraction of the track.
    pub progress_bar_rect: Option<Rect>,
    /// Last-rendered now-playing art panel rect. Mouse clicks inside this
    /// area are swallowed so they don't pass through to the body rows
    /// underneath.
    pub art_panel_rect: Option<Rect>,
    /// Now-playing art layout mode, cycled by `e` and the art mouse click.
    /// Persists across runs via state.json.
    pub art_layout: ArtLayout,
    /// Path to the cross-run state file (`state.json`). When set, mouse
    /// clicks that change `art_layout` also persist the new value here.
    pub state_path: Option<std::path::PathBuf>,
    /// `[ui] restore_session`: save and restore the session (queue, volume,
    /// shuffle/repeat, mode, tab) via the state file.
    pub restore_session: bool,
    /// Fingerprint of the last saved session (`crate::session`).
    pub session_fp: u64,
    /// When `Some(uri)`, the renderer overlays that cover full-screen
    /// (centered, 60% of terminal area, single-line border). Click anywhere
    /// or press any non-allowed key to close. Set by mouse clicks on
    /// inline thumbnails; cleared on overlay-close.
    pub expanded_art_uri: Option<String>,
    /// Dedicated protocol for the expanded-art overlay. Separate from the
    /// shared `protocols` map (which is keyed by uri and used by inline
    /// thumbs) so the overlay's large-rect resize state can't fight with
    /// the same image's small-rect thumb in the body — that double-render
    /// caused the "top-left chunk of zoom appears in the icon" flicker on
    /// `v` toggle. Tuple = (uri, protocol); replaced when the user
    /// expands a different uri, dropped on overlay close.
    pub expanded_art_protocol: Option<(String, StatefulProtocol)>,
    /// Last-rendered hit-rects for inline thumbnails (image cell only,
    /// not the row text). Populated by `widgets::thumb_list`; consumed
    /// by `handle_mouse` to detect clicks on the thumb image.
    pub thumb_hits: Vec<(Rect, String)>,
    /// URIs the user has pinned to the top of browse views. Persisted in
    /// `state.json` so the set survives restarts.
    pub pinned: std::collections::HashSet<String>,
    /// Open the song-action modal on the hovered row. Rendered as a
    /// centered popup with a vim-style key list. `None` = closed.
    pub action_menu_open: bool,
    pub action_menu_sel: usize,
    /// Add-to-Playlist picker modal state. `None` = closed.
    pub playlist_picker: Option<PlaylistPicker>,
    /// Last-rendered volume readout rect. Mouse-wheel inside it nudges
    /// volume up/down without paging the body list.
    pub volume_rect: Option<Rect>,
    /// Last-rendered now-playing text rect (title + artist + album rows
    /// in the bottom bar, excluding the progress bar and the right-side
    /// volume / state cells). Click handler maps mouse buttons to
    /// transport: left = previous, middle = play/pause, right = next.
    pub now_playing_text_rect: Option<Rect>,
    /// Last-rendered rect of the `<<` previous-track glyph on row 0 of
    /// the bottom bar. Left-click → Action::PrevTrack.
    pub prev_rect: Option<Rect>,
    /// Last-rendered rect of the `[playing]/[paused]/[stopped]` state
    /// label on row 0. Left-click → Action::PlayPause.
    pub playpause_rect: Option<Rect>,
    /// Last-rendered rect of the `>>` next-track glyph on row 0.
    /// Left-click → Action::NextTrack.
    pub next_rect: Option<Rect>,
    /// Shared 0..=100 download-progress slot. `255` = no active download.
    /// Updated by the YouTube source's spawned download task; read by
    /// the status-toast renderer.
    pub download_progress: std::sync::Arc<std::sync::atomic::AtomicU8>,
    pub shutdown: CancellationToken,

    /// Outbound channel to the MPRIS D-Bus bridge. None when MPRIS init failed
    /// or the platform doesn't support it; calls become no-ops.
    pub mpris_cmd_tx: Option<UnboundedSender<crate::mpris::MprisCommand>>,
    /// Snapshot of last MPRIS-pushed state — `sync_mpris` diffs against these
    /// to avoid spamming D-Bus subscribers when nothing changed.
    mpris_last_uri: Option<String>,
    mpris_last_state: Option<PlayState>,
    mpris_last_volume: Option<u8>,
}

#[derive(Debug, Clone)]
pub struct SearchGroup {
    pub scheme: &'static str,
    pub items: Vec<Item>,
}

/// True iff the queue item's title / artist / album contains the given
/// lowercase pattern. Used by the in-view filter (`/`) to hide non-matching
/// rows. Substring match — no fuzzy scoring in v1.
fn queue_item_matches(item: &crate::queue::QueuedItem, q_lower: &str) -> bool {
    let t = item.display.title.to_lowercase();
    if t.contains(q_lower) {
        return true;
    }
    if let Some(a) = &item.display.artist {
        if a.to_lowercase().contains(q_lower) {
            return true;
        }
    }
    if let Some(a) = &item.display.album {
        if a.to_lowercase().contains(q_lower) {
            return true;
        }
    }
    false
}

/// Max Spotify track-load failures in a row before playback halts instead of
/// skipping onward. Bounds the auto-skip so a dead session or an all-unavailable
/// context can't stampede the queue into a Spotify rate-limit.
const MAX_CONSECUTIVE_PLAY_FAILURES: u32 = 3;

/// Whether a track-load failure should skip to the next item or halt playback.
#[derive(Debug, PartialEq, Eq)]
enum PlayFailureAction {
    Skip,
    Halt,
}

/// Pure policy over the back-to-back failure count, split out so it's
/// unit-testable without a live dispatcher/session.
fn play_failure_action(consecutive: u32) -> PlayFailureAction {
    if consecutive >= MAX_CONSECUTIVE_PLAY_FAILURES {
        PlayFailureAction::Halt
    } else {
        PlayFailureAction::Skip
    }
}

impl App {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        local: Arc<LocalSource>,
        dispatcher: Dispatcher,
        art_cache: Arc<ArtCache>,
        term: Term,
        thumb_cells: u16,
        column_headers: bool,
        wrap_columns: bool,
        art_height_pct: u16,
        art_width_pct: u16,
        keymap: Keymap,
        theme: Theme,
        base_theme: Theme,
        hooks: Hooks,
        tabs: Vec<Category>,
        tab_overrides: indexmap::IndexMap<String, Vec<String>>,
        tab_alignment: TabAlignment,
        active_source: SourceMode,
        available_modes: Vec<SourceMode>,
        thumb_cycle: Vec<crate::term_probe::ThumbMode>,
    ) -> (Self, UnboundedReceiver<AppEvent>) {
        let mut category_states: HashMap<Category, CategoryState> = HashMap::new();
        for c in &tabs {
            if c.is_browse() {
                category_states.insert(*c, CategoryState::new());
            }
        }
        let (app_event_tx, app_event_rx) = mpsc::unbounded_channel::<AppEvent>();
        let app = Self {
            tabs,
            tab_overrides,
            active_tab_idx: 0,
            tab_alignment,
            category_states,
            status: None,
            status_set_at: None,
            status_severity: Default::default(),
            status_log: Default::default(),
            messages_visible: false,
            dirty: true,
            queue: Queue::new(),
            queue_cursor: 0,
            queue_top: 0,
            dispatcher,
            local,
            art_cache,
            probe_capture: None,
            term,
            protocols: HashMap::new(),
            fetching: HashSet::new(),
            app_event_tx,
            thumb_cells,
            column_headers,
            wrap_columns,
            art_height_pct,
            art_width_pct,
            thumb_cycle,
            now_playing_protocol: None,
            now_playing_art: None,
            now_playing_uri: None,
            consecutive_play_failures: 0,
            mpd_offline: false,
            now_playing_aspect: None,
            lyrics_visible: false,
            lyrics: None,
            playback: None,
            master_volume: 80,
            last_volume_at: None,
            shuffle: false,
            repeat: RepeatMode::Off,
            tick_counter: 0,
            last_progress_quantum: None,
            open_view_snapshot: None,
            keymap,
            leader: None,
            leader_key: None,
            leader_deadline: None,
            clear_confirm_deadline: None,
            queue_undo: None,
            search_query: crate::line_edit::LineEdit::new(),
            search_input_focused: false,
            search_results: Vec::new(),
            search_cursor: 0,
            search_top: 0,
            search_generation: 0,
            search_in_flight: false,
            search_errors: Vec::new(),
            command_buffer: crate::line_edit::LineEdit::new(),
            command_input_focused: false,
            window_focused: true,
            theme,
            base_theme,
            active_source,
            available_modes,
            help_visible: false,
            help_scroll: 0,
            pending_cursor_restore: None,
            help_max_scroll: std::cell::Cell::new(u16::MAX),
            lyrics_scroll: 0,
            lyrics_max_scroll: std::cell::Cell::new(u16::MAX),
            device_modal_open: false,
            device_modal_loading: false,
            devices: Vec::new(),
            device_modal_sel: 0,
            sort_modal_open: false,
            sort_modal_sel: 0,
            current_liked: None,
            hooks,
            last_active_scheme: None,
            filter_input: None,
            filter_saved: None,
            filter_active: HashMap::new(),
            filtered_browse_indices: None,
            row_cache: Vec::new(),
            row_cache_key: None,
            tab_rects: Vec::new(),
            body_rect: None,
            body_row_heights: Vec::new(),
            body_top_at_render: 0,
            progress_bar_rect: None,
            art_panel_rect: None,
            art_layout: ArtLayout::Expanded,
            state_path: None,
            restore_session: false,
            session_fp: 0,
            expanded_art_uri: None,
            expanded_art_protocol: None,
            thumb_hits: Vec::new(),
            pinned: std::collections::HashSet::new(),
            action_menu_open: false,
            action_menu_sel: 0,
            playlist_picker: None,
            volume_rect: None,
            now_playing_text_rect: None,
            prev_rect: None,
            playpause_rect: None,
            next_rect: None,
            download_progress: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(255)),
            shutdown: CancellationToken::new(),
            mpris_cmd_tx: None,
            mpris_last_uri: None,
            mpris_last_state: None,
            mpris_last_volume: None,
        };
        (app, app_event_rx)
    }

    /// Push diff'd playback state to the MPRIS bridge. Cheap when nothing
    /// changed: each branch early-returns on equality with the cached
    /// snapshot. Called from the main event loop after every action.
    pub fn sync_mpris(&mut self) {
        let Some(tx) = &self.mpris_cmd_tx else {
            return;
        };
        // Track / metadata change.
        let cur_uri = self.queue.current().map(|c| c.uri.clone());
        if cur_uri != self.mpris_last_uri {
            if let Some(item) = self.queue.current() {
                let d = &item.display;
                let _ = tx.send(crate::mpris::MprisCommand::Metadata {
                    title: d.title.clone(),
                    artists: d.artist.clone().map(|a| vec![a]).unwrap_or_default(),
                    album: d.album.clone(),
                    duration_ms: d
                        .duration
                        .map(|x| x.as_millis().min(u32::MAX as u128) as u32)
                        .unwrap_or(0),
                    art_url: d.art_uri.clone(),
                });
            }
            self.mpris_last_uri = cur_uri;
        }
        // Playback status.
        let state = self.playback.as_ref().map(|p| p.state);
        if state != self.mpris_last_state {
            let s = match state {
                Some(PlayState::Playing) => crate::mpris::MprisStatus::Playing,
                Some(PlayState::Paused) => crate::mpris::MprisStatus::Paused,
                Some(PlayState::Stopped) | None => crate::mpris::MprisStatus::Stopped,
            };
            let _ = tx.send(crate::mpris::MprisCommand::PlaybackStatus(s));
            self.mpris_last_state = state;
        }
        // Volume — track master_volume, not per-source playback.volume, since
        // master is what fuga's slider actually controls.
        if Some(self.master_volume) != self.mpris_last_volume {
            let _ = tx.send(crate::mpris::MprisCommand::Volume(self.master_volume));
            self.mpris_last_volume = Some(self.master_volume);
        }
    }

    pub fn active_category(&self) -> Category {
        self.tabs[self.active_tab_idx]
    }

    /// Pick the next available source mode in canonical cycle order, skipping
    /// disabled (unregistered) sources. Wraps. Returns the current mode when
    /// only one source is registered.
    pub fn next_mode(&self) -> SourceMode {
        if self.available_modes.is_empty() {
            return self.active_source;
        }
        let cur_idx = self
            .available_modes
            .iter()
            .position(|m| *m == self.active_source)
            .unwrap_or(0);
        let next_idx = (cur_idx + 1) % self.available_modes.len();
        self.available_modes[next_idx]
    }

    /// Append one streaming row batch to the matching view. Drops the batch
    /// when the user has navigated away (stack depth changed) so partial
    /// pages from a stale stream don't pollute a different view. Runs the
    /// usual auto-sort detection once `batch.finished == true` so disc /
    /// recently-added ordering still kicks in after the full set arrives.
    pub fn handle_row_batch(&mut self, batch: RowBatch) {
        let RowBatch {
            view_id,
            batch,
            finished,
            is_extend,
        } = batch;
        let Some(state) = self.category_states.get_mut(&view_id.category) else {
            return;
        };
        // Epoch guard: dropping batches from a previous descend in the same
        // category — covers both "user backed out and went elsewhere" and
        // "user backed out and re-descended (same URI or not)". The depth
        // check stays as a cheap pre-filter for the common case.
        if state.stack.len() != view_id.depth {
            return;
        }
        if state.descend_epoch != view_id.epoch {
            return;
        }
        let originating_uri = state.descend_uris.last().cloned().unwrap_or_default();
        let Some(LibraryView::Entries { entries, .. }) = state.stack.last_mut() else {
            return;
        };
        let mut extend_cursor: Option<usize> = None;
        match batch {
            Ok(rows) if !rows.is_empty() => {
                if is_extend {
                    extend_cursor = Some(entries.len());
                }
                entries.extend(rows);
                self.dirty = true;
            }
            Ok(_) => {} // empty batch — finished sentinel or no-op page
            Err(e) => {
                state.streaming = false;
                // A rate-limit error anywhere in the chain gets a clean,
                // actionable message (with the countdown) instead of the raw
                // "load failed: …" wrapper.
                let msg = e
                    .chain()
                    .find_map(|c| c.downcast_ref::<crate::source::spotify::governor::RateLimited>())
                    .map(|rl| rl.to_string())
                    .unwrap_or_else(|| format!("load failed: {e}"));
                self.set_status(msg);
                return;
            }
        }
        let entries_now = entries.len();
        if let Some(cursor) = extend_cursor {
            state.cursor = cursor;
            tracing::info!(
                cursor = state.cursor,
                top = state.top,
                entries_total = entries_now,
                "extend: handler appended"
            );
        }
        // Skip auto-sort + pinning on extend: the view is already sorted
        // from the original descend, and re-running the pass would scramble
        // the cursor we just set to the first new row.
        if finished && is_extend {
            state.streaming = false;
            self.dirty = true;
            return;
        }
        if finished {
            state.streaming = false;
            // Auto-sort once the full stream is in. Mirrors the non-streaming
            // path's heuristic: track_no → TrackNumber; sort_hint OR spotify
            // playlist URI → RecentlyAdded. The spotify-playlist override
            // exists because some playlists don't populate `added_at`, but
            // the desktop convention is still newest-first.
            let has_track_no = entries
                .iter()
                .any(|e| e.display.as_ref().and_then(|d| d.track_no).is_some());
            let has_hint = entries
                .iter()
                .any(|e| e.display.as_ref().and_then(|d| d.sort_hint).is_some());
            let is_spotify_playlist = originating_uri.starts_with("spotify:playlist:");
            let auto_axis = if has_track_no {
                Some(SortAxis::TrackNumber)
            } else if is_spotify_playlist || has_hint {
                Some(SortAxis::RecentlyAdded)
            } else {
                None
            };
            // Root view (depth 1): respect user's modal-set sort if any,
            // else auto-detect, else the category default (so Local Albums
            // still lands alpha-sorted even without sort_hint metadata).
            // Sub-views (depth > 1): auto-detect wins — album-track listings
            // need TrackNumber regardless of what sort the parent root used.
            let is_root = view_id.depth == 1;
            let final_axis = if is_root {
                state
                    .sort
                    .or(auto_axis)
                    .or_else(|| default_sort_for(view_id.category))
            } else {
                auto_axis
            };
            if let Some(axis) = final_axis {
                if let Some(view) = state.stack.last_mut() {
                    sort_library_view(view, axis);
                    // Root: only set state.sort if user hasn't picked one yet.
                    // Sub-view: overwrite so the sort modal opens pre-selected
                    // to the auto-detected axis the user just landed in.
                    if !is_root || state.sort.is_none() {
                        state.sort = Some(axis);
                    }
                }
            }
            // Pinning only applies at the root view (pins are URIs that show
            // up in tab landings, not in descended sub-views).
            if is_root {
                let pinned = self.pinned.clone();
                if let Some(state) = self.category_states.get_mut(&view_id.category) {
                    if let Some(view) = state.stack.last_mut() {
                        apply_pinning(view, &pinned);
                    }
                }
            }
            self.restore_refreshed_cursor(view_id.category);
            self.dirty = true;
        }
    }

    /// Put the cursor back on the row hovered before a refresh. Skipped
    /// when the user already moved off row 0 during the reload. With a
    /// filter active the cursor indexes filtered rows, so only the clamped
    /// old index is used there.
    fn restore_refreshed_cursor(&mut self, cat: Category) {
        if !matches!(&self.pending_cursor_restore, Some((c, _, _)) if *c == cat) {
            return;
        }
        let Some((_, uri, old)) = self.pending_cursor_restore.take() else {
            return;
        };
        let filtered = self.filter_active.get(&cat).is_some_and(|f| !f.is_empty());
        let Some(state) = self.category_states.get_mut(&cat) else {
            return;
        };
        if state.cursor != 0 {
            return;
        }
        let Some(LibraryView::Entries { entries, .. }) = state.stack.last() else {
            return;
        };
        let uri = if filtered { None } else { uri };
        state.cursor = restore_cursor_index(
            entries.iter().map(|e| e.uri.as_str()),
            uri.as_deref(),
            old,
            entries.len(),
        );
    }

    /// Theme tinted by the *playing* track's source rather than the active
    /// browse mode. Falls back to the active-mode theme when nothing is
    /// playing or the playing scheme doesn't map to a known `SourceMode`.
    /// Used for now-playing visuals (art panel border, bottom-bar title) so
    /// they stay tied to what's actually playing while the user browses
    /// elsewhere.
    pub fn playing_theme(&self) -> std::borrow::Cow<'_, Theme> {
        let scheme = match self.queue.current() {
            Some(q) => q.source_scheme,
            None => return std::borrow::Cow::Borrowed(&self.theme),
        };
        match SourceMode::from_scheme(scheme) {
            Some(mode) if mode != self.active_source => {
                std::borrow::Cow::Owned(self.base_theme.clone().with_source_accent(mode))
            }
            _ => std::borrow::Cow::Borrowed(&self.theme),
        }
    }

    /// Switch source mode: rebuild tab list, swap theme palette, reset active
    /// tab + cursor, force re-fetch of the new root view. Idempotent when
    /// `mode == self.active_source`.
    pub async fn set_mode(&mut self, mode: SourceMode) {
        if mode == self.active_source {
            return;
        }
        self.active_source = mode;
        self.theme = self.base_theme.clone().with_source_accent(mode);
        self.tabs = crate::tabs_for_mode(mode, &self.tab_overrides);
        // Make sure every browse tab in the new list has a CategoryState slot.
        for c in &self.tabs {
            if c.is_browse() {
                self.category_states.entry(*c).or_default();
            }
        }
        self.active_tab_idx = 0;
        // Clear every browse-category state on mode switch. A tab like
        // `Albums` means "Local Albums" in Local mode but "Saved Albums"
        // (Spotify) in Spotify mode — leaving the old loaded view in place
        // would show the wrong source's data after a `t` toggle.
        for s in self.category_states.values_mut() {
            s.stack.clear();
            s.parent_cursors.clear();
            s.descend_uris.clear();
            s.origin_tabs.clear();
            s.cursor = 0;
            s.top = 0;
            s.loaded = false;
            s.streaming = false;
            // sort: keep prior preference so re-fetch lands on the same axis.
        }
        // Filters are keyed by category, not source: drop them so a filter
        // typed in one source does not leak into the same tab of another.
        self.filter_active.clear();
        self.filter_input = None;
        let from = self.last_active_scheme;
        self.set_status(format!("mode: {}", mode.label()));
        crate::hooks::on_source_switch(&self.hooks, from, mode.scheme());
        self.ensure_active_loaded().await;
        self.dirty = true;
    }

    /// Topmost view in the active category's stack, or None if not yet
    /// loaded (or if the active category is non-browse like Queue/Search).
    pub fn current_view(&self) -> Option<&LibraryView> {
        let cat = self.active_category();
        self.category_states.get(&cat).and_then(|s| s.stack.last())
    }

    /// URI of the container currently visible in the active browse tab
    /// (e.g. `spotify:playlist:...` when inside a playlist). `None` at root.
    pub fn current_descend_uri(&self) -> Option<&str> {
        let cat = self.active_category();
        self.category_states
            .get(&cat)
            .and_then(|s| s.descend_uris.last())
            .map(|s| s.as_str())
    }

    pub fn current_view_len(&self) -> usize {
        match self.current_view() {
            Some(LibraryView::Entries { entries, .. }) => entries.len(),
            Some(LibraryView::Tracks { items, .. }) => items.len(),
            Some(LibraryView::Sections { sections, .. }) => {
                // header rows + entry rows
                sections.iter().map(|s| s.entries.len() + 1).sum()
            }
            None => 0,
        }
    }

    pub fn current_view_title(&self) -> String {
        match self.current_view() {
            Some(LibraryView::Entries { label, .. }) => label.clone(),
            Some(LibraryView::Tracks { label, .. }) => label.clone(),
            Some(LibraryView::Sections { label, .. }) => label.clone(),
            None => self.active_category().label().to_string(),
        }
    }

    fn set_status<S: Into<String>>(&mut self, s: S) {
        let s: String = s.into();
        let sev = crate::status_log::Severity::classify(&s);
        self.push_status(sev, s);
    }

    /// Error toast: red, lingers 8s, kept in the `:messages` log.
    fn set_error<S: Into<String>>(&mut self, s: S) {
        self.push_status(crate::status_log::Severity::Error, s.into());
    }

    pub fn push_status(&mut self, sev: crate::status_log::Severity, mut s: String) {
        // The renderer truncates to the available width; this cap only
        // bounds pathological messages (a dumped response body, say).
        const MAX: usize = 300;
        if s.chars().count() > MAX {
            s = s.chars().take(MAX.saturating_sub(1)).collect::<String>() + "…";
        }
        self.status_log.push(sev, s.clone());
        self.status = Some(s);
        self.status_severity = sev;
        self.status_set_at = Some(Instant::now());
        self.dirty = true;
    }

    /// (cursor, length) for the active tab.
    fn cursor_for_tab(&self) -> (usize, usize) {
        let cat = self.active_category();
        let len = match cat {
            Category::Queue => self
                .filtered_queue_len()
                .unwrap_or_else(|| self.queue.len()),
            Category::Search => self.search_results_flat_len(),
            _ => self
                .filtered_browse_len()
                .unwrap_or_else(|| self.current_view_len()),
        };
        let cur = match cat {
            Category::Queue => self.queue_cursor,
            Category::Search => self.search_cursor,
            _ => self
                .category_states
                .get(&cat)
                .map(|s| s.cursor)
                .unwrap_or(0),
        };
        (cur, len)
    }

    /// Active in-view filter pattern for the current tab, if any.
    pub fn current_filter(&self) -> Option<&str> {
        let cat = self.active_category();
        self.filter_active
            .get(&cat)
            .map(|s| s.as_str())
            .filter(|s| !s.is_empty())
    }

    /// Indices of queue items that match the active filter, in queue order.
    /// `None` when no filter is active for the current tab — callers should
    /// fall back to the unfiltered queue.
    pub fn filtered_queue_indices(&self) -> Option<Vec<usize>> {
        let q = self.current_filter()?;
        let q = q.to_lowercase();
        let items = self.queue.items();
        Some(
            items
                .iter()
                .enumerate()
                .filter(|(_, it)| queue_item_matches(it, &q))
                .map(|(i, _)| i)
                .collect(),
        )
    }

    fn filtered_queue_len(&self) -> Option<usize> {
        if !matches!(self.active_category(), Category::Queue) {
            return None;
        }
        self.filtered_queue_indices().map(|v| v.len())
    }

    /// Filtered length for the current browse view's rows. Reads the cached
    /// indices populated by the most recent `render_browse` (via
    /// `set_filtered_browse_indices`); `None` when no filter is active for
    /// the current tab.
    fn filtered_browse_len(&self) -> Option<usize> {
        self.current_filter()?;
        self.filtered_browse_indices.as_ref().map(|v| v.len())
    }

    /// Resolve a filtered cursor (browse tab) to the original row index. The
    /// renderer caches the filter mapping each frame; activate / enqueue
    /// paths consume it here.
    pub fn filtered_browse_cursor_to_orig(&self, cursor: usize) -> Option<usize> {
        let _ = self.current_filter()?;
        self.filtered_browse_indices
            .as_ref()
            .and_then(|v| v.get(cursor).copied())
    }

    /// Cache the original-row indices for the current browse view so action
    /// handlers can map a filtered cursor back to its original position.
    /// Also clamps the browse cursor to the filtered length: the mapping is
    /// only fresh here, after the renderer rebuilds it.
    pub fn set_filtered_browse_indices(&mut self, indices: Option<Vec<usize>>) {
        let filtered_len = indices.as_ref().map(|v| v.len());
        self.filtered_browse_indices = indices;
        let cat = self.active_category();
        if let (Some(len), Some(s)) = (filtered_len, self.category_states.get_mut(&cat)) {
            let max = len.saturating_sub(1);
            if s.cursor > max {
                s.cursor = max;
                self.dirty = true;
            }
        }
    }

    /// Original row index under a browse cursor. With a filter active this
    /// is the cached mapping, or `None` past the filtered tail (never a
    /// hidden row). Without a filter it is the cursor itself.
    fn browse_cursor_orig(&self, cursor: usize) -> Option<usize> {
        let indices = self
            .current_filter()
            .and(self.filtered_browse_indices.as_deref());
        filtered_to_orig(indices, cursor)
    }

    /// Original queue index under `queue_cursor`, through the queue filter.
    /// `None` when a filter is active and no visible row is under the cursor.
    fn queue_cursor_orig(&self) -> Option<usize> {
        filtered_to_orig(self.filtered_queue_indices().as_deref(), self.queue_cursor)
    }

    /// Resolve a filtered cursor (queue tab) to the original queue index.
    /// Returns `None` if no filter is active or the cursor is past the end.
    pub fn filtered_queue_cursor_to_orig(&self, cursor: usize) -> Option<usize> {
        let indices = self.filtered_queue_indices()?;
        indices.get(cursor).copied()
    }

    /// Clamp tab cursors to the filtered list length so movement keys can't
    /// step past the visible tail when a filter shrinks the row count.
    pub fn clamp_cursor_to_filter(&mut self) {
        let cat = self.active_category();
        let new_len = match cat {
            Category::Queue => self
                .filtered_queue_len()
                .unwrap_or_else(|| self.queue.len()),
            _ => return,
        };
        if new_len == 0 {
            self.set_cursor(0);
        } else if matches!(cat, Category::Queue) && self.queue_cursor >= new_len {
            self.queue_cursor = new_len - 1;
            self.dirty = true;
        }
    }

    fn set_cursor(&mut self, idx: usize) {
        let cat = self.active_category();
        match cat {
            Category::Queue => self.queue_cursor = idx,
            Category::Search => self.search_cursor = idx,
            _ => {
                if let Some(s) = self.category_states.get_mut(&cat) {
                    s.cursor = idx;
                }
            }
        }
        self.dirty = true;
    }

    /// Total rows in the flattened search-results list. Headers are no
    /// longer rendered (tab bar + theme accent convey source), so the
    /// flat length is just the sum of item counts.
    pub fn search_results_flat_len(&self) -> usize {
        self.search_results.iter().map(|g| g.items.len()).sum()
    }

    async fn handle_action(&mut self, action: Action) -> Result<()> {
        match action {
            Action::Quit => self.shutdown.cancel(),
            Action::NextTab => {
                if !self.tabs.is_empty() {
                    self.active_tab_idx = (self.active_tab_idx + 1) % self.tabs.len();
                    self.ensure_active_loaded().await;
                    self.dirty = true;
                }
            }
            Action::PrevTab => {
                if !self.tabs.is_empty() {
                    self.active_tab_idx = if self.active_tab_idx == 0 {
                        self.tabs.len() - 1
                    } else {
                        self.active_tab_idx - 1
                    };
                    self.ensure_active_loaded().await;
                    self.dirty = true;
                }
            }
            Action::TabByIndex(n) => {
                let n = n as usize;
                if n < self.tabs.len() && n != self.active_tab_idx {
                    self.active_tab_idx = n;
                    self.ensure_active_loaded().await;
                    self.dirty = true;
                }
            }
            Action::JumpRoots => {
                // Pop active category back to its root view. If non-browse tab,
                // no-op.
                let cat = self.active_category();
                if let Some(s) = self.category_states.get_mut(&cat) {
                    s.stack.truncate(1);
                    s.parent_cursors.clear();
                    s.descend_uris.clear();
                    s.origin_tabs.clear();
                    s.cursor = 0;
                    s.top = 0;
                    self.dirty = true;
                }
            }
            Action::SourceJump(scheme) => {
                // Switch source mode (same code path as `t`-cycle). The
                // previous implementation only re-pointed `active_tab_idx`
                // within the current tab list, which silently no-op'd in
                // any mode where the target source wasn't represented as a
                // tab — defeating the purpose of `gl`/`gs`/`gr`/`gf`/`gy`.
                let Some(mode) = SourceMode::from_scheme(&scheme) else {
                    self.set_status(format!("unknown source: {scheme}"));
                    return Ok(());
                };
                if self.dispatcher.get(mode.scheme()).is_none() {
                    self.set_status(format!("source not registered: {scheme}"));
                    return Ok(());
                }
                self.set_mode(mode).await;
            }
            Action::VolumeUp => {
                if self.volume_debounce_fired() {
                    self.master_volume = self.master_volume.saturating_add(10).min(100);
                    self.push_volume().await;
                    self.set_status(format!("vol: {}%", self.master_volume));
                }
            }
            Action::VolumeDown => {
                if self.volume_debounce_fired() {
                    self.master_volume = self.master_volume.saturating_sub(10);
                    self.push_volume().await;
                    self.set_status(format!("vol: {}%", self.master_volume));
                }
            }
            Action::SetVolume(v) => {
                self.master_volume = v.min(100);
                self.push_volume().await;
                self.set_status(format!("vol: {}%", self.master_volume));
            }
            Action::FocusSearch => {
                if let Some(idx) = self.tabs.iter().position(|c| *c == Category::Search) {
                    self.active_tab_idx = idx;
                }
                self.search_input_focused = true;
                self.search_query.end();
                self.dirty = true;
            }
            Action::FocusCommand => {
                self.command_input_focused = true;
                self.command_buffer.clear();
                self.dirty = true;
            }
            Action::Down => {
                let (cur, len) = self.cursor_for_tab();
                if len > 0 {
                    self.set_cursor((cur + 1).min(len - 1));
                }
            }
            Action::Up => {
                let (cur, _) = self.cursor_for_tab();
                self.set_cursor(cur.saturating_sub(1));
            }
            Action::PageDown => {
                let (cur, len) = self.cursor_for_tab();
                if len > 0 {
                    self.set_cursor((cur + 10).min(len - 1));
                }
            }
            Action::PageUp => {
                let (cur, _) = self.cursor_for_tab();
                self.set_cursor(cur.saturating_sub(10));
            }
            Action::Top => self.set_cursor(0),
            Action::Bottom => {
                let (_, len) = self.cursor_for_tab();
                self.set_cursor(len.saturating_sub(1));
            }
            Action::Activate => {
                // A user-chosen play starts a fresh failure run.
                self.consecutive_play_failures = 0;
                self.activate().await?
            }
            Action::Enqueue => self.enqueue_current().await?,
            Action::Back => {
                self.back();
                // Back may land on a root that a cross-tab descend seeded as
                // an unloaded placeholder; load it now.
                self.ensure_active_loaded().await;
            }
            Action::PlayPause => self.toggle_pause().await?,
            Action::Play | Action::Pause => {
                let state = self.playback.as_ref().map(|p| p.state);
                match idempotent_transport(&action, state) {
                    Some(Transport::Pause) => self.dispatcher.pause().await?,
                    Some(Transport::Resume) => self.dispatcher.resume().await?,
                    None => {}
                }
            }
            Action::NextTrack => {
                let rep = self.repeat;
                if let Some(item) = self.queue.advance_with(rep).cloned() {
                    self.consecutive_play_failures = 0;
                    self.start_play(item)?;
                }
                self.dirty = true;
            }
            Action::PrevTrack => {
                // ncspot-like: first press within the first 5s of the track
                // jumps to the previous queue entry; later presses restart
                // the current track. Avoids accidental skip-back when the
                // user just wanted to start the song over.
                let elapsed = self
                    .playback
                    .as_ref()
                    .map(|p| p.elapsed)
                    .unwrap_or(Duration::ZERO);
                if elapsed >= Duration::from_secs(5) {
                    if let Some(src) = self.dispatcher.sounding_source() {
                        if let Err(e) = src.seek(Duration::ZERO).await {
                            tracing::warn!("seek-to-start: {e}");
                        }
                    }
                } else {
                    let rep = self.repeat;
                    if let Some(item) = self.queue.back(rep).cloned() {
                        self.consecutive_play_failures = 0;
                        self.start_play(item)?;
                    }
                }
                self.dirty = true;
            }
            Action::Stop => {
                self.dispatcher.stop().await?;
                self.dirty = true;
            }
            Action::Refresh => self.refresh_current_view().await,
            Action::ToggleThumb => self.cycle_thumb_mode().await,
            Action::CycleSource => {
                let next = self.next_mode();
                self.set_mode(next).await;
            }
            Action::ToggleHelp => {
                self.help_visible = !self.help_visible;
                self.dirty = true;
            }
            Action::ToggleLyrics => {
                self.lyrics_visible = !self.lyrics_visible;
                // Lazily fetch on open when the loaded lyrics don't match the
                // playing track (or none are loaded yet).
                if self.lyrics_visible {
                    let stale = match (&self.lyrics, &self.now_playing_uri) {
                        (Some(l), Some(u)) => &l.uri != u,
                        (None, Some(_)) => true,
                        _ => false,
                    };
                    if stale {
                        if let Some(cur) = self.queue.current().cloned() {
                            self.spawn_lyrics_fetch(&cur);
                        }
                    }
                }
                self.dirty = true;
            }
            Action::ToggleLike => self.toggle_like().await,
            Action::OpenDevicePicker => self.open_device_picker(),
            Action::TransferToSelectedDevice => self.transfer_to_selected_device().await,
            Action::SeekToPermille(p) => self.seek_to_permille(p).await,
            Action::SeekRelative(secs) => self.seek_relative(secs).await,
            Action::ToggleShuffle => {
                self.shuffle = !self.shuffle;
                // Shuffle is the queue order itself: turning it on reorders
                // the unplayed auto items. Turning it off keeps the current
                // order — the original order is not kept to restore.
                if self.shuffle {
                    self.queue.shuffle_upcoming();
                }
                self.set_status(if self.shuffle {
                    "shuffle on"
                } else {
                    "shuffle off"
                });
            }
            Action::CycleRepeat => {
                self.repeat = self.repeat.cycle();
                let label = match self.repeat {
                    RepeatMode::Off => "repeat off",
                    RepeatMode::All => "repeat all",
                    RepeatMode::Track => "repeat track",
                };
                self.set_status(label);
            }
            Action::OpenSortModal => {
                if !self.active_category().is_browse() {
                    self.set_status("sort: not a browse tab");
                } else {
                    self.sort_modal_open = true;
                    let cur = self
                        .category_states
                        .get(&self.active_category())
                        .and_then(|s| s.sort);
                    self.sort_modal_sel = cur
                        .and_then(|a| SortAxis::all().iter().position(|x| *x == a))
                        .unwrap_or(0);
                    self.dirty = true;
                }
            }
            Action::ApplySelectedSort => self.apply_selected_sort(),
            Action::FollowPlaying => self.follow_playing(),
            Action::ClearQueue => self.confirm_clear_queue().await,
            Action::RemoveFromQueue => self.remove_from_queue().await,
            Action::MoveQueueItemUp => self.move_queue_item(true),
            Action::MoveQueueItemDown => self.move_queue_item(false),
            Action::UndoQueue => self.undo_queue().await,
            Action::ExpandHoveredArt => self.expand_hovered_art().await,
            Action::ToggleArtSize => self.cycle_art_layout(),
            Action::OpenActionMenu => self.open_action_menu(),
            Action::TogglePinHovered => self.toggle_pin_hovered(),
            Action::FilterInPage => self.begin_filter_input(),
            Action::DownloadHovered => self.download_hovered().await,
            Action::None => {}
        }
        Ok(())
    }

    /// Empty the queue and stop the active source. Triggered by
    /// `Action::ClearQueue` (default key `C`) and the `:clear` command.
    /// Remove the row under the cursor in the Queue tab. If the removed
    /// row is currently playing, stop playback and advance cursor stays at
    /// same index (which is now the next item or end-of-list).
    async fn remove_from_queue(&mut self) {
        if !matches!(self.active_category(), Category::Queue) {
            return;
        }
        let Some(idx) = self.queue_cursor_orig() else {
            return;
        };
        let was_current = self.queue.current_index() == Some(idx);
        let snap = self.queue.snapshot();
        if !self.queue.remove(idx) {
            return;
        }
        self.queue_undo = Some(snap);
        let len = self.queue.len();
        if len == 0 {
            self.queue_cursor = 0;
        } else if self.queue_cursor >= len {
            self.queue_cursor = len - 1;
        }
        // The cursor indexes filtered rows while a filter is active.
        self.clamp_cursor_to_filter();
        if was_current {
            if let Err(e) = self.dispatcher.stop().await {
                tracing::warn!("remove_from_queue stop: {e}");
            }
            self.refresh_now_playing().await;
        }
        self.set_status("removed from queue");
        self.dirty = true;
    }

    async fn clear_queue(&mut self) {
        if !self.queue.is_empty() {
            self.queue_undo = Some(self.queue.snapshot());
        }
        self.queue.clear();
        self.queue_cursor = 0;
        if let Err(e) = self.dispatcher.stop().await {
            tracing::warn!("clear_queue stop: {e}");
        }
        self.last_active_scheme = None;
        self.set_status("queue cleared");
        self.dirty = true;
    }

    /// `C` key path: the first press arms, a second press within 2 s clears.
    /// `:clear` calls `clear_queue` directly and stays immediate.
    async fn confirm_clear_queue(&mut self) {
        if self.queue.is_empty() {
            self.set_status("queue is already empty");
            return;
        }
        let now = Instant::now();
        if self.clear_confirm_deadline.take().is_some_and(|d| now < d) {
            self.clear_queue().await;
            return;
        }
        self.clear_confirm_deadline = Some(now + Duration::from_secs(2));
        self.set_status("press C again to clear the queue");
        self.dirty = true;
    }

    /// Restore the queue snapshot taken by the last clear / remove. Playback
    /// is not resumed; the user presses Enter to play again.
    async fn undo_queue(&mut self) {
        let Some(snap) = self.queue_undo.take() else {
            self.set_status("nothing to undo");
            return;
        };
        self.queue.restore(snap);
        let len = self.queue.len();
        if self.queue_cursor >= len {
            self.queue_cursor = len.saturating_sub(1);
        }
        self.refresh_now_playing().await;
        self.set_status("queue restored");
        self.dirty = true;
    }

    /// Move the Queue row under the cursor one step; the cursor follows it.
    fn move_queue_item(&mut self, up: bool) {
        if !matches!(self.active_category(), Category::Queue) {
            self.set_status("move: queue tab only");
            return;
        }
        if self.current_filter().is_some() {
            self.set_status("move: clear the / filter first");
            return;
        }
        let from = self.queue_cursor;
        let to = if up {
            from.checked_sub(1)
        } else {
            Some(from + 1)
        };
        if let Some(to) = to {
            if self.queue.move_item(from, to) {
                self.queue_cursor = to;
                self.dirty = true;
            }
        }
    }

    fn begin_filter_input(&mut self) {
        // Guard: Search tab without results has nothing to filter — and the
        // current `filter_input` machinery is keyed off `active_category`,
        // which doesn't apply to the flat search-results list anyway. Tell
        // the user instead of silently entering an unresponsive mode.
        if matches!(self.active_category(), Category::Search) {
            if self.search_results.is_empty() {
                self.set_status("filter: run a search first (press s)");
                return;
            }
            self.set_status("filter: not supported on Search tab — refine your query");
            return;
        }
        // Seed with the committed filter so `/` edits it instead of wiping it.
        self.filter_saved = self.current_filter().map(str::to_owned);
        let seed = self.filter_saved.clone().unwrap_or_default();
        self.filter_input = Some(crate::line_edit::LineEdit::with_text(&seed));
        self.set_status("filter: typing… Enter=commit, Esc=cancel");
        self.dirty = true;
    }

    /// Mirror the live `/` buffer into the active tab's filter so the list
    /// narrows as the user types. An empty buffer shows the full list.
    fn sync_live_filter(&mut self) {
        let buf = self
            .filter_input
            .as_ref()
            .map(|e| e.as_str().to_string())
            .unwrap_or_default();
        let cat = self.active_category();
        if buf.is_empty() {
            self.filter_active.remove(&cat);
        } else {
            self.filter_active.insert(cat, buf);
        }
        self.clamp_cursor_to_filter();
    }

    /// Bracketed paste: insert into whichever text input has focus, as one
    /// line. Ignored when no input is focused.
    pub fn handle_paste(&mut self, text: &str) {
        if let Some(e) = self.filter_input.as_mut() {
            e.insert_str(text);
            self.sync_live_filter();
        } else if self.command_input_focused {
            self.command_buffer.insert_str(text);
        } else if self.search_input_focused {
            self.search_query.insert_str(text);
        } else {
            return;
        }
        self.dirty = true;
    }

    /// Open the Spotify device-picker modal and synchronously fetch the list.
    /// The fetch typically takes <300ms; the brief block keeps the code simple
    /// versus a deferred-results channel.
    /// Open the device modal immediately (showing its loading state) and fetch
    /// the device list on a background task so a slow/rate-limited Web-API call
    /// never freezes the loop. The list arrives as `AppEvent::Devices`.
    fn open_device_picker(&mut self) {
        let Some(spotify) = self.dispatcher.get("spotify").cloned() else {
            self.set_status("device picker: Spotify source not enabled");
            return;
        };
        self.device_modal_open = true;
        self.device_modal_loading = true;
        self.devices.clear();
        self.device_modal_sel = 0;
        self.dirty = true;
        let tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let res = spotify.list_devices().await.map_err(|e| e.to_string());
            let _ = tx.send(AppEvent::Devices(res));
        });
    }

    /// Relative seek by `secs` (negative = back). Clamped to [0, duration].
    /// No-op if no track or duration unknown (streams).
    async fn seek_relative(&mut self, secs: i32) {
        let Some(playback) = self.playback.as_ref() else {
            return;
        };
        let Some(dur) = playback.duration else {
            self.set_status("seek: stream has no duration");
            return;
        };
        let cur = playback.elapsed.as_secs() as i64;
        let dur_s = dur.as_secs() as i64;
        let mut tgt = cur + secs as i64;
        if tgt < 0 {
            tgt = 0;
        }
        if tgt > dur_s {
            tgt = dur_s;
        }
        let target = std::time::Duration::from_secs(tgt as u64);
        let Some(src) = self.dispatcher.sounding_source() else {
            return;
        };
        if let Err(e) = src.seek(target).await {
            self.set_error(format!("seek: {e}"));
        } else {
            self.dirty = true;
        }
    }

    async fn seek_to_permille(&mut self, permille: u16) {
        let Some(playback) = self.playback.as_ref() else {
            return;
        };
        let Some(dur) = playback.duration else {
            self.set_status("seek: no track duration available");
            return;
        };
        let target_ms = (dur.as_millis() as u64).saturating_mul(permille.min(1000) as u64) / 1000;
        let target = std::time::Duration::from_millis(target_ms);
        let Some(src) = self.dispatcher.sounding_source() else {
            return;
        };
        if let Err(e) = src.seek(target).await {
            self.set_error(format!("seek: {e}"));
        } else {
            self.dirty = true;
        }
    }

    async fn transfer_to_selected_device(&mut self) {
        let Some(target) = self.devices.get(self.device_modal_sel).cloned() else {
            self.device_modal_open = false;
            return;
        };
        let Some(spotify) = self.dispatcher.get("spotify").cloned() else {
            self.set_status("transfer: Spotify source not enabled");
            self.device_modal_open = false;
            return;
        };
        match spotify.transfer_to_device(&target.id).await {
            Ok(()) => self.set_status(format!("transfer → {}", target.name)),
            Err(e) => self.set_error(format!("transfer: {e}")),
        }
        self.device_modal_open = false;
        self.dirty = true;
    }

    fn back(&mut self) {
        // Lyrics view is a full-body overlay; Esc / h closes it first.
        if self.lyrics_visible {
            self.lyrics_visible = false;
            self.dirty = true;
            return;
        }
        let cat = self.active_category();
        // Esc on a committed-filter view should clear the filter first,
        // not pop the stack — otherwise a user who hits Enter to commit a
        // filter has no obvious way out (the input box is gone, so the
        // filter-input Esc handler doesn't fire). A second Esc with no
        // filter set then falls through to the normal back-pop.
        if self.filter_input.is_none() && self.filter_active.remove(&cat).is_some() {
            self.clamp_cursor_to_filter();
            self.dirty = true;
            return;
        }
        // Restore origin-tab BEFORE the borrow of `self.category_states`
        // ends, so we can use `self.active_tab_idx` after the if-let.
        let restore_tab: Option<usize> = if let Some(s) = self.category_states.get_mut(&cat) {
            if s.stack.len() > 1 {
                s.stack.pop();
                // Restore the parent's cursor/top stashed at descend time;
                // fall back to (0, 0) if missing (shouldn't happen, but
                // belt-and-braces).
                let (c, t) = s.parent_cursors.pop().unwrap_or((0, 0));
                s.cursor = c;
                s.top = t;
                s.descend_uris.pop();
                let origin = s.origin_tabs.pop().unwrap_or(None);
                // Any in-flight stream targets the view we just popped; its
                // batches will be filtered by the depth check in
                // handle_row_batch. Clear the flag so the header dots stop.
                s.streaming = false;
                self.dirty = true;
                origin
            } else {
                None
            }
        } else {
            None
        };
        if let Some(tab_idx) = restore_tab {
            if tab_idx < self.tabs.len() {
                self.active_tab_idx = tab_idx;
            }
        }
    }

    /// Lazy-load the active browse category's root view via the streaming
    /// pipeline. Pushes an empty Entries view immediately (so the header dots
    /// and breadcrumb show right away) and spawns a `browse_streaming` task;
    /// pages stream in through `handle_row_batch`, which runs sort + pinning
    /// once the stream finishes. No-op when already loaded or on non-browse
    /// tabs.
    pub async fn ensure_active_loaded(&mut self) {
        let cat = self.active_category();
        if !cat.is_browse() {
            return;
        }
        // History is fed from the dispatcher's in-memory record, not a
        // source stream. Rebuild on every visit (≤500 entries, cheap) so
        // new plays show up immediately.
        if cat == Category::History {
            self.load_history_view();
            return;
        }
        // A descended view over an unloaded placeholder root (cross-tab
        // descend from Search) counts as loaded until Back reaches the root;
        // loading now would wipe the pushed view.
        let already = self
            .category_states
            .get(&cat)
            .map(|s| s.loaded || s.stack.len() > 1)
            .unwrap_or(true);
        if already {
            return;
        }
        let (scheme, label, uri) = match self.category_root_request(cat) {
            Ok(t) => t,
            Err(e) => {
                self.set_error(format!("load {}: {e}", cat.label()));
                if let Some(s) = self.category_states.get_mut(&cat) {
                    s.stack = vec![LibraryView::Entries {
                        scheme: "local",
                        label: cat.label().to_string(),
                        entries: Vec::new(),
                    }];
                    s.cursor = 0;
                    s.top = 0;
                    s.loaded = true;
                    s.streaming = false;
                }
                self.dirty = true;
                return;
            }
        };
        let src = match self.dispatcher.get(scheme).cloned() {
            Some(s) => s,
            None => {
                self.set_status(format!("source missing: {scheme}"));
                if let Some(s) = self.category_states.get_mut(&cat) {
                    s.stack = vec![LibraryView::Entries {
                        scheme,
                        label: cat.label().to_string(),
                        entries: Vec::new(),
                    }];
                    s.cursor = 0;
                    s.top = 0;
                    s.loaded = true;
                    s.streaming = false;
                }
                self.dirty = true;
                return;
            }
        };
        // Stash the default axis on state.sort so the sort modal opens
        // pre-selected even before the stream finishes. handle_row_batch
        // re-applies it after the rows arrive (sort needs the data).
        let default_axis = match (cat, self.active_source) {
            (Category::Albums, SourceMode::Spotify) => Some(SortAxis::RecentlyAdded),
            _ => default_sort_for(cat),
        };
        let view_id = if let Some(s) = self.category_states.get_mut(&cat) {
            if s.sort.is_none() {
                s.sort = default_axis;
            }
            s.stack = vec![LibraryView::Entries {
                scheme,
                label,
                entries: Vec::new(),
            }];
            s.cursor = 0;
            s.top = 0;
            s.loaded = true;
            // descend_uris stays empty at root (only filled on DescendEntry);
            // `current_descend_uri` and the playlist-membership check both
            // depend on that invariant.
            s.descend_uris.clear();
            s.parent_cursors.clear();
            s.origin_tabs.clear();
            s.descend_epoch = s.descend_epoch.wrapping_add(1);
            s.streaming = true;
            ViewId {
                category: cat,
                depth: 1,
                epoch: s.descend_epoch,
            }
        } else {
            return;
        };
        self.dirty = true;
        spawn_browse_stream(src, uri, view_id, self.app_event_tx.clone());
    }

    /// Build the History tab's view from the dispatcher's recently-played
    /// record: one `Sections` view, one section per contiguous same-scheme
    /// run — chronological (newest first), with activation + inline thumbs
    /// riding the existing per-section scheme plumbing. Entries whose source
    /// isn't registered this run (e.g. Spotify disabled) are skipped.
    fn load_history_view(&mut self) {
        let mut sections: Vec<Section> = Vec::new();
        if let Some(h) = self.dispatcher.history() {
            for e in &h.entries {
                let Some(src) = self.dispatcher.get(&e.scheme) else {
                    continue;
                };
                let scheme = src.scheme();
                let entry = Entry {
                    uri: e.uri.clone(),
                    label: e.display.title.clone(),
                    kind: EntryKind::Track,
                    display: Some(e.display.clone()),
                };
                match sections.last_mut() {
                    Some(s) if s.scheme == scheme => s.entries.push(entry),
                    _ => sections.push(Section {
                        scheme,
                        display_name: src.display_name().to_string(),
                        entries: vec![entry],
                    }),
                }
            }
        }
        let s = self.category_states.entry(Category::History).or_default();
        s.stack = vec![LibraryView::Sections {
            label: "History".into(),
            sections,
        }];
        let rows = s
            .stack
            .last()
            .map(|v| match v {
                LibraryView::Sections { sections, .. } => sections
                    .iter()
                    .map(|sec| sec.entries.len() + 1)
                    .sum::<usize>(),
                _ => 0,
            })
            .unwrap_or(0);
        s.cursor = s.cursor.min(rows.saturating_sub(1));
        s.top = s.top.min(s.cursor);
        s.loaded = true;
        s.streaming = false;
        self.dirty = true;
    }

    /// Returns `(scheme, label, uri)` for a browse category's root view —
    /// the shape `browse_streaming(uri)` needs. Mode-driven; mirrors the
    /// dispatch table the old `fetch_category_root` walked synchronously.
    fn category_root_request(&self, cat: Category) -> Result<(&'static str, String, String)> {
        match cat {
            Category::Directories => Ok(("local", "Directories".into(), "local:dir:".into())),
            Category::Albums => match self.active_source {
                SourceMode::Local => Ok(("local", "Albums".into(), String::new())),
                SourceMode::Spotify => Ok((
                    "spotify",
                    "Saved Albums".into(),
                    "spotify:view:saved_albums".into(),
                )),
                _ => Err(anyhow::anyhow!("Albums: not available in this mode")),
            },
            Category::Artists => Ok((
                "spotify",
                "Followed Artists".into(),
                "spotify:view:followed_artists".into(),
            )),
            Category::Playlists => match self.active_source {
                SourceMode::Local => Ok(("local", "Playlists".into(), "local:playlists".into())),
                SourceMode::Spotify => Ok((
                    "spotify",
                    "Playlists".into(),
                    "spotify:view:playlists".into(),
                )),
                _ => Err(anyhow::anyhow!("Playlists: not available in this mode")),
            },
            Category::Radio => Ok(("radio", "Radio".into(), String::new())),
            Category::SomaFm => Ok(("somafm", "SomaFM".into(), String::new())),
            Category::Spotify => Ok(("spotify", "Library".into(), String::new())),
            Category::Podcasts => Ok((
                "spotify",
                "Podcasts".into(),
                "spotify:view:saved_shows".into(),
            )),
            Category::YouTube => Ok(("youtube", "Saved".into(), "youtube:saved".into())),
            Category::Stations => match self.active_source {
                SourceMode::SomaFm => Ok(("somafm", "SomaFM".into(), String::new())),
                SourceMode::Radio => Ok(("radio", "Radio".into(), String::new())),
                _ => Err(anyhow::anyhow!("Stations: not available in this mode")),
            },
            _ => Err(anyhow::anyhow!("non-browse category: {}", cat.label())),
        }
    }

    async fn cycle_thumb_mode(&mut self) {
        // Walk the configured cycle list. If current mode isn't in the
        // list, jump to its head; otherwise step to the next entry,
        // wrapping. Single-entry list = no-op (status only).
        let next = if self.thumb_cycle.is_empty() {
            self.term.mode.cycle()
        } else {
            let cur_idx = self.thumb_cycle.iter().position(|m| *m == self.term.mode);
            match cur_idx {
                Some(i) => self.thumb_cycle[(i + 1) % self.thumb_cycle.len()],
                None => self.thumb_cycle[0],
            }
        };
        self.term.apply_mode(next);
        self.set_status(format!("thumbs: {}", next.as_str()));
        // Drop all cached protocols so they rebuild with the new picker mode.
        self.protocols.clear();
        self.fetching.clear();
        self.now_playing_protocol = None;
        self.now_playing_art = None;
        self.now_playing_uri = None;
        self.now_playing_aspect = None;
        self.refresh_now_playing().await;
    }

    async fn activate(&mut self) -> Result<()> {
        // Command bar Enter routes through the parser; bar wins regardless of tab.
        if self.command_input_focused {
            return self.run_command().await;
        }
        match self.active_category() {
            Category::Queue => self.activate_queue().await,
            Category::Search => self.activate_search().await,
            _ => self.activate_browse().await,
        }
    }

    async fn run_command(&mut self) -> Result<()> {
        self.command_buffer.remember();
        let raw = self.command_buffer.take();
        self.command_input_focused = false;
        self.dirty = true;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        let mut parts = trimmed.split_whitespace();
        let cmd = parts.next().unwrap();
        let args: Vec<&str> = parts.collect();
        match cmd {
            "q" | "quit" => self.shutdown.cancel(),
            "add" => {
                let uri = args.join(" ");
                if uri.is_empty() {
                    self.set_status(":add needs a URI");
                } else {
                    self.cmd_add(&uri).await?;
                }
            }
            "play" => {
                let uri = args.join(" ");
                if uri.is_empty() {
                    self.set_status(":play needs a URI");
                } else {
                    self.cmd_play(&uri).await?;
                }
            }
            "goto" => {
                if let Some(idx) = args.first().and_then(|s| s.parse::<usize>().ok()) {
                    self.cmd_goto(idx).await?;
                } else {
                    self.set_status(":goto <n>");
                }
            }
            "vol" => {
                if let Some(v) = args.first().and_then(|s| s.parse::<u8>().ok()) {
                    self.master_volume = v.min(100);
                    self.push_volume().await;
                    self.set_status(format!("vol: {}%", self.master_volume));
                } else {
                    self.set_status(":vol <0..100>");
                }
            }
            "clear" => self.clear_queue().await,
            "messages" | "mes" => {
                self.help_visible = false;
                self.help_scroll = 0;
                self.messages_visible = true;
                self.dirty = true;
            }
            other => self.set_status(format!("unknown command: {other}")),
        }
        Ok(())
    }

    async fn cmd_add(&mut self, uri: &str) -> Result<()> {
        let scheme = uri.split(':').next().unwrap_or("");
        let src = self
            .dispatcher
            .get(scheme)
            .ok_or_else(|| anyhow::anyhow!("no source for scheme: {scheme}"))?
            .clone();
        let scheme_static = src.scheme();
        let qi = QueuedItem {
            source_scheme: scheme_static,
            uri: uri.to_string(),
            display: crate::types::ItemDisplay {
                title: uri.to_string(),
                artist: None,
                album: None,
                art_uri: None,
                art_uri_full: None,
                duration: None,
                sort_hint: None,
                track_no: None,
                year_hint: None,
            },
        };
        self.queue.push(qi);
        self.set_status(format!("queued: {uri}"));
        Ok(())
    }

    async fn cmd_play(&mut self, uri: &str) -> Result<()> {
        let scheme = uri.split(':').next().unwrap_or("");
        let src = self
            .dispatcher
            .get(scheme)
            .ok_or_else(|| anyhow::anyhow!("no source for scheme: {scheme}"))?
            .clone();
        let scheme_static = src.scheme();
        let qi = QueuedItem {
            source_scheme: scheme_static,
            uri: uri.to_string(),
            display: crate::types::ItemDisplay {
                title: uri.to_string(),
                artist: None,
                album: None,
                art_uri: None,
                art_uri_full: None,
                duration: None,
                sort_hint: None,
                track_no: None,
                year_hint: None,
            },
        };
        self.queue.push(qi.clone());
        let last = self.queue.len() - 1;
        self.queue.set_current(last);
        self.start_play(qi)
    }

    async fn cmd_goto(&mut self, idx: usize) -> Result<()> {
        if idx >= self.queue.len() {
            self.set_status(format!(
                ":goto out of range (queue len {})",
                self.queue.len()
            ));
            return Ok(());
        }
        let item = self.queue.items()[idx].clone();
        self.queue.set_current(idx);
        self.start_play(item)
    }

    /// Add the cursor's current item to the queue without changing the
    /// currently-playing track. Mirrors `activate()` for the play paths but
    /// skips `dispatcher.play()` + `set_current()`. Browse/descend behavior
    /// stays the same as Activate.
    async fn enqueue_current(&mut self) -> Result<()> {
        match self.active_category() {
            Category::Queue => Ok(()),
            Category::Search => self.enqueue_search().await,
            _ => self.enqueue_browse().await,
        }
    }

    async fn enqueue_browse(&mut self) -> Result<()> {
        let cat = self.active_category();
        let Some(state) = self.category_states.get(&cat) else {
            return Ok(());
        };
        // Filter active with no visible row under the cursor: do nothing
        // rather than fall back to a hidden unfiltered row.
        let Some(cur) = self.browse_cursor_orig(state.cursor) else {
            return Ok(());
        };
        let qi: Option<QueuedItem> = match state.stack.last() {
            Some(LibraryView::Entries {
                scheme, entries, ..
            }) => entries.get(cur).and_then(|e| match e.kind {
                EntryKind::Track => Some(QueuedItem {
                    source_scheme: scheme,
                    uri: e.uri.clone(),
                    display: e.display.clone().unwrap_or(crate::types::ItemDisplay {
                        title: e.label.clone(),
                        artist: None,
                        album: None,
                        art_uri: None,
                        art_uri_full: None,
                        duration: None,
                        sort_hint: None,
                        track_no: None,
                        year_hint: None,
                    }),
                }),
                _ => None,
            }),
            Some(LibraryView::Tracks { items, .. }) => items.get(cur).map(|it| QueuedItem {
                source_scheme: "local",
                uri: it.uri.clone(),
                display: it.display.clone(),
            }),
            Some(LibraryView::Sections { sections, .. }) => sections_row_at(sections, cur)
                .and_then(|hit| match hit {
                    SectionHit::Header => None,
                    SectionHit::Entry { scheme, entry } => match entry.kind {
                        EntryKind::Track => Some(QueuedItem {
                            source_scheme: scheme,
                            uri: entry.uri.clone(),
                            display: entry.display.clone().unwrap_or(crate::types::ItemDisplay {
                                title: entry.label.clone(),
                                artist: None,
                                album: None,
                                art_uri: None,
                                art_uri_full: None,
                                duration: None,
                                sort_hint: None,
                                track_no: None,
                                year_hint: None,
                            }),
                        }),
                        _ => None,
                    },
                }),
            None => None,
        };
        if let Some(qi) = qi {
            let title = qi.display.title.clone();
            self.queue.push_manual(qi);
            self.set_status(format!("queued: {title}"));
            self.dirty = true;
        } else {
            self.set_status("not a track");
        }
        Ok(())
    }

    async fn enqueue_search(&mut self) -> Result<()> {
        let mut idx = self.search_cursor;
        for group in &self.search_results {
            if idx < group.items.len() {
                let item = group.items[idx].clone();
                let scheme = group.scheme;
                let qi = QueuedItem {
                    source_scheme: scheme,
                    uri: item.uri.clone(),
                    display: item.display.clone(),
                };
                let title = qi.display.title.clone();
                self.queue.push_manual(qi);
                self.set_status(format!("queued: {title}"));
                self.dirty = true;
                return Ok(());
            }
            idx -= group.items.len();
        }
        Ok(())
    }

    async fn activate_search(&mut self) -> Result<()> {
        if self.search_input_focused {
            // Enter inside the input box runs the query.
            self.run_search();
            return Ok(());
        }
        // Otherwise: cursor sits on a flattened row — find which group/item.
        let mut idx = self.search_cursor;
        for group in &self.search_results {
            if idx < group.items.len() {
                let item = group.items[idx].clone();
                let scheme = group.scheme;
                // Collection URIs (album / playlist / show / artist) descend
                // into their tracks/episodes via the source's browse(). Plain
                // track URIs (or bare base62 IDs) fall through to play.
                if scheme == "spotify"
                    && (item.uri.starts_with("spotify:album:")
                        || item.uri.starts_with("spotify:playlist:")
                        || item.uri.starts_with("spotify:show:")
                        || item.uri.starts_with("spotify:artist:"))
                {
                    return self.descend_from_search(scheme, &item).await;
                }
                let qi = QueuedItem {
                    source_scheme: scheme,
                    uri: item.uri.clone(),
                    display: item.display.clone(),
                };
                // Already queued: play that entry instead of pushing a
                // duplicate on every Enter.
                let target = match queue_index_of(self.queue.items(), scheme, &qi.uri) {
                    Some(i) => i,
                    None => {
                        self.queue.push(qi.clone());
                        self.queue.len() - 1
                    }
                };
                self.queue.set_current(target);
                return self.start_play(qi);
            }
            idx -= group.items.len();
        }
        Ok(())
    }

    /// Switch to the source's library/landing tab, browse the collection URI,
    /// and push the result onto the category stack. Lets Enter on an album /
    /// playlist / podcast / artist search result open its contents instead of
    /// no-op'ing on "not a track URI".
    async fn descend_from_search(&mut self, scheme: &'static str, item: &Item) -> Result<()> {
        let src = self
            .dispatcher
            .get(scheme)
            .ok_or_else(|| anyhow::anyhow!("source missing: {scheme}"))?
            .clone();
        let entries = src.browse(&item.uri).await?;
        // Pick a landing tab for this scheme. For Spotify, the `Spotify`
        // category is the catch-all library/landing view; pushing onto its
        // stack lands the user on the descended collection.
        let target_cat = if scheme == "spotify" {
            crate::types::Category::Spotify
        } else {
            crate::types::Category::Albums
        };
        // Record the originating tab BEFORE switching, so back() can
        // return the user to the Search tab they descended from.
        let origin_tab_idx = self.active_tab_idx;
        let switched_tabs = if let Some(idx) = self.tabs.iter().position(|c| *c == target_cat) {
            let crossed = idx != self.active_tab_idx;
            self.active_tab_idx = idx;
            crossed
        } else {
            false
        };
        // Search → descend implies the user picked from the search list;
        // drop any in-page filter so the child view starts clean.
        self.filter_active.remove(&target_cat);
        self.filter_input = None;
        let s = self.category_states.entry(target_cat).or_default();
        // Never-visited tab: seed an empty placeholder root (left
        // `loaded = false`) so Back has a level to return to and the
        // pushed view survives a later visit. `ensure_active_loaded` fills
        // the root once Back reaches it.
        if s.stack.is_empty() {
            s.stack.push(LibraryView::Entries {
                scheme,
                label: target_cat.label().to_string(),
                entries: Vec::new(),
            });
            s.cursor = 0;
            s.top = 0;
            s.loaded = false;
        }
        s.parent_cursors.push((s.cursor, s.top));
        s.descend_uris.push(item.uri.clone());
        s.origin_tabs.push(if switched_tabs {
            Some(origin_tab_idx)
        } else {
            None
        });
        s.stack.push(LibraryView::Entries {
            scheme,
            label: item.display.title.clone(),
            entries,
        });
        s.cursor = 0;
        s.top = 0;
        self.set_status(format!("opened: {}", item.display.title));
        self.dirty = true;
        Ok(())
    }

    /// Fan out the current query across the active source on a background task
    /// so a slow source (a yt-dlp search can take up to 20s) never freezes the
    /// event loop. Results arrive as `AppEvent::SearchResults`, guarded by a
    /// generation so a superseded query is dropped. Empty query clears results.
    pub fn run_search(&mut self) {
        self.search_query.remember();
        let q = self.search_query.as_str().trim().to_string();
        // Enter submits the query — unfocus the input box either way.
        self.search_input_focused = false;
        if q.is_empty() {
            self.search_results.clear();
            self.search_errors.clear();
            self.search_in_flight = false;
            self.search_cursor = 0;
            self.dirty = true;
            return;
        }
        // Mode-driven: search the active source only. `t` cycles which.
        let active_scheme = self.active_source.scheme();
        let schemes: Vec<&'static str> = self
            .dispatcher
            .schemes()
            .filter(|s| *s == active_scheme)
            .collect();
        let sources: Vec<(&'static str, std::sync::Arc<dyn crate::source::MusicSource>)> = schemes
            .iter()
            .filter_map(|s| self.dispatcher.get(s).map(|src| (*s, src.clone())))
            .collect();
        self.search_generation = self.search_generation.wrapping_add(1);
        let generation = self.search_generation;
        self.search_in_flight = true;
        // Stale rows would sit under "searching…" and stay activatable.
        self.search_results.clear();
        self.search_errors.clear();
        self.search_cursor = 0;
        self.set_status(format!("searching: {q}"));
        tracing::info!("run_search: query={q:?} sources={}", sources.len());
        let tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let futs = sources.into_iter().map(|(scheme, src)| {
                let q = q.clone();
                async move { (scheme, src.search(&q).await) }
            });
            let outcomes = futures::future::join_all(futs).await;
            let mut groups: Vec<SearchGroup> = Vec::new();
            let mut errors: Vec<String> = Vec::new();
            for (scheme, res) in outcomes {
                match res {
                    Ok(items) if !items.is_empty() => groups.push(SearchGroup { scheme, items }),
                    Ok(_) => {}
                    Err(e) => {
                        tracing::warn!("search {scheme}: {e}");
                        errors.push(format!("{scheme}: {e}"));
                    }
                }
            }
            let _ = tx.send(AppEvent::SearchResults {
                generation,
                groups,
                errors,
            });
        });
    }

    async fn activate_browse(&mut self) -> Result<()> {
        // Remap the cursor through the active filter (`/`) so the user picks
        // the row they actually see, not the row at the same index in the
        // unfiltered list.
        let cat = self.active_category();
        let Some(state) = self.category_states.get(&cat) else {
            return Ok(());
        };
        // Filter active with no visible row under the cursor: do nothing
        // rather than fall back to a hidden unfiltered row.
        let Some(cur) = self.browse_cursor_orig(state.cursor) else {
            return Ok(());
        };
        let action = match state.stack.last() {
            Some(LibraryView::Entries {
                scheme, entries, ..
            }) => entries.get(cur).map(|e| match e.kind {
                EntryKind::Track => {
                    let _ = scheme;
                    LibraryActivate::PlayEntry { entry: e.clone() }
                }
                EntryKind::Directory if e.uri.contains("?offset=") => {
                    LibraryActivate::ExtendCurrent {
                        scheme,
                        uri: e.uri.clone(),
                    }
                }
                EntryKind::Album if *scheme == "local" => LibraryActivate::ExpandAlbum {
                    label: e.label.clone(),
                },
                EntryKind::Album
                | EntryKind::Directory
                | EntryKind::Artist
                | EntryKind::Playlist => LibraryActivate::DescendEntry {
                    scheme,
                    uri: e.uri.clone(),
                    label: e.label.clone(),
                },
            }),
            Some(LibraryView::Tracks { items, .. }) => items
                .get(cur)
                .map(|it| LibraryActivate::PlayItem { item: it.clone() }),
            Some(LibraryView::Sections { sections, .. }) => sections_row_at(sections, cur)
                .and_then(|hit| match hit {
                    SectionHit::Header => None,
                    SectionHit::Entry { scheme, entry } => Some(match entry.kind {
                        EntryKind::Track => LibraryActivate::PlayEntry {
                            entry: entry.clone(),
                        },
                        EntryKind::Directory if entry.uri.contains("?offset=") => {
                            LibraryActivate::ExtendCurrent {
                                scheme,
                                uri: entry.uri.clone(),
                            }
                        }
                        _ => LibraryActivate::DescendEntry {
                            scheme,
                            uri: entry.uri.clone(),
                            label: entry.label.clone(),
                        },
                    }),
                }),
            None => None,
        };

        let Some(action) = action else { return Ok(()) };
        match action {
            LibraryActivate::DescendEntry { scheme, uri, label } => {
                let src = self
                    .dispatcher
                    .get(scheme)
                    .ok_or_else(|| anyhow::anyhow!("source missing: {scheme}"))?
                    .clone();
                // Descending into a row means the user picked an item from
                // the filtered list — the filter pattern doesn't apply to
                // the child view, so drop it.
                self.filter_active.remove(&cat);
                self.filter_input = None;
                // Push an empty Entries view synchronously so the user gets
                // immediate feedback (breadcrumb advances, "loading…" state
                // is visible). The streaming task then appends rows as each
                // pagination page lands; `handle_row_batch` runs auto-sort
                // detection once the stream finishes.
                let view_id = if let Some(s) = self.category_states.get_mut(&cat) {
                    s.parent_cursors.push((s.cursor, s.top));
                    s.descend_uris.push(uri.clone());
                    s.origin_tabs.push(None);
                    s.stack.push(LibraryView::Entries {
                        scheme,
                        label,
                        entries: Vec::new(),
                    });
                    s.cursor = 0;
                    s.top = 0;
                    s.descend_epoch = s.descend_epoch.wrapping_add(1);
                    s.streaming = true;
                    Some(ViewId {
                        category: cat,
                        depth: s.stack.len(),
                        epoch: s.descend_epoch,
                    })
                } else {
                    None
                };
                self.dirty = true;
                if let Some(view_id) = view_id {
                    spawn_browse_stream(src, uri.clone(), view_id, self.app_event_tx.clone());
                }
            }
            LibraryActivate::ExpandAlbum { label } => {
                let items = self.local.songs_in_album(&label).await?;
                self.filter_active.remove(&cat);
                self.filter_input = None;
                if let Some(s) = self.category_states.get_mut(&cat) {
                    s.parent_cursors.push((s.cursor, s.top));
                    s.origin_tabs.push(None);
                    // Local album view: sort by track # when MPD plumbed it.
                    // Falls back to alpha for files without track tag.
                    let mut view = LibraryView::Tracks { label, items };
                    sort_library_view(&mut view, SortAxis::TrackNumber);
                    s.stack.push(view);
                    s.cursor = 0;
                    s.top = 0;
                }
                self.dirty = true;
            }
            LibraryActivate::ExtendCurrent { scheme, uri } => {
                let src = self
                    .dispatcher
                    .get(scheme)
                    .ok_or_else(|| anyhow::anyhow!("source missing: {scheme}"))?
                    .clone();
                // Pop the (load more) sentinel and flip the streaming flag
                // synchronously so the header dots show immediately. The
                // browse itself goes on a background task — calling it on
                // the main loop would freeze the UI for the duration of
                // mercury hydration + Web API placeholder fallback (tens
                // of seconds for a large playlist page).
                let view_id = if let Some(s) = self.category_states.get_mut(&cat) {
                    if let Some(LibraryView::Entries { entries, .. }) = s.stack.last_mut() {
                        entries.pop();
                    }
                    s.streaming = true;
                    s.descend_epoch = s.descend_epoch.wrapping_add(1);
                    Some(ViewId {
                        category: cat,
                        depth: s.stack.len(),
                        epoch: s.descend_epoch,
                    })
                } else {
                    None
                };
                self.dirty = true;
                if let Some(view_id) = view_id {
                    spawn_browse_extend(src, uri, view_id, self.app_event_tx.clone());
                }
            }
            LibraryActivate::PlayEntry { entry } => {
                self.play_track_in_context(&entry.uri).await?;
            }
            LibraryActivate::PlayItem { item } => {
                self.play_track_in_context(&item.uri).await?;
            }
        }
        Ok(())
    }

    /// Smart auto-queue: replace the auto-queue with every track in the
    /// current view (preserving manual prefix), set current to the picked
    /// track, play. Honors shuffle by shuffling the auto-section once on
    /// insert. `selected_uri` is the user-clicked track's URI, used to find
    /// the offset within the view's track list after any filtering.
    async fn play_track_in_context(&mut self, selected_uri: &str) -> Result<()> {
        let cat = self.active_category();
        let tracks: Vec<QueuedItem> =
            match self.category_states.get(&cat).and_then(|s| s.stack.last()) {
                Some(LibraryView::Entries {
                    scheme, entries, ..
                }) => entries
                    .iter()
                    .filter(|e| matches!(e.kind, EntryKind::Track))
                    .map(|e| entry_to_queued(scheme, e))
                    .collect(),
                Some(LibraryView::Tracks { items, .. }) => items
                    .iter()
                    .map(|it| QueuedItem {
                        source_scheme: "local",
                        uri: it.uri.clone(),
                        display: it.display.clone(),
                    })
                    .collect(),
                Some(LibraryView::Sections { sections, .. }) => sections
                    .iter()
                    .flat_map(|sec| {
                        let scheme = sec.scheme;
                        sec.entries
                            .iter()
                            .filter(|e| matches!(e.kind, EntryKind::Track))
                            .map(move |e| entry_to_queued(scheme, e))
                    })
                    .collect(),
                None => Vec::new(),
            };
        if tracks.is_empty() {
            return Ok(());
        }
        let mut tracks = tracks;
        let mut chosen_idx = tracks
            .iter()
            .position(|qi| qi.uri == selected_uri)
            .unwrap_or(0);
        if self.shuffle {
            // The chosen track plays first; the rest follow in random order.
            // Shuffling it into the middle would skip everything before it,
            // since advance now walks the queue linearly.
            let chosen = tracks.remove(chosen_idx);
            shuffle_in_place(&mut tracks);
            tracks.insert(0, chosen);
            chosen_idx = 0;
        }
        self.queue.replace_auto(tracks, chosen_idx);
        let item = self
            .queue
            .current()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("queue empty after replace"))?;
        self.start_play(item)
    }

    async fn activate_queue(&mut self) -> Result<()> {
        // When a `/` filter is active, queue_cursor indexes the FILTERED row
        // list shown to the user. Translate it to an original queue index
        // before touching the queue or playback engine.
        let Some(orig_idx) = self.queue_cursor_orig() else {
            return Ok(());
        };
        if let Some(qi) = self.queue.items().get(orig_idx).cloned() {
            self.queue.set_current(orig_idx);
            self.start_play(qi)?;
        }
        Ok(())
    }

    /// Apply the modal's selected sort axis to the active category's top
    /// view. Every axis (including Year / RecentlyAdded, which sort by the
    /// `ItemDisplay` year/sort hints) is honored; rows missing a hint sink to
    /// the bottom in source order.
    fn apply_selected_sort(&mut self) {
        let axis = match SortAxis::all().get(self.sort_modal_sel) {
            Some(a) => *a,
            None => {
                self.sort_modal_open = false;
                return;
            }
        };
        let cat = self.active_category();
        if let Some(s) = self.category_states.get_mut(&cat) {
            s.sort = Some(axis);
            if let Some(view) = s.stack.last_mut() {
                sort_library_view(view, axis);
            }
            s.cursor = 0;
            s.top = 0;
        }
        self.sort_modal_open = false;
        let label = match axis {
            SortAxis::AlphaAsc => "sort: A-Z",
            SortAxis::AlphaDesc => "sort: Z-A",
            SortAxis::Duration => "sort: duration",
            SortAxis::Year => "sort: year (newest first)",
            SortAxis::RecentlyAdded => "sort: recently-added",
            SortAxis::TrackNumber => "sort: track #",
        };
        self.set_status(label);
    }

    /// Scroll the active list to the row that's currently playing. Queue
    /// tab snaps the cursor to `queue.current_index()`; browse tabs scan
    /// the topmost view's items for a matching `(scheme, uri)` and move
    /// the cursor there. No-op (with a toast) when the playing track isn't
    /// reachable from the active view.
    fn follow_playing(&mut self) {
        let Some(cur) = self.queue.current().cloned() else {
            self.set_status("nothing playing");
            return;
        };
        let cat = self.active_category();
        if matches!(cat, Category::Queue) {
            if let Some(idx) = self.queue.current_index() {
                self.queue_cursor = idx;
                self.dirty = true;
            }
            return;
        }
        if !cat.is_browse() {
            self.set_status("follow: switch to Queue or a library tab");
            return;
        }
        let Some(state) = self.category_states.get_mut(&cat) else {
            self.set_status("follow: view not loaded yet");
            return;
        };
        let Some(view) = state.stack.last() else {
            self.set_status("follow: empty view");
            return;
        };
        let target_uri = cur.uri.as_str();
        let target_scheme = cur.source_scheme;
        let idx: Option<usize> = match view {
            LibraryView::Entries {
                scheme, entries, ..
            } => {
                if *scheme == target_scheme {
                    entries.iter().position(|e| e.uri == target_uri)
                } else {
                    None
                }
            }
            LibraryView::Tracks { items, .. } => {
                if target_scheme == "local" {
                    items.iter().position(|it| it.uri == target_uri)
                } else {
                    None
                }
            }
            LibraryView::Sections { sections, .. } => {
                let mut row = 0usize;
                let mut found: Option<usize> = None;
                for sec in sections {
                    row += 1; // section header row
                    if sec.scheme == target_scheme {
                        if let Some(off) = sec.entries.iter().position(|e| e.uri == target_uri) {
                            found = Some(row + off);
                            break;
                        }
                    }
                    row += sec.entries.len();
                }
                found
            }
        };
        if let Some(i) = idx {
            state.cursor = i;
            self.dirty = true;
            return;
        }
        // Not in this view — fall back to the Queue tab so the user can
        // see what's playing without searching every category. Move cursor
        // to the playing index there too.
        if let Some(qidx) = self.tabs.iter().position(|c| matches!(c, Category::Queue)) {
            self.active_tab_idx = qidx;
            if let Some(cur) = self.queue.current_index() {
                self.queue_cursor = cur;
            }
            self.set_status("jumped to Queue (not in current view)");
            self.dirty = true;
        } else {
            self.set_status("not in current view");
        }
    }

    async fn refresh_current_view(&mut self) {
        let cat = self.active_category();
        if !cat.is_browse() {
            self.dirty = true;
            return;
        }
        // Re-baseline the open-view poller so the reload doesn't re-trigger it.
        self.open_view_snapshot = None;
        // Remember the user's place; the reload below resets the cursor.
        let old_cursor = self
            .category_states
            .get(&cat)
            .map(|s| s.cursor)
            .unwrap_or(0);
        self.pending_cursor_restore = Some((cat, self.hovered_uri(), old_cursor));

        // Preferred path: re-stream the current Entries view in place so the
        // descent is preserved (Liked Songs, a playlist, …) and bypass the
        // browse cache so an external change (a newly-liked song) shows up —
        // without this the cache serves the same `Fresh` copy for an hour.
        let descend_uri = self
            .category_states
            .get(&cat)
            .and_then(|s| s.descend_uris.last().cloned());
        let top_is_entries = matches!(
            self.category_states.get(&cat).and_then(|s| s.stack.last()),
            Some(LibraryView::Entries { .. })
        );
        if let (Some(uri), true) = (descend_uri, top_is_entries) {
            let scheme = uri.split(':').next().unwrap_or("");
            if let Some(src) = self.dispatcher.get(scheme).cloned() {
                if let Some(rem) = src.rate_limit_remaining() {
                    self.pending_cursor_restore = None;
                    self.set_status(format!(
                        "Spotify rate-limited — retry in {}",
                        crate::source::spotify::governor::fmt_dur(rem)
                    ));
                    self.dirty = true;
                    return;
                }
                src.invalidate(&uri).await;
                let view_id = if let Some(s) = self.category_states.get_mut(&cat) {
                    if let Some(LibraryView::Entries { entries, .. }) = s.stack.last_mut() {
                        entries.clear();
                    }
                    s.cursor = 0;
                    s.top = 0;
                    s.descend_epoch = s.descend_epoch.wrapping_add(1);
                    s.streaming = true;
                    ViewId {
                        category: cat,
                        depth: s.stack.len(),
                        epoch: s.descend_epoch,
                    }
                } else {
                    return;
                };
                self.dirty = true;
                spawn_browse_stream(src, uri, view_id, self.app_event_tx.clone());
                self.set_status("refreshed");
                return;
            }
        }

        // Fallback (root view, or a non-streamed Tracks view like an album
        // expansion): drop the root's cache, then re-run the lazy load.
        if let Ok((scheme, _label, root_uri)) = self.category_root_request(cat) {
            if let Some(src) = self.dispatcher.get(scheme).cloned() {
                src.invalidate(&root_uri).await;
            }
        }
        if let Some(s) = self.category_states.get_mut(&cat) {
            s.stack.clear();
            s.parent_cursors.clear();
            s.descend_uris.clear();
            s.origin_tabs.clear();
            s.loaded = false;
            s.streaming = false;
            s.cursor = 0;
            s.top = 0;
        }
        self.ensure_active_loaded().await;
        self.set_status("refreshed");
    }

    /// Kick a background task that fetches a cheap change-token for the
    /// currently-open pollable Spotify view (Liked / a playlist) and stashes
    /// it in `poll_result`. Spawned so the Spotify API lock — which a large
    /// browse can hold for seconds — never stalls the event loop.
    fn spawn_view_poll(&self) {
        // Don't poll for external edits while tabbed away — the user isn't
        // looking, and it's the dominant idle source of Web-API calls.
        if !self.window_focused {
            return;
        }
        let cat = self.active_category();
        if !cat.is_browse() {
            return;
        }
        let Some(path) = self
            .category_states
            .get(&cat)
            .and_then(|s| s.descend_uris.last().cloned())
        else {
            return;
        };
        let pollable = path == "spotify:view:saved_tracks" || path.starts_with("spotify:playlist:");
        if !pollable {
            return;
        }
        let Some(src) = self.dispatcher.get("spotify").cloned() else {
            return;
        };
        // Don't poll while rate-limited — it would re-ping a banned API every
        // cycle and risk extending the cooldown.
        if src.rate_limit_remaining().is_some() {
            return;
        }
        let tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            if let Some(snap) = src.view_snapshot(&path).await {
                let _ = tx.send(AppEvent::ViewPoll(path, snap));
            }
        });
    }

    /// Act on a `(path, snapshot)` produced by `spawn_view_poll`. Refreshes
    /// the open view when its snapshot changed since the baseline; otherwise
    /// just records the baseline. Dropped if the user navigated away.
    async fn handle_view_poll(&mut self, path: String, snap: String) {
        let cur_path = {
            let cat = self.active_category();
            self.category_states
                .get(&cat)
                .and_then(|s| s.descend_uris.last().cloned())
        };
        if cur_path.as_deref() != Some(path.as_str()) {
            return;
        }
        match &self.open_view_snapshot {
            Some((p, s)) if p == &path => {
                if s != &snap {
                    self.open_view_snapshot = Some((path, snap));
                    self.refresh_current_view().await;
                    self.set_status("refreshed — external change");
                }
            }
            _ => {
                self.open_view_snapshot = Some((path, snap));
            }
        }
    }

    async fn toggle_pause(&mut self) -> Result<()> {
        // Nothing started this run (e.g. a restored session): start the
        // current queue item instead of pausing a source that never played.
        // A load in flight: Space must not restart it.
        if self.dispatcher.pending().is_some() {
            self.set_status("loading…");
            return Ok(());
        }
        if self.dispatcher.sounding_scheme().is_none() {
            if let Some(item) = self.queue.current().cloned() {
                return self.start_play(item);
            }
        }
        // Pick branch from cached playback state instead of trial-and-erroring
        // resume → pause. Spotify's resume returns Ok unconditionally, so the
        // old fallback never fired and Space never actually paused.
        let paused = matches!(
            self.playback.as_ref().map(|p| p.state),
            Some(PlayState::Paused)
        );
        if paused {
            self.dispatcher.resume().await?;
        } else {
            self.dispatcher.pause().await?;
        }
        Ok(())
    }

    /// Toggle the saved/liked state. Targets the hovered row when one is
    /// visible (any browse list / queue), falling back to the currently
    /// playing track when nothing is hovered (e.g. on the Now Playing tab).
    /// Refreshes `current_liked` only when toggling the currently-playing
    /// track so the bottom-bar star stays accurate.
    async fn toggle_like(&mut self) {
        // Resolve target URI + source scheme. Hovered wins.
        // Whether the target is the playing track is decided when the result
        // lands (`AppEvent::LikeToggled`), since the track may change meanwhile.
        let (uri, scheme): (String, String) = if let Some(uri) = self.hovered_uri() {
            let scheme = uri.split(':').next().unwrap_or("").to_string();
            (uri, scheme)
        } else if let Some(cur) = self.queue.current().cloned() {
            (cur.uri, cur.source_scheme.to_string())
        } else {
            self.set_status("like: nothing under cursor or playing");
            return;
        };
        let Some(src) = self.dispatcher.get(scheme.as_str()).cloned() else {
            self.set_status(format!("like: source `{scheme}` not enabled"));
            return;
        };
        // Probe current saved-state for the target so the toggle direction
        // matches reality (don't trust `current_liked` — it tracks the
        // currently playing track, not the hovered row). Both round trips run
        // on a background task; the result lands as `AppEvent::LikeToggled`.
        let tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let was_liked = match src.is_saved(&uri).await {
                Ok(b) => b,
                Err(e) => {
                    let _ = tx.send(AppEvent::Toast(format!("like: {e}")));
                    return;
                }
            };
            let res = if was_liked {
                src.unsave(&uri).await
            } else {
                src.save(&uri).await
            };
            let _ = tx.send(AppEvent::LikeToggled {
                uri,
                scheme,
                was_liked,
                res: res.map_err(|e| format!("like failed: {e}")),
            });
        });
    }

    /// Refresh `current_liked` from the source. No-op if no current track or
    /// the source doesn't track saves.
    async fn refresh_liked(&mut self) {
        let Some(cur) = self.queue.current().cloned() else {
            self.current_liked = None;
            return;
        };
        let Some(src) = self.dispatcher.get(cur.source_scheme).cloned() else {
            self.current_liked = None;
            return;
        };
        // Clear the stale value now; the probe result arrives as
        // `AppEvent::Liked` and applies only if the track is unchanged.
        self.current_liked = None;
        let tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let liked = match src.is_saved(&cur.uri).await {
                Ok(b) => Some(b),
                Err(e) => {
                    tracing::debug!("is_saved failed: {e}");
                    None
                }
            };
            let _ = tx.send(AppEvent::Liked {
                uri: cur.uri,
                liked,
            });
        });
    }

    /// Write current cross-run state (art_layout, pins) to disk. Silent on
    /// IO error — losing the state is harmless, next launch falls back to
    /// the config default.
    pub(crate) fn persist_state(&self) {
        if let Some(p) = &self.state_path {
            let mut pinned: Vec<String> = self.pinned.iter().cloned().collect();
            pinned.sort();
            crate::app_state::AppState {
                // Legacy mirror so an older build still restores collapse.
                art_collapsed: self.art_layout == ArtLayout::Collapsed,
                art_layout: Some(self.art_layout.as_str().to_string()),
                pinned,
                session: self.restore_session.then(|| crate::session::snapshot(self)),
            }
            .save(p);
        }
    }

    /// Toggle pin state on the hovered row's URI. Persists to state.json
    /// so the pin survives restart. New pins land at the top of the next
    /// re-fetched view (existing views show the change after refresh).
    fn toggle_pin_hovered(&mut self) {
        let Some(uri) = self.hovered_uri() else {
            self.set_status("pin: nothing under cursor");
            return;
        };
        let added = if self.pinned.remove(&uri) {
            false
        } else {
            self.pinned.insert(uri.clone());
            true
        };
        // Re-pin the active view in-place so the user sees the change
        // without needing to re-fetch.
        let cat = self.active_category();
        if let Some(s) = self.category_states.get_mut(&cat) {
            if let Some(top) = s.stack.last_mut() {
                apply_pinning(top, &self.pinned);
            }
        }
        self.persist_state();
        self.set_status(if added { "pinned" } else { "unpinned" });
        self.dirty = true;
    }

    /// EntryKind of the row under the cursor, when the active view carries
    /// one (browse Entries / Sections). Track lists and the Queue return
    /// `Track`. Returns `None` if no row is hovered.
    fn hovered_kind(&self) -> Option<EntryKind> {
        match self.active_category() {
            Category::Queue => Some(EntryKind::Track),
            _ => {
                let cat = self.active_category();
                let s = self.category_states.get(&cat)?;
                let cur = self.browse_cursor_orig(s.cursor)?;
                match s.stack.last()? {
                    LibraryView::Entries { entries, .. } => Some(entries.get(cur)?.kind.clone()),
                    LibraryView::Tracks { .. } => Some(EntryKind::Track),
                    LibraryView::Sections { sections, .. } => {
                        let hit = sections_row_at(sections, cur)?;
                        if let SectionHit::Entry { entry, .. } = hit {
                            Some(entry.kind.clone())
                        } else {
                            None
                        }
                    }
                }
            }
        }
    }

    /// URI of the row under the cursor (any browse view + queue). Falls
    /// back to `display.art_uri`-based heuristic when raw `uri` isn't on
    /// the row (rare).
    fn hovered_uri(&self) -> Option<String> {
        match self.active_category() {
            Category::Queue => {
                let q = self.queue.items().get(self.queue_cursor_orig()?)?;
                Some(q.uri.clone())
            }
            Category::Search => {
                let mut idx = self.search_cursor;
                for group in &self.search_results {
                    if idx < group.items.len() {
                        return Some(group.items.get(idx)?.uri.clone());
                    }
                    idx -= group.items.len();
                }
                None
            }
            _ => {
                let cat = self.active_category();
                let s = self.category_states.get(&cat)?;
                let cur = self.browse_cursor_orig(s.cursor)?;
                match s.stack.last()? {
                    LibraryView::Entries { entries, .. } => Some(entries.get(cur)?.uri.clone()),
                    LibraryView::Tracks { items, .. } => Some(items.get(cur)?.uri.clone()),
                    LibraryView::Sections { sections, .. } => {
                        let hit = sections_row_at(sections, cur)?;
                        if let SectionHit::Entry { entry, .. } = hit {
                            Some(entry.uri.clone())
                        } else {
                            None
                        }
                    }
                }
            }
        }
    }

    fn open_action_menu(&mut self) {
        if self.hovered_uri().is_none() {
            self.set_status("action menu: nothing under cursor");
            return;
        }
        self.action_menu_open = true;
        self.action_menu_sel = 0;
        self.dirty = true;
    }

    /// Returns the labels for action-menu rows in selection order. Items
    /// adapt to the hovered row's EntryKind + source. A row that doesn't
    /// support an action (e.g. "Go to artist" on an Artist) drops it from
    /// the menu so the user only sees what's actionable.
    pub fn action_menu_labels(&self) -> Vec<&'static str> {
        let uri = self.hovered_uri().unwrap_or_default();
        let is_spotify = uri.starts_with("spotify:");
        let is_spotify_track = uri.starts_with("spotify:track:");
        let is_spotify_show = uri.starts_with("spotify:show:");
        let is_youtube = uri.starts_with("youtube:");
        let pinned = self.pinned.contains(&uri);
        let kind = self.hovered_kind();
        let mut out = Vec::new();
        out.push(if pinned { "Unpin" } else { "Pin to top" });

        use EntryKind::*;
        let queueable = matches!(kind, Some(Track) | Some(Album) | Some(Directory))
            || is_spotify_show
            || is_youtube;
        if queueable {
            out.push("Add to queue");
        }

        if is_spotify_track {
            out.push("Like / Unlike");
            out.push("Go to artist");
            out.push("Go to album");
            out.push("Add to playlist");
            // "Remove from playlist" only when the current browse view is
            // a Spotify playlist (i.e. we're looking at tracks inside one).
            if self
                .current_descend_uri()
                .map(|u| u.starts_with("spotify:playlist:"))
                .unwrap_or(false)
            {
                out.push("Remove from playlist");
            }
            out.push("Song radio");
        } else if is_spotify && matches!(kind, Some(Album)) {
            out.push("Go to artist");
        } else if is_youtube {
            out.push("Like / Unlike");
            out.push("Download");
        }
        // Browser handoff — any Spotify or YouTube row can be opened on
        // the web. Linux: xdg-open via the `open` crate. macOS: open(1).
        if (is_spotify && web_url_for_uri(&uri).is_some()) || is_youtube {
            out.push("Open in browser");
        }
        out
    }

    pub async fn run_action_menu(&mut self) {
        let labels = self.action_menu_labels();
        let Some(&label) = labels.get(self.action_menu_sel) else {
            return;
        };
        self.action_menu_open = false;
        self.dirty = true;
        match label {
            "Pin to top" | "Unpin" => self.toggle_pin_hovered(),
            "Add to queue" => {
                // Re-use the existing enqueue flow (action `a`): push hovered
                // row as a manual queue insert.
                if let Err(e) = self.handle_action(Action::Enqueue).await {
                    self.set_error(format!("enqueue: {e}"));
                }
            }
            "Like / Unlike" => self.toggle_like().await,
            "Go to album" => self.navigate_to_relation("album").await,
            "Go to artist" => self.navigate_to_relation("artist").await,
            "Add to playlist" => self.open_playlist_picker().await,
            "Remove from playlist" => self.remove_hovered_from_current_playlist().await,
            "Song radio" => self.queue_song_radio().await,
            "Download" => self.download_hovered().await,
            "Open in browser" => self.open_hovered_in_browser(),
            _ => {}
        }
    }

    /// Open the hovered row's canonical web URL in the user's default
    /// browser. The `open` crate routes through `open(1)` on macOS and
    /// `xdg-open` on Linux, so the same call works on both. Status toast
    /// reports success or the underlying error.
    fn open_hovered_in_browser(&mut self) {
        let Some(uri) = self.hovered_uri() else {
            self.set_status("nothing under cursor");
            return;
        };
        let Some(url) = web_url_for_uri(&uri) else {
            self.set_status(format!("no web URL for {uri}"));
            return;
        };
        match open::that_detached(&url) {
            Ok(()) => self.set_status(format!("opened: {url}")),
            Err(e) => self.set_error(format!("open failed: {e}")),
        }
    }

    /// Download the hovered YouTube track to disk via yt-dlp. Spawns the
    /// work in a background task so the UI keeps rendering; the
    /// `download_progress` atomic is updated as percentages stream in
    /// from yt-dlp's stderr, and the status toast carries a terse
    /// completion / failure message at the end.
    async fn download_hovered(&mut self) {
        let Some(uri) = self.hovered_uri() else {
            self.set_status("nothing under cursor");
            return;
        };
        if !uri.starts_with("youtube:") {
            self.set_status("not a YouTube track");
            return;
        }
        let Some(src) = self.dispatcher.get("youtube").cloned() else {
            self.set_status("YouTube not enabled");
            return;
        };
        use std::sync::atomic::Ordering;
        if self.download_progress.load(Ordering::Relaxed) <= 100 {
            self.set_status("download in progress");
            return;
        }
        self.download_progress.store(0, Ordering::Relaxed);
        self.set_status("downloading");
        self.dirty = true;
        let progress = self.download_progress.clone();
        let tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let res = src.download(&uri, Some(progress.clone())).await;
            progress.store(255, Ordering::Relaxed);
            let msg = match res {
                Ok(path) => {
                    tracing::info!("youtube download done: {}", path.display());
                    "downloaded".to_string()
                }
                Err(e) => {
                    tracing::warn!("youtube download failed: {e:#}");
                    format!("download: {}", short_err(&e))
                }
            };
            let _ = tx.send(AppEvent::Toast(msg));
        });
    }

    /// Single drain point for background `AppEvent`s. Called by the loop's
    /// `app_event_rx` arm. Async because a view-poll refresh hits the source.
    pub async fn handle_app_event(&mut self, ev: AppEvent) {
        match ev {
            AppEvent::Toast(msg) => self.set_status(msg),
            AppEvent::Lyrics(lyr) => {
                // The user may have skipped on while the fetch was in flight;
                // only apply lyrics that still match the playing track.
                if self.now_playing_uri.as_deref() == Some(lyr.uri.as_str()) {
                    self.lyrics = Some(lyr);
                    self.dirty = true;
                }
            }
            AppEvent::ViewPoll(path, snap) => self.handle_view_poll(path, snap).await,
            AppEvent::Rows(batch) => self.handle_row_batch(batch),
            AppEvent::SearchResults {
                generation,
                groups,
                errors,
            } => {
                // Drop results from a superseded query (user searched again or
                // typed on while this one was in flight).
                if generation != self.search_generation {
                    return;
                }
                let total: usize = groups.iter().map(|g| g.items.len()).sum();
                self.search_in_flight = false;
                self.search_results = groups;
                self.search_cursor = 0;
                self.search_top = 0;
                if errors.is_empty() {
                    self.set_status(format!("results: {total}"));
                } else {
                    self.set_error(format!("search failed: {}", errors.join("; ")));
                }
                self.search_errors = errors;
                self.dirty = true;
            }
            AppEvent::Devices(res) => {
                // Ignore a late device list if the user already closed the modal.
                if !self.device_modal_open {
                    return;
                }
                match res {
                    Ok(devs) => {
                        if let Some(idx) = devs.iter().position(|d| d.is_active) {
                            self.device_modal_sel = idx;
                        }
                        self.devices = devs;
                    }
                    Err(e) => {
                        self.set_error(format!("device list: {e}"));
                        self.device_modal_open = false;
                    }
                }
                self.device_modal_loading = false;
                self.dirty = true;
            }
            AppEvent::Wake => self.dirty = true,
            AppEvent::NowPlayingArt { uri, img } => {
                // The user may have skipped on while the fetch was in flight.
                if self.now_playing_uri.as_deref() != Some(uri.as_str()) {
                    return;
                }
                match img {
                    Ok(arc) => {
                        use image::GenericImageView;
                        let (w, h) = (*arc).dimensions();
                        self.now_playing_aspect = Some((w, h));
                        let proto = self.term.picker.new_resize_protocol((*arc).clone());
                        self.now_playing_protocol = Some(proto);
                        self.now_playing_art = Some(arc);
                    }
                    Err(e) => {
                        tracing::debug!("now-playing art unavailable: {e}");
                        self.now_playing_protocol = None;
                        self.now_playing_art = None;
                        self.now_playing_aspect = None;
                    }
                }
                self.dirty = true;
            }
            AppEvent::Liked { uri, liked } => {
                if self.now_playing_uri.as_deref() == Some(uri.as_str()) {
                    self.current_liked = liked;
                    self.dirty = true;
                }
            }
            AppEvent::LikeToggled {
                uri,
                scheme,
                was_liked,
                res,
            } => match res {
                Ok(()) => {
                    // Re-check at apply time: the track may have changed.
                    if self.queue.current().is_some_and(|c| c.uri == uri) {
                        self.current_liked = Some(!was_liked);
                    }
                    // Invalidate the YouTube Saved view so the new entry shows
                    // up immediately when the user switches to the tab.
                    // `loaded = false` makes ensure_active_loaded refetch;
                    // without it the cleared tab stays blank.
                    if scheme == "youtube" {
                        if let Some(s) = self.category_states.get_mut(&Category::YouTube) {
                            s.stack.clear();
                            s.parent_cursors.clear();
                            s.descend_uris.clear();
                            s.origin_tabs.clear();
                            s.cursor = 0;
                            s.top = 0;
                            s.loaded = false;
                        }
                    }
                    self.set_status(if was_liked { "unliked" } else { "liked" });
                    self.dirty = true;
                    if scheme == "youtube" && self.active_category() == Category::YouTube {
                        self.ensure_active_loaded().await;
                    }
                }
                Err(e) => self.set_status(e),
            },
            AppEvent::Relation {
                origin,
                kind,
                rel_uri,
                entries,
            } => self.apply_relation(origin, &kind, rel_uri, entries),
            AppEvent::PlayStarted { generation, item } => {
                if self.dispatcher.finish_play(generation, &item) {
                    // A returned play is not proof the track sounds: Spotify
                    // reports a failed load later as an Error event, and MPD
                    // reports a dead stream later via its `error` field. The
                    // failure run clears on Spotify Playing and after 2 s of
                    // MPD playback, so a queue of dead streams still halts.
                    self.set_status(format!("playing: {}", item.display.title));
                    // Re-apply a volume changed while the play loaded.
                    self.push_volume().await;
                    self.refresh_now_playing().await;
                    self.dirty = true;
                }
            }
            AppEvent::PlayFailed { generation, err } => {
                if crate::dispatch::is_current(generation, self.dispatcher.generation()) {
                    self.dispatcher.clear_pending(generation);
                    self.on_play_failed(&err).await;
                }
            }
        }
    }

    /// Start playing `item` in the background. Queue position is already
    /// chosen by the caller; resolve + play run in a spawned task that
    /// reports `PlayStarted` / `PlayFailed`. Errors only for an unknown
    /// scheme.
    fn start_play(&mut self, item: QueuedItem) -> Result<()> {
        let (generation, fut) = self.dispatcher.start_play(&item, self.master_volume)?;
        self.set_status(format!("loading {}…", item.display.title));
        self.dirty = true;
        let tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let ev = match fut.await {
                Ok(crate::dispatch::PlayOutcome::Started) => {
                    AppEvent::PlayStarted { generation, item }
                }
                Ok(crate::dispatch::PlayOutcome::Superseded) => return,
                Err(e) => AppEvent::PlayFailed {
                    generation,
                    err: format!("{e:#}"),
                },
            };
            let _ = tx.send(ev);
        });
        Ok(())
    }

    /// A play failed to start. Skip onward with the same bounded run as a
    /// Spotify track error, so a dead URL does not dead-stop the queue.
    async fn on_play_failed(&mut self, err: &str) {
        self.consecutive_play_failures += 1;
        match play_failure_action(self.consecutive_play_failures) {
            PlayFailureAction::Halt => self.set_status(format!(
                "playback halted: {} tracks failed in a row (last: {err})",
                self.consecutive_play_failures
            )),
            PlayFailureAction::Skip => {
                self.set_status(format!("play failed ({err}) — skipping"));
                self.advance_queue().await;
            }
        }
        self.dirty = true;
    }

    /// Kick a background lyrics fetch for `cur`, mirroring the YouTube download
    /// task: set `Loading` synchronously, then deliver via `lyrics_inbox` +
    /// `wake_tx`. lrclib matches on duration, so a track without one resolves
    /// straight to `NotFound`.
    fn spawn_lyrics_fetch(&mut self, cur: &crate::queue::QueuedItem) {
        self.lyrics_scroll = 0;
        let uri = cur.uri.clone();
        let scheme = cur.source_scheme;
        let title = cur.display.title.clone();
        let artist = cur.display.artist.clone().unwrap_or_default();
        // lrclib matches on duration; fall back to the live playback duration
        // when the browse path didn't carry one (MPD directory listings don't).
        let duration = cur
            .display
            .duration
            .or_else(|| self.playback.as_ref().and_then(|p| p.duration));
        tracing::debug!(scheme, %title, %artist, ?duration, "lyrics fetch");
        self.lyrics = Some(crate::lyrics::TrackLyrics::loading(uri.clone()));
        self.dirty = true;
        let src = self.dispatcher.get(scheme).cloned();
        let tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            // Embedded lyrics (local files) win over the network lookup.
            let embedded = match &src {
                Some(s) => s.embedded_lyrics(&uri).await.ok().flatten(),
                None => None,
            };
            let res = if let Some(blob) = embedded {
                crate::lyrics::from_text(uri, &blob)
            } else if let Some(d) = duration {
                crate::lyrics::fetch(uri, &title, &artist, d).await
            } else {
                crate::lyrics::TrackLyrics::not_found(uri)
            };
            let _ = tx.send(AppEvent::Lyrics(res));
        });
    }

    /// Remove the hovered Spotify track from the playlist currently being
    /// viewed. Looks up the playlist URI via `current_descend_uri`. On
    /// success, refreshes the view so the row disappears.
    async fn remove_hovered_from_current_playlist(&mut self) {
        let Some(track_uri) = self.hovered_uri() else {
            self.set_status("remove: nothing under cursor");
            return;
        };
        if !track_uri.starts_with("spotify:track:") {
            self.set_status("remove: not a Spotify track");
            return;
        }
        let Some(playlist_uri) = self.current_descend_uri().map(|s| s.to_string()) else {
            self.set_status("remove: not inside a playlist");
            return;
        };
        if !playlist_uri.starts_with("spotify:playlist:") {
            self.set_status("remove: current view isn't a playlist");
            return;
        }
        let Some(src) = self.dispatcher.get("spotify").cloned() else {
            self.set_status("remove: Spotify source not enabled");
            return;
        };
        match src.remove_from_playlist(&playlist_uri, &track_uri).await {
            Ok(()) => {
                self.set_status("removed from playlist");
                self.refresh_current_view().await;
            }
            Err(e) => self.set_error(format!("remove from playlist: {e}")),
        }
    }

    /// Commit the playlist picker selection: call add_to_playlist on the
    /// Spotify source with the selected playlist URI + the cached track
    /// URI. Closes the modal regardless of result.
    async fn commit_playlist_picker(&mut self) {
        let Some(picker) = self.playlist_picker.take() else {
            return;
        };
        self.dirty = true;
        let Some(pl) = picker.entries.get(picker.sel) else {
            self.set_status("add to playlist: no selection");
            return;
        };
        let Some(src) = self.dispatcher.get("spotify").cloned() else {
            self.set_status("add to playlist: Spotify source not enabled");
            return;
        };
        match src.add_to_playlist(&pl.uri, &picker.track_uri).await {
            Ok(()) => self.set_status(format!("added to {}", pl.label)),
            Err(e) => self.set_error(format!("add to playlist: {e}")),
        }
    }

    /// Open the Add-to-Playlist picker: load the user's writable
    /// playlists, render a modal, and on select call playlist_add_items
    /// with the hovered Spotify track URI.
    async fn open_playlist_picker(&mut self) {
        let Some(uri) = self.hovered_uri() else {
            self.set_status("add to playlist: nothing under cursor");
            return;
        };
        if !uri.starts_with("spotify:track:") {
            self.set_status("add to playlist: not a Spotify track");
            return;
        }
        let Some(src) = self.dispatcher.get("spotify").cloned() else {
            self.set_status("add to playlist: Spotify source not enabled");
            return;
        };
        let playlists = match src.browse("spotify:view:saved_playlists_picker").await {
            Ok(v) => v,
            Err(e) => {
                self.set_error(format!("add to playlist: {e}"));
                return;
            }
        };
        self.playlist_picker = Some(PlaylistPicker {
            track_uri: uri,
            entries: playlists,
            sel: 0,
        });
        self.dirty = true;
    }

    /// Replace the auto-queue with ~30 tracks similar to the hovered track
    /// and start playing the first one. Manual-prefix (items added via `a`)
    /// survives — the radio behaves like clicking a track in a playlist:
    /// the soft suffix swaps, the pinned queue doesn't.
    async fn queue_song_radio(&mut self) {
        let Some(uri) = self.hovered_uri() else {
            self.set_status("song radio: nothing under cursor");
            return;
        };
        if !uri.starts_with("spotify:track:") {
            self.set_status("song radio: only works on Spotify tracks");
            return;
        }
        let Some(src) = self.dispatcher.get("spotify").cloned() else {
            self.set_status("song radio: Spotify source not enabled");
            return;
        };
        let path = format!(
            "spotify:radio:track:{}",
            uri.trim_start_matches("spotify:track:")
        );
        let entries = match src.browse(&path).await {
            Ok(v) => v,
            Err(e) => {
                self.set_error(format!("song radio: {e}"));
                return;
            }
        };
        let tracks: Vec<QueuedItem> = entries
            .into_iter()
            .filter(|e| matches!(e.kind, EntryKind::Track))
            .map(|e| QueuedItem {
                source_scheme: "spotify",
                uri: e.uri,
                display: e.display.unwrap_or_default(),
            })
            .collect();
        if tracks.is_empty() {
            self.set_status("song radio: no tracks returned");
            return;
        }
        let count = tracks.len();
        self.queue.replace_auto(tracks, 0);
        let Some(qi) = self.queue.current().cloned() else {
            self.set_status("song radio: queue empty after replace");
            return;
        };
        let vol = self.master_volume;
        if let Err(e) = self.dispatcher.play(&qi, vol).await {
            self.set_error(format!("song radio: play: {e}"));
            return;
        }
        self.set_status(format!("song radio: {count} tracks"));
        self.refresh_now_playing().await;
    }

    /// Navigate to the artist or album of the hovered track. Asks the
    /// Spotify source to resolve the related URI, then pushes a browse
    /// view onto the Spotify category stack.
    async fn navigate_to_relation(&mut self, kind: &str) {
        let Some(uri) = self.hovered_uri() else {
            self.set_status(format!("go to {kind}: no row"));
            return;
        };
        if !uri.starts_with("spotify:track:") {
            self.set_status(format!("go to {kind}: not a Spotify track"));
            return;
        }
        let Some(src) = self.dispatcher.get("spotify").cloned() else {
            self.set_status("go to: Spotify source not enabled");
            return;
        };
        // Resolve + browse on a background task; the result lands as
        // `AppEvent::Relation` and is dropped if the user navigated elsewhere.
        let origin = self.nav_origin();
        let kind = kind.to_string();
        let tx = self.app_event_tx.clone();
        self.set_status(format!("go to {kind}: loading…"));
        tokio::spawn(async move {
            let rel_uri = match src.relation_uri(&uri, &kind).await {
                Ok(u) => u,
                Err(e) => {
                    let _ = tx.send(AppEvent::Toast(format!("go to {kind}: {e}")));
                    return;
                }
            };
            // For artist, we want the artist landing page (top tracks). Use
            // the existing artist subview path so the browse arm fires.
            let path = if kind == "artist" {
                let id = rel_uri.trim_start_matches("spotify:artist:");
                format!("spotify:artistview:{id}:top")
            } else {
                rel_uri.clone()
            };
            let entries = src.browse(&path).await.map_err(|e| e.to_string());
            let _ = tx.send(AppEvent::Relation {
                origin,
                kind,
                rel_uri,
                entries,
            });
        });
    }

    /// Where the user is right now: (active tab, its view-stack depth). A
    /// spawned navigation captures this and applies its result only if it is
    /// unchanged on arrival.
    fn nav_origin(&self) -> (usize, usize) {
        let depth = self
            .category_states
            .get(&self.active_category())
            .map_or(0, |s| s.stack.len());
        (self.active_tab_idx, depth)
    }

    /// Apply a resolved go-to-artist/album: push a browse view onto the
    /// Spotify category stack. Dropped if the user navigated meanwhile.
    fn apply_relation(
        &mut self,
        origin: (usize, usize),
        kind: &str,
        rel_uri: String,
        entries: Result<Vec<Entry>, String>,
    ) {
        if self.nav_origin() != origin {
            return;
        }
        let entries = match entries {
            Ok(e) => e,
            Err(e) => {
                self.set_error(format!("go to {kind}: {e}"));
                return;
            }
        };
        let origin_tab_idx = self.active_tab_idx;
        let switched_tabs = if let Some(idx) = self
            .tabs
            .iter()
            .position(|c| *c == crate::types::Category::Spotify)
        {
            let crossed = idx != self.active_tab_idx;
            self.active_tab_idx = idx;
            crossed
        } else {
            false
        };
        let s = self
            .category_states
            .entry(crate::types::Category::Spotify)
            .or_default();
        s.parent_cursors.push((s.cursor, s.top));
        s.origin_tabs.push(if switched_tabs {
            Some(origin_tab_idx)
        } else {
            None
        });
        s.stack.push(LibraryView::Entries {
            scheme: "spotify",
            label: format!("{kind}: {rel_uri}"),
            entries,
        });
        s.cursor = 0;
        s.top = 0;
        self.set_status(format!("go to {kind}"));
        self.dirty = true;
    }

    /// Cycle the now-playing art layout: Expanded → Collapsed → Sidebar →
    /// Expanded. Rebuilds the image protocol from the stored source so a
    /// fresh graphics id is transmitted at the new size — reusing the old
    /// protocol leaves the larger Kitty placement blank after a small→large
    /// change (only a fresh id repaints). Bound to the `e` key and the
    /// art-panel mouse click.
    fn cycle_art_layout(&mut self) {
        self.art_layout = self.art_layout.next();
        if let Some(img) = self.now_playing_art.as_ref() {
            let proto = self.term.picker.new_resize_protocol((**img).clone());
            self.now_playing_protocol = Some(proto);
        }
        self.persist_state();
        self.dirty = true;
    }

    /// Force every cached image protocol to re-transmit on the next draw by
    /// rebuilding it with a fresh graphics id. ratatui-image transmits a kitty
    /// bitmap exactly once (its internal AtomicBool), then only re-emits the
    /// id-colored placeholder cells; tmux preserves those cells across a
    /// window-switch redraw but not the bitmap, so the cached protocols would
    /// otherwise paint bare placeholder glyphs forever. Same fresh-id repaint
    /// the size toggle and song change already rely on. Called from run_loop on
    /// FocusGained (tmux only). See decisions.md 2026-06-26.
    fn invalidate_image_protocols(&mut self) {
        // Inline row thumbs: drop so thumb_list rebuilds visible rows from the
        // art cache (fresh ids) on the next render.
        self.protocols.clear();
        // Now-playing panel: rebuild from the retained source image.
        if let Some(img) = self.now_playing_art.as_ref() {
            let proto = self.term.picker.new_resize_protocol((**img).clone());
            self.now_playing_protocol = Some(proto);
        }
        // Expanded-art overlay, if open: drop so ui::render rebuilds it from the
        // cache on the next frame.
        self.expanded_art_protocol = None;
    }

    /// One-shot deferred capability probe for launches that started in an
    /// unfocused tmux pane (see `Term::probe`): now that this pane has focus,
    /// tmux routes terminal replies back here — but crossterm's event reader
    /// owns stdin, so instead of reading the tty we send the query and let
    /// the reply arrive as key events, matched by `feed_probe_capture` during
    /// a short capture window. Called from run_loop on FocusGained (tmux only).
    fn start_deferred_probe(&mut self) {
        if !self.term.deferred_probe || self.term.kitty_capable {
            return;
        }
        self.term.deferred_probe = false;
        use std::io::Write;
        let mut out = std::io::stdout();
        if out
            .write_all(crate::term_probe::KITTY_QUERY_TMUX)
            .and_then(|()| out.flush())
            .is_ok()
        {
            self.probe_capture = Some((
                crate::term_probe::KittyReplyScanner::default(),
                Instant::now() + Duration::from_millis(600),
            ));
            tracing::debug!("deferred kitty probe sent; capture window open");
        }
    }

    /// Feed a key event to the open deferred-probe capture window, if any.
    /// True = the event is part of the probe reply and must not reach the
    /// keymap. On a full `i=31;OK` match, upgrades to kitty and re-renders —
    /// what startup detection would have done had it been able to probe.
    fn feed_probe_capture(&mut self, k: &crossterm::event::KeyEvent) -> bool {
        use crossterm::event::KeyCode;
        let Some((scanner, deadline)) = self.probe_capture.as_mut() else {
            return false;
        };
        if Instant::now() > *deadline {
            self.probe_capture = None;
            return false;
        }
        let KeyCode::Char(c) = k.code else {
            return false;
        };
        if !scanner.feed(c) {
            return false;
        }
        if scanner.matched() {
            self.probe_capture = None;
            self.term.kitty_capable = true;
            // Upgrade only from the startup halfblocks fallback — a mode the
            // user has since cycled to stays put.
            if self.term.mode == crate::term_probe::ThumbMode::Halfblocks {
                self.term.apply_mode(crate::term_probe::ThumbMode::Kitty);
                self.invalidate_image_protocols();
                self.dirty = true;
            }
            tracing::debug!("deferred kitty probe matched; upgraded to kitty");
        }
        true
    }

    /// Open the expanded-art overlay on the row under the cursor. Picks
    /// the largest art URL the row exposes (`art_uri_full` first, else
    /// `art_uri`). Spawns a fetch so Spotify's high-res CDN URL lands in
    /// the cache even when only the small thumb was previously fetched.
    async fn expand_hovered_art(&mut self) {
        let (uri, scheme) = match self.hovered_art_uri() {
            Some(p) => p,
            None => {
                self.set_status("expand: no art on this row");
                return;
            }
        };
        // Prefetch full-size art if not cached. ArtCache keys by URI so the
        // small/large variants live in separate cache entries — fetching the
        // full URI here doesn't disturb the small thumb cache.
        if self.art_cache.peek(&uri).is_none() {
            self.kick_art_fetch(uri.clone(), scheme);
        }
        self.expanded_art_uri = Some(uri);
        self.dirty = true;
    }

    /// Look up the cursor's display, returning (art_uri_full || art_uri,
    /// source_scheme). Handles browse views (Entries/Tracks/Sections) and
    /// the Queue tab.
    fn hovered_art_uri(&self) -> Option<(String, &'static str)> {
        match self.active_category() {
            Category::Queue => {
                let q = self.queue.items().get(self.queue_cursor_orig()?)?;
                let uri = q
                    .display
                    .art_uri_full
                    .clone()
                    .or_else(|| q.display.art_uri.clone())?;
                Some((uri, q.source_scheme))
            }
            Category::Search => {
                let mut idx = self.search_cursor;
                for group in &self.search_results {
                    if idx < group.items.len() {
                        let item = group.items.get(idx)?;
                        let uri = item
                            .display
                            .art_uri_full
                            .clone()
                            .or_else(|| item.display.art_uri.clone())?;
                        return Some((uri, group.scheme));
                    }
                    idx -= group.items.len();
                }
                None
            }
            _ => {
                let cat = self.active_category();
                let s = self.category_states.get(&cat)?;
                let cur = self.browse_cursor_orig(s.cursor)?;
                match s.stack.last()? {
                    LibraryView::Entries {
                        scheme, entries, ..
                    } => {
                        let e = entries.get(cur)?;
                        let d = e.display.as_ref()?;
                        let uri = d.art_uri_full.clone().or_else(|| d.art_uri.clone())?;
                        Some((uri, *scheme))
                    }
                    LibraryView::Tracks { items, .. } => {
                        let it = items.get(cur)?;
                        let uri = it
                            .display
                            .art_uri_full
                            .clone()
                            .or_else(|| it.display.art_uri.clone())?;
                        Some((uri, "local"))
                    }
                    LibraryView::Sections { sections, .. } => {
                        let hit = sections_row_at(sections, cur)?;
                        if let SectionHit::Entry { scheme, entry } = hit {
                            let d = entry.display.as_ref()?;
                            let uri = d.art_uri_full.clone().or_else(|| d.art_uri.clone())?;
                            Some((uri, scheme))
                        } else {
                            None
                        }
                    }
                }
            }
        }
    }

    /// Spawn an art fetch for `uri` against `scheme`'s source. Mirrors the
    /// thumb-list fetch path so the overlay benefits from the same
    /// concurrency cap + disk persistence.
    fn kick_art_fetch(&mut self, uri: String, scheme: &'static str) {
        if self.fetching.contains(&uri) {
            return;
        }
        let Some(src) = self.dispatcher.get(scheme).cloned() else {
            return;
        };
        self.fetching.insert(uri.clone());
        let cache = self.art_cache.clone();
        let tx = self.app_event_tx.clone();
        let key = uri.clone();
        tokio::spawn(async move {
            let _ = cache
                .get(&key, || async {
                    src.art(&key, crate::types::ArtSize::Full).await
                })
                .await;
            let _ = tx.send(AppEvent::Wake);
        });
    }

    /// Returns true if a volume step should fire now; false if the previous
    /// step was less than 120ms ago (OS autorepeat held key). Updates the
    /// timestamp on a successful fire.
    fn volume_debounce_fired(&mut self) -> bool {
        let now = Instant::now();
        let fire = match self.last_volume_at {
            Some(prev) => now.duration_since(prev) >= Duration::from_millis(120),
            None => true,
        };
        if fire {
            self.last_volume_at = Some(now);
        }
        fire
    }

    pub async fn push_volume(&mut self) {
        if let Some(src) = self.dispatcher.sounding_source() {
            let _ = src.set_volume(self.master_volume).await;
        }
        self.dirty = true;
    }

    /// Periodic tick: drop stale leader, refresh playback status from the
    /// active source.
    pub async fn on_tick(&mut self) {
        if let Some(deadline) = self.leader_deadline {
            if Instant::now() > deadline {
                self.leader = None;
                self.leader_key = None;
                self.leader_deadline = None;
                self.dirty = true;
            }
        }
        // Auto-clear status toast after ~3s so transient feedback doesn't
        // linger in the top-left after the user moves on. Suppress the
        // clear while a download is in progress so the "downloading"
        // toast stays pinned until the task finishes.
        let dl_active = self
            .download_progress
            .load(std::sync::atomic::Ordering::Relaxed)
            <= 100;
        if let Some(set_at) = self.status_set_at {
            if set_at.elapsed() >= self.status_severity.timeout() && !dl_active {
                self.status = None;
                self.status_set_at = None;
                self.dirty = true;
            }
        }
        self.tick_counter = self.tick_counter.wrapping_add(1);
        // Open-view change polling (Spotify Liked / playlists). Kick a fresh
        // poll every ~60s (240 ticks * 250ms) — long enough that this
        // background change detector is a non-factor for the Web-API rate
        // limit, still responsive enough for external edits. Skipped entirely
        // while tabbed away. The result arrives as `AppEvent::ViewPoll`.
        if self.tick_counter.is_multiple_of(240) {
            self.spawn_view_poll();
        }
        // Repaint when any browse view is mid-stream so the animated
        // header dots actually advance (otherwise the tick early-returns
        // below for non-playing sessions and the dots freeze).
        if self.category_states.values().any(|s| s.streaming) {
            self.dirty = true;
        }
        let playing = matches!(
            self.playback.as_ref().map(|p| p.state),
            Some(PlayState::Playing)
        );
        if !playing && !self.tick_counter.is_multiple_of(4) {
            return;
        }
        let Some(scheme) = self.dispatcher.sounding_scheme() else {
            return;
        };
        let Some(src) = self.dispatcher.get(scheme).cloned() else {
            return;
        };
        if let Ok(Some(s)) = src.playback_status().await {
            if scheme != "spotify" && self.handle_mpd_error(&s).await {
                return;
            }
            // MPD-backed sources (local/radio/somafm/youtube) hand MPD exactly
            // one track and emit no end-of-track event, so the unified queue
            // would dead-end at every track boundary. Detect the natural end
            // here — a Playing→Stopped transition where the last poll left the
            // position within ~1.5s of the track duration — and advance. The
            // duration test self-excludes live streams (radio/somafm report no
            // duration) and a mid-track user stop; Spotify is skipped because it
            // self-advances via its own EndOfTrack event (advancing here too
            // would double-skip).
            // A few seconds of real MPD playback proves the stream works.
            if scheme != "spotify"
                && s.state == PlayState::Playing
                && s.elapsed >= Duration::from_secs(2)
            {
                self.consecutive_play_failures = 0;
            }
            let mpd_track_ended = scheme != "spotify"
                && s.state == PlayState::Stopped
                && self.playback.as_ref().is_some_and(|p| {
                    p.state == PlayState::Playing
                        && p.duration.is_some_and(|d| {
                            d.saturating_sub(p.elapsed) <= Duration::from_millis(1500)
                        })
                });
            if mpd_track_ended {
                self.playback = Some(s);
                self.advance_queue().await;
                // Reflect the freshly-started track immediately so the UI does
                // not show a stale "stopped" until the next poll (or freeze on a
                // stale "playing" frame when the queue has run out).
                if let Some(src2) = self.dispatcher.sounding_source() {
                    if let Ok(Some(s2)) = src2.playback_status().await {
                        self.playback = Some(s2);
                    }
                }
                self.dirty = true;
                return;
            }
            // State/volume changes always redraw. Elapsed is polled at
            // sub-second precision but only ever *shown* at coarse quanta — the
            // mm:ss label is whole-second, the progress bar steps in eighths of
            // a cell, and the synced-lyrics active line flips only when elapsed
            // crosses a timestamp. Gating dirty on that rendered quantum (not
            // on raw elapsed inequality) collapses steady-state redraws from
            // ~4/sec to only the frames where a glyph actually changes, with
            // byte-identical output. The 250ms poll cadence is unchanged, so
            // the bar stays just as smooth on wide terminals.
            let state_vol_changed = self
                .playback
                .as_ref()
                .map(|p| p.state != s.state || p.volume != s.volume)
                .unwrap_or(true);
            let quantum = self.elapsed_render_quantum(&s);
            let elapsed_changed = self.last_progress_quantum != Some(quantum);
            // Sync master_volume from the source so external changes (Spotify
            // Connect from phone, MPRIS, MPD client, etc.) reflect in the UI
            // without the user having to touch +/-.
            if s.volume != self.master_volume {
                self.master_volume = s.volume;
            }
            self.playback = Some(s);
            if state_vol_changed || elapsed_changed {
                self.last_progress_quantum = Some(quantum);
                self.dirty = true;
            }
        }
    }

    /// The coarse, *rendered* representation of the current playback position:
    /// `(whole_seconds, progress_bar_eighths, synced_lyrics_active_line)`.
    /// `on_tick` compares this between polls so it only marks the UI dirty when
    /// one of these visible values actually changes.
    fn elapsed_render_quantum(&self, s: &crate::types::PlaybackStatus) -> (u64, usize, usize) {
        // Whole-second label (ui::fmt_mmss) and the indeterminate-stream bar,
        // which scrolls on elapsed.as_secs().
        let secs = s.elapsed.as_secs();
        // Eighths of a cell along the determinate progress bar, matching
        // ui::build_progress_bar. bar_width is read back from the last render's
        // cached inner rect; it only changes on resize (which forces its own
        // redraw), so a stale value can at worst cause one extra redraw, never
        // a missed one.
        let eighths = match (s.duration, self.progress_bar_rect) {
            (Some(d), Some(bar)) if d.as_secs() > 0 && bar.width > 0 => {
                let ratio = (s.elapsed.as_secs_f64() / d.as_secs_f64()).clamp(0.0, 1.0);
                (f64::from(bar.width) * 8.0 * ratio).round() as usize
            }
            _ => 0,
        };
        // Synced-lyrics active line only affects the screen while the lyrics
        // pane is open; mirrors the selection in ui::render_lyrics.
        let lyric_idx = if self.lyrics_visible {
            self.lyrics
                .as_ref()
                .map(|lyr| {
                    let cur_ms = s.elapsed.as_millis();
                    let mut active = 0usize;
                    for (i, (t, _)) in lyr.lines.iter().enumerate() {
                        if *t <= cur_ms {
                            active = i;
                        } else {
                            break;
                        }
                    }
                    active
                })
                .unwrap_or(0)
        } else {
            0
        };
        (secs, eighths, lyric_idx)
    }

    /// Filter a keymap action while the lyrics view is open. Movement keys
    /// scroll plain lyrics; Back / Quit / ToggleLyrics close the view;
    /// transport passes through; anything else becomes `Action::None`.
    fn lyrics_key_action(&mut self, action: Action) -> Action {
        let max = self.lyrics_max_scroll.get();
        let scroll = match action {
            Action::Down => Some(self.lyrics_scroll.saturating_add(1)),
            Action::Up => Some(self.lyrics_scroll.saturating_sub(1)),
            Action::PageDown => Some(self.lyrics_scroll.saturating_add(10)),
            Action::PageUp => Some(self.lyrics_scroll.saturating_sub(10)),
            Action::Top => Some(0),
            Action::Bottom => Some(max),
            _ => None,
        };
        if let Some(v) = scroll {
            self.lyrics_scroll = v.min(max);
            self.dirty = true;
            return Action::None;
        }
        match action {
            Action::Back | Action::Quit | Action::ToggleLyrics => Action::ToggleLyrics,
            Action::PlayPause
            | Action::NextTrack
            | Action::PrevTrack
            | Action::SeekRelative(_)
            | Action::VolumeUp
            | Action::VolumeDown
            | Action::SetVolume(_) => action,
            _ => Action::None,
        }
    }

    /// Translate a key event through the keymap, with leader-buffer + input-mode
    /// support. Returns `Action::None` when the key was consumed (e.g. typing
    /// into the search box). Returns the appropriate Action otherwise.
    pub fn key_to_action(&mut self, ev: crossterm::event::KeyEvent) -> Action {
        // Device picker modal: j/k navigate, Enter transfers, Esc/q closes.
        if self.device_modal_open {
            use crossterm::event::KeyCode;
            self.dirty = true;
            match ev.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.device_modal_open = false;
                    return Action::None;
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    if !self.devices.is_empty() {
                        self.device_modal_sel =
                            (self.device_modal_sel + 1).min(self.devices.len() - 1);
                    }
                    return Action::None;
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    self.device_modal_sel = self.device_modal_sel.saturating_sub(1);
                    return Action::None;
                }
                KeyCode::Enter => return Action::TransferToSelectedDevice,
                _ => return Action::None,
            }
        }
        // Sort modal: j/k navigate, Enter applies, Esc/q closes.
        if self.sort_modal_open {
            use crossterm::event::KeyCode;
            self.dirty = true;
            let len = SortAxis::all().len();
            match ev.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.sort_modal_open = false;
                    return Action::None;
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    self.sort_modal_sel = (self.sort_modal_sel + 1).min(len - 1);
                    return Action::None;
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    self.sort_modal_sel = self.sort_modal_sel.saturating_sub(1);
                    return Action::None;
                }
                KeyCode::Enter => return Action::ApplySelectedSort,
                _ => return Action::None,
            }
        }
        // Help / :messages overlay: vim-style scroll (j/k/C-d/C-u/g/G),
        // Esc/q/? closes.
        if self.help_visible || self.messages_visible {
            use crossterm::event::{KeyCode, KeyModifiers};
            match (ev.code, ev.modifiers) {
                (KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?'), _) => {
                    self.help_visible = false;
                    self.messages_visible = false;
                    self.help_scroll = 0;
                    self.dirty = true;
                }
                (KeyCode::Char('j') | KeyCode::Down, _) => {
                    self.help_scroll = self
                        .help_scroll
                        .saturating_add(1)
                        .min(self.help_max_scroll.get());
                    self.dirty = true;
                }
                (KeyCode::Char('k') | KeyCode::Up, _) => {
                    self.help_scroll = self.help_scroll.saturating_sub(1);
                    self.dirty = true;
                }
                (KeyCode::Char('d'), m) if m.contains(KeyModifiers::CONTROL) => {
                    self.help_scroll = self
                        .help_scroll
                        .saturating_add(10)
                        .min(self.help_max_scroll.get());
                    self.dirty = true;
                }
                (KeyCode::Char('u'), m) if m.contains(KeyModifiers::CONTROL) => {
                    self.help_scroll = self.help_scroll.saturating_sub(10);
                    self.dirty = true;
                }
                (KeyCode::Char('g'), _) => {
                    self.help_scroll = 0;
                    self.dirty = true;
                }
                (KeyCode::Char('G'), _) => {
                    self.help_scroll = self.help_max_scroll.get();
                    self.dirty = true;
                }
                _ => {}
            }
            return Action::None;
        }
        // Ctrl-C in a text input cancels it, same as Esc.
        let ev = if ev.code == crossterm::event::KeyCode::Char('c')
            && ev
                .modifiers
                .contains(crossterm::event::KeyModifiers::CONTROL)
            && (self.filter_input.is_some()
                || self.command_input_focused
                || self.search_input_focused)
        {
            crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Esc)
        } else {
            ev
        };
        // In-view filter (`/`) takes precedence over normal key bindings.
        // While input is focused, characters extend the live filter pattern;
        // Enter commits, Esc cancels and clears any committed filter for
        // the active tab so the user is never stuck with a hidden filter.
        if self.filter_input.is_some() {
            use crossterm::event::KeyCode;
            self.dirty = true;
            match ev.code {
                KeyCode::Esc => {
                    // Cancel: restore the filter committed before `/` opened.
                    self.filter_input = None;
                    let cat = self.active_category();
                    match self.filter_saved.take() {
                        Some(prev) => self.filter_active.insert(cat, prev),
                        None => self.filter_active.remove(&cat),
                    };
                    self.clamp_cursor_to_filter();
                }
                KeyCode::Enter => {
                    let buf = self.filter_input.take().unwrap_or_default().take();
                    self.filter_saved = None;
                    let cat = self.active_category();
                    if buf.is_empty() {
                        self.filter_active.remove(&cat);
                    } else {
                        self.filter_active.insert(cat, buf);
                    }
                    self.clamp_cursor_to_filter();
                }
                _ => {
                    if self
                        .filter_input
                        .as_mut()
                        .is_some_and(|e| e.handle_key(&ev))
                    {
                        self.sync_live_filter();
                    }
                }
            }
            return Action::None;
        }
        // Command bar takes precedence over everything else.
        if self.command_input_focused {
            use crossterm::event::KeyCode;
            self.dirty = true;
            match ev.code {
                KeyCode::Esc => {
                    self.command_input_focused = false;
                    self.command_buffer.clear();
                }
                KeyCode::Enter => return Action::Activate,
                KeyCode::Up => self.command_buffer.history_prev(),
                KeyCode::Down => self.command_buffer.history_next(),
                _ => {
                    self.command_buffer.handle_key(&ev);
                }
            }
            return Action::None;
        }
        // Search input mode: only when /-focused, intercepts text.
        if self.search_input_focused {
            use crossterm::event::KeyCode;
            self.dirty = true;
            match ev.code {
                KeyCode::Esc => self.search_input_focused = false,
                KeyCode::Enter => return Action::Activate,
                KeyCode::Up => self.search_query.history_prev(),
                KeyCode::Down => self.search_query.history_next(),
                _ => {
                    self.search_query.handle_key(&ev);
                }
            }
            return Action::None;
        }
        let chord = KeyChord::from_event(ev);
        // Lyrics view captures input: scroll / close keys act on the lyrics,
        // transport keys pass, everything else is swallowed so it never
        // reaches the hidden list behind the view.
        if self.lyrics_visible && !self.action_menu_open && self.playlist_picker.is_none() {
            self.leader = None;
            self.leader_deadline = None;
            let action = self.keymap.lookup(chord).cloned().unwrap_or(Action::None);
            return self.lyrics_key_action(action);
        }
        if let Some(active) = self.leader.take() {
            self.leader_key = None;
            self.leader_deadline = None;
            self.dirty = true;
            // An unmatched second key falls through to the normal keymap
            // instead of being swallowed.
            if let Some(a) = active.lookup(chord) {
                return a.clone();
            }
        }
        if let Some(leader) = self.keymap.leader(chord).cloned() {
            self.leader = Some(leader);
            self.leader_key = Some(chord);
            self.leader_deadline = Some(Instant::now() + Duration::from_millis(1500));
            self.dirty = true;
            return Action::None;
        }
        self.keymap.lookup(chord).cloned().unwrap_or(Action::None)
    }

    async fn refresh_now_playing(&mut self) {
        let Some(cur) = self.queue.current().cloned() else {
            self.now_playing_protocol = None;
            self.now_playing_art = None;
            self.now_playing_uri = None;
            self.now_playing_aspect = None;
            self.current_liked = None;
            set_window_title("fuga");
            return;
        };
        if self.now_playing_uri.as_deref() == Some(&cur.uri) {
            return;
        }
        // Window title: `<title> — <artist>` capped at 60 chars so tmux /
        // kitty embedded multiplexers don't truncate ugly. Set on every
        // track change.
        set_window_title(&format_window_title(
            &cur.display.title,
            cur.display.artist.as_deref(),
        ));
        // Don't auto-reset art_layout on track change — preference now
        // persists across runs, and users on small terminals want it to
        // stay collapsed.
        self.now_playing_uri = Some(cur.uri.clone());
        // Refresh lyrics for the new track only while the view is open, so
        // users who never open it don't generate lrclib traffic on every skip.
        if self.lyrics_visible {
            self.spawn_lyrics_fetch(&cur);
        }
        // Probe liked status in the background — Spotify has the only real impl.
        self.refresh_liked().await;
        crate::hooks::on_track_change(&self.hooks, &cur);
        let new_scheme = cur.source_scheme;
        if self.last_active_scheme != Some(new_scheme) {
            crate::hooks::on_source_switch(&self.hooks, self.last_active_scheme, new_scheme);
            self.last_active_scheme = Some(new_scheme);
        }

        // Prefer the largest CDN URL when the source supplied one (Spotify
        // populates this on tracks); fall back to small thumb URL, then the
        // library URI as a last resort.
        let art_uri = cur
            .display
            .art_uri_full
            .clone()
            .or_else(|| cur.display.art_uri.clone())
            .unwrap_or_else(|| cur.uri.clone());

        // Route via the *source's* scheme rather than parsing the URI:
        // `art_uri_full` for Spotify is an `https://i.scdn.co/...` URL, which
        // would split to scheme "https" and miss every registered source.
        // Mirrors the inline-thumb path in `widgets/thumb_list.rs`.
        // Fetch + decode on a background task; the protocol is built in the
        // `AppEvent::NowPlayingArt` handler (needs `self.term.picker`) and only
        // if the track is still current.
        let cache = self.art_cache.clone();
        let scheme = cur.source_scheme;
        let src_opt = self.dispatcher.get(scheme).cloned();
        let uri = cur.uri.clone();
        let tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let key = art_uri;
            let img = cache
                .get(&key, || async {
                    let src =
                        src_opt.ok_or_else(|| anyhow::anyhow!("no source for scheme: {scheme}"))?;
                    src.art(&key, ArtSize::Full).await
                })
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(AppEvent::NowPlayingArt { uri, img });
        });
        self.dirty = true;
    }

    /// Advance to the next queue item honoring shuffle/repeat, reporting a
    /// dispatch failure as a status. Shared by the clean-end and the
    /// skip-on-failure paths in `handle_spotify_event`.
    async fn advance_queue(&mut self) {
        let rep = self.repeat;
        if let Some(item) = self.queue.advance_with(rep).cloned() {
            if let Err(e) = self.start_play(item) {
                self.set_error(format!("queue advance error: {e}"));
            }
        }
    }

    async fn handle_spotify_event(&mut self, ev: crate::source::spotify::SpotifyEvent) {
        use crate::source::spotify::SpotifyEvent;
        match ev {
            SpotifyEvent::EndOfTrack => {
                // Clean track end = playback is healthy; clear the failure run.
                self.consecutive_play_failures = 0;
                self.advance_queue().await;
            }
            SpotifyEvent::Playing => {
                // A track actually started — the failure run is broken.
                self.consecutive_play_failures = 0;
                self.set_status("spotify: playing");
            }
            SpotifyEvent::Paused => self.set_status("spotify: paused"),
            SpotifyEvent::Stopped => {}
            SpotifyEvent::Loading => self.set_status("spotify: loading"),
            SpotifyEvent::AuthRejected => {
                // Not a bad track: the playback credential is dead, so every
                // remaining item would fail the same way. Halt on the first
                // one and name the fix.
                self.consecutive_play_failures = 0;
                self.set_status("Spotify playback auth rejected — run `fuga --spotify-auth`");
            }
            SpotifyEvent::Error(s) => {
                // A track failed to start (librespot Unavailable: a CDN 530 with
                // no fallback in librespot 0.8.0, a region restriction, or a load
                // failure after a connection hiccup). Skip to the next queue item
                // instead of dead-stopping at 0:00 — but bound it: after
                // MAX_CONSECUTIVE_PLAY_FAILURES back-to-back failures (a dead
                // session, or a context where every track is unavailable), halt
                // and surface the problem rather than stampeding the queue into a
                // Spotify rate-limit.
                self.consecutive_play_failures += 1;
                match play_failure_action(self.consecutive_play_failures) {
                    PlayFailureAction::Halt => self.set_error(format!(
                        "playback halted: {} tracks failed in a row (last: {s}) — check connection",
                        self.consecutive_play_failures
                    )),
                    PlayFailureAction::Skip => {
                        self.set_status(format!("track unavailable ({s}) — skipping"));
                        self.advance_queue().await;
                    }
                }
            }
        }
        self.dirty = true;
    }

    /// Execute one IPC line and return a one-line reply for the client.
    pub async fn handle_ipc(&mut self, line: &str) -> String {
        let mut parts = line.split_whitespace();
        let cmd = parts.next().unwrap_or("");
        let rest: Vec<&str> = parts.collect();
        match cmd {
            "play" => {
                let uri = rest.join(" ");
                if uri.is_empty() {
                    return "err: play needs a uri".into();
                }
                match self.cmd_play(&uri).await {
                    Ok(_) => format!("ok: loading {uri}"),
                    Err(e) => format!("err: {e}"),
                }
            }
            // Same path as the keybinds, so shuffle/repeat and the
            // restart-if-past-5s rule apply to IPC too.
            "next" => match self.handle_action(Action::NextTrack).await {
                Ok(_) => "ok".into(),
                Err(e) => format!("err: {e}"),
            },
            "prev" => match self.handle_action(Action::PrevTrack).await {
                Ok(_) => "ok".into(),
                Err(e) => format!("err: {e}"),
            },
            "pause" => match self.toggle_pause().await {
                Ok(_) => "ok".into(),
                Err(e) => format!("err: {e}"),
            },
            "stop" => match self.dispatcher.stop().await {
                Ok(_) => "ok".into(),
                Err(e) => format!("err: {e}"),
            },
            "vol" => match rest.first().and_then(|s| s.parse::<u8>().ok()) {
                Some(v) => {
                    self.master_volume = v.min(100);
                    self.push_volume().await;
                    format!("ok: vol {}", self.master_volume)
                }
                None => "err: vol needs 0..100".into(),
            },
            "status" => {
                let cur = self.queue.current();
                let title = cur.map(|c| c.display.title.clone()).unwrap_or_default();
                let artist = cur
                    .and_then(|c| c.display.artist.clone())
                    .unwrap_or_default();
                let scheme = cur.map(|c| c.source_scheme.to_string()).unwrap_or_default();
                let (el, dur) = self
                    .playback
                    .as_ref()
                    .map(|p| (p.elapsed.as_secs(), p.duration.map(|d| d.as_secs())))
                    .unwrap_or((0, None));
                let dur_s = match dur {
                    Some(d) => format!("{}:{:02}", d / 60, d % 60),
                    None => "?".into(),
                };
                format!(
                    "{title} | {artist} | {}:{:02}/{dur_s} | {scheme}",
                    el / 60,
                    el % 60
                )
            }
            other => format!("err: unknown cmd '{other}'"),
        }
    }

    /// Resolve a click/scroll into an Action. Wheel = up/down. Click on the
    /// tab bar selects that tab. Click in the body sets the cursor to the
    /// hit row and activates it (single-click play, like rmpc).
    /// Wheel step inside the open modal / overlay. Picker and action menu
    /// clamp (no wrap); device, sort, help and lyrics reuse their j/k path.
    fn scroll_overlay(&mut self, down: bool) {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        self.dirty = true;
        let step = |sel: usize, n: usize| {
            if down {
                (sel + 1).min(n.saturating_sub(1))
            } else {
                sel.saturating_sub(1)
            }
        };
        if let Some(p) = self.playlist_picker.as_mut() {
            p.sel = step(p.sel, p.entries.len());
            return;
        }
        if self.action_menu_open {
            self.action_menu_sel = step(self.action_menu_sel, self.action_menu_labels().len());
            return;
        }
        let code = if down { KeyCode::Down } else { KeyCode::Up };
        let _ = self.key_to_action(KeyEvent::new(code, KeyModifiers::NONE));
    }

    pub fn handle_mouse(&mut self, ev: MouseEvent) -> Action {
        let (x, y) = (ev.column, ev.row);
        // Expanded-art overlay locks the mouse plane. Any mouse event closes
        // the overlay; we don't pass anything through to underlying widgets.
        if self.expanded_art_uri.is_some() {
            self.expanded_art_uri = None;
            self.expanded_art_protocol = None;
            self.dirty = true;
            return Action::None;
        }
        // Open modal: the wheel drives its selection / scroll (same as j/k)
        // and every click is swallowed, so nothing reaches a hidden row.
        // Keys (Esc/q) close modals. The lyrics view covers only the body:
        // the wheel scrolls lyrics (except over the volume widget) and body
        // clicks are swallowed; bar / tab clicks still work.
        let modal = self.device_modal_open
            || self.sort_modal_open
            || self.help_visible
            || self.action_menu_open
            || self.playlist_picker.is_some();
        let over_volume = self.volume_rect.is_some_and(|r| rect_contains(&r, x, y));
        if modal || (self.lyrics_visible && !over_volume) {
            match ev.kind {
                MouseEventKind::ScrollDown => {
                    self.scroll_overlay(true);
                    return Action::None;
                }
                MouseEventKind::ScrollUp => {
                    self.scroll_overlay(false);
                    return Action::None;
                }
                _ if modal => return Action::None,
                _ => {}
            }
        }
        match ev.kind {
            MouseEventKind::ScrollDown => {
                if let Some(r) = self.volume_rect {
                    if rect_contains(&r, x, y) {
                        return Action::VolumeDown;
                    }
                }
                Action::Down
            }
            MouseEventKind::ScrollUp => {
                if let Some(r) = self.volume_rect {
                    if rect_contains(&r, x, y) {
                        return Action::VolumeUp;
                    }
                }
                Action::Up
            }
            MouseEventKind::Down(MouseButton::Right) => Action::None,
            MouseEventKind::Down(MouseButton::Middle) => Action::None,
            MouseEventKind::Down(MouseButton::Left) => {
                // Expanded-art overlay active: any click closes. Mouse
                // handler short-circuits above this match arm too, but
                // keep the explicit close here for safety.
                if self.expanded_art_uri.is_some() {
                    self.expanded_art_uri = None;
                    self.expanded_art_protocol = None;
                    self.dirty = true;
                    return Action::None;
                }
                // Click on an inline row thumbnail no longer opens the
                // overlay (user feedback: too click-happy). Use `V` to
                // open the art for the hovered row instead. Click still
                // moves the cursor to that row via the body-hit path
                // below.
                // Art panel: left-click cycles the art layout (Expanded →
                // Collapsed → Sidebar), same as the `e` key. Click still
                // swallowed so it never falls through to a body row
                // underneath. New state persisted to state.json so it
                // survives restarts.
                if let Some(art) = self.art_panel_rect {
                    if rect_contains(&art, x, y) {
                        self.cycle_art_layout();
                        return Action::None;
                    }
                }
                // Progress bar? Click anywhere on the bar to seek there.
                if let Some(bar) = self.progress_bar_rect {
                    if rect_contains(&bar, x, y) && bar.width > 0 {
                        let offset = x.saturating_sub(bar.x) as u32;
                        let permille = ((offset * 1000) / bar.width as u32).min(1000) as u16;
                        return Action::SeekToPermille(permille);
                    }
                }
                // Transport widgets on row 0 of the bottom bar. Check
                // these before the broader volume rect since prev/next
                // rects sit inside it.
                if let Some(r) = self.prev_rect {
                    if rect_contains(&r, x, y) {
                        return Action::PrevTrack;
                    }
                }
                if let Some(r) = self.playpause_rect {
                    if rect_contains(&r, x, y) {
                        return Action::PlayPause;
                    }
                }
                if let Some(r) = self.next_rect {
                    if rect_contains(&r, x, y) {
                        return Action::NextTrack;
                    }
                }
                // Tab bar?
                for (rect, idx) in &self.tab_rects {
                    if rect_contains(rect, x, y) {
                        if *idx < u8::MAX as usize {
                            return Action::TabByIndex(*idx as u8);
                        }
                        return Action::None;
                    }
                }
                // Body? Walk per-row heights (rows can be 1 or `thumb_cells`
                // tall now) instead of dividing by a single row_h.
                if let Some(body) = self.body_rect {
                    if rect_contains(&body, x, y)
                        && !self.lyrics_visible
                        && !self.body_row_heights.is_empty()
                    {
                        let mut acc: u16 = 0;
                        let rel_y = y.saturating_sub(body.y);
                        let mut visible_row: Option<usize> = None;
                        for (i, h) in self.body_row_heights.iter().enumerate() {
                            if rel_y < acc + *h {
                                visible_row = Some(i);
                                break;
                            }
                            acc += *h;
                        }
                        if let Some(vr) = visible_row {
                            let target = self.body_top_at_render + vr;
                            let (_, len) = self.cursor_for_tab();
                            if target < len {
                                self.set_cursor(target);
                                return Action::Activate;
                            }
                        }
                    }
                }
                Action::None
            }
            _ => Action::None,
        }
    }

    async fn handle_mpd_event(&mut self, ev: MpdLink) {
        match ev {
            MpdLink::PlayerChanged => {
                if let Ok(Some(cur)) = self.local.current_song().await {
                    self.set_status(format!("MPD: {}", cur.display.title));
                }
            }
            MpdLink::Lost(e) => {
                self.mpd_offline = true;
                self.set_error(format!("MPD connection lost ({e}) — reconnecting"));
            }
            MpdLink::Reconnected => {
                self.mpd_offline = false;
                self.set_status("MPD reconnected");
            }
        }
        self.dirty = true;
    }

    /// React to MPD's sticky `error` field (failed stream, 404, decode error).
    /// A failure after our own play counts toward the shared failure cap and
    /// skips to the next queue item. Returns true when it handled an error.
    async fn handle_mpd_error(&mut self, s: &crate::types::PlaybackStatus) -> bool {
        let Some(action) = mpd_handle::error_action(s.error.as_deref(), self.playback.is_some())
        else {
            return false;
        };
        let msg = s.error.clone().unwrap_or_default();
        if let Err(e) = self.local.clear_error().await {
            tracing::warn!("MPD clearerror: {e:#}");
        }
        if action == mpd_handle::MpdErrorAction::ClearSilently {
            tracing::info!("cleared stale MPD error: {msg}");
            return false;
        }
        tracing::warn!("MPD playback error: {msg}");
        self.playback = Some(s.clone());
        self.consecutive_play_failures += 1;
        match play_failure_action(self.consecutive_play_failures) {
            PlayFailureAction::Halt => self.set_status(format!(
                "playback halted: {} tracks failed in a row (last: MPD: {msg})",
                self.consecutive_play_failures
            )),
            PlayFailureAction::Skip => {
                self.set_status(format!("MPD error ({msg}) — skipping"));
                self.advance_queue().await;
            }
        }
        self.dirty = true;
        true
    }
}

/// Map a cursor through a filter's original-row indices. No filter: the
/// cursor itself. Filter: the mapped row, or `None` past the filtered tail.
fn filtered_to_orig(indices: Option<&[usize]>, cursor: usize) -> Option<usize> {
    match indices {
        Some(v) => v.get(cursor).copied(),
        None => Some(cursor),
    }
}

/// First queue index holding `uri` from source `scheme`.
fn queue_index_of(items: &[QueuedItem], scheme: &str, uri: &str) -> Option<usize> {
    items
        .iter()
        .position(|q| q.source_scheme == scheme && q.uri == uri)
}

/// Cursor index after a refresh: the row whose URI matches `uri`, else
/// `old` clamped to the new length.
fn restore_cursor_index<'a>(
    uris: impl Iterator<Item = &'a str>,
    uri: Option<&str>,
    old: usize,
    len: usize,
) -> usize {
    let mut uris = uris;
    uri.and_then(|u| uris.position(|x| x == u))
        .unwrap_or_else(|| old.min(len.saturating_sub(1)))
}

fn rect_contains(r: &Rect, x: u16, y: u16) -> bool {
    x >= r.x && x < r.x.saturating_add(r.width) && y >= r.y && y < r.y.saturating_add(r.height)
}

/// Compress an anyhow error to a single short user-facing line. Keeps
/// only the top-level message (drops the cause chain `e:#` would show)
/// and strips noisy substrings — URL bodies in particular blow out the
/// toast for what's usually a one-word "rate-limited" or "403" problem.
fn short_err(e: &anyhow::Error) -> String {
    let mut s = e.to_string();
    // Drop everything past the first colon-followed-by-URL. The pattern
    // we see most often is "GET https://...: <status>" — keep <status>,
    // drop the URL.
    if let Some(idx) = s.find("https://") {
        // Find next ": " after the URL to keep the status code.
        let tail = &s[idx..];
        if let Some(end) = tail.find(": ") {
            s = format!("{}{}", &s[..idx], &tail[end + 2..]);
        } else {
            s.truncate(idx);
        }
    }
    // Same for http://
    if let Some(idx) = s.find("http://") {
        let tail = &s[idx..];
        if let Some(end) = tail.find(": ") {
            s = format!("{}{}", &s[..idx], &tail[end + 2..]);
        } else {
            s.truncate(idx);
        }
    }
    s.trim().to_string()
}

enum LibraryActivate {
    DescendEntry {
        scheme: &'static str,
        uri: String,
        label: String,
    },
    ExpandAlbum {
        label: String,
    },
    /// Append more entries to the current view (paged "load more" sentinel).
    ExtendCurrent {
        scheme: &'static str,
        uri: String,
    },
    PlayEntry {
        entry: Entry,
    },
    PlayItem {
        item: Item,
    },
}

/// Result of resolving a flattened row index inside a `LibraryView::Sections`.
pub enum SectionHit<'a> {
    /// Cursor sits on a section header. Activation no-ops.
    Header,
    Entry {
        scheme: &'static str,
        entry: &'a Entry,
    },
}

/// Reorder the given view in place. Year / RecentlyAdded fall back to
/// alpha-asc since fuga doesn't yet carry those fields on `ItemDisplay`.
/// Convert a track-typed `Entry` into a `QueuedItem`. Falls back to the
/// label when no `ItemDisplay` is attached.
fn entry_to_queued(scheme: &'static str, e: &Entry) -> QueuedItem {
    QueuedItem {
        source_scheme: scheme,
        uri: e.uri.clone(),
        display: e.display.clone().unwrap_or(crate::types::ItemDisplay {
            title: e.label.clone(),
            artist: None,
            album: None,
            art_uri: None,
            art_uri_full: None,
            duration: None,
            sort_hint: None,
            track_no: None,
            year_hint: None,
        }),
    }
}

/// Spawn the streaming task for a `browse_streaming(uri)` call. Forwards
/// every page-batch to `row_tx` and sends a final `finished` sentinel once
/// the source's stream completes. Holds the sentinel for at least
/// `MIN_VISIBLE_MS` so the header dots don't flash off invisibly on fast
/// paths (Local browse, Spotify Library landing, cache hits).
fn spawn_browse_stream(
    src: std::sync::Arc<dyn crate::source::MusicSource>,
    uri: String,
    view_id: ViewId,
    row_tx: tokio::sync::mpsc::UnboundedSender<AppEvent>,
) {
    const MIN_VISIBLE_MS: u64 = 600;
    tokio::spawn(async move {
        let started = std::time::Instant::now();
        let (batch_tx, mut batch_rx) = tokio::sync::mpsc::channel::<Result<Vec<Entry>>>(16);
        let log_uri = uri.clone();
        let stream_fut = async move {
            src.browse_streaming(&uri, batch_tx).await;
        };
        let forward_fut = async {
            while let Some(batch) = batch_rx.recv().await {
                if let Err(e) = &batch {
                    tracing::warn!(uri = %log_uri, "browse failed: {e:#}");
                }
                if row_tx
                    .send(AppEvent::Rows(RowBatch {
                        view_id,
                        batch,
                        finished: false,
                        is_extend: false,
                    }))
                    .is_err()
                {
                    return;
                }
            }
            let elapsed = started.elapsed();
            let min = std::time::Duration::from_millis(MIN_VISIBLE_MS);
            if elapsed < min {
                tokio::time::sleep(min - elapsed).await;
            }
            let _ = row_tx.send(AppEvent::Rows(RowBatch {
                view_id,
                batch: Ok(Vec::new()),
                finished: true,
                is_extend: false,
            }));
        };
        tokio::join!(stream_fut, forward_fut);
    });
}

/// Spawn the background task for a "load more" activation. Calls
/// `src.browse(uri)` once (the load-more sentinel encodes the next offset
/// in its URI: `spotify:playlist:X?offset=200`), then sends the result as
/// a single batch with `is_extend=true` + `finished=true`. `handle_row_batch`
/// appends the rows and jumps the cursor to the first new row, skipping
/// the auto-sort pass so the user's scroll position is preserved.
///
/// Runs on its own tokio task so the main event loop keeps drawing while
/// the load is in flight — without this, mercury hydration + Web API
/// fallback for placeholders can freeze the UI for tens of seconds.
fn spawn_browse_extend(
    src: std::sync::Arc<dyn crate::source::MusicSource>,
    uri: String,
    view_id: ViewId,
    row_tx: tokio::sync::mpsc::UnboundedSender<AppEvent>,
) {
    const MIN_VISIBLE_MS: u64 = 600;
    tokio::spawn(async move {
        let started = std::time::Instant::now();
        tracing::info!(uri = %uri, "extend: browse start");
        let result = src.browse(&uri).await;
        match &result {
            Ok(rows) => tracing::info!(uri = %uri, rows = rows.len(), "extend: browse ok"),
            Err(e) => tracing::warn!(uri = %uri, error = %e, "extend: browse err"),
        }
        let elapsed = started.elapsed();
        let min = std::time::Duration::from_millis(MIN_VISIBLE_MS);
        if elapsed < min {
            tokio::time::sleep(min - elapsed).await;
        }
        let _ = row_tx.send(AppEvent::Rows(RowBatch {
            view_id,
            batch: result,
            finished: true,
            is_extend: true,
        }));
    });
}

/// Float every entry whose URI is in `pinned` to the top of the view,
/// preserving relative order both inside the pinned partition and inside
/// the unpinned tail. Stable, O(n).
fn apply_pinning(view: &mut LibraryView, pinned: &std::collections::HashSet<String>) {
    if pinned.is_empty() {
        return;
    }
    match view {
        LibraryView::Entries { entries, .. } => {
            let mut pin: Vec<Entry> = Vec::new();
            let mut rest: Vec<Entry> = Vec::new();
            for e in entries.drain(..) {
                if pinned.contains(&e.uri) {
                    pin.push(e);
                } else {
                    rest.push(e);
                }
            }
            entries.extend(pin);
            entries.extend(rest);
        }
        LibraryView::Tracks { items, .. } => {
            let mut pin: Vec<Item> = Vec::new();
            let mut rest: Vec<Item> = Vec::new();
            for it in items.drain(..) {
                if pinned.contains(&it.uri) {
                    pin.push(it);
                } else {
                    rest.push(it);
                }
            }
            items.extend(pin);
            items.extend(rest);
        }
        LibraryView::Sections { sections, .. } => {
            for sec in sections {
                let mut pin: Vec<Entry> = Vec::new();
                let mut rest: Vec<Entry> = Vec::new();
                for e in sec.entries.drain(..) {
                    if pinned.contains(&e.uri) {
                        pin.push(e);
                    } else {
                        rest.push(e);
                    }
                }
                sec.entries.extend(pin);
                sec.entries.extend(rest);
            }
        }
    }
}

/// Default sort axis for a browse category's root view. `None` keeps the
/// source-returned order (rare — most tabs benefit from an explicit axis).
fn default_sort_for(cat: Category) -> Option<SortAxis> {
    use Category::*;
    match cat {
        // Filesystem layout + saved/added order. Source-returned order is
        // already useful (MPD: alpha by path; Spotify: recently-added).
        Directories | Playlists | Podcasts => Some(SortAxis::RecentlyAdded),
        // Album list = alpha by title.
        Albums | Artists => Some(SortAxis::AlphaAsc),
        _ => None,
    }
}

fn sort_library_view(view: &mut LibraryView, axis: SortAxis) {
    fn entry_key_alpha(e: &Entry) -> String {
        e.label.to_lowercase()
    }
    fn entry_key_dur(e: &Entry) -> u64 {
        e.display
            .as_ref()
            .and_then(|d| d.duration)
            .map(|d| d.as_secs())
            .unwrap_or(u64::MAX)
    }
    fn item_key_dur(it: &Item) -> u64 {
        it.display.duration.map(|d| d.as_secs()).unwrap_or(u64::MAX)
    }
    // Newest first: sort by `-sort_hint` so larger timestamps land at top.
    // Rows without a hint group together and preserve source order via
    // stable sort (empty tie-break string means equal keys).
    fn entry_key_recent(e: &Entry) -> (i64, &'static str) {
        match e.display.as_ref().and_then(|d| d.sort_hint) {
            Some(t) => (-t, ""),
            None => (i64::MAX, ""),
        }
    }
    fn item_key_recent(it: &Item) -> (i64, &'static str) {
        match it.display.sort_hint {
            Some(t) => (-t, ""),
            None => (i64::MAX, ""),
        }
    }
    fn entry_key_track(e: &Entry) -> (u32, String) {
        let no = e
            .display
            .as_ref()
            .and_then(|d| d.track_no)
            .unwrap_or(u32::MAX);
        (no, entry_key_alpha(e))
    }
    fn item_key_track(it: &Item) -> (u32, String) {
        let no = it.display.track_no.unwrap_or(u32::MAX);
        (no, it.display.title.to_lowercase())
    }
    // Year sort: newest-first by release year (`-year`), alpha-by-label as
    // tie-break so tracks released the same year don't jitter randomly.
    // Rows without a year sink to the bottom (i32::MIN negated = MAX key).
    fn entry_key_year(e: &Entry) -> (i32, String) {
        let y = e
            .display
            .as_ref()
            .and_then(|d| d.year_hint)
            .unwrap_or(i32::MIN);
        (-y, entry_key_alpha(e))
    }
    fn item_key_year(it: &Item) -> (i32, String) {
        let y = it.display.year_hint.unwrap_or(i32::MIN);
        (-y, it.display.title.to_lowercase())
    }
    let alpha_asc = matches!(axis, SortAxis::AlphaAsc);
    let alpha_desc = matches!(axis, SortAxis::AlphaDesc);
    let by_dur = matches!(axis, SortAxis::Duration);
    let by_year = matches!(axis, SortAxis::Year);
    let by_recent = matches!(axis, SortAxis::RecentlyAdded);
    let by_track = matches!(axis, SortAxis::TrackNumber);
    match view {
        LibraryView::Entries { entries, .. } => {
            if alpha_asc {
                entries.sort_by_cached_key(entry_key_alpha);
            } else if alpha_desc {
                entries.sort_by_cached_key(|e| std::cmp::Reverse(entry_key_alpha(e)));
            } else if by_dur {
                entries.sort_by_key(entry_key_dur);
            } else if by_year {
                entries.sort_by_cached_key(entry_key_year);
            } else if by_recent {
                entries.sort_by_cached_key(entry_key_recent);
            } else if by_track {
                entries.sort_by_cached_key(entry_key_track);
            }
        }
        LibraryView::Tracks { items, .. } => {
            if alpha_asc {
                items.sort_by_cached_key(|it| it.display.title.to_lowercase());
            } else if alpha_desc {
                items.sort_by_cached_key(|it| std::cmp::Reverse(it.display.title.to_lowercase()));
            } else if by_dur {
                items.sort_by_key(item_key_dur);
            } else if by_year {
                items.sort_by_cached_key(item_key_year);
            } else if by_recent {
                items.sort_by_cached_key(item_key_recent);
            } else if by_track {
                items.sort_by_cached_key(item_key_track);
            }
        }
        LibraryView::Sections { sections, .. } => {
            for sec in sections {
                if alpha_asc {
                    sec.entries.sort_by_cached_key(entry_key_alpha);
                } else if alpha_desc {
                    sec.entries
                        .sort_by_cached_key(|e| std::cmp::Reverse(entry_key_alpha(e)));
                } else if by_dur {
                    sec.entries.sort_by_key(entry_key_dur);
                } else if by_year {
                    sec.entries.sort_by_cached_key(entry_key_year);
                } else if by_recent {
                    sec.entries.sort_by_cached_key(entry_key_recent);
                } else if by_track {
                    sec.entries.sort_by_cached_key(entry_key_track);
                }
            }
        }
    }
}

/// Map a flattened row index into a section + entry (or a header). Layout:
/// header, entry…, header, entry…  — one row per header, one per entry.
pub fn sections_row_at<'a>(sections: &'a [Section], idx: usize) -> Option<SectionHit<'a>> {
    let mut remaining = idx;
    for sec in sections {
        if remaining == 0 {
            return Some(SectionHit::Header);
        }
        remaining -= 1;
        if remaining < sec.entries.len() {
            return Some(SectionHit::Entry {
                scheme: sec.scheme,
                entry: &sec.entries[remaining],
            });
        }
        remaining -= sec.entries.len();
    }
    None
}

pub async fn run(
    config: Config,
    mpd_events: UnboundedReceiver<MpdLink>,
    mut app: App,
    app_event_rx: UnboundedReceiver<AppEvent>,
    spotify_events: UnboundedReceiver<crate::source::spotify::SpotifyEvent>,
    mpris: Option<crate::mpris::MprisHandles>,
) -> Result<()> {
    // Spawn the unix-socket control plane so `fuga play <uri>` etc. work
    // against this running instance. Listener task lives until process exit.
    let (ipc_tx, ipc_rx) = mpsc::unbounded_channel::<crate::ipc::IpcRequest>();
    tokio::spawn(async move {
        if let Err(e) = crate::ipc::serve(ipc_tx).await {
            tracing::warn!("ipc server: {e}");
        }
    });

    let (mpris_event_rx, mpris_cmd_tx) = match mpris {
        Some(h) => (Some(h.event_rx), Some(h.command_tx)),
        None => (None, None),
    };
    app.mpris_cmd_tx = mpris_cmd_tx;

    // Populate the initial active tab BEFORE entering the TUI loop. Without
    // this, the first render shows the body "loading Directories…"
    // placeholder forever (no tab switch fires `ensure_active_loaded`).
    app.ensure_active_loaded().await;

    crossterm::terminal::enable_raw_mode().context("enable raw mode")?;
    let mut stdout = io::stdout();
    crossterm::execute!(
        stdout,
        crossterm::terminal::EnterAlternateScreen,
        crossterm::event::EnableMouseCapture,
        crossterm::event::EnableBracketedPaste,
        // Focus reporting: lets run_loop re-transmit kitty art on a tmux
        // window-switch return (FocusGained). tmux forwards it only when its
        // focus-events option is on (set in Term::probe).
        crossterm::event::EnableFocusChange
    )
    .context("enter alt screen")?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend).context("init terminal")?;

    let res = run_loop(
        &mut terminal,
        &mut app,
        mpd_events,
        app_event_rx,
        spotify_events,
        ipc_rx,
        mpris_event_rx,
        config.ui.fps_cap,
    )
    .await;
    // Final session save on quit; the loop also saves on change (tick).
    app.persist_state();

    crossterm::terminal::disable_raw_mode().ok();
    crossterm::execute!(
        io::stdout(),
        crossterm::event::DisableFocusChange,
        crossterm::event::DisableBracketedPaste,
        crossterm::event::DisableMouseCapture,
        crossterm::terminal::LeaveAlternateScreen
    )
    .ok();
    terminal.show_cursor().ok();

    // librespot's Player::Drop blocks on a thread-join inside its own nested
    // runtime, and several background tasks (the IPC accept loop, the MPRIS
    // thread, librespot's session/spirc) are never aborted. Letting `app` drop
    // here stalls the future, so the process never exits and the shell hangs
    // until Ctrl-C. App state is persisted eagerly (no Drop work to lose), so
    // exit directly and let the OS reclaim the audio/session threads.
    if let Err(e) = &res {
        tracing::error!("run loop: {e:#}");
    }
    crate::ipc::remove_socket();
    std::process::exit(0);
}

#[allow(clippy::too_many_arguments)] // event-loop wiring: each channel is distinct
async fn run_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    mut mpd_events: UnboundedReceiver<MpdLink>,
    mut app_event_rx: UnboundedReceiver<AppEvent>,
    mut spotify_events: UnboundedReceiver<crate::source::spotify::SpotifyEvent>,
    mut ipc_rx: UnboundedReceiver<crate::ipc::IpcRequest>,
    mut mpris_events: Option<UnboundedReceiver<crate::mpris::MprisEvent>>,
    fps_cap: u16,
) -> Result<()> {
    // Terminal input runs on a dedicated blocking thread. `crossterm::event::read()`
    // parks until a real key/mouse/resize event, so the runtime never spins. The
    // async `EventStream` it replaces was polled from the `select!` below and
    // busy-spun on its internal parking_lot mutex (~one full core, even while
    // idle — confirmed by sampling on macOS); a blocking read avoids that
    // entirely. The thread exits when the channel closes or `read()` errors;
    // fuga tears down via `process::exit`, so no explicit join is needed.
    let (input_tx, mut input_rx) = mpsc::unbounded_channel::<Event>();
    std::thread::Builder::new()
        .name("fuga-input".into())
        .spawn(move || {
            while let Ok(ev) = crossterm::event::read() {
                if input_tx.send(ev).is_err() {
                    break;
                }
            }
        })
        .ok();
    let mut tick = tick_interval();
    // Minimum interval between draws. At the default 30fps this never throttles
    // legitimate frames (steady-state dirty is <=4Hz), but it coalesces any
    // burst of dirty-setting events into one draw and honors a user-lowered
    // `fps_cap`. A deferred frame is always redrawn within one tick (<=250ms).
    let frame_min = Duration::from_millis(1000 / u64::from(fps_cap.max(1)));
    let mut last_draw = Instant::now()
        .checked_sub(frame_min)
        .unwrap_or_else(Instant::now);
    // Set true by the input arm so a keystroke renders on the next loop turn
    // without waiting for `frame_min`; reset after each draw. Keeps key input
    // 1:1 with frames while background events stay coalesced.
    let mut force_draw = false;

    loop {
        if app.dirty && (force_draw || last_draw.elapsed() >= frame_min) {
            terminal.draw(|f| ui::render(app, f)).context("draw")?;
            app.dirty = false;
            last_draw = Instant::now();
        }
        force_draw = false;

        tokio::select! {
            biased;
            _ = app.shutdown.cancelled() => break,
            ev = input_rx.recv() => {
                // Key input bypasses the `frame_min` coalescing gate (via
                // `force_draw`) so holding or tapping j/k renders every step
                // immediately instead of beating against the 30fps clock and
                // skipping rows. The gate still coalesces bursty BACKGROUND
                // events (streaming rows, ticks, playback status) in the arms
                // below.
                if matches!(&ev, Some(Event::Key(_))) {
                    force_draw = true;
                }
                match ev {
                Some(Event::Key(k)) => {
                    // Any key implies the window is focused — a robust fallback
                    // for terminals that miss FocusGained.
                    app.window_focused = true;
                    // Drop auto-repeat key events: holding +/- or H/L should
                    // act per-press, not blast actions at the OS repeat rate.
                    // Press + Release pass; Repeat ignored.
                    if k.kind == KeyEventKind::Repeat {
                        continue;
                    }
                    // Deferred-probe reply capture: the kitty answer arrives
                    // as key events (crossterm owns stdin — see
                    // start_deferred_probe). Divert reply-frame chars from
                    // the keymap; everything else falls through.
                    if app.feed_probe_capture(&k) {
                        continue;
                    }
                    let action = app.key_to_action(k);
                    // Add-to-playlist picker: j/k navigate, Enter commits, Esc cancels.
                    if app.playlist_picker.is_some() {
                        let n = app
                            .playlist_picker
                            .as_ref()
                            .map(|p| p.entries.len())
                            .unwrap_or(0);
                        match action {
                            Action::Down if n > 0 => {
                                if let Some(p) = app.playlist_picker.as_mut() {
                                    p.sel = (p.sel + 1) % n;
                                }
                                app.dirty = true;
                            }
                            Action::Up if n > 0 => {
                                if let Some(p) = app.playlist_picker.as_mut() {
                                    p.sel = if p.sel == 0 { n - 1 } else { p.sel - 1 };
                                }
                                app.dirty = true;
                            }
                            Action::Activate => app.commit_playlist_picker().await,
                            Action::Back | Action::Quit => {
                                app.playlist_picker = None;
                                app.dirty = true;
                            }
                            _ => {}
                        }
                        continue;
                    }
                    // Action menu modal: j/k navigate, Enter selects, Esc closes.
                    if app.action_menu_open {
                        let n = app.action_menu_labels().len();
                        match action {
                            Action::Down if n > 0 => {
                                app.action_menu_sel = (app.action_menu_sel + 1) % n;
                                app.dirty = true;
                            }
                            Action::Up if n > 0 => {
                                app.action_menu_sel = if app.action_menu_sel == 0 {
                                    n - 1
                                } else {
                                    app.action_menu_sel - 1
                                };
                                app.dirty = true;
                            }
                            Action::Activate => app.run_action_menu().await,
                            Action::Back | Action::Quit => {
                                app.action_menu_open = false;
                                app.dirty = true;
                            }
                            _ => {}
                        }
                        continue;
                    }
                    // Expanded-art overlay locks the input plane. Only Space
                    // (play/pause) + q (Quit) survive; everything else closes
                    // the overlay and is otherwise swallowed.
                    if app.expanded_art_uri.is_some() {
                        match action {
                            Action::PlayPause => {
                                if let Err(e) = app.handle_action(Action::PlayPause).await {
                                    app.set_error(format!("error: {e}"));
                                }
                            }
                            Action::Quit => app.shutdown.cancel(),
                            _ => {
                                app.expanded_art_uri = None;
                                app.expanded_art_protocol = None;
                                app.dirty = true;
                            }
                        }
                        continue;
                    }
                    if action != Action::None {
                        if let Err(e) = app.handle_action(action).await {
                            app.set_error(format!("error: {e}"));
                        }
                    }
                }
                Some(Event::Mouse(m)) => {
                    let action = app.handle_mouse(m);
                    if action != Action::None {
                        if let Err(e) = app.handle_action(action).await {
                            app.set_error(format!("error: {e}"));
                        }
                    }
                }
                Some(Event::Paste(text)) => {
                    app.handle_paste(&text);
                    force_draw = true;
                }
                Some(Event::Resize(_, _)) => app.dirty = true,
                // Returning to a hidden tmux window repaints the pane's text
                // cells but not the once-transmitted kitty bitmaps, leaving the
                // art as bare (reddish) placeholder glyphs. Rebuild the image
                // protocols — fresh graphics ids force a re-transmit — on the
                // focus-return. tmux only (focus-events enabled in Term::probe);
                // outside tmux the terminal keeps art resident across focus, so
                // a rebuild would be needless re-encode work. See decisions.md
                // 2026-06-26.
                Some(Event::FocusGained) => {
                    app.window_focused = true;
                    if std::env::var_os("TMUX").is_some() {
                        app.invalidate_image_protocols();
                        // First focus after a probe-skipped startup: the pane
                        // can finally hear a reply — probe now.
                        app.start_deferred_probe();
                    }
                    app.dirty = true;
                }
                Some(Event::FocusLost) => {
                    // Pause background view-polling while tabbed away.
                    app.window_focused = false;
                }
                None => break,
                }
            },
            // The MPD supervisor owns the event stream and survives
            // reconnects, so this channel only closes at process exit.
            Some(e) = mpd_events.recv() => app.handle_mpd_event(e).await,
            // `Some(..) =` rather than binding the whole Option: only handle
            // real items, never a phantom None. (The control-plane sender is
            // kept alive even when the socket can't bind — see ipc::serve — so
            // these channels don't close under the loop and busy-spin it.)
            Some(e) = spotify_events.recv() => {
                app.handle_spotify_event(e).await;
            }
            Some(ev) = app_event_rx.recv() => {
                app.handle_app_event(ev).await;
            }
            _ = tick.tick() => {
                app.on_tick().await;
                crate::session::save_if_changed(app);
            }
            Some(req) = ipc_rx.recv() => {
                let reply = app.handle_ipc(&req.line).await;
                let _ = req.reply.send(reply);
            }
            ev = recv_mpris(&mut mpris_events) => {
                if let Some(e) = ev {
                    let action = mpris_event_to_action(e);
                    if action != Action::None {
                        if let Err(err) = app.handle_action(action).await {
                            app.set_error(format!("error: {err:#}"));
                        }
                    }
                }
            }
        }
        // Push state diffs to MPRIS subscribers after every loop iteration.
        // Cheap when nothing changed (early-return on equality).
        app.sync_mpris();
    }
    Ok(())
}

/// Helper that returns Pending if mpris isn't enabled, so the select arm just
/// never fires on non-Linux / disabled builds.
///
/// Also parks (drops the receiver) the moment the channel closes. The mpris
/// thread exits when it can't reach the D-Bus session bus (no bus on headless
/// servers, plain SSH, minimal WMs, containers), which drops every event sender
/// and closes this receiver. A closed `UnboundedReceiver::recv()` returns
/// `None` *ready* on every poll, so without disabling the arm the `select!`
/// loop busy-spins at ~100% CPU. Setting `*rx = None` routes subsequent polls to
/// the `pending()` branch. Same closed-channel spin class as decisions.md
/// 2026-06-24; this arm was the one that fix didn't cover (found 2026-06-28).
async fn recv_mpris(
    rx: &mut Option<UnboundedReceiver<crate::mpris::MprisEvent>>,
) -> Option<crate::mpris::MprisEvent> {
    match rx.as_mut() {
        Some(r) => {
            let ev = r.recv().await;
            if ev.is_none() {
                *rx = None;
            }
            ev
        }
        None => std::future::pending().await,
    }
}

/// The dispatcher call an MPRIS Play/Pause needs, given the cached state.
#[derive(Debug, PartialEq, Eq)]
enum Transport {
    Pause,
    Resume,
}

/// MPRIS Play/Pause are idempotent (spec): Pause acts only while Playing,
/// Play only while Paused; everything else is a no-op. `playerctl -a pause`
/// from suspend / BT hooks once resumed a paused fuga — and Spotify's
/// resume rebuilds a dead session and plays aloud. Play-from-Stopped is
/// deliberately not handled: it needs a track to start.
fn idempotent_transport(action: &Action, state: Option<PlayState>) -> Option<Transport> {
    match (action, state) {
        (Action::Pause, Some(PlayState::Playing)) => Some(Transport::Pause),
        (Action::Play, Some(PlayState::Paused)) => Some(Transport::Resume),
        _ => None,
    }
}

fn mpris_event_to_action(ev: crate::mpris::MprisEvent) -> Action {
    use crate::mpris::MprisEvent;
    match ev {
        MprisEvent::PlayPause => Action::PlayPause,
        MprisEvent::Play => Action::Play,
        MprisEvent::Pause => Action::Pause,
        MprisEvent::Next => Action::NextTrack,
        MprisEvent::Previous => Action::PrevTrack,
        MprisEvent::Stop => Action::Stop,
        MprisEvent::SetVolume(v) => Action::SetVolume(v),
    }
}

fn tick_interval() -> Interval {
    let mut i = time::interval(Duration::from_millis(250));
    i.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    i
}

/// Render `<title> — <artist>` (or just `<title>`) and truncate to a
/// terminal-multiplexer-friendly length. tmux's status-line / kitty's
/// tab bar can both eat long titles; 60 chars is the sweet spot for
/// "fits in 80-col status without truncation while still informative."
fn format_window_title(title: &str, artist: Option<&str>) -> String {
    const MAX: usize = 60;
    let raw = match artist {
        Some(a) if !a.is_empty() => format!("{title} — {a}"),
        _ => title.to_string(),
    };
    if raw.chars().count() <= MAX {
        return raw;
    }
    let mut out: String = raw.chars().take(MAX.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Set the terminal window title (OSC 2). Works in tmux passthrough,
/// kitty, iTerm2, GNOME Terminal — anywhere crossterm's SetTitle is
/// supported. Silently no-ops if the terminal doesn't honor OSC.
fn set_window_title(title: &str) {
    let _ = crossterm::execute!(std::io::stdout(), crossterm::terminal::SetTitle(title));
}

/// Map an internal URI to its canonical https URL for the "Open in
/// browser" action. Returns None for sources without a web presence
/// (local files, radio streams, SomaFM channels).
///
/// Spotify URIs `spotify:<kind>:<id>` map to
/// `https://open.spotify.com/<kind>/<id>` for any supported `<kind>`
/// (track, album, artist, playlist, show, episode).
///
/// YouTube URIs `youtube:<video_id>` map to
/// `https://www.youtube.com/watch?v=<video_id>`.
pub fn web_url_for_uri(uri: &str) -> Option<String> {
    if let Some(rest) = uri.strip_prefix("spotify:") {
        // Strip the leading kind segment from URIs like "spotify:track:abc"
        // and reassemble the path. Reject malformed inputs.
        let (kind, id) = rest.split_once(':')?;
        if id.is_empty() {
            return None;
        }
        return match kind {
            "track" | "album" | "artist" | "playlist" | "show" | "episode" => {
                Some(format!("https://open.spotify.com/{kind}/{id}"))
            }
            _ => None,
        };
    }
    if let Some(id) = uri.strip_prefix("youtube:") {
        if id.is_empty() {
            return None;
        }
        return Some(format!("https://www.youtube.com/watch?v={id}"));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{
        PlayFailureAction, Transport, filtered_to_orig, idempotent_transport,
        mpris_event_to_action, play_failure_action, queue_index_of, restore_cursor_index,
    };
    use crate::keys::Action;
    use crate::mpris::MprisEvent;
    use crate::types::PlayState;

    #[test]
    fn mpris_play_pause_map_to_distinct_actions() {
        assert_eq!(mpris_event_to_action(MprisEvent::Pause), Action::Pause);
        assert_eq!(mpris_event_to_action(MprisEvent::Play), Action::Play);
        assert_eq!(
            mpris_event_to_action(MprisEvent::PlayPause),
            Action::PlayPause
        );
    }

    #[test]
    fn mpris_pause_while_paused_is_noop() {
        // `playerctl -a pause` from the suspend / BT hooks must never resume.
        assert_eq!(
            idempotent_transport(&Action::Pause, Some(PlayState::Paused)),
            None
        );
        assert_eq!(
            idempotent_transport(&Action::Pause, Some(PlayState::Stopped)),
            None
        );
        assert_eq!(idempotent_transport(&Action::Pause, None), None);
    }

    #[test]
    fn mpris_pause_while_playing_pauses() {
        assert_eq!(
            idempotent_transport(&Action::Pause, Some(PlayState::Playing)),
            Some(Transport::Pause)
        );
    }

    #[test]
    fn mpris_play_while_not_paused_is_noop() {
        assert_eq!(
            idempotent_transport(&Action::Play, Some(PlayState::Playing)),
            None
        );
        assert_eq!(
            idempotent_transport(&Action::Play, Some(PlayState::Stopped)),
            None
        );
        assert_eq!(idempotent_transport(&Action::Play, None), None);
    }

    #[test]
    fn mpris_play_while_paused_resumes() {
        assert_eq!(
            idempotent_transport(&Action::Play, Some(PlayState::Paused)),
            Some(Transport::Resume)
        );
    }

    #[test]
    fn play_failure_skips_below_cap_then_halts() {
        // The first two back-to-back failures skip onward; the third (== cap)
        // halts, and it stays halted past the cap.
        assert_eq!(play_failure_action(1), PlayFailureAction::Skip);
        assert_eq!(play_failure_action(2), PlayFailureAction::Skip);
        assert_eq!(play_failure_action(3), PlayFailureAction::Halt);
        assert_eq!(play_failure_action(4), PlayFailureAction::Halt);
    }

    #[test]
    fn filtered_cursor_never_maps_to_hidden_row() {
        assert_eq!(filtered_to_orig(None, 3), Some(3));
        assert_eq!(filtered_to_orig(Some(&[2, 5]), 1), Some(5));
        // Filter with zero matches: Enter must not fall back to row 0.
        assert_eq!(filtered_to_orig(Some(&[]), 0), None);
        assert_eq!(filtered_to_orig(Some(&[2, 5]), 2), None);
    }

    #[test]
    fn refresh_restores_cursor_by_uri_then_index() {
        let uris = ["a", "b", "c"];
        assert_eq!(
            restore_cursor_index(uris.iter().copied(), Some("c"), 0, 3),
            2
        );
        assert_eq!(
            restore_cursor_index(uris.iter().copied(), Some("z"), 1, 3),
            1
        );
        assert_eq!(
            restore_cursor_index(uris.iter().copied(), Some("z"), 9, 3),
            2
        );
        assert_eq!(restore_cursor_index(uris.iter().copied(), None, 9, 0), 0);
    }

    #[test]
    fn search_activate_finds_queued_copy() {
        let mk = |scheme: &'static str, uri: &str| crate::queue::QueuedItem {
            source_scheme: scheme,
            uri: uri.to_string(),
            display: crate::types::ItemDisplay {
                title: uri.to_string(),
                artist: None,
                album: None,
                art_uri: None,
                art_uri_full: None,
                duration: None,
                sort_hint: None,
                track_no: None,
                year_hint: None,
            },
        };
        let q = vec![mk("youtube", "x"), mk("spotify", "y")];
        assert_eq!(queue_index_of(&q, "spotify", "y"), Some(1));
        assert_eq!(queue_index_of(&q, "youtube", "y"), None);
        assert_eq!(queue_index_of(&q, "spotify", "z"), None);
    }
}
