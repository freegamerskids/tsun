//! Studio's pages: the uploads grid (folders, drafts and published releases) with the uploads
//! in flight above it, the insights beside it, and one release's own page.

use rune::{Color, El, FileDialogOptions, Icon, Tx, col, el, icon, row, spacer, text};

use crate::app::{Notice, SearchState, Ui};
use crate::history::Route;
use crate::studio::{
    Change, FileStatus, Insights, LyricsStatus, Release, ReleaseDetail, StudioTrack, Subject, Window,
};
use crate::studio_upload::{IMAGE_EXTENSIONS, Stage};
use crate::theme::{
    BODY, CAPS, H1, H2, HERO, ICON_CLOSE, ICON_DOWN, ICON_EDIT, ICON_FOLDER, ICON_LYRICS, ICON_PAUSE,
    ICON_PLAY, ICON_TRASH, ICON_UP, Palette, SMALL, TRACK,
};
use crate::ui::cards::{cover_tile_large, title_with_badge};
use crate::ui::settings_widgets::{self as w, Tone};
use crate::ui::studio::{Card, Shown, StudioDialog, StudioTab, Upload};
use crate::ui::tracks::{ALBUM_H, IndexList, Page, TRACK_H, blocks_page, grid_page, rows_page, section};
use crate::util::format_duration;
use crate::widgets::{primary_button, secondary_button, track_count};

const CARD: f32 = 168.0;
const COVER: f32 = 240.0;
const CHART_H: f32 = 120.0;

// ---------------------------------------------------------------------------------------------
// Uploads and insights

pub(crate) fn studio_content(s: &Ui, p: Palette) -> El {
    let studio = &s.studio;
    let mut page = if studio.tab == StudioTab::Insights {
        insights_page(s)
    } else {
        uploads_page(s)
    };
    let mut head = vec![section("title", title).after(21.0)];
    if studio.at_root() {
        head.push(section("tabs", tabs).after(21.0));
    }
    if !studio.uploads.is_empty() {
        head.push(section("uploads", |s, p| uploads(s, p, None)).after(21.0));
    }
    page = page.leading_first(head);
    page.render(s, p)
}

fn title(s: &Ui, p: Palette) -> El {
    let studio = &s.studio;
    let name = match studio.at_root() {
        true => "Studio".to_owned(),
        false => studio.folder_name.clone().unwrap_or_else(|| "Folder".to_owned()),
    };
    let mut bar = row().w_full().gap(12.0).center_y()
        .child(text(name).key("studio-title").font(H1).color(p.text).grow(1.0).min_w(0.0).truncate());
    if !studio.at_root() {
        let delete = Change::DeleteFolder(studio.folder.clone());
        bar = bar
            .child(secondary_button(p, "Rename", true, |s: &mut Ui, _: &mut Tx| {
                s.open_studio_dialog(StudioDialog::Folder { rename: true })
            }).key("studio-folder-rename"))
            .child(secondary_button(p, "Delete folder", true, move |s: &mut Ui, _: &mut Tx| {
                s.open_studio_dialog(StudioDialog::Confirm(delete.clone()))
            }).key("studio-folder-delete"));
    }
    bar.child(secondary_button(p, "New folder", true, |s: &mut Ui, _: &mut Tx| {
        s.open_studio_dialog(StudioDialog::Folder { rename: false })
    }).key("studio-new-folder"))
    .child(primary_button(p, "Upload", true, |s: &mut Ui, _: &mut Tx| {
        s.open_studio_dialog(StudioDialog::Upload { release: None })
    }).key("studio-upload"))
}

/// The Uploads / Insights switch, and the open one's own filter at the other end.
fn tabs(s: &Ui, p: Palette) -> El {
    let studio = &s.studio;
    let tab = |tab: StudioTab, key: &str, label: &str| {
        w::segment_item(p, key, label, studio.tab == tab).on_press(move |s: &mut Ui| s.set_studio_tab(tab))
    };
    let filter = match studio.tab {
        StudioTab::Uploads => w::segmented(p, Shown::ALL.map(|shown| {
            let key = format!("studio-shown-{}", shown.label());
            w::segment_item(p, &key, shown.label(), studio.shown == shown)
                .on_press(move |s: &mut Ui| s.set_studio_shown(shown))
        })),
        StudioTab::Insights => w::segmented(p, Window::ALL.map(|window| {
            let key = format!("studio-window-{}", window.label());
            w::segment_item(p, &key, window.label(), studio.window == window)
                .on_press(move |s: &mut Ui| s.set_studio_window(window))
        })),
    };
    row().w_full().gap(16.0).center_y()
        .child(el().w(220.0).child(w::segmented(p, [
            tab(StudioTab::Uploads, "studio-tab-uploads", "Uploads"),
            tab(StudioTab::Insights, "studio-tab-insights", "Insights"),
        ]).w_full()))
        .child(spacer())
        .child(el().w(300.0).child(filter.w_full()))
}

