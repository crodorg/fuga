use std::hash::{Hash, Hasher};
use std::time::Duration;

use image::imageops::FilterType;
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Tabs, Wrap};
use ratatui_image::{Resize, StatefulImage};

use crate::app::{App, ArtLayout, LibraryView};
use crate::config::TabAlignment;
use crate::theme::Theme;
use crate::types::{Category, PlayState};
use crate::widgets::text::width as text_width;
use crate::widgets::thumb_list::{ColumnLayout, ThumbListCtx, ThumbRowSpec, render_thumb_list};

/// Build a `ThumbRowSpec` from a browse `Entry`. Track entries get the
/// rmpc-style 4-column layout; everything else (album/artist/playlist
/// landing rows, "load more" sentinels) renders the plain label.
fn entry_to_row(
    e: &crate::types::Entry,
    scheme: &'static str,
    now_playing: bool,
    pinned: bool,
) -> ThumbRowSpec {
    use crate::types::EntryKind;
    let art_uri = e.display.as_ref().and_then(|d| d.art_uri.clone());
    let track_cols = match (&e.kind, e.display.as_ref()) {
        (EntryKind::Track, Some(d)) => Some(crate::widgets::thumb_list::TrackColumns {
            artist: d.artist.clone().unwrap_or_default(),
            title: d.title.clone(),
            album: d.album.clone().unwrap_or_default(),
            duration: d.duration,
        }),
        _ => None,
    };
    ThumbRowSpec {
        label: e.label.clone(),
        art_uri,
        source_scheme: Some(scheme),
        track_cols,
        is_now_playing: now_playing,
        pinned,
        is_header: false,
        row_h_override: None,
    }
}

/// Per-source column scheme for a browse category. Drives the header labels
/// and the row layout. `rows` is consulted only for YouTube: when no row
/// carries album metadata (the usual case) the Album column is dropped and
/// Artist/Song widen; if some row does have an album, the standard 4-column
/// layout is used so nothing is hidden.
fn columns_for(cat: Category, rows: &[ThumbRowSpec]) -> ColumnLayout {
    match cat {
        Category::Podcasts => ColumnLayout::podcast(),
        Category::YouTube => {
            let any_album = rows.iter().any(|r| {
                r.track_cols
                    .as_ref()
                    .is_some_and(|c| !c.album.trim().is_empty())
            });
            if any_album {
                ColumnLayout::standard()
            } else {
                ColumnLayout::no_album()
            }
        }
        Category::Radio => ColumnLayout::radio(),
        // Standalone SomaFM tab and the merged Stations tab both use the
        // SomaFM scheme (Artist/Radio/Genre/Time); radio rows in the merged
        // tab simply fill the Radio column and leave the rest blank.
        Category::SomaFm | Category::Stations => ColumnLayout::somafm(),
        // Local, Spotify tracks, albums/artists/playlists (their descended
        // track lists), and anything else fall back to the standard layout.
        _ => ColumnLayout::standard(),
    }
}

/// `(uri, scheme)` of the currently-playing queue item, if any. Used to
/// flag the matching browse / queue row for now-playing highlight.
fn playing_key(app: &App) -> Option<(String, &'static str)> {
    app.queue
        .current()
        .map(|q| (q.uri.clone(), q.source_scheme))
}

/// Smallest frame the layout fits: tabs (3) + bottom bar (6) + a 3-row body
/// in height; a 40-col popup in width. Below this, popups would collapse.
const MIN_W: u16 = 40;
const MIN_H: u16 = 12;

pub fn render(app: &mut App, f: &mut Frame<'_>) {
    let area = f.area();
    if area.width < MIN_W || area.height < MIN_H {
        // Drop stale hit-test rects so clicks on the notice do nothing.
        app.tab_rects.clear();
        app.body_rect = None;
        app.progress_bar_rect = None;
        app.art_panel_rect = None;
        app.volume_rect = None;
        app.now_playing_text_rect = None;
        app.prev_rect = None;
        app.playpause_rect = None;
        app.next_rect = None;
        let msg = format!("terminal too small: need {MIN_W}x{MIN_H}");
        let row = Rect {
            y: area.y + area.height / 2,
            height: 1.min(area.height),
            ..area
        };
        f.render_widget(
            Paragraph::new(msg)
                .alignment(Alignment::Center)
                .wrap(Wrap { trim: true })
                .style(app.theme.fg()),
            Rect {
                y: row.y.saturating_sub(1).max(area.y),
                height: 3.min(area.height),
                ..row
            },
        );
        return;
    }
    // 6 rows: 4 text rows (title/artist/album/source) + progress + volume.
    // Shuffle/repeat icons share the volume row at left.
    let bottom_h: u16 = 6;

    // Sidebar mode: the now-playing block becomes a full-height right column
    // (status over art) and the list is a clean full-height rectangle. Only
    // when something is playing and the terminal is roomy enough; otherwise
    // fall through to the standard overlay layout below.
    let sidebar_w = if app.art_layout == ArtLayout::Sidebar {
        compute_sidebar_dims(app, area, bottom_h)
    } else {
        None
    };

    // `body_area` (for the toast) + `toast_art` (art inset, standard mode
    // only — nothing overlaps the body in sidebar mode) + `popup_area` (where
    // popups/modals center) fall out of whichever branch runs. In sidebar
    // mode popups are confined to the left list rectangle: the Kitty
    // placeholder protocol packs each image row into the row's first cell, so
    // a popup touching even one column of the art column blanks entire image
    // rows.
    let (body_area, toast_art, popup_area) = if let Some(col_w) = sidebar_w {
        // tabs (full width) / lower region
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(3), Constraint::Min(1)])
            .split(area);
        let tabs_area = rows[0];
        let lower = rows[1];
        record_tab_rects(app, tabs_area);
        render_tabs(app, f, tabs_area);

        // list | now-playing column
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(1), Constraint::Length(col_w)])
            .split(lower);
        let body_left = cols[0];
        let col = cols[1];

        // status (top) over art (fills the rest)
        let colrows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(bottom_h), Constraint::Min(1)])
            .split(col);
        let status_rect = colrows[0];
        let art_rect = colrows[1];

        // List never overlaps the art here, so no scrollbar clamp (art_top_y
        // = None) — it runs the full height of the left rectangle.
        render_body(app, f, body_left, None);
        app.volume_rect = None;
        render_bottom_bar(app, f, status_rect);
        app.art_panel_rect = None;
        render_sidebar_art(app, f, art_rect);
        (body_left, None, body_left)
    } else {
        // Standard 3-row stack: tabs / body / bottom bar.
        let layout = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(1),
                Constraint::Length(bottom_h),
            ])
            .split(area);
        let tabs_area = layout[0];
        let body_area = layout[1];
        let bottom_full = layout[2];

        // Compute art-panel size (or None when not playable / too tight).
        // Dropped when the bottom bar left beside it could not keep a
        // readable title column next to the fixed transport strip.
        let art_dims = compute_art_dims(app, area, bottom_h)
            .filter(|(w, _)| area.width.saturating_sub(*w) >= BAR_MIN_W);

        // Bottom bar shrinks horizontally so nothing renders beneath the album
        // cover; the art panel will overlay the bottom-right corner of the
        // terminal, protruding upward into the body area.
        let bottom_area = match art_dims {
            Some((art_w, _)) if bottom_full.width > art_w + 4 => Rect {
                x: bottom_full.x,
                y: bottom_full.y,
                width: bottom_full.width.saturating_sub(art_w),
                height: bottom_full.height,
            },
            _ => bottom_full,
        };

        record_tab_rects(app, tabs_area);
        render_tabs(app, f, tabs_area);

        // Where the art panel will land — passed to the body so the scrollbar
        // shrinks to end just above the panel's top border.
        let art_top_y: Option<u16> = art_dims.map(|(_, h)| area.bottom().saturating_sub(h));

        render_body(app, f, body_area, art_top_y);
        app.volume_rect = None;
        render_bottom_bar(app, f, bottom_area);
        app.art_panel_rect = None;
        if let Some((art_w, art_h)) = art_dims {
            render_art_panel(app, f, area, art_w, art_h, bottom_h);
        }
        (body_area, art_dims, area)
    };

    if app.status.is_some() || app.leader_key.is_some() || app.mpd_offline {
        render_status_toast(app, f, body_area, toast_art);
    }
    if app.help_visible {
        render_help(app, f, popup_area);
    }
    if app.messages_visible {
        render_messages(app, f, popup_area);
    }
    if app.device_modal_open {
        render_device_modal(app, f, popup_area);
    }
    if app.sort_modal_open {
        render_sort_modal(app, f, popup_area);
    }
    if app.command_input_focused {
        render_command_bar(app, f, popup_area);
    }
    if app.action_menu_open {
        render_action_menu(app, f, popup_area);
    }
    if app.playlist_picker.is_some() {
        render_playlist_picker(app, f, popup_area);
    }
    // Expanded-art overlay sits on top of everything. Rendered last so it
    // covers tab bar, body, bottom bar.
    if app.expanded_art_uri.is_some() {
        render_expanded_art(app, f, area);
    }
}

/// Render the list body (lyrics / queue / search / browse) into `body_area`.
/// `art_top_y` clamps the scrollbar to stop above an overlapping art panel
/// (standard mode); pass `None` when nothing overlaps the body (sidebar mode).
/// Shared by both layout branches in `render`.
fn render_body(app: &mut App, f: &mut Frame<'_>, body_area: Rect, art_top_y: Option<u16>) {
    app.body_rect = Some(body_area);
    if app.lyrics_visible {
        render_lyrics(app, f, body_area);
    } else {
        match app.active_category() {
            Category::Queue => render_queue(app, f, body_area, art_top_y),
            Category::Search => render_search(app, f, body_area),
            _ => render_browse(app, f, body_area, art_top_y),
        }
    }
}

/// Column width for the sidebar art layout, or `None` when it shouldn't run
/// (nothing playing, thumbs off, or the terminal too small to keep a usable
/// list beside a legible column). `art_width_pct` sets the column width as a
/// share of the full terminal width; the list keeps at least 30 columns.
fn compute_sidebar_dims(app: &App, area: Rect, bottom_h: u16) -> Option<u16> {
    use crate::term_probe::ThumbMode;
    app.now_playing_protocol.as_ref()?;
    if matches!(app.term.mode, ThumbMode::Off) {
        return None;
    }
    // Need room for tabs (3) + status (bottom_h) + a few rows of art, and a
    // wide enough terminal to split without crushing the list.
    if area.width < 60 || area.height < bottom_h + 12 {
        return None;
    }
    let w_pct = app.art_width_pct.clamp(15, 100) as u32;
    let col_w = ((w_pct * area.width as u32) / 100) as u16;
    // Keep the list usable (≥30 cols) and the column legible (≥20 cols).
    let max_col = area.width.saturating_sub(30);
    if max_col < 20 {
        return None;
    }
    Some(col_w.clamp(20, max_col))
}

/// Render the now-playing cover into the sidebar column's lower rect: a
/// bordered panel with the image centered and aspect-fit inside. Sets
/// `art_panel_rect` so a click still cycles the layout. Tinted by the
/// playing source to match the status block above it.
fn render_sidebar_art(app: &mut App, f: &mut Frame<'_>, rect: Rect) {
    if rect.height < 3 || rect.width < 6 {
        app.art_panel_rect = None;
        return;
    }
    f.render_widget(Clear, rect);
    app.art_panel_rect = Some(rect);

    // No border box, but the image is centered in the column (not anchored to
    // the top). Largest aspect-correct sub-rect of the full column (cells are
    // taller than wide, so account for both pixel axes), centered on both axes
    // — then Scale fills it crisply without distortion.
    let (cw, ch) = app.term.picker.font_size();
    let (cell_w, cell_h) = (cw as f64, ch as f64);
    let (iw, ih) = app.now_playing_aspect.unwrap_or((1, 1));
    let img_aspect = if ih > 0 { iw as f64 / ih as f64 } else { 1.0 };
    let rect_w_px = rect.width as f64 * cell_w;
    let rect_h_px = rect.height as f64 * cell_h;
    let (art_w_px, art_h_px) = if rect_w_px / rect_h_px > img_aspect {
        (rect_h_px * img_aspect, rect_h_px)
    } else {
        (rect_w_px, rect_w_px / img_aspect)
    };
    let art_w = ((art_w_px / cell_w).round() as u16).clamp(1, rect.width);
    let art_h = ((art_h_px / cell_h).round() as u16).clamp(1, rect.height);
    let img_rect = Rect {
        x: rect.x + (rect.width - art_w) / 2,
        y: rect.y + (rect.height - art_h) / 2,
        width: art_w,
        height: art_h,
    };
    if let Some(proto) = app.now_playing_protocol.as_mut() {
        let img = StatefulImage::default().resize(Resize::Scale(Some(FilterType::Lanczos3)));
        f.render_stateful_widget(img, img_rect, proto);
    }
}

fn render_action_menu(app: &App, f: &mut Frame<'_>, area: Rect) {
    let labels = app.action_menu_labels();
    if labels.is_empty() {
        return;
    }
    let w = 38u16.min(area.width.saturating_sub(4));
    let h = (labels.len() as u16 + 2).min(area.height.saturating_sub(4));
    let popup = centered(area, w, h);
    f.render_widget(Clear, popup);
    let block = Block::default()
        .title(Span::styled(
            " actions — j/k Enter Esc ",
            app.theme.accent(),
        ))
        .borders(Borders::ALL)
        .border_style(app.theme.block_border());
    let lines: Vec<Line<'_>> = labels
        .iter()
        .enumerate()
        .map(|(i, label)| {
            let cursor = if i == app.action_menu_sel { ">" } else { " " };
            let style = if i == app.action_menu_sel {
                app.theme.selection()
            } else {
                app.theme.fg()
            };
            Line::from(vec![
                Span::styled(format!("{cursor} "), app.theme.accent()),
                Span::styled((*label).to_string(), style),
            ])
        })
        .collect();
    f.render_widget(Paragraph::new(lines).block(block), popup);
}

/// Add-to-playlist picker modal. Renders a centered list of the user's
/// writable Spotify playlists. j/k to navigate, Enter to commit, Esc to
/// cancel. Track URI is held in `app.playlist_picker`.
fn render_playlist_picker(app: &App, f: &mut Frame<'_>, area: Rect) {
    let Some(p) = app.playlist_picker.as_ref() else {
        return;
    };
    if p.entries.is_empty() {
        let popup = Rect {
            x: area.x + area.width / 4,
            y: area.y + area.height / 3,
            width: area.width / 2,
            height: 5,
        }
        .intersection(area);
        f.render_widget(Clear, popup);
        let block = Block::default()
            .title(Span::styled(" add to playlist ", app.theme.accent()))
            .borders(Borders::ALL)
            .border_style(app.theme.block_border());
        f.render_widget(
            Paragraph::new("no writable playlists found").block(block),
            popup,
        );
        return;
    }
    let max_h = (p.entries.len() as u16 + 2).min(area.height.saturating_sub(4));
    let w = 60u16.min(area.width.saturating_sub(4));
    let h = max_h.max(5);
    let popup = centered(area, w, h);
    f.render_widget(Clear, popup);
    let block = Block::default()
        .title(Span::styled(
            " add to playlist — j/k Enter Esc ",
            app.theme.accent(),
        ))
        .borders(Borders::ALL)
        .border_style(app.theme.block_border());
    let visible_h = popup.height.saturating_sub(2) as usize;
    // Naive scroll: keep sel in view.
    let top = p.sel.saturating_sub(visible_h.saturating_sub(1));
    let lines: Vec<Line<'_>> = p
        .entries
        .iter()
        .enumerate()
        .skip(top)
        .take(visible_h)
        .map(|(i, e)| {
            let cursor = if i == p.sel { ">" } else { " " };
            let style = if i == p.sel {
                app.theme.selection()
            } else {
                app.theme.fg()
            };
            Line::from(vec![
                Span::styled(format!("{cursor} "), app.theme.accent()),
                Span::styled(e.label.clone(), style),
            ])
        })
        .collect();
    f.render_widget(Paragraph::new(lines).block(block), popup);
}

/// Expanded art overlay. Rect is sized to the image's natural aspect (no
/// arbitrary letterbox) capped at ~60% of the terminal area, and shifted
/// LEFT when the default centered position would overlap the now-playing
/// art panel in the bottom-right.
fn render_expanded_art(app: &mut App, f: &mut Frame<'_>, area: Rect) {
    let Some(uri) = app.expanded_art_uri.clone() else {
        return;
    };
    // Build a dedicated protocol for the overlay. Sharing the inline
    // thumb's protocol (keyed by uri in `app.protocols`) caused a
    // single-frame top-left zoom artifact in the thumb because the
    // resize state would flip from small-rect to large-rect mid-frame.
    let needs_build = match &app.expanded_art_protocol {
        Some((u, _)) => u != &uri,
        None => true,
    };
    if needs_build {
        if let Some(img) = app.art_cache.peek(&uri) {
            let proto = app.term.picker.new_resize_protocol((*img).clone());
            app.expanded_art_protocol = Some((uri.clone(), proto));
        }
    }

    // Draw nothing until the full-size image is decoded and cached. The fetch
    // is kicked in `expand_hovered_art`; until it lands, drawing would pop the
    // border up at the 60% budget rect and then snap to the image's true size
    // once it loads. The overlay sizes itself to the image, so it can only be
    // drawn once the image exists.
    if app.art_cache.peek(&uri).is_none() {
        return;
    }

    // Budget rect: 60% of terminal. Then ask ratatui-image's own resize
    // pipeline what cells the Fit-scaled image will actually paint. That
    // way the border wraps the painted image flush — no rounding-induced
    // whitespace on the right/bottom.
    let budget_w = ((area.width as f64 * 0.6).max(20.0).min(area.width as f64)) as u16;
    let budget_h = ((area.height as f64 * 0.6).max(8.0).min(area.height as f64)) as u16;

    let (inner_w_cells, inner_h_cells) = if let Some(img) = app.art_cache.peek(&uri) {
        let font_size = app.term.picker.font_size();
        let source = ratatui_image::protocol::ImageSource::new(
            (*img).clone(),
            font_size,
            image::Rgba([0, 0, 0, 0]),
        );
        let avail = Rect::new(0, 0, budget_w.saturating_sub(2), budget_h.saturating_sub(2));
        let rect = Resize::Fit(None).render_area(&source, font_size, avail);
        (rect.width.max(1), rect.height.max(1))
    } else {
        (
            budget_w.saturating_sub(2).max(1),
            budget_h.saturating_sub(2).max(1),
        )
    };
    let w = inner_w_cells.saturating_add(2);
    let h = inner_h_cells.saturating_add(2);

    // Center horizontally + vertically.
    let mut x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;

    // Shift left if the overlay would overlap the now-playing art panel.
    if let Some(np) = app.art_panel_rect {
        let overlay_right = x + w;
        if overlay_right > np.x && y + h > np.y && x < np.x + np.width && y < np.y + np.height {
            // Move overlay leftward so its right edge stops 2 cells before
            // the now-playing panel. Clamp to area.x.
            let target_right = np.x.saturating_sub(2);
            if target_right > area.x + w {
                x = target_right - w;
            } else {
                x = area.x;
            }
        }
    }

    let rect = Rect {
        x,
        y,
        width: w,
        height: h,
    }
    .intersection(area);
    f.render_widget(Clear, rect);
    let block = Block::default()
        .title(Span::styled(
            " art — any key/click to close ",
            app.theme.accent(),
        ))
        .borders(Borders::ALL)
        .border_style(app.theme.block_border());
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    if let Some((_, proto)) = app.expanded_art_protocol.as_mut() {
        let img = StatefulImage::default().resize(Resize::Fit(None));
        f.render_stateful_widget(img, inner, proto);
    } else {
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "loading full-size art…",
                app.theme.dim(),
            ))),
            inner,
        );
    }
}