fn uploads_page(s: &Ui) -> Page {
    let studio = &s.studio;
    let cards = studio.cards.clone();
    let list = IndexList { rows: (0..cards.len()).collect(), generation: studio.rev };
    let page = grid_page(s, "studio-content", list, ALBUM_H, move |s, p, index| match cards.get(index) {
        Some(Card::Folder { entry }) => folder_card(s, p, *entry),
        Some(Card::Release { release, entry }) => release_card(s, p, *release, *entry),
        None => el(),
    });
    // The folder's listing only matters while it is what the grid shows.
    let states = [&studio.releases_state, &studio.entries_state];
    let states = if studio.shown == Shown::All { &states[..] } else { &states[..1] };
    let empty = match (studio.shown, studio.at_root()) {
        (Shown::Published, _) => "Nothing published yet. Open a draft to publish it.",
        (Shown::Drafts, _) => "No drafts.",
        (Shown::All, true) => "Upload your music and it appears here. New releases stay private until you publish them.",
        (Shown::All, false) => "This folder is empty.",
    };
    state_note(page, states, studio.cards.is_empty(), "Loading your uploads…", empty)
}

/// Adds the loading, failure or empty note a page's rows need.
fn state_note(page: Page, states: &[&SearchState], empty: bool, loading: &'static str, none: &'static str) -> Page {
    let failure = states.iter().find_map(|state| match state {
        SearchState::Failed(error) => Some(error.clone()),
        _ => None,
    });
    if let Some(error) = failure {
        return page.trailing(section("failed", move |_, p| {
            col().w_full().gap(12.0)
                .child(text(error.clone()).font(BODY).color(p.dim).wrap_anywhere())
                .child(row().child(secondary_button(p, "Try again", true, |s: &mut Ui, _: &mut Tx| {
                    s.refresh_studio()
                }).key("studio-retry")))
        }).before(21.0));
    }
    if !empty {
        return page;
    }
    let note = if states.iter().all(|state| **state == SearchState::Done) { none } else { loading };
    page.trailing(section("note", move |_, p| {
        col().w_full().child(text(note).font(BODY).color(p.dim).wrap())
    }))
}

/// A small round icon button.
fn icon_button(
    p: Palette,
    key: String,
    label: String,
    glyph: &'static Icon,
    enabled: bool,
    on: impl Fn(&mut Ui) + 'static,
) -> El {
    let mut button = el().key(key).role("button").label(label)
        .size(28.0, 28.0).radius(14.0).center()
        .focusable(enabled).disabled(!enabled)
        .child(icon(glyph, 15.0).color(if enabled { p.dim } else { p.border }));
    if enabled {
        button = button.hover(p.card_hover).press(p.accent.alpha(0.25)).on_press(on);
    }
    button
}

/// The button that moves a card to another folder; only the folder view knows the card's place.
fn move_button(s: &Ui, p: Palette, entry: Option<usize>, title: &str) -> Option<El> {
    let item = s.studio.entries.get(entry?)?.item.clone();
    let title = title.to_owned();
    let label = format!("Move {title} to a folder");
    Some(icon_button(p, format!("studio-move-{item}"), label, &ICON_FOLDER, true, move |s| {
        s.open_studio_dialog(StudioDialog::Move { item: item.clone(), title: title.clone() })
    }))
}

fn card(key: String, label: String, open: Route, art: El, title: El, detail: El, action: Option<El>) -> El {
    let open_art = open.clone();
    // The page's rows sit a point apart, so the space between two rows of cards is the card's.
    col().w(CARD).pb(20.0).gap(8.0)
        .child(el().key(key).role("button").label(label).focusable(true)
            .on_press(move |s: &mut Ui| s.navigate(open_art.clone())).child(art))
        .child(row().w_full().gap(4.0).center_y()
            .child(col().grow(1.0).min_w(0.0).gap(4.0)
                .on_press(move |s: &mut Ui| s.navigate(open.clone()))
                .child(title).child(detail))
            .children(action))
}