/// Carve the tab-bar rect into per-tab cells so the mouse layer can hit-test.
/// Mirrors how `Tabs` widget lays out the title row inside the borders.
/// Honors `tab_alignment` so click targets land on the visible labels even
/// when the bar is centered or right-aligned.
fn record_tab_rects(app: &mut App, area: Rect) {
    let inner = Block::default().borders(Borders::ALL).inner(area);
    app.tab_rects.clear();
    if app.tabs.is_empty() {
        return;
    }
    // ratatui's Tabs widget uses " label " (label + 2 surrounding spaces) per
    // tab and "│" (1 cell) as separator. Total width matches that layout.
    let mode = app.active_source;
    let widths: Vec<u16> = app
        .tabs
        .iter()
        .map(|c| text_width(c.label_for(mode)) as u16 + 2)
        .collect();
    let total: u16 = widths.iter().copied().sum::<u16>() + (widths.len().saturating_sub(1)) as u16; // separators
    let mut x = match app.tab_alignment {
        TabAlignment::Left => inner.x.saturating_add(1),
        TabAlignment::Center => inner
            .x
            .saturating_add(inner.width.saturating_sub(total) / 2),
        TabAlignment::Right => inner
            .x
            .saturating_add(inner.width.saturating_sub(total))
            .saturating_sub(1),
    };
    for (i, w) in widths.iter().enumerate() {
        let rect = Rect {
            x,
            y: inner.y,
            width: *w,
            height: inner.height,
        };
        app.tab_rects.push((rect, i));
        x = x.saturating_add(*w).saturating_add(1);
    }
}

fn render_status_toast(app: &App, f: &mut Frame<'_>, body: Rect, art: Option<(u16, u16)>) {
    if body.height < 3 || body.width < 8 {
        return;
    }
    // Pending leader shows as `g-` ahead of any status text. With no live
    // toast, a lost MPD link keeps a persistent offline badge.
    let leader = app
        .leader_key
        .map(|c| format!("{}-", crate::help::chord_label(&c)));
    let status = app
        .status
        .as_deref()
        .filter(|s| !s.is_empty())
        .or(app.mpd_offline.then_some("MPD offline"));
    if leader.is_none() && status.is_none() {
        return;
    }
    // The notification now lives on the body box's BOTTOM border row, pinned
    // to the right edge and styled as plain letters (no reversed block) so it
    // mirrors the title on the opposite corner. When the now-playing cover is
    // up it overlays the bottom-right corner, so inset the toast to the left
    // of the art width — same shrink the bottom bar uses — to keep it clear
    // of the image.
    let art_w = art.map(|(w, _)| w).unwrap_or(0);
    let right = body.right().saturating_sub(art_w);
    let avail = right.saturating_sub(body.x);
    // Leave the list's bottom-left `Title (N)` border title visible: reserve
    // up to half the row (max 32 cols) on the left.
    let max_w = avail.saturating_sub(2 + (avail / 2).min(32)) as usize;
    let mut spans: Vec<Span<'_>> = vec![Span::raw(" ")];
    let mut used = 1usize;
    if let Some(l) = leader {
        used += l.chars().count() + 1;
        spans.push(Span::styled(l, app.theme.accent()));
        spans.push(Span::raw(" "));
    }
    if let Some(s) = status {
        let style = match app.status_severity {
            crate::status_log::Severity::Error => app.theme.error(),
            crate::status_log::Severity::Info => app.theme.fg(),
        };
        let text = truncate_with_ellipsis(s, max_w.saturating_sub(used + 1));
        used += text.chars().count() + 1;
        spans.push(Span::styled(text, style));
        spans.push(Span::raw(" "));
    }
    let label_w = (used as u16).min(max_w as u16);
    if label_w == 0 {
        return;
    }
    let row = Rect {
        x: right.saturating_sub(label_w + 2),
        y: body.bottom().saturating_sub(1),
        width: label_w,
        height: 1,
    };
    f.render_widget(Clear, row);
    f.render_widget(Paragraph::new(Line::from(spans)).style(app.theme.fg()), row);
}

/// `:messages` overlay: recent status messages, newest first, with age.
fn render_messages(app: &App, f: &mut Frame<'_>, area: Rect) {
    use crate::status_log::{Severity, fmt_age};
    let mut lines: Vec<Line<'_>> = app
        .status_log
        .iter()
        .rev()
        .map(|e| {
            let style = match e.severity {
                Severity::Error => app.theme.error(),
                Severity::Info => app.theme.fg(),
            };
            Line::from(vec![
                Span::styled(format!("{:>4}  ", fmt_age(e.at.elapsed())), app.theme.dim()),
                Span::styled(e.text.clone(), style),
            ])
        })
        .collect();
    if lines.is_empty() {
        lines.push(Line::from(Span::styled("no messages yet", app.theme.dim())));
    }
    render_scroll_overlay(app, f, area, " messages — j/k/g/G, Esc closes ", lines);
}

/// Vim-style command bar — single row at the very bottom of the screen,
/// drawn on top of the bottom bar's first row when active.
fn render_command_bar(app: &App, f: &mut Frame<'_>, area: Rect) {
    if area.height < 2 {
        return;
    }
    let row = Rect {
        x: area.x,
        y: area.y + area.height - 1,
        width: area.width,
        height: 1,
    };
    f.render_widget(Clear, row);
    let mut spans = vec![Span::styled(":", app.theme.accent())];
    spans.extend(app.command_buffer.spans(app.theme.fg()));
    let line = Line::from(spans);
    f.render_widget(Paragraph::new(line), row);
}

/// Put the terminal cursor on the `/` filter text, which lives in the list's
/// bottom border title. `prefix` is the title text before the filter buffer.
fn set_filter_cursor(app: &App, f: &mut Frame<'_>, area: Rect, prefix: &str) {
    let Some(edit) = app.filter_input.as_ref() else {
        return;
    };
    if area.width < 3 || area.height == 0 {
        return;
    }
    let typed: String = edit.as_str().chars().take(edit.cursor()).collect();
    let col = Span::raw(format!("{prefix}{typed}")).width() as u16;
    // Title starts one cell in, after the border corner.
    let x = (area.x + 1).saturating_add(col).min(area.right() - 2);
    f.set_cursor_position((x, area.bottom() - 1));
}

fn render_tabs(app: &App, f: &mut Frame<'_>, area: Rect) {
    let mode = app.active_source;
    let titles: Vec<Line<'_>> = app
        .tabs
        .iter()
        .map(|c| Line::from(Span::styled(c.label_for(mode), app.theme.fg())))
        .collect();
    let alignment = match app.tab_alignment {
        TabAlignment::Left => Alignment::Left,
        TabAlignment::Center => Alignment::Center,
        TabAlignment::Right => Alignment::Right,
    };
    // Mode badge in the top-left title slot. Colored to match the active
    // source's palette so the user always sees which mode the borders belong
    // to without scanning the screen.
    let badge = format!(" {} ", mode.label());
    let mut block = Block::default()
        .title(Line::from(Span::styled(badge.clone(), app.theme.accent())))
        .title_alignment(alignment);
    // Discoverability: dim "? help" in the corner the badge doesn't use,
    // only when both fit on the border row.
    if let Some(hint) = help_hint(app) {
        let need = (badge.chars().count() + hint.chars().count()) as u16 + 4;
        if area.width >= need {
            let line = Line::from(Span::styled(hint, app.theme.dim()));
            block = block.title(match app.tab_alignment {
                TabAlignment::Right => line.left_aligned(),
                _ => line.right_aligned(),
            });
        }
    }
    let block = block
        .borders(Borders::ALL)
        .border_style(app.theme.block_border());
    let _ = alignment;
    let inner = block.inner(area);
    f.render_widget(block, area);
    if app.tabs.is_empty() {
        return;
    }
    let widths: Vec<u16> = app
        .tabs
        .iter()
        .map(|c| text_width(c.label_for(mode)) as u16 + 2)
        .collect();
    let total: u16 = widths.iter().copied().sum::<u16>() + (widths.len().saturating_sub(1)) as u16;
    let pad = inner.width.saturating_sub(total);
    let (left_pad, right_pad) = match app.tab_alignment {
        TabAlignment::Left => (0u16, pad),
        TabAlignment::Center => (pad / 2, pad - pad / 2),
        TabAlignment::Right => (pad, 0),
    };
    let split = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(left_pad),
            Constraint::Length(total),
            Constraint::Length(right_pad),
        ])
        .split(inner);
    let center = split[1];
    let tabs = Tabs::new(titles)
        .select(app.active_tab_idx)
        .highlight_style(app.theme.selection());
    f.render_widget(tabs, center);
}

/// " <key> help " for the first key bound to toggle-help, if any.
fn help_hint(app: &App) -> Option<String> {
    let chord = app
        .keymap
        .bindings
        .iter()
        .filter(|(_, a)| **a == crate::keys::Action::ToggleHelp)
        .map(|(c, _)| crate::help::chord_label(c))
        .min()?;
    Some(format!(" {chord} help "))
}

/// Build the browse row list (owned) plus, when a filter is active, the
/// original-row index map. Extracted so `render_browse` can skip it on frames
/// where nothing but the scroll position changed (see `browse_rows_sig`).
fn build_browse_rows(
    view: Option<&LibraryView>,
    cat: Category,
    pk: &Option<(String, &'static str)>,
    pinned: &std::collections::HashSet<String>,
    q_lower: Option<&str>,
) -> (Vec<ThumbRowSpec>, Option<Vec<usize>>) {
    let now_playing_match = |scheme: &'static str, uri: &str| -> bool {
        match pk {
            Some((u, s)) => *s == scheme && u == uri,
            None => false,
        }
    };
    let rows: Vec<ThumbRowSpec> = match view {
        Some(LibraryView::Entries {
            scheme, entries, ..
        }) => entries
            .iter()
            .map(|e| {
                entry_to_row(
                    e,
                    scheme,
                    now_playing_match(scheme, &e.uri),
                    pinned.contains(&e.uri),
                )
            })
            .collect(),
        Some(LibraryView::Tracks { items, .. }) => items
            .iter()
            .map(|it| ThumbRowSpec {
                label: it.display.title.clone(),
                art_uri: it.display.art_uri.clone().or_else(|| Some(it.uri.clone())),
                source_scheme: Some("local"),
                track_cols: Some(crate::widgets::thumb_list::TrackColumns {
                    artist: it.display.artist.clone().unwrap_or_default(),
                    title: it.display.title.clone(),
                    album: it.display.album.clone().unwrap_or_default(),
                    duration: it.display.duration,
                }),
                is_now_playing: now_playing_match("local", &it.uri),
                pinned: pinned.contains(&it.uri),
                is_header: false,
                row_h_override: None,
            })
            .collect(),
        Some(LibraryView::Sections { sections, .. }) => {
            let mut out: Vec<ThumbRowSpec> = Vec::new();
            for sec in sections {
                out.push(ThumbRowSpec::plain(
                    format!("── {} ──", sec.display_name),
                    None,
                    Some(sec.scheme),
                ));
                for e in &sec.entries {
                    out.push(entry_to_row(
                        e,
                        sec.scheme,
                        now_playing_match(sec.scheme, &e.uri),
                        pinned.contains(&e.uri),
                    ));
                }
            }
            out
        }
        None => vec![ThumbRowSpec::plain(
            format!("loading {}…", cat.label()),
            None,
            None,
        )],
    };

    match q_lower {
        Some(q) => {
            let mut filtered = Vec::new();
            let mut indices = Vec::new();
            for (i, r) in rows.iter().enumerate() {
                if crate::widgets::thumb_list::row_matches(r, q) {
                    filtered.push(r.clone());
                    indices.push(i);
                }
            }
            (filtered, Some(indices))
        }
        None => (rows, None),
    }
}

/// Cheap O(1) signature of everything that determines browse row *content*:
/// category + view identity (epoch/depth) + a size-and-endpoints fingerprint of
/// the entries + the active filter + the now-playing target + pin count.
/// Scrolling changes none of these, so the signature is stable across a scroll
/// and the cached row list is reused instead of rebuilt every frame. Sampling
/// first/mid/last URIs catches same-length reorders (sort, pin-to-top) that a
/// bare length would miss.
fn browse_rows_sig(
    cat: Category,
    epoch: u64,
    depth: usize,
    view: Option<&LibraryView>,
    q_lower: Option<&str>,
    pk: &Option<(String, &'static str)>,
    pins_len: usize,
) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    0u8.hash(&mut h); // path discriminant: browse
    cat.hash(&mut h);
    epoch.hash(&mut h);
    depth.hash(&mut h);
    q_lower.hash(&mut h);
    match pk {
        Some((u, s)) => {
            1u8.hash(&mut h);
            u.hash(&mut h);
            s.hash(&mut h);
        }
        None => 0u8.hash(&mut h),
    }
    pins_len.hash(&mut h);
    match view {
        Some(LibraryView::Entries { entries, .. }) => {
            1u8.hash(&mut h);
            let n = entries.len();
            n.hash(&mut h);
            if n > 0 {
                entries[0].uri.hash(&mut h);
                entries[n / 2].uri.hash(&mut h);
                entries[n - 1].uri.hash(&mut h);
            }
        }
        Some(LibraryView::Tracks { items, .. }) => {
            2u8.hash(&mut h);
            let n = items.len();
            n.hash(&mut h);
            if n > 0 {
                items[0].uri.hash(&mut h);
                items[n / 2].uri.hash(&mut h);
                items[n - 1].uri.hash(&mut h);
            }
        }
        Some(LibraryView::Sections { sections, .. }) => {
            3u8.hash(&mut h);
            sections.len().hash(&mut h);
            let total: usize = sections.iter().map(|s| s.entries.len()).sum();
            total.hash(&mut h);
            if let Some(e) = sections.first().and_then(|s| s.entries.first()) {
                e.uri.hash(&mut h);
            }
            if let Some(e) = sections.last().and_then(|s| s.entries.last()) {
                e.uri.hash(&mut h);
            }
        }
        None => 4u8.hash(&mut h),
    }
    h.finish()
}

/// Signature for the queue view — see `browse_rows_sig`. Covers queue length,
/// the current-item marker (drives the `>` prefix and now-playing flag), the
/// filter, and pin count, plus endpoint URIs to catch same-length replacements.
fn queue_rows_sig(
    items: &[crate::queue::QueuedItem],
    cur: Option<usize>,
    filter_buf: Option<&str>,
    committed: Option<&str>,
    pins_len: usize,
) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    1u8.hash(&mut h); // path discriminant: queue
    let n = items.len();
    n.hash(&mut h);
    cur.hash(&mut h);
    filter_buf.hash(&mut h);
    committed.hash(&mut h);
    pins_len.hash(&mut h);
    if n > 0 {
        items[0].uri.hash(&mut h);
        items[n / 2].uri.hash(&mut h);
        items[n - 1].uri.hash(&mut h);
    }
    h.finish()
}

fn render_browse(app: &mut App, f: &mut Frame<'_>, area: Rect, art_top_y: Option<u16>) {
    let base_title = app.current_view_title();
    let cat = app.active_category();
    let pk = playing_key(app);

    // In-view filter (`/`): rows shown are the filtered subset; the original
    // -row indices are cached on App so activate/enqueue can remap the cursor
    // back to its position in the unfiltered list.
    let filter_buf = app.filter_input.as_ref().map(|e| e.as_str().to_string());
    let active_filter = app.current_filter().map(str::to_owned);
    let q_lower = filter_buf
        .clone()
        .or(active_filter.clone())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase());

    // Rebuild the row list only when the underlying data changes — navigation,
    // streaming append, sort/pin reorder, filter, now-playing, or pins — never
    // on a pure scroll. Otherwise the O(N) clone of every row's strings would
    // run every frame and spike the CPU on large lists.
    let sig = {
        let cs = app.category_states.get(&cat);
        let view = cs.and_then(|s| s.stack.last());
        let epoch = cs.map(|s| s.descend_epoch).unwrap_or(0);
        let depth = cs.map(|s| s.stack.len()).unwrap_or(0);
        browse_rows_sig(
            cat,
            epoch,
            depth,
            view,
            q_lower.as_deref(),
            &pk,
            app.pinned.len(),
        )
    };
    if app.row_cache_key != Some(sig) {
        let (rows, indices) = {
            let view = app.category_states.get(&cat).and_then(|s| s.stack.last());
            build_browse_rows(view, cat, &pk, &app.pinned, q_lower.as_deref())
        };
        app.set_filtered_browse_indices(indices);
        app.row_cache = rows;
        app.row_cache_key = Some(sig);
    }
    // Borrow the cached rows out for the render so the widget can take
    // `&mut app` for its other fields; restored right after.
    let rows = std::mem::take(&mut app.row_cache);

    let title = match (&filter_buf, &active_filter) {
        (Some(buf), _) => {
            set_filter_cursor(app, f, area, &format!("{base_title}  /"));
            format!("{base_title}  /{buf}")
        }
        (None, Some(committed)) if !committed.is_empty() => {
            format!("{base_title}  /{committed}")
        }
        _ => base_title,
    };
    // Animated `loading…` indicator while the streaming task is feeding
    // rows into this view, rendered as a right-aligned secondary title on
    // the block. tick_counter advances every 250ms so phase cycles ~750ms.
    // "loading" prefix keeps the indicator readable on a busy header; the
    // bare dot dance was easy to miss at the very edge.
    let right_title = if app
        .category_states
        .get(&cat)
        .map(|s| s.streaming)
        .unwrap_or(false)
    {
        let phase = (app.tick_counter as usize) % 3;
        let dots = match phase {
            0 => ".  ",
            1 => ".. ",
            _ => "...",
        };
        Some(format!("loading{dots}"))
    } else {
        None
    };

    let empty_msg = match app.category_states.get(&cat) {
        Some(s) if s.streaming => "loading…",
        Some(s) if s.loaded => "empty",
        _ => "not loaded — press r",
    };

    let (cursor_raw, mut top) = match app.category_states.get(&cat) {
        Some(s) => (s.cursor, s.top),
        None => (0, 0),
    };
    let cursor = cursor_raw.min(rows.len().saturating_sub(1));
    app.body_top_at_render = top;
    let mut visible_heights: Vec<u16> = Vec::new();
    let mut thumb_hits: Vec<(Rect, String)> = Vec::new();
    let ctx = ThumbListCtx {
        area,
        title,
        rows: &rows,
        cursor,
        top: &mut top,
        thumb_cells: app.thumb_cells,
        mode: app.term.mode,
        theme: &app.theme,
        art_top_y,
        visible_row_heights: &mut visible_heights,
        thumb_hits: &mut thumb_hits,
        count_override: None,
        right_title,
        empty_msg: Some(empty_msg.into()),
        show_column_headers: app.column_headers,
        columns: columns_for(cat, &rows),
        wrap_columns: app.wrap_columns,
    };
    render_thumb_list(
        f,
        ctx,
        &app.art_cache,
        &app.dispatcher,
        &app.term.picker,
        &mut app.protocols,
        &mut app.fetching,
        &app.app_event_tx,
    );
    app.body_row_heights = visible_heights;
    app.thumb_hits = thumb_hits;
    app.row_cache = rows;
    if let Some(s) = app.category_states.get_mut(&cat) {
        s.top = top;
    }
    if let Some(b) = app.body_rect.as_mut() {
        b.x = b.x.saturating_add(1);
        b.y = b.y.saturating_add(1);
        b.width = b.width.saturating_sub(2);
        b.height = b.height.saturating_sub(2);
    }
}