fn folder_card(s: &Ui, p: Palette, entry: usize) -> El {
    let Some(Subject::Folder(folder)) = s.studio.entries.get(entry).map(|entry| &entry.subject) else {
        return el();
    };
    let count = folder.count.map(|count| format!("{count} item{}", if count == 1 { "" } else { "s" }));
    card(
        format!("studio-folder-{}", folder.id),
        format!("Open folder {}", folder.name),
        Route::StudioFolder(folder.id.clone()),
        el().size(CARD, CARD).radius(4.0).fill(p.card).hover(p.card_hover).center()
            .child(icon(&ICON_FOLDER, 56.0).color(p.dim)),
        text(folder.name.clone()).font(TRACK).color(p.text).truncate(),
        text(count.unwrap_or_else(|| "Folder".to_owned())).font(SMALL).color(p.dim),
        move_button(s, p, Some(entry), &folder.name),
    )
}

fn release_card(s: &Ui, p: Palette, index: usize, entry: Option<usize>) -> El {
    let Some(release) = s.studio.releases.get(index) else { return el() };
    let detail = match (release.published, release.plays) {
        (true, Some(plays)) => format!("{} · {}", release.kind.label(), plays_label(plays)),
        (true, None) => format!("{} · Published", release.kind.label()),
        (false, _) => format!("{} · Draft", release.kind.label()),
    };
    card(
        format!("studio-release-{}", release.id),
        format!("Open {}", release.title),
        Route::StudioRelease(release.id),
        cover_tile_large(s, p, release.cover.as_deref(), CARD),
        title_with_badge(p, text(release.title.clone()).font(TRACK).color(p.text).truncate(), release.explicit),
        text(detail).font(SMALL).color(p.dim).truncate(),
        move_button(s, p, entry, &release.title),
    )
}

fn plays_label(plays: u64) -> String {
    format!("{plays} play{}", if plays == 1 { "" } else { "s" })
}

/// The uploads in flight or in trouble: all of them, or only `release`'s on its own page.
fn uploads(s: &Ui, p: Palette, release: Option<u64>) -> El {
    let list = s.studio.uploads.iter().filter(|upload| release.is_none() || upload.release == release);
    col().w_full().gap(10.0).children(list.map(|upload| upload_card(p, upload)))
}

fn upload_card(p: Palette, upload: &Upload) -> El {
    let id = upload.id;
    let (done, total) = (upload.done(), upload.items.len());
    let status = match (upload.finished, total) {
        (true, _) => format!("{done} of {total} uploaded"),
        (false, 0) => "Uploading the cover…".to_owned(),
        (false, _) => format!("Uploading · {done} of {total}"),
    };
    let label = if upload.finished { "Dismiss" } else { "Cancel upload" };
    let mut body = w::card(p).key(format!("studio-batch-{id}")).padding(14.0).gap(10.0).child(
        row().w_full().gap(12.0).center_y()
            .child(col().grow(1.0).min_w(0.0).gap(3.0)
                .child(text(upload.title.clone()).font(TRACK).color(p.text).truncate())
                .child(text(status).font(SMALL).color(p.dim)))
            .child(icon_button(p, format!("studio-batch-{id}-close"), label.to_owned(), &ICON_CLOSE, true, move |s| {
                s.studio_dismiss_upload(id)
            })),
    );
    if let Some(error) = &upload.error {
        body = body.child(text(error.clone()).font(SMALL).color(p.danger).wrap_anywhere());
    }
    for (source, stage) in &upload.items {
        let (label, color, fraction) = match stage {
            Stage::Waiting => ("Waiting".to_owned(), p.faint, None),
            Stage::Preparing => ("Preparing…".to_owned(), p.dim, None),
            Stage::Uploading(percent) => (format!("{percent}%"), p.dim, Some(f32::from(*percent) / 100.0)),
            Stage::Done => ("Uploaded".to_owned(), w::tone_color(Tone::Ok, p), None),
            Stage::Failed(error) => (error.clone(), p.danger, None),
        };
        let mut line = row().key(format!("studio-item-{}", source.item)).w_full().gap(12.0).center_y()
            .child(text(source.title.clone()).font(SMALL).color(p.text).grow(1.0).min_w(0.0).truncate());
        if let Some(fraction) = fraction {
            line = line.child(bar(p, fraction, 4.0).w(140.0));
        }
        body = body.child(line.child(text(label).font(SMALL).color(color).shrink().min_w(0.0).truncate()));
    }
    body
}

/// A plain bar filled to `fraction`.
fn bar(p: Palette, fraction: f32, height: f32) -> El {
    let fraction = fraction.clamp(0.0, 1.0);
    row().w_full().h(height).radius(height / 2.0).fill(p.card_hover)
        .child(el().w_frac(fraction).h(height).radius(height / 2.0).fill(p.text))
}