fn render_queue(app: &mut App, f: &mut Frame<'_>, area: Rect, art_top_y: Option<u16>) {
    let cur = app.queue.current_index();
    let filter_buf = app.filter_input.as_ref().map(|e| e.as_str().to_string());
    let committed_filter = app
        .current_filter()
        .filter(|_| filter_buf.is_none())
        .map(|s| s.to_string());

    // Rebuild only when the queue, its current item, the filter, or pins
    // change — not on scroll. See render_browse for the rationale.
    let sig = queue_rows_sig(
        app.queue.items(),
        cur,
        filter_buf.as_deref(),
        committed_filter.as_deref(),
        app.pinned.len(),
    );
    if app.row_cache_key != Some(sig) {
        let filter_indices = app.filtered_queue_indices();
        let all_rows: Vec<ThumbRowSpec> = app
            .queue
            .items()
            .iter()
            .enumerate()
            .map(|(i, q)| {
                // Now-playing gets the widget's "▶" marker gutter.
                let title = q.display.title.clone();
                ThumbRowSpec {
                    label: title.clone(),
                    art_uri: q.display.art_uri.clone().or_else(|| Some(q.uri.clone())),
                    source_scheme: Some(q.source_scheme),
                    track_cols: Some(crate::widgets::thumb_list::TrackColumns {
                        artist: q.display.artist.clone().unwrap_or_default(),
                        title,
                        album: q.display.album.clone().unwrap_or_default(),
                        duration: q.display.duration,
                    }),
                    is_now_playing: Some(i) == cur,
                    pinned: app.pinned.contains(&q.uri),
                    is_header: false,
                    row_h_override: None,
                }
            })
            .collect();
        let rows: Vec<ThumbRowSpec> = match &filter_indices {
            Some(idx) => idx
                .iter()
                .filter_map(|i| all_rows.get(*i).cloned())
                .collect(),
            None => all_rows,
        };
        app.row_cache = rows;
        app.row_cache_key = Some(sig);
    }
    let rows = std::mem::take(&mut app.row_cache);
    let title = match (&filter_buf, &committed_filter) {
        (Some(buf), _) => {
            set_filter_cursor(app, f, area, "Queue  /");
            format!("Queue  /{buf}")
        }
        (None, Some(committed)) => format!("Queue  /{committed}"),
        _ => "Queue".to_string(),
    };
    app.body_top_at_render = app.queue_top;
    let mut visible_heights: Vec<u16> = Vec::new();
    let mut thumb_hits: Vec<(Rect, String)> = Vec::new();
    let ctx = ThumbListCtx {
        area,
        title,
        rows: &rows,
        cursor: app.queue_cursor,
        top: &mut app.queue_top,
        thumb_cells: app.thumb_cells,
        mode: app.term.mode,
        theme: &app.theme,
        art_top_y,
        visible_row_heights: &mut visible_heights,
        thumb_hits: &mut thumb_hits,
        count_override: None,
        right_title: None,
        empty_msg: Some("queue empty — Enter plays, a adds".into()),
        show_column_headers: app.column_headers,
        // Queue is cross-source; keep the standard Artist/Song/Album/Time.
        columns: ColumnLayout::standard(),
        wrap_columns: app.wrap_columns,
    };
    render_thumb_list(
        f,
        ctx,
        &app.art_cache,
        &app.dispatcher,
        &app.term.picker,
        &mut app.protocols,
        &mut app.fetching,
        &app.app_event_tx,
    );
    app.body_row_heights = visible_heights;
    app.thumb_hits = thumb_hits;
    app.row_cache = rows;
    if let Some(b) = app.body_rect.as_mut() {
        b.x = b.x.saturating_add(1);
        b.y = b.y.saturating_add(1);
        b.width = b.width.saturating_sub(2);
        b.height = b.height.saturating_sub(2);
    }
}

fn render_search(app: &mut App, f: &mut Frame<'_>, area: Rect) {
    // Top: input box. Bottom: flattened result list (group headers + items)
    // rendered through the same thumb_list widget as browse / queue so the
    // search view shows inline thumbnails for every result row.
    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(1)])
        .split(area);

    let input_block = Block::default()
        .title(Span::styled(
            if app.search_input_focused {
                " search (Enter=run, Esc=cancel) "
            } else {
                " search (s to focus) "
            },
            app.theme.accent(),
        ))
        .borders(Borders::ALL)
        .border_style(app.theme.block_border());
    let input_line = if app.search_input_focused {
        Line::from(app.search_query.spans(app.theme.fg()))
    } else {
        Line::from(app.search_query.as_str().to_string())
    };
    let input = Paragraph::new(input_line)
        .style(app.theme.fg())
        .block(input_block);
    f.render_widget(input, split[0]);

    let body_area = split[1];

    if app.search_results.is_empty() || app.search_in_flight {
        let body_block = Block::default()
            .title(Span::styled(" results ", app.theme.accent()))
            .borders(Borders::ALL)
            .border_style(app.theme.block_border());
        let inner = body_block.inner(body_area);
        f.render_widget(body_block, body_area);
        let lines: Vec<Line<'_>> = if app.search_in_flight {
            vec![Line::from(Span::styled("searching…", app.theme.dim()))]
        } else if !app.search_errors.is_empty() {
            app.search_errors
                .iter()
                .map(|e| {
                    Line::from(Span::styled(
                        format!("search failed — {e}"),
                        app.theme.error(),
                    ))
                })
                .collect()
        } else if app.search_query.is_empty() {
            vec![Line::from(Span::styled(
                "press s to start a search",
                app.theme.dim(),
            ))]
        } else {
            vec![Line::from(Span::styled("no results", app.theme.dim()))]
        };
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
        return;
    }

    // Build a flat row list. Search is mode-driven (one group per active
    // source), and the tab bar / source theme already communicate context,
    // so no group header lines are rendered — every row is a result.
    let mut rows: Vec<ThumbRowSpec> = Vec::new();
    for group in &app.search_results {
        for item in &group.items {
            let label = match (&item.display.artist, &item.display.album) {
                (Some(a), Some(al)) => format!("{a} — {al} — {}", item.display.title),
                (Some(a), None) => format!("{a} — {}", item.display.title),
                _ => item.display.title.clone(),
            };
            rows.push(ThumbRowSpec {
                label,
                art_uri: item
                    .display
                    .art_uri
                    .clone()
                    .or_else(|| Some(item.uri.clone())),
                source_scheme: Some(group.scheme),
                track_cols: None,
                is_now_playing: false,
                pinned: false,
                is_header: false,
                row_h_override: None,
            });
        }
    }
    let data_count = rows.len();

    let mut visible_heights: Vec<u16> = Vec::new();
    let mut thumb_hits: Vec<(Rect, String)> = Vec::new();
    let ctx = ThumbListCtx {
        area: body_area,
        title: "results".into(),
        rows: &rows,
        cursor: app.search_cursor,
        top: &mut app.search_top,
        thumb_cells: app.thumb_cells,
        mode: app.term.mode,
        theme: &app.theme,
        art_top_y: None,
        visible_row_heights: &mut visible_heights,
        thumb_hits: &mut thumb_hits,
        count_override: Some(data_count),
        right_title: None,
        empty_msg: None,
        show_column_headers: app.column_headers,
        // Search rows are plain-label (no track_cols), so the header never
        // draws; the layout is unused but must be provided.
        columns: ColumnLayout::standard(),
        wrap_columns: app.wrap_columns,
    };
    render_thumb_list(
        f,
        ctx,
        &app.art_cache,
        &app.dispatcher,
        &app.term.picker,
        &mut app.protocols,
        &mut app.fetching,
        &app.app_event_tx,
    );
    app.body_row_heights = visible_heights;
    app.thumb_hits = thumb_hits;
}

fn render_bottom_bar(app: &mut App, f: &mut Frame<'_>, area: Rect) {
    // Tint the WHOLE now-playing block — border, accent, volume, shuffle,
    // repeat, progress bar — by the *playing* track's source, not the active
    // browse mode. So while you browse YouTube with Spotify playing, the
    // entire bottom row stays green. Cloned to an owned Theme so it doesn't
    // borrow `app` across the rect mutations below.
    let pt = app.playing_theme().into_owned();
    let playing_border = pt.block_border();
    let playing_accent = pt.accent();

    // No title — state moved next to volume. Title slot otherwise left a
    // single-cell gap in the top border where the play/pause glyph used
    // to live.
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(playing_border);
    let inner = block.inner(area);
    f.render_widget(block, area);

    if inner.height < 4 {
        // Tiny terminal — fall back to single line of progress so the bar
        // still tells the user "what + how far". Skip the right-column meta.
        app.progress_bar_rect = render_progress_row(app, f, inner, &pt);
        app.volume_rect = None;
        return;
    }

    // Layout: 4 stacked rows. The first three are info (left text + right
    // meta), the last is the full-width progress bar. Each info row pairs a
    // text field on the left with a small status field on the right so the
    // progress bar can claim the full width below.
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // title  | volume
            Constraint::Length(1), // artist | shuf · rep
            Constraint::Length(1), // album  | SPT · OGG · 320
            Constraint::Min(1),    // progress
        ])
        .split(inner);

    let (title, artist, album) = match app.queue.current() {
        Some(q) => {
            // Prefer live stream title (ICY StreamTitle for SomaFM / radio).
            // When it differs from the queue title (station name), the queue
            // title slides into the album slot so both are visible.
            let live = app
                .playback
                .as_ref()
                .and_then(|p| p.stream_title.as_ref())
                .filter(|t| !t.is_empty())
                .filter(|t| t.as_str() != q.display.title);
            let (title, album_override) = match live {
                Some(live) => (live.clone(), Some(q.display.title.clone())),
                None => (q.display.title.clone(), None),
            };
            (
                title,
                q.display.artist.clone().unwrap_or_default(),
                album_override
                    .or_else(|| q.display.album.clone())
                    .unwrap_or_default(),
            )
        }
        None => ("(idle)".into(), String::new(), String::new()),
    };

    // Row 0: title (accent) | `<<  [playing]  >>  VOL`.
    // `<<` and `>>` glyphs are click targets for prev/next; the state
    // label is the click target for play/pause. Liked badge moved to
    // row 1 so this row is purely transport + volume.
    let (state_label, state_style) = match app.playback.as_ref().map(|p| p.state) {
        Some(PlayState::Playing) => ("[playing]", playing_accent),
        Some(PlayState::Paused) => ("[paused] ", app.theme.dim()),
        _ => ("[stopped]", app.theme.dim()),
    };
    let vol_str = format!("VOL {:>3}%", app.master_volume);
    let dim = app.theme.dim();
    let row0_right = Line::from(vec![
        Span::styled("<<", playing_accent),
        Span::raw("  "),
        Span::styled(state_label, state_style),
        Span::raw("  "),
        Span::styled(">>", playing_accent),
        Span::raw("  "),
        Span::styled(vol_str, pt.volume()),
    ]);
    render_text_with_right(f, rows[0], &title, playing_accent, row0_right);

    // Transport widget rects. The right cell sample is the full row-0
    // right string; widget offsets within it map to the glyph spans.
    const ROW0_RIGHT_SAMPLE: &str = "<<  [playing]  >>  VOL 100%";
    let row0_right_rect = right_cell_rect(rows[0], ROW0_RIGHT_SAMPLE);
    if row0_right_rect.width >= ROW0_RIGHT_SAMPLE.len() as u16 {
        let base_x = row0_right_rect.x;
        let y = row0_right_rect.y;
        app.prev_rect = Some(Rect {
            x: base_x,
            y,
            width: 2,
            height: 1,
        });
        app.playpause_rect = Some(Rect {
            x: base_x + 4,
            y,
            width: 9,
            height: 1,
        });
        app.next_rect = Some(Rect {
            x: base_x + 15,
            y,
            width: 2,
            height: 1,
        });
    } else {
        app.prev_rect = None;
        app.playpause_rect = None;
        app.next_rect = None;
    }
    // Volume rect spans the full right cell so scroll-wheel anywhere
    // on the strip nudges volume (existing behavior). Left-clicks on
    // the transport rects above are matched before this rect in the
    // mouse handler.
    app.volume_rect = Some(row0_right_rect);

    // Row 1: artist (fg) | [liked] · shuf · rep. The liked badge sits
    // left of shuf/rep on the right edge.
    let liked_badge = match app.current_liked {
        Some(true) => Some(Span::styled("♥", playing_accent)),
        Some(false) => Some(Span::styled("♡", dim)),
        None => None,
    };
    let mut row1_spans: Vec<Span<'static>> = Vec::new();
    if let Some(badge) = liked_badge {
        row1_spans.push(badge);
        row1_spans.push(Span::raw("  "));
    }
    row1_spans.extend(shuf_rep_spans(app, &pt));
    render_text_with_right(f, rows[1], &artist, app.theme.fg(), Line::from(row1_spans));

    // Row 2: album (dim) | SPT · OGG · 320 kbps. Source abbreviated so the
    // line stays short on narrow terminals; codec + kbps come from
    // PlaybackStatus when the source plumbs them through.
    let source_meta = source_meta_line(app);
    render_text_with_right(f, rows[2], &album, app.theme.dim(), source_meta);

    // Row 3: progress bar — full width.
    app.progress_bar_rect = render_progress_row(app, f, rows[3], &pt);

    // Bounding rect for the three text rows (title / artist / album).
    // Mouse handler maps left/middle/right clicks here to prev / play-pause
    // / next so the now-playing text doubles as a transport surface. The
    // right-cell volume strip on row 0 is matched first in the click
    // handler, so volume clicks still win there.
    app.now_playing_text_rect = Some(Rect {
        x: rows[0].x,
        y: rows[0].y,
        width: rows[0].width,
        height: rows[0].height + rows[1].height + rows[2].height,
    });
}