// ---------------------------------------------------------------------------------------------
// Insights

fn insights_page(s: &Ui) -> Page {
    let studio = &s.studio;
    let mut page = rows_page("studio-insights", 0, studio.rev, 1.0, |_, _, _| el());
    if studio.insight().is_some() {
        page = page
            .leading(section("numbers", |s, p| s.studio.insight().map_or_else(el, |i| numbers(p, i))).after(24.0))
            .leading(section("chart", |s, p| s.studio.insight().map_or_else(el, |i| chart(p, i))).after(24.0))
            .leading(section("breakdown", |s, p| s.studio.insight().map_or_else(el, |i| breakdown(p, i))));
    }
    state_note(
        page,
        &[&studio.insights_state],
        studio.insight().is_none(),
        "Loading your insights…",
        "TIDAL has no streaming numbers for you yet.",
    )
}

fn numbers(p: Palette, insights: &Insights) -> El {
    let count = |value: Option<u64>| value.map_or_else(|| "—".to_owned(), |value| value.to_string());
    let tile = |label: &str, value: String, note: Option<(String, Color)>| {
        let mut tile = col().grow(1.0).min_w(120.0).padding(16.0).gap(4.0).radius(12.0)
            .fill(p.card).border(1.0, p.border)
            .child(text(label.to_owned()).font(SMALL).color(p.dim))
            .child(text(value).font(H1).color(p.text));
        if let Some((note, color)) = note {
            tile = tile.child(text(note).font(SMALL).color(color));
        }
        tile
    };
    let change = insights.previous.filter(|&previous| previous > 0).map(|previous| {
        let percent = (insights.plays as f64 / previous as f64 - 1.0) * 100.0;
        let tone = if percent < 0.0 { p.danger } else { w::tone_color(Tone::Ok, p) };
        (format!("{percent:+.0}% on the period before"), tone)
    });
    row().w_full().gap(12.0).items_stretch()
        .child(tile("Streams", insights.plays.to_string(), change))
        .child(tile("Listeners", count(insights.listeners), None))
        .child(tile("New followers", count(insights.followers), None))
        .child(tile("Saves", count(insights.saves), None))
}

fn chart(p: Palette, insights: &Insights) -> El {
    let peak = insights.series.iter().map(|(_, plays)| *plays).max().unwrap_or(0).max(1);
    let bars = insights.series.iter().map(|(date, plays)| {
        let height = (*plays as f32 / peak as f32 * CHART_H).max(2.0);
        el().role("image").label(format!("{date}: {}", plays_label(*plays)))
            .grow(1.0).min_w(1.0).h(height).radius(2.0).fill(p.text).hover(p.dim)
    });
    col().w_full().gap(10.0)
        .child(row().w_full().center_y()
            .child(text("Streams over time").font(H2).color(p.text).grow(1.0))
            .child(text(format!("Peak {peak}")).font(SMALL).color(p.faint)))
        .child(row().key("studio-chart").w_full().h(CHART_H).gap(3.0).items_end().children(bars))
        .child(row().w_full()
            .child(text(insights.start.clone()).font(SMALL).color(p.faint).grow(1.0))
            .child(text(insights.end.clone()).font(SMALL).color(p.faint)))
}

fn breakdown(p: Palette, insights: &Insights) -> El {
    let ranked = |title: &str, rows: Vec<(String, u64)>| {
        let peak = rows.iter().map(|(_, value)| *value).max().unwrap_or(0).max(1);
        let mut block = col().grow(1.0).min_w(0.0).gap(12.0)
            .child(text(title.to_owned()).font(H2).color(p.text));
        if rows.is_empty() {
            block = block.child(text("Not enough listeners yet.").font(SMALL).color(p.dim));
        }
        block.children(rows.into_iter().map(|(label, value)| {
            col().w_full().gap(5.0)
                .child(row().w_full().gap(8.0)
                    .child(text(label).font(SMALL).color(p.dim).grow(1.0).min_w(0.0).truncate())
                    .child(text(value.to_string()).font(SMALL).color(p.text)))
                .child(bar(p, value as f32 / peak as f32, 4.0))
        }))
    };
    let sources = insights.sources.iter().map(|(source, plays)| (source_label(source), *plays)).collect();
    let tracks = insights.top_tracks.iter().map(|(_, title, plays)| (title.clone(), *plays)).collect();
    row().w_full().gap(32.0).items_start()
        .child(ranked("Top tracks", tracks))
        .child(ranked("Where they listen from", sources))
        .child(ranked("Listeners by country", insights.countries.clone()))
}

fn source_label(source: &str) -> String {
    match source {
        "MIXES_AND_RADIO" => "Mixes & radio",
        "ALBUMS_AND_PROFILE" => "Your releases & profile",
        "TIDAL_PLAYLISTS" => "TIDAL playlists",
        "LISTENER_PLAYLISTS" => "Listeners' playlists",
        "LISTENER_COLLECTIONS" => "Listeners' collections",
        "SEARCH" => "Search",
        _ => "Other",
    }
    .to_owned()
}

// ---------------------------------------------------------------------------------------------
// One release

pub(crate) fn studio_release_content(s: &Ui, p: Palette) -> El {
    let studio = &s.studio;
    let Some(detail) = &studio.detail else {
        let page = blocks_page("studio-release");
        return state_note(page, &[&studio.detail_state], true, "Loading release…", "").render(s, p);
    };
    let release = detail.release.id;
    let count = detail.tracks.len();
    let mut page = rows_page("studio-release", count, studio.rev, TRACK_H, |s, p, index| {
        let Some(detail) = &s.studio.detail else { return el() };
        match detail.tracks.get(index) {
            Some(track) => track_row(s, p, index, detail.tracks.len(), track),
            None => el(),
        }
    })
    .leading(section("header", |s, p| s.studio.detail.as_ref().map_or_else(el, |detail| header(s, p, detail))).after(27.0));
    if studio.uploads.iter().any(|upload| upload.release == Some(release)) {
        page = page.leading(section("uploads", move |s, p| uploads(s, p, Some(release))).after(21.0));
    }
    state_note(page, &[&studio.detail_state], count == 0, "Loading release…", "No tracks yet. Add some to this release.")
        .render(s, p)
}

fn header(s: &Ui, p: Palette, detail: &ReleaseDetail) -> El {
    let release = &detail.release;
    let (tone, status) = match (release.published, release.paid) {
        (true, true) => (Tone::Ok, "Published · paid"),
        (true, false) => (Tone::Ok, "Published"),
        (false, _) => (Tone::Off, "Draft"),
    };
    let details = col().grow(1.0).min_w(0.0).gap(12.0)
        .child(text(release.kind.label().to_uppercase()).font(CAPS).color(p.dim))
        .child(title_with_badge(p, text(release.title.clone()).font(HERO).color(p.text).truncate(), release.explicit))
        .child(row().gap(10.0).center_y()
            .child(w::status_badge(p, tone, status))
            .child(text(meta(release, detail.tracks.len())).font(SMALL).color(p.dim).truncate()))
        .child(actions(s, p, detail));
    let cover = el().key("studio-cover").role("button").label("Change the cover")
        .radius(4.0).focusable(true)
        .on_press_tx(|_: &mut Ui, tx: &mut Tx| pick_cover(tx, Ui::studio_replace_cover))
        .child(cover_tile_large(s, p, release.cover.as_deref(), COVER));
    row().w_full().gap(32.0).items_start()
        .child(col().gap(8.0).items_center()
            .child(cover)
            .child(text("Press the cover to change it").font(SMALL).color(p.faint)))
        .child(details)
}

/// Asks for a cover image and hands it to `on`.
pub(crate) fn pick_cover(tx: &mut Tx, on: fn(&mut Ui, std::path::PathBuf)) {
    let options = FileDialogOptions { title: "Choose a cover".to_owned(), ..Default::default() }
        .filter("Images", IMAGE_EXTENSIONS);
    tx.open_file(options, move |s: &mut Ui, result, _: &mut Tx| match result {
        Ok(Some(path)) => on(s, path),
        Ok(None) => {}
        Err(error) => s.notice = Some(Notice::error(format!("The file chooser is unavailable: {error}"))),
    });
}

fn meta(release: &Release, loaded: usize) -> String {
    let mut parts = vec![track_count((release.tracks as u64).max(loaded as u64))];
    parts.extend(release.duration.filter(|&secs| secs > 0).map(format_duration));
    parts.extend(release.release_date.clone());
    parts.extend(release.plays.map(plays_label));
    parts.extend(release.listeners.map(|count| format!("{count} listener{}", if count == 1 { "" } else { "s" })));
    parts.join(" · ")
}