/// Render the progress bar (and elapsed/total labels) in a single row,
/// returning the inner clickable rect of the bar (None if the row is too
/// narrow). Reused by both the 4-row and degraded layouts.
fn render_progress_row(app: &App, f: &mut Frame<'_>, area: Rect, theme: &Theme) -> Option<Rect> {
    let (elapsed, duration) = app
        .playback
        .as_ref()
        .map(|p| (p.elapsed, p.duration))
        .unwrap_or((Duration::ZERO, None));
    let bar = build_progress_bar(elapsed, duration, area.width as usize, theme);
    f.render_widget(Paragraph::new(bar), area);
    duration.and_then(|d| {
        let elapsed_w = fmt_mmss(elapsed).chars().count() as u16;
        let total_w = fmt_mmss(d).chars().count() as u16;
        let r = progress_bar_inner_rect(area, elapsed_w, total_w);
        (r.width > 0).then_some(r)
    })
}

/// Build the shuffle + repeat span pair. Active states use the accent
/// theme; inactive use dim. Identical to the prior bottom-meter rendering
/// so the styling stays consistent after the layout shift.
fn shuf_rep_spans(app: &App, theme: &Theme) -> Vec<Span<'static>> {
    let shuf_style = if app.shuffle {
        theme.accent()
    } else {
        theme.dim()
    };
    let rep_label = match app.repeat {
        crate::queue::RepeatMode::Off | crate::queue::RepeatMode::All => "REP",
        crate::queue::RepeatMode::Track => "REP\u{00b7}1",
    };
    let rep_style = if matches!(app.repeat, crate::queue::RepeatMode::Off) {
        theme.dim()
    } else {
        theme.accent()
    };
    vec![
        Span::styled("SHUF", shuf_style),
        Span::raw("  "),
        Span::styled(rep_label, rep_style),
    ]
}

/// Build the source-metadata line: `SPT · OGG · 320 kbps`. Codec + bitrate
/// segments are dropped when the active source doesn't supply them.
fn source_meta_line(app: &App) -> Line<'static> {
    let scheme = app.queue.current().map(|q| q.source_scheme).unwrap_or("");
    let mut parts: Vec<String> = Vec::new();
    // Queue position (`3/42`), cmus/ncspot style.
    if let Some(i) = app.queue.current_index() {
        parts.push(format!("{}/{}", i + 1, app.queue.items().len()));
    }
    parts.push(short_scheme(scheme).to_string());
    if let Some(p) = app.playback.as_ref() {
        if let Some(c) = p.codec.as_deref() {
            if !c.is_empty() {
                parts.push(c.to_string());
            }
        }
        if let Some(b) = p.bitrate_kbps {
            if b > 0 {
                parts.push(format!("{b} kbps"));
            }
        }
    }
    Line::from(Span::styled(parts.join(" \u{00b7} "), app.theme.header()))
}

/// Three-letter abbreviations for the bottom-bar source indicator. Tab
/// labels and breadcrumbs continue to use full names from `display_name()`;
/// this is purely a footer-bar shortener so the right column fits when the
/// terminal is narrow.
fn short_scheme(s: &str) -> &'static str {
    match s {
        "spotify" => "SPT",
        "local" => "LOC",
        "somafm" => "SFM",
        "radio" => "RAD",
        "youtube" => "YT",
        "" => "",
        _ => "???",
    }
}

/// Render `left` text on the left and `right` aligned to the right edge of
/// `area`. Truncates the left text with `…` if it would overlap the right
/// column. The right side is a pre-styled `Line` so callers can mix glyph
/// styles (e.g. accent SHUF + dim REP).
fn render_text_with_right(
    f: &mut Frame<'_>,
    area: Rect,
    left: &str,
    left_style: ratatui::style::Style,
    right: Line<'static>,
) {
    if area.width == 0 {
        return;
    }
    let right_w = right
        .spans
        .iter()
        .map(|s| text_width(&s.content))
        .sum::<usize>() as u16;
    // Reserve at least 1 cell of padding between the columns when the left
    // string would otherwise butt up against the right segment.
    let pad: u16 = if right_w > 0 { 1 } else { 0 };
    let left_w = area.width.saturating_sub(right_w + pad);
    let left_rect = Rect {
        x: area.x,
        y: area.y,
        width: left_w,
        height: 1,
    };
    let right_rect = Rect {
        x: area.x + left_w + pad,
        y: area.y,
        width: right_w,
        height: 1,
    };
    let truncated = truncate_with_ellipsis(left, left_w as usize);
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(truncated, left_style))),
        left_rect,
    );
    if right_w > 0 {
        f.render_widget(
            Paragraph::new(right).alignment(Alignment::Right),
            right_rect,
        );
    }
}

fn right_cell_rect(area: Rect, sample: &str) -> Rect {
    let w = text_width(sample) as u16;
    let w = w.min(area.width);
    Rect {
        x: area.x + area.width.saturating_sub(w),
        y: area.y,
        width: w,
        height: 1,
    }
}

fn truncate_with_ellipsis(s: &str, width: usize) -> String {
    crate::widgets::text::truncate_to_width(s, width)
}

/// Compute the inner clickable rect of the progress bar (excluding the
/// elapsed/total time labels). Returned width can be 0 when there's no room.
fn progress_bar_inner_rect(area: Rect, elapsed_w: u16, total_w: u16) -> Rect {
    let label_w = elapsed_w.saturating_add(total_w).saturating_add(2);
    let bar_w = area.width.saturating_sub(label_w);
    Rect {
        x: area.x.saturating_add(elapsed_w).saturating_add(1),
        y: area.y,
        width: bar_w,
        height: 1,
    }
}

/// Compute (art_w, art_h) for the bottom-right art panel, or `None` when art
/// is unavailable or the terminal is too small. Width is derived from height
/// using the live cell pixel ratio so the inner pixel area is square — a
/// square album cover lines up exactly without margin or crop under
/// `Resize::Fit`.
/// Narrowest bottom bar that keeps a ≥20-cell title column: 2 border cells,
/// the 27-cell row-0 transport strip, 1 cell of padding, 20 for the title.
const BAR_MIN_W: u16 = 2 + 27 + 1 + 20;