fn actions(s: &Ui, p: Palette, detail: &ReleaseDetail) -> El {
    let release = &detail.release;
    let (id, loaded) = (release.id, s.studio.detail_state == SearchState::Done);
    let ready = detail.tracks.iter().any(|track| track.status == FileStatus::Ready);
    let open = |dialog: StudioDialog| move |s: &mut Ui, _: &mut Tx| s.open_studio_dialog(dialog.clone());
    let publish = if release.published {
        secondary_button(p, "Unpublish", loaded, open(StudioDialog::Confirm(Change::Unpublish(id))))
            .key("studio-unpublish")
    } else {
        primary_button(p, "Publish", loaded, open(StudioDialog::Publish)).key("studio-publish")
    };
    // A published release has its public page; a draft needs a link of its own.
    let published = release.published;
    let link = secondary_button(p, "Copy link", true, move |s: &mut Ui, tx: &mut Tx| {
        if published {
            tx.copy(format!("https://tidal.com/album/{id}"));
            s.notice = Some(Notice::info("Album link copied to the clipboard"));
        } else {
            s.studio_share(id);
        }
    });
    row().w_full().gap(10.0).center_y().flex_wrap().mt(4.0)
        .child(publish)
        .child(secondary_button(p, "Play", ready, |s: &mut Ui, _: &mut Tx| s.studio_play(None)).key("studio-play"))
        .child(secondary_button(p, "Add tracks", loaded, open(StudioDialog::Upload { release: Some(id) })).key("studio-add"))
        .child(secondary_button(p, "Edit", loaded, open(StudioDialog::EditRelease)).key("studio-edit"))
        .child(link.key("studio-link"))
        .child(secondary_button(p, "Delete", loaded, open(StudioDialog::Confirm(Change::DeleteRelease(id)))).key("studio-delete"))
}

fn track_row(s: &Ui, p: Palette, index: usize, count: usize, track: &StudioTrack) -> El {
    let id = track.id;
    let current = s.now_playing.as_ref().is_some_and(|playing| playing.id == id);
    let playing = current && !s.paused;
    let ready = track.status == FileStatus::Ready;
    let play = icon_button(
        p,
        format!("studio-play-{id}"),
        format!("{} {}", if playing { "Pause" } else { "Play" }, track.title),
        if playing { &ICON_PAUSE } else { &ICON_PLAY },
        ready,
        move |s| match s.now_playing.as_ref().is_some_and(|playing| playing.id == id) {
            true => s.toggle_pause(),
            false => s.studio_play(Some(id)),
        },
    );
    let tone = match track.status {
        FileStatus::Missing | FileStatus::Processing | FileStatus::Ready => Tone::Warn,
        FileStatus::Flagged | FileStatus::Ai | FileStatus::Failed => Tone::Error,
    };
    let transcribing = track.lyrics.as_ref().is_some_and(|lyrics| lyrics.status == LyricsStatus::Working);
    let release = s.studio.open.unwrap_or_default();
    let delete = Change::DeleteTrack { release, id };
    row().key(format!("studio-track-{id}")).w_full().h(TRACK_H).px(12.0).gap(12.0).center_y()
        .radius(6.0).hover(p.card)
        .child(text((index + 1).to_string()).font(SMALL).color(p.faint).w(24.0))
        .child(play)
        .child(el().grow(1.0).min_w(0.0)
            .child(title_with_badge(p, text(track.title.clone()).font(TRACK).color(p.text).truncate(), track.explicit)))
        .children(track.status.label().map(|label| w::status_badge(p, tone, label)))
        .children(transcribing.then(|| w::status_badge(p, Tone::Warn, "Transcribing")))
        .child(text(track.plays.map(plays_label).unwrap_or_default()).font(SMALL).color(p.dim))
        .child(text(track.duration.map(format_duration).unwrap_or_default()).font(SMALL).color(p.dim).w(48.0))
        .child(icon_button(p, format!("studio-up-{id}"), "Move up".to_owned(), &ICON_UP, index > 0, move |s| {
            s.studio_move_track(id, false)
        }))
        .child(icon_button(p, format!("studio-down-{id}"), "Move down".to_owned(), &ICON_DOWN, index + 1 < count, move |s| {
            s.studio_move_track(id, true)
        }))
        .child(icon_button(p, format!("studio-lyrics-{id}"), format!("Lyrics of {}", track.title), &ICON_LYRICS, true, move |s| {
            s.open_studio_dialog(StudioDialog::Lyrics { id })
        }))
        .child(icon_button(p, format!("studio-edit-{id}"), format!("Edit {}", track.title), &ICON_EDIT, true, move |s| {
            s.open_studio_dialog(StudioDialog::EditTrack { id })
        }))
        .child(icon_button(p, format!("studio-delete-{id}"), format!("Delete {}", track.title), &ICON_TRASH, true, move |s| {
            s.open_studio_dialog(StudioDialog::Confirm(delete.clone()))
        }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Cmd, Login, Page as AppPage, init};
    use crate::studio::{Entry, Event, Folder, Listing, ROOT_FOLDER, Request};
    use rune::{Env, Key, KeyEvent, Mods, Runtime};
    use std::sync::mpsc::Receiver;

    fn release(id: u64, title: &str, published: bool) -> Release {
        Release { id, title: title.to_owned(), artist: "A".to_owned(), published, tracks: 1, ..Release::default() }
    }

    /// The whole window, signed in, on a Studio with one folder, one draft and one published
    /// release.
    fn window() -> (Runtime<Ui>, Receiver<Cmd>) {
        let mut s = init();
        s.login = Login::LoggedIn;
        let commands = s.cmd_rx.take().unwrap();
        s.navigate(Route::Studio);
        s.apply_studio(Event::Releases(Ok(vec![release(1, "Draft one", false), release(2, "Out now", true)])));
        let folder = Folder { id: "f".to_owned(), name: "Demos".to_owned(), count: Some(3) };
        let entries = [Subject::Release(1), Subject::Folder(folder), Subject::Release(2)];
        let entries = entries.into_iter().enumerate()
            .map(|(index, subject)| Entry { item: format!("i{index}"), subject }).collect();
        s.apply_studio(Event::Folder { id: ROOT_FOLDER.to_owned(), result: Ok(Listing { name: None, entries }) });
        let mut rt = Runtime::new(s, crate::ui::view, (1120.0, 900.0), Env::new(true, 1.0));
        rt.on_key = Some(crate::app::on_key);
        settle(&mut rt);
        while commands.try_recv().is_ok() {}
        (rt, commands)
    }

    fn settle(rt: &mut Runtime<Ui>) {
        rt.invalidate();
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }
    }

    fn press(rt: &mut Runtime<Ui>, key: &str) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("{key} is drawn"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        settle(rt);
    }

    fn drawn(rt: &Runtime<Ui>, wanted: &str) -> bool {
        rt.elements()
            .into_iter()
            .any(|element| !element.exiting && element.text.is_some_and(|text| text.contains(wanted)))
    }

    fn sent(commands: &Receiver<Cmd>) -> Vec<Request> {
        commands.try_iter().filter_map(|command| match command {
            Cmd::Studio(request) => Some(request),
            _ => None,
        }).collect()
    }

    fn open_draft(rt: &mut Runtime<Ui>, statuses: &[FileStatus]) {
        press(rt, "studio-release-1");
        assert_eq!(rt.state.page, AppPage::StudioRelease);
        let tracks = statuses.iter().enumerate().map(|(index, &status)| StudioTrack {
            id: 10 + index as u64, title: format!("Song {index}"), status, ..StudioTrack::default()
        }).collect();
        let detail = ReleaseDetail { release: release(1, "Draft one", false), tracks };
        rt.state.apply_studio(Event::Release { id: 1, result: Ok(detail) });
        settle(rt);
    }

    #[test]
    fn cards_open_folders_and_filters_narrow_the_grid() {
        let _env = crate::settings::lock_config_env();
        let (mut rt, commands) = window();
        assert!(drawn(&rt, "Demos") && drawn(&rt, "Draft one") && drawn(&rt, "Out now"));
        press(&mut rt, "studio-shown-Drafts");
        assert!(drawn(&rt, "Draft one") && !drawn(&rt, "Out now") && !drawn(&rt, "Demos"));
        press(&mut rt, "studio-shown-All");
        press(&mut rt, "studio-folder-f");
        assert_eq!(rt.state.studio.folder, "f");
        assert!(drawn(&rt, "Demos"), "the folder's name is its page's title at once");
        assert!(sent(&commands).iter().any(|request| matches!(request, Request::Folder(id) if id == "f")));
        rt.state.go_back();
        assert_eq!(rt.state.studio.folder, ROOT_FOLDER);
    }

    /// Publishing takes the dialog's own button, and that stays off until every track is ready.
    #[test]
    fn publishing_waits_for_processing_and_for_the_confirmation() {
        let _env = crate::settings::lock_config_env();
        let (mut rt, commands) = window();
        open_draft(&mut rt, &[FileStatus::Ready, FileStatus::Processing]);
        assert!(drawn(&rt, "Processing"));
        press(&mut rt, "studio-publish");
        assert!(drawn(&rt, "must finish processing"));
        sent(&commands);
        press(&mut rt, "studio-publish-submit");
        assert!(sent(&commands).is_empty(), "a blocked publish sends nothing");
        rt.key(KeyEvent { key: Key::Escape, mods: Mods::default() });
        rt.state.studio.detail.as_mut().unwrap().tracks[1].status = FileStatus::Ready;
        settle(&mut rt);
        press(&mut rt, "studio-publish");
        assert!(sent(&commands).is_empty(), "opening the dialog publishes nothing");
        press(&mut rt, "studio-publish-submit");
        assert!(matches!(sent(&commands)[..], [Request::Change(Change::Publish { id: 1, free: true })]));
    }

    #[test]
    fn deleting_asks_first_and_a_folder_says_what_goes_with_it() {
        let _env = crate::settings::lock_config_env();
        let (mut rt, commands) = window();
        open_draft(&mut rt, &[FileStatus::Ready]);
        sent(&commands);
        press(&mut rt, "studio-delete-10");
        assert!(sent(&commands).is_empty() && drawn(&rt, "permanently deletes “Song 0”"));
        press(&mut rt, "studio-confirm");
        assert!(matches!(sent(&commands)[..], [Request::Change(Change::DeleteTrack { release: 1, id: 10 })]));

        rt.state.navigate(Route::StudioFolder("f".to_owned()));
        settle(&mut rt);
        press(&mut rt, "studio-folder-delete");
        assert!(drawn(&rt, "Everything in “Demos” is deleted from TIDAL too"));
    }

    /// Return breaks the line in the lyrics editor instead of sending half the lyrics.
    #[test]
    fn return_adds_a_line_of_lyrics() {
        let _env = crate::settings::lock_config_env();
        let (mut rt, commands) = window();
        open_draft(&mut rt, &[FileStatus::Ready]);
        press(&mut rt, "studio-lyrics-10");
        assert!(rt.find("studio-lyrics-transcribe").is_some(), "a ready track can be transcribed");
        sent(&commands);
        for key in [Key::Text("a".to_owned()), Key::Enter, Key::Text("b".to_owned())] {
            rt.key(KeyEvent { key, mods: Mods::default() });
            settle(&mut rt);
        }
        assert_eq!(rt.state.studio.form.lyrics.text, "a\nb");
        assert!(sent(&commands).is_empty());
        press(&mut rt, "studio-form-submit");
        assert!(matches!(sent(&commands)[..], [Request::Change(Change::SaveLyrics { id: 10, .. })]));
    }

    /// Dropped files open the upload dialog with their names; the dialog needs one to go on.
    #[test]
    fn dropped_audio_fills_the_upload_dialog() {
        let _env = crate::settings::lock_config_env();
        let dir = std::env::temp_dir().join(format!("tsun-studio-drop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (song, cover) = (dir.join("My Song.flac"), dir.join("cover.png"));
        std::fs::write(&song, b"x").unwrap();
        std::fs::write(&cover, b"x").unwrap();
        let (mut rt, _commands) = window();
        press(&mut rt, "studio-upload");
        assert!(rt.state.studio.upload_ready(None).is_err());
        rt.state.studio_drop(&[song.clone()]);
        rt.state.studio_drop(&[song]);
        rt.state.studio_drop(&[cover.clone()]);
        settle(&mut rt);
        let draft = &rt.state.studio.draft;
        assert_eq!(draft.files.len(), 1, "the same file is added once");
        assert_eq!(draft.files[0].title, "My Song");
        assert_eq!(draft.cover.as_deref(), Some(cover.as_path()));
        assert_eq!(rt.state.studio.form.title.text, "My Song");
        assert!(rt.state.studio.upload_ready(None).is_ok());
        assert!(drawn(&rt, "Upload 1 track") && drawn(&rt, "cover.png"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn insights_draw_the_chosen_window() {
        let _env = crate::settings::lock_config_env();
        let (mut rt, _commands) = window();
        press(&mut rt, "studio-tab-insights");
        let insights = |window, plays, previous| Insights {
            window, plays, previous, series: vec![("2026-12-01".to_owned(), 3), ("2026-12-02".to_owned(), 0)],
            ..Insights::default()
        };
        rt.state.apply_studio(Event::Insights(Ok(vec![
            insights(Window::Week, 111, Some(222)),
            insights(Window::Month, 492, Some(0)),
        ])));
        settle(&mut rt);
        assert!(drawn(&rt, "492") && !drawn(&rt, "period before"), "no change to report from zero");
        press(&mut rt, "studio-window-7 days");
        assert!(drawn(&rt, "111") && drawn(&rt, "-50%"));
        press(&mut rt, "studio-window-12 months");
        assert!(drawn(&rt, "no streaming numbers"));
    }
}