fn compute_art_dims(app: &App, area: Rect, bottom_h: u16) -> Option<(u16, u16)> {
    use crate::term_probe::ThumbMode;
    app.now_playing_protocol.as_ref()?;
    // T-toggle to Off: art panel disappears, body reclaims the space.
    if matches!(app.term.mode, ThumbMode::Off) {
        return None;
    }
    if area.height < bottom_h + 10 || area.width < 70 {
        return None;
    }

    // Collapsed mode (user left-clicked the art): keep art visible but
    // shrunk to bottom-bar height so it no longer protrudes into the list
    // body. Width derived from bottom_h × image aspect so the cover stays
    // proportional.
    if app.art_layout == ArtLayout::Collapsed {
        let (cw, ch) = app.term.picker.font_size();
        let cell_w_px = cw as f64;
        let cell_h_px = ch as f64;
        let (img_w_px, img_h_px) = app
            .now_playing_aspect
            .map(|(w, h)| (w as f64, h as f64))
            .unwrap_or((1.0, 1.0));
        let img_aspect = if img_h_px > 0.0 {
            img_w_px / img_h_px
        } else {
            1.0
        };
        let inner_h_cells = bottom_h.saturating_sub(1).max(1);
        let inner_h_px = inner_h_cells as f64 * cell_h_px;
        let inner_w_px = inner_h_px * img_aspect;
        let inner_w_cells = (inner_w_px / cell_w_px).round().max(1.0) as u16;
        let art_w = inner_w_cells
            .saturating_add(1)
            .min(area.width.saturating_sub(24))
            .max(6);
        return Some((art_w, bottom_h));
    }

    // Cell pixel dimensions — terminal cells are taller than wide, so we
    // need both axes to keep the image's pixel aspect undistorted when
    // mapped onto the cell grid.
    let (cw, ch) = app.term.picker.font_size();
    let cell_w_px = cw as f64;
    let cell_h_px = ch as f64;

    // Source image aspect (in pixels). Defaults to 1:1 (square) when the
    // image hasn't been decoded yet — matches the previous behavior so
    // album covers (which dominate) keep their square panel.
    let (img_w_px, img_h_px) = app
        .now_playing_aspect
        .map(|(w, h)| (w as f64, h as f64))
        .unwrap_or((1.0, 1.0));
    let img_aspect = if img_h_px > 0.0 {
        img_w_px / img_h_px
    } else {
        1.0
    };

    // Two-axis size knobs from `[ui]`. Each is a percentage of the
    // available space along that axis. Vertical 100% = panel top edge
    // flush against the tab bar's bottom border. Horizontal 100% =
    // panel runs from the 24-cell left-text margin to the right edge.
    // Defaults (70 / 40) preserve the prior look on a typical terminal.
    let h_pct = app.art_height_pct.clamp(20, 100) as u32;
    let w_pct = app.art_width_pct.clamp(15, 100) as u32;

    // The layout in `render` puts a 3-row tab bar above the body, so the
    // panel can grow upward at most `area.height - 3` rows total
    // (including its own top border and the bottom-bar protrusion).
    let available_h = area.height.saturating_sub(3) as u32;
    let available_w = area.width.saturating_sub(24) as u32;

    let max_h = ((h_pct * available_h) / 100) as u16;
    let budget_w: u16 = ((w_pct * available_w) / 100).max(22) as u16;
    let min_h: u16 = 10;

    // Round height to whole cells from the budget width, then back-derive
    // width from THAT height so the inner rect's pixel aspect exactly
    // matches the image. Without the back-derive, the inner rect is wider
    // (or shorter) than aspect demands, so `Resize::Fit` letterboxes and
    // leaves a gap on one edge of the panel.
    let initial_inner_w_px = (budget_w.saturating_sub(1)) as f64 * cell_w_px;
    let initial_inner_h_px = initial_inner_w_px / img_aspect;
    let mut inner_h_cells = (initial_inner_h_px / cell_h_px).round().max(1.0) as u16;

    // Clamp inner height to the panel-height window first.
    let max_inner_h = max_h.saturating_sub(1);
    let min_inner_h = min_h.saturating_sub(1);
    if inner_h_cells > max_inner_h {
        inner_h_cells = max_inner_h;
    } else if inner_h_cells < min_inner_h {
        inner_h_cells = min_inner_h;
    }

    // Back-derive width from rounded height so the inner rect's pixel
    // aspect matches the image; `Resize::Scale` then fills it without
    // distortion.
    let actual_inner_h_px = inner_h_cells as f64 * cell_h_px;
    let actual_inner_w_px = actual_inner_h_px * img_aspect;
    let mut inner_w_cells = (actual_inner_w_px / cell_w_px).round().max(1.0) as u16;

    // If the two knobs disagree (e.g. tall + narrow), the back-derived
    // width may exceed the width budget. Pin width to the budget and
    // recompute height to preserve aspect — round-tripping with .round()
    // here would let width creep back over budget.
    if inner_w_cells.saturating_add(1) > budget_w {
        inner_w_cells = budget_w.saturating_sub(1).max(1);
        let new_inner_w_px = inner_w_cells as f64 * cell_w_px;
        let new_inner_h_px = new_inner_w_px / img_aspect;
        inner_h_cells = (new_inner_h_px / cell_h_px).round().max(1.0) as u16;
    }

    let art_w = inner_w_cells
        .saturating_add(1)
        .min(budget_w)
        .min(area.width.saturating_sub(24))
        .max(16);
    let art_h = inner_h_cells.saturating_add(1);

    if art_w < 16 || art_h < 8 {
        return None;
    }
    Some((art_w, art_h))
}

/// Overlay the art panel anchored to the bottom-right of the terminal. The
/// panel protrudes upward from the bottom bar into the body area: top-left
/// corner is `┌`, top edge `─`, left edge `│`. Where the panel's left edge
/// crosses the bottom-bar's top and bottom border rows, stitch in `┤`
/// connectors so the lines meet cleanly.
fn render_art_panel(
    app: &mut App,
    f: &mut Frame<'_>,
    term: Rect,
    art_w: u16,
    art_h: u16,
    bottom_h: u16,
) {
    let art_rect = Rect {
        x: term.right().saturating_sub(art_w),
        y: term.bottom().saturating_sub(art_h),
        width: art_w,
        height: art_h,
    };
    app.art_panel_rect = Some(art_rect);

    // Tint by the playing source, not the active browse mode — matches the
    // bottom-bar tint so the entire now-playing block reads as one unit.
    let playing_border = app.playing_theme().block_border();

    f.render_widget(Clear, art_rect);

    // Collapsed mode: art sits flush inside the bottom-bar height, no
    // borders. The stray "extra line to the left and above" the user saw
    // was the LEFT + TOP border drawing over the bottom-bar's own border.
    // Render the image into the full art_rect, then return — skip all
    // stitching too.
    if app.art_layout == ArtLayout::Collapsed {
        if let Some(proto) = app.now_playing_protocol.as_mut() {
            let img = StatefulImage::default().resize(Resize::Scale(Some(FilterType::Lanczos3)));
            f.render_stateful_widget(img, art_rect, proto);
        }
        return;
    }

    // LEFT + TOP borders. Image inner pre-shrunk so it doesn't overlap the
    // bottom-bar's right vertical: art_rect's left column carries the LEFT
    // border, which sits adjacent to (not on top of) the bottom-bar's
    // rightmost interior column. Body area's bottom border meets the art's
    // TOP border via stitching corners below.
    let block = Block::default()
        .borders(Borders::LEFT | Borders::TOP)
        .border_style(playing_border);
    let inner = block.inner(art_rect);
    f.render_widget(block, art_rect);

    if let Some(proto) = app.now_playing_protocol.as_mut() {
        // Scale (not Fit): Fit caps at the image's native size, so a 640px
        // Spotify cover never grew beyond 640px even when the inner rect
        // was ~966px on Retina — leaving large whitespace right and below.
        // Scale fills the inner rect; compute_art_dims sets the inner
        // pixel aspect to match the image, so the fill is undistorted.
        // Lanczos3 filter: Nearest is fast but visibly chunky when scaling
        // a 640px cover up ~50%; Lanczos3 is the standard sharp-but-clean
        // choice and the per-frame cost is negligible for one image.
        let img = StatefulImage::default().resize(Resize::Scale(Some(FilterType::Lanczos3)));
        f.render_stateful_widget(img, inner, proto);
    }

    // Stitching: ratatui's `Block` draws ` ` (space) at the top-left corner
    // when only LEFT+TOP borders are set, so we paint the corner glyph
    // ourselves. Then connect the LEFT border to the bottom-bar's top + bot
    // horizontals (┤) and the TOP border to the body area's bottom and to
    // the bottom-bar's right vertical (┴ / ┐).
    let buf = f.buffer_mut();
    let bb_top = term.bottom().saturating_sub(bottom_h);

    // Top-left corner of the art panel — the body area's right border (if
    // any) and the art's LEFT border meet here; the art's TOP border runs
    // rightward from this cell. Use ┌ since there's no border above-left.
    if let Some(c) = buf.cell_mut((art_rect.x, art_rect.y)) {
        c.set_symbol("┌");
        c.set_style(playing_border);
    }

    // Top-right corner: art's TOP border ends here, and the body block's
    // right vertical "│" continues above. Glyph: LEFT + UP = ┘.
    let right = art_rect.x.saturating_add(art_w).saturating_sub(1);
    if right < term.right() {
        if let Some(c) = buf.cell_mut((right, art_rect.y)) {
            c.set_symbol("┘");
            c.set_style(playing_border);
        }
    }

    // Body's bottom border (row bb_top - 1) draws "─" left of art_rect.x;
    // art's LEFT "│" passes through that cell, so stitch ┤ to merge them.
    // No analogous horizontal exists at the bottom-bar's top/bottom rows
    // at this column (bottom_bar was shrunk to stop short of art panel),
    // so don't add notches there — they'd imply phantom horizontals.
    if art_rect.y < bb_top {
        let body_bottom = bb_top.saturating_sub(1);
        if art_rect.y <= body_bottom {
            if let Some(c) = buf.cell_mut((art_rect.x, body_bottom)) {
                c.set_symbol("┤");
                c.set_style(playing_border);
            }
        }
    }
}

/// `0:42 ━━━━●─────────── 4:17` style bar. For radio (no duration) renders an
/// indeterminate scrolling pattern with elapsed-only timestamp.
fn build_progress_bar(
    elapsed: Duration,
    duration: Option<Duration>,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    let elapsed_str = fmt_mmss(elapsed);
    match duration {
        Some(d) if d.as_secs() > 0 => {
            let total_str = fmt_mmss(d);
            let bar_width = width.saturating_sub(elapsed_str.len() + total_str.len() + 2);
            if bar_width == 0 {
                return Line::from(vec![Span::styled(
                    format!("{elapsed_str} {total_str}"),
                    theme.fg(),
                )]);
            }
            let ratio = (elapsed.as_secs_f64() / d.as_secs_f64()).clamp(0.0, 1.0);
            // Sub-cell precision via 8 horizontal block glyphs. Smoother than
            // a discrete head marker and lines up with adjacent cells cleanly.
            let total_eighths = (bar_width as f64 * 8.0 * ratio).round() as usize;
            let full = total_eighths / 8;
            let part = total_eighths % 8;
            let filled_part: String = "█".repeat(full);
            let partial = match part {
                0 => "",
                1 => "▏",
                2 => "▎",
                3 => "▍",
                4 => "▌",
                5 => "▋",
                6 => "▊",
                _ => "▉",
            };
            let unfilled_w = bar_width.saturating_sub(full + if part > 0 { 1 } else { 0 });
            let unfilled_part: String = "·".repeat(unfilled_w);
            let mut spans = vec![
                Span::styled(format!("{elapsed_str} "), theme.dim()),
                Span::styled(filled_part, theme.progress()),
            ];
            if part > 0 {
                spans.push(Span::styled(partial, theme.progress()));
            }
            spans.push(Span::styled(unfilled_part, theme.progress_track()));
            spans.push(Span::styled(format!(" {total_str}"), theme.dim()));
            Line::from(spans)
        }
        _ => {
            // Indeterminate / live-stream bar: scrolling block pattern.
            let bar_width = width.saturating_sub(elapsed_str.len() + 1);
            if bar_width == 0 {
                return Line::from(vec![Span::styled(elapsed_str, theme.dim())]);
            }
            let offset = (elapsed.as_secs() as usize) % bar_width.max(1);
            let mut bar = String::with_capacity(bar_width * 3);
            for i in 0..bar_width {
                if (i + offset) % 6 < 3 {
                    bar.push('▓');
                } else {
                    bar.push('░');
                }
            }
            Line::from(vec![
                Span::styled(format!("{elapsed_str} "), theme.dim()),
                Span::styled(bar, theme.progress()),
            ])
        }
    }
}

fn fmt_mmss(d: Duration) -> String {
    crate::widgets::text::fmt_duration(d)
}

/// Modal help overlay: every binding in the active keymap, plus leader chords.
/// Press `?`, `q`, or `Esc` to close. Centered, themed, dim border.
/// Dedicated lyrics view: takes over the body area while `lyrics_visible`.
/// Synced lyrics center the active line (advanced against playback position)
/// and highlight it; plain lyrics render as a static centered block. Ported
/// from spotatui `player.rs::draw_lyrics`.
fn render_lyrics(app: &App, f: &mut Frame<'_>, area: Rect) {
    use crate::lyrics::LyricsStatus;

    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Lyrics ")
        .border_style(app.theme.dim());
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    // Centered single-line message for the non-rendered states.
    let message = |f: &mut Frame<'_>, msg: &str| {
        let p = Paragraph::new(msg)
            .style(app.theme.dim())
            .alignment(Alignment::Center);
        let r = Rect {
            x: inner.x,
            y: inner.y + inner.height / 2,
            width: inner.width,
            height: 1,
        };
        f.render_widget(p, r);
    };

    let Some(lyr) = app.lyrics.as_ref() else {
        message(f, "No track playing.");
        return;
    };

    match lyr.status {
        LyricsStatus::Loading => message(f, "Loading lyrics..."),
        LyricsStatus::NotFound => message(f, "No lyrics found for this track."),
        LyricsStatus::Plain => {
            // Nothing to sync against — render the whole block centered, wrapped.
            let lines: Vec<Line<'static>> = lyr
                .lines
                .iter()
                .map(|(_, t)| Line::from(Span::styled(t.clone(), app.theme.fg())))
                .collect();
            // shortcut: wrapped-row count assumes one cell per char; wide
            // glyphs may leave the last rows reachable only via scroll past
            // max. Upgrade to Paragraph::line_count once it is stable.
            let w = inner.width.max(1) as usize;
            let rows: usize = lyr
                .lines
                .iter()
                .map(|(_, t)| t.chars().count().max(1).div_ceil(w))
                .sum();
            let max_scroll = rows
                .saturating_sub(inner.height as usize)
                .min(u16::MAX as usize) as u16;
            app.lyrics_max_scroll.set(max_scroll);
            let p = Paragraph::new(lines)
                .alignment(Alignment::Center)
                .wrap(Wrap { trim: false })
                .scroll((app.lyrics_scroll.min(max_scroll), 0));
            f.render_widget(p, inner);
        }
        LyricsStatus::Synced => {
            // Last line whose timestamp has passed is the active one.
            let cur_ms = app
                .playback
                .as_ref()
                .map(|p| p.elapsed.as_millis())
                .unwrap_or(0);
            let mut active = 0usize;
            for (i, (t, _)) in lyr.lines.iter().enumerate() {
                if *t <= cur_ms {
                    active = i;
                } else {
                    break;
                }
            }

            // Anchor the active line to the vertical center, rendering the
            // window of lines around it row by row.
            let mid = (inner.height / 2) as i32;
            for row in 0..inner.height as i32 {
                let idx = active as i32 + row - mid;
                if idx < 0 || idx as usize >= lyr.lines.len() {
                    continue;
                }
                let (_, text) = &lyr.lines[idx as usize];
                let style = if idx as usize == active {
                    app.theme.accent().add_modifier(Modifier::BOLD)
                } else {
                    app.theme.dim()
                };
                let p = Paragraph::new(text.clone())
                    .style(style)
                    .alignment(Alignment::Center);
                let r = Rect {
                    x: inner.x,
                    y: inner.y + row as u16,
                    width: inner.width,
                    height: 1,
                };
                f.render_widget(p, r);
            }
        }
    }
}

fn render_help(app: &App, f: &mut Frame<'_>, area: Rect) {
    let sections = crate::help::help_sections(&app.keymap);
    let key_w = sections
        .iter()
        .flat_map(|s| s.rows.iter())
        .map(|r| r.keys.chars().count())
        .max()
        .unwrap_or(8)
        + 2;

    let mut lines: Vec<Line<'_>> = Vec::new();
    for (i, sec) in sections.iter().enumerate() {
        if i > 0 {
            lines.push(Line::from(""));
        }
        lines.push(Line::from(Span::styled(sec.title, app.theme.header())));
        for r in &sec.rows {
            let mut spans = vec![
                Span::styled(format!("{:<key_w$}", r.keys), app.theme.accent()),
                Span::styled(r.label.clone(), app.theme.fg()),
            ];
            if let Some(d) = &r.descr {
                spans.push(Span::raw("  "));
                spans.push(Span::styled(d.clone(), app.theme.dim()));
            }
            lines.push(Line::from(spans));
        }
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "press ? / q / Esc to close",
        app.theme.dim(),
    )));
    render_scroll_overlay(app, f, area, " help — j/k/C-d/C-u/g/G ", lines);
}

/// Centered, scrollable text popup shared by the help and `:messages`
/// overlays. Scroll position is `app.help_scroll` (one overlay at a time).
fn render_scroll_overlay(
    app: &App,
    f: &mut Frame<'_>,
    area: Rect,
    title: &str,
    lines: Vec<Line<'_>>,
) {
    let total_lines = lines.len() as u16;
    // Cap popup at 80% of screen height; keyboard scroll handles overflow.
    let popup_h = (total_lines + 2)
        .min((area.height as f32 * 0.8) as u16)
        .max(6);
    // Lower bound before the area clamp: the popup must never leave `area`
    // (in sidebar mode overflowing right would blank art rows — see render).
    let popup_w: u16 = lines
        .iter()
        .map(|l| l.width() as u16)
        .max()
        .unwrap_or(40)
        .saturating_add(4)
        .max(40)
        .min(area.width.saturating_sub(2));
    let popup = centered(area, popup_w, popup_h);
    f.render_widget(Clear, popup);
    let block = Block::default()
        .title(Span::styled(title.to_string(), app.theme.accent()))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(app.theme.leader_border));
    // Inner content rows = popup height - 2 (top/bottom border). Clamp scroll
    // so we never run past the last line; G (= u16::MAX) collapses here too.
    let inner_h = popup.height.saturating_sub(2);
    let max_scroll = total_lines.saturating_sub(inner_h);
    app.help_max_scroll.set(max_scroll);
    let scroll = app.help_scroll.min(max_scroll);
    f.render_widget(
        Paragraph::new(lines).block(block).scroll((scroll, 0)),
        popup,
    );
}

/// `w`x`h` rect centered in `area`, clamped so it never leaves `area`
/// (an out-of-buffer `Clear` panics on tiny terminals).
fn centered(area: Rect, w: u16, h: u16) -> Rect {
    Rect {
        x: area.x + (area.width.saturating_sub(w)) / 2,
        y: area.y + (area.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    }
    .intersection(area)
}

/// Sort axis picker. j/k navigate, Enter applies, Esc/q closes. Per-tab
/// persistence handled in `App::apply_selected_sort`.
fn render_sort_modal(app: &App, f: &mut Frame<'_>, area: Rect) {
    use crate::types::SortAxis;
    let title = " Sort — j/k Enter Esc ";
    let lines: Vec<Line<'_>> = SortAxis::all()
        .iter()
        .enumerate()
        .map(|(i, axis)| {
            let cursor = if i == app.sort_modal_sel { ">" } else { " " };
            let style = if i == app.sort_modal_sel {
                app.theme.selection()
            } else {
                app.theme.fg()
            };
            Line::from(vec![
                Span::styled(format!("{cursor} "), app.theme.accent()),
                Span::styled(axis.label(), style),
            ])
        })
        .collect();
    let popup_w: u16 = lines
        .iter()
        .map(|l| l.width() as u16)
        .max()
        .unwrap_or(40)
        .saturating_add(4)
        .max(40)
        .min(area.width.saturating_sub(2));
    let popup_h = (lines.len() as u16 + 2)
        .min(area.height.saturating_sub(2))
        .max(4);
    let popup = centered(area, popup_w, popup_h);
    f.render_widget(Clear, popup);
    let block = Block::default()
        .title(Span::styled(title, app.theme.accent()))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(app.theme.leader_border));
    f.render_widget(Paragraph::new(lines).block(block), popup);
}

/// Spotify Connect device picker. Lists active + idle devices; arrow row
/// marks the currently-active one. Enter transfers playback.
fn render_device_modal(app: &App, f: &mut Frame<'_>, area: Rect) {
    let title = " Spotify devices — j/k Enter Esc ";
    let mut lines: Vec<Line<'_>> = Vec::new();
    if app.device_modal_loading {
        lines.push(Line::from(Span::styled(
            "fetching devices…",
            app.theme.dim(),
        )));
    } else if app.devices.is_empty() {
        lines.push(Line::from(Span::styled(
            "no devices visible — open Spotify on phone/desktop first",
            app.theme.dim(),
        )));
    } else {
        for (i, d) in app.devices.iter().enumerate() {
            let cursor = if i == app.device_modal_sel { ">" } else { " " };
            // Three-char active marker so it's visible against the fg theme
            // even on terminals where a single asterisk reads as whitespace.
            let active = if d.is_active { "[*]" } else { "[ ]" };
            let vol = d
                .volume_percent
                .map(|v| format!(" {v}%"))
                .unwrap_or_default();
            let row_style = if i == app.device_modal_sel {
                app.theme.selection()
            } else {
                app.theme.fg()
            };
            lines.push(Line::from(vec![
                Span::styled(format!("{cursor} "), app.theme.accent()),
                Span::styled(format!("{active} "), app.theme.accent()),
                Span::styled(d.name.clone(), row_style),
                Span::raw("  "),
                Span::styled(format!("[{}]{vol}", d.kind), app.theme.dim()),
            ]));
        }
    }

    let popup_w: u16 = lines
        .iter()
        .map(|l| l.width() as u16)
        .max()
        .unwrap_or(40)
        .saturating_add(4)
        .max(40)
        .min(area.width.saturating_sub(2));
    let popup_h = (lines.len() as u16 + 2)
        .min(area.height.saturating_sub(2))
        .max(4);
    let popup = centered(area, popup_w, popup_h);
    f.render_widget(Clear, popup);
    let block = Block::default()
        .title(Span::styled(title, app.theme.accent()))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(app.theme.leader_border));
    f.render_widget(Paragraph::new(lines).block(block), popup);
}
