//! Studio's dialogs: picking files to upload, editing a release or a track, folders, and the
//! confirmations in front of everything that publishes or deletes.

use std::path::PathBuf;

use rune::{El, FileDialogOptions, ScrollSpec, TextEdit, TextStyle, Tx, col, el, icon, row, text, text_input};

use crate::app::{Notice, Ui};
use crate::local;
use crate::studio::{Change, FileStatus, Genre, LyricsStatus, MAX_GENRES, ROOT_FOLDER, ReleaseKind, Subject};
use crate::theme::{BODY, ICON_CLOSE, ICON_FOLDER, Palette, SMALL, TRACK};
use crate::ui::dialogs::{card, card_sized, danger_button, field_label, primary};
use crate::ui::settings_widgets as w;
use crate::ui::studio::StudioDialog;
use crate::ui::studio_pages::pick_cover;
use crate::widgets::{secondary_button, track_count};

pub(crate) fn dialog(s: &Ui, p: Palette, dialog: &StudioDialog) -> El {
    match dialog {
        StudioDialog::Upload { release } => upload(s, p, *release),
        StudioDialog::EditRelease => edit_release(s, p),
        StudioDialog::EditTrack { id } => edit_track(s, p, *id),
        StudioDialog::Lyrics { id } => lyrics(s, p, *id),
        StudioDialog::Folder { rename } => folder(s, p, *rename),
        StudioDialog::Move { item, title } => move_to(s, p, item, title),
        StudioDialog::Confirm(change) => confirm(s, p, change),
        StudioDialog::Publish => publish(s, p),
    }
}

/// Cancel and the dialog's own button.
fn footer(p: Palette, action: El) -> El {
    row().w_full().gap(12.0).items_end()
        .child(el().grow(1.0))
        .child(secondary_button(p, "Cancel", true, |s: &mut Ui, _: &mut Tx| s.close_dialog()))
        .child(action)
}

fn field(
    p: Palette,
    label: &str,
    key: &str,
    edit: &TextEdit,
    placeholder: &str,
    on: fn(&mut Ui) -> &mut TextEdit,
) -> El {
    col().w_full().gap(6.0)
        .child(field_label(label, p))
        .child(
            row().w_full().h(40.0).px(12.0).radius(8.0).fill(p.bg).border(1.0, p.border).center_y()
                .child(
                    text_input(edit, TextStyle::new(14.0, 400.0))
                        .key(key)
                        .single_line()
                        .grow(1.0)
                        .color(p.text)
                        .placeholder(placeholder, p.faint)
                        .on_edit(on)
                        .on_submit(|s: &mut Ui, _: &mut Tx| s.submit_studio_form()),
                ),
        )
}

fn problem(p: Palette, error: Option<&str>) -> Option<El> {
    error.map(|error| text(error.to_owned()).key("studio-problem").font(SMALL).color(p.danger).wrap())
}

fn kinds(p: Palette, selected: ReleaseKind, on: fn(&mut Ui, ReleaseKind)) -> El {
    col().w_full().gap(6.0)
        .child(field_label("Type", p))
        .child(w::segmented(p, ReleaseKind::ALL.map(|kind| {
            w::segment_item(p, &format!("studio-kind-{}", kind.label()), kind.label(), kind == selected)
                .on_press(move |s: &mut Ui| on(s, kind))
        })).w_full())
}

fn paragraph(p: Palette, body: impl Into<String>) -> El {
    text(body.into()).font(BODY).color(p.dim).wrap_anywhere()
}

fn upload(s: &Ui, p: Palette, release: Option<u64>) -> El {
    let studio = &s.studio;
    let draft = &studio.draft;
    let mut body = col().w_full().gap(14.0);
    if release.is_none() {
        body = body
            .child(field(p, "Release title", "studio-form-title", &studio.form.title, "Taken from your first file", |s| {
                &mut s.studio.form.title
            }))
            .child(kinds(p, draft.kind(), |s, kind| s.studio.draft.kind = Some(kind)));
    }
    let mut files = col().w_full().gap(2.0);
    for file in &draft.files {
        let item = file.item;
        files = files.child(
            row().key(format!("studio-file-{item}")).w_full().h(36.0).px(8.0).gap(10.0).center_y().radius(6.0)
                .child(text(file.title.clone()).font(TRACK).color(p.text).grow(1.0).min_w(0.0).truncate())
                .child(
                    el().key(format!("studio-file-{item}-remove")).role("button").label(format!("Remove {}", file.title))
                        .size(24.0, 24.0).radius(12.0).center().hover(p.card_hover).focusable(true)
                        .on_press(move |s: &mut Ui| s.studio.draft.files.retain(|file| file.item != item))
                        .child(icon(&ICON_CLOSE, 12.0).color(p.dim)),
                ),
        );
    }
    let mut list = col().w_full().gap(6.0).child(field_label("Files", p));
    list = if draft.files.is_empty() {
        list.child(paragraph(p, "WAV, FLAC and AIFF sound best. MP3, M4A and OGG work too, up to 5 GB each."))
    } else {
        list.child(col().w_full().max_h(180.0).shrink().min_h(0.0)
            .scroll(ScrollSpec { stick_bottom: false }).child(files))
    };
    body = body
        .child(list.child(row().gap(8.0)
            .child(secondary_button(p, "Add file…", true, |_: &mut Ui, tx: &mut Tx| {
                let options = FileDialogOptions { title: "Add a track".to_owned(), ..Default::default() }
                    .filter("Audio", local::EXTENSIONS);
                tx.open_file(options, |s: &mut Ui, result, _: &mut Tx| chosen(s, result.map_err(|error| error.to_string())));
            }).key("studio-add-file"))
            .child(secondary_button(p, "Add folder…", true, |_: &mut Ui, tx: &mut Tx| {
                let options = FileDialogOptions { title: "Add a folder of tracks".to_owned(), ..Default::default() };
                tx.open_folder(options, |s: &mut Ui, result, _: &mut Tx| chosen(s, result.map_err(|error| error.to_string())));
            }).key("studio-add-folder"))));
    if release.is_none() {
        let cover = draft.cover.as_ref().and_then(|path| path.file_name()).map(|name| name.to_string_lossy().into_owned());
        body = body.child(col().w_full().gap(6.0)
            .child(field_label("Cover", p))
            .child(row().w_full().gap(12.0).center_y()
                .child(secondary_button(p, "Choose image…", true, |_: &mut Ui, tx: &mut Tx| {
                    pick_cover(tx, Ui::studio_set_cover)
                }).key("studio-choose-cover"))
                .child(text(cover.unwrap_or_else(|| "Optional. JPEG or PNG, up to 10 MB.".to_owned()))
                    .font(SMALL).color(p.dim).grow(1.0).min_w(0.0).truncate_middle())))
            .child(paragraph(p, "The release stays a private draft until you publish it. Upload only music you have the rights to."));
    }
    let ready = studio.upload_ready(release).is_ok();
    let label = match draft.files.len() {
        0 => "Upload".to_owned(),
        count => format!("Upload {}", track_count(count as u64)),
    };
    let title = if release.is_some() { "Add tracks" } else { "New release" };
    card_sized(
        p,
        "studio-upload-dialog",
        title,
        500.0,
        body,
        footer(p, primary(p, &label, ready, "studio-upload-submit", |s: &mut Ui| s.submit_studio_upload())),
    )
}

/// The answer of the upload dialog's file or folder chooser.
fn chosen(s: &mut Ui, result: Result<Option<PathBuf>, String>) {
    match result {
        Ok(Some(path)) => s.studio_add_files(&[path]),
        Ok(None) => {}
        Err(error) => s.notice = Some(Notice::error(format!("The file chooser is unavailable: {error}"))),
    }
}

fn edit_release(s: &Ui, p: Palette) -> El {
    let form = &s.studio.form;
    let edit = s.studio.release_edit();
    let body = col().w_full().gap(14.0)
        .child(field(p, "Title", "studio-form-title", &form.title, "Release title", |s| &mut s.studio.form.title))
        .child(kinds(p, form.kind, |s, kind| s.studio.form.kind = kind))
        .child(field(p, "Release date", "studio-form-date", &form.date, "YYYY-MM-DD", |s| &mut s.studio.form.date))
        .child(field(p, "UPC", "studio-form-code", &form.code, "Optional", |s| &mut s.studio.form.code))
        .children(problem(p, edit.as_ref().err().copied()));
    let save = primary(p, "Save", edit.is_ok(), "studio-form-submit", |s: &mut Ui| s.submit_studio_form());
    card(p, "studio-edit-dialog", "Edit release", body, footer(p, save))
}

fn edit_track(s: &Ui, p: Palette, id: u64) -> El {
    let form = &s.studio.form;
    let edit = s.studio.track_edit(id);
    let body = col().w_full().gap(14.0)
        .child(field(p, "Title", "studio-form-title", &form.title, "Track title", |s| &mut s.studio.form.title))
        .child(row().w_full().gap(12.0)
            .child(el().grow(2.0).min_w(0.0)
                .child(field(p, "ISRC", "studio-form-code", &form.code, "Optional", |s| &mut s.studio.form.code)))
            .child(el().grow(1.0).min_w(0.0)
                .child(field(p, "BPM", "studio-form-bpm", &form.bpm, "—", |s| &mut s.studio.form.bpm))))
        .child(genres(s, p, id))
        .child(w::toggle_row(p, "studio-form-explicit", "Explicit", None, form.explicit, |s: &mut Ui| {
            s.studio.form.explicit = !s.studio.form.explicit
        }))
        .children(problem(p, edit.as_ref().err().copied()));
    let save = primary(p, "Save", edit.is_ok(), "studio-form-submit", |s: &mut Ui| s.submit_studio_form());
    card_sized(p, "studio-track-dialog", "Edit track", 520.0, body, footer(p, save))
}

/// The genre picker: every genre TIDAL offers, with the track's own marked. One the track has
/// but TIDAL no longer offers is listed too, so it can be taken off.
fn genres(s: &Ui, p: Palette, id: u64) -> El {
    let studio = &s.studio;
    let picked = &studio.form.genres;
    let own = studio.track(id).map(|track| track.genres.as_slice()).unwrap_or_default();
    let retired = own.iter().filter(|genre| studio.genres.iter().all(|offered| offered.id != genre.id));
    let chip = |genre: &Genre| {
        let on = picked.contains(&genre.id);
        let enabled = on || picked.len() < MAX_GENRES;
        let toggle = genre.id.clone();
        let mut chip = el().key(format!("studio-genre-{}", genre.id)).role("checkbox").label(genre.name.clone())
            .h(28.0).px(12.0).radius(14.0).center().focusable(enabled).disabled(!enabled)
            .fill(if on { p.accent } else { p.bg })
            .border(1.0, p.border)
            .child(text(genre.name.clone()).font(SMALL).color(match (on, enabled) {
                (true, _) => p.accent_ink,
                (false, true) => p.dim,
                (false, false) => p.faint,
            }));
        if enabled {
            chip = chip.on_press(move |s: &mut Ui| s.toggle_studio_genre(&toggle));
        }
        chip
    };
    let chips: Vec<El> = studio.genres.iter().chain(retired).map(chip).collect();
    col().w_full().gap(6.0)
        .child(field_label(&format!("Genres · {} of {MAX_GENRES}", picked.len()), p))
        .child(row().w_full().gap(6.0).flex_wrap().children(chips))
}

fn lyrics(s: &Ui, p: Palette, id: u64) -> El {
    let studio = &s.studio;
    let Some(track) = studio.track(id) else { return el() };
    let release = studio.open.unwrap_or_default();
    let saved = track.lyrics.as_ref();
    let status = saved.map(|lyrics| lyrics.status);
    let mut body = col().w_full().gap(12.0).child(text(track.title.clone()).font(TRACK).color(p.dim).truncate());
    if status == Some(LyricsStatus::Working) {
        body = body.child(paragraph(p, "TIDAL is transcribing this track. The lyrics appear here when it is done."));
        let close = row().w_full().items_end()
            .child(el().grow(1.0))
            .child(secondary_button(p, "Close", true, |s: &mut Ui, _: &mut Tx| s.close_dialog()));
        return card_sized(p, "studio-lyrics-dialog", "Lyrics", 560.0, body, close);
    }
    let editor = text_input(&studio.form.lyrics, TextStyle::new(14.0, 400.0))
        .key("studio-form-lyrics")
        .w_full()
        .color(p.text)
        .placeholder("Write or paste the lyrics", p.faint)
        .on_edit(|s: &mut Ui| &mut s.studio.form.lyrics)
        // Return submits a field unless told otherwise; in lyrics it breaks the line.
        .on_submit(|s: &mut Ui, _: &mut Tx| {
            s.studio.form.lyrics.insert("\n");
        });
    body = body
        .child(col().w_full().padding(12.0).radius(8.0).fill(p.bg).border(1.0, p.border)
            .child(rune::auto_grow(editor, 8, 18)))
        .child(text("For synced lyrics, start every line with its time, like [00:12.50].").font(SMALL).color(p.faint).wrap());
    let edit = studio.lyrics_edit(id);
    // An empty editor is where everyone starts, not a mistake.
    if !studio.form.lyrics.text.trim().is_empty() {
        body = body.children(problem(p, edit.as_ref().err().copied()));
    } else if status == Some(LyricsStatus::Failed) {
        body = body.child(paragraph(p, "TIDAL could not transcribe this track. Write the lyrics yourself or try again."));
    }
    let mut actions = row().w_full().gap(12.0).items_end();
    match saved {
        Some(lyrics) if status == Some(LyricsStatus::Ready) => {
            let delete = Change::DeleteLyrics { release, id, lyrics: lyrics.id.clone() };
            actions = actions.child(secondary_button(p, "Delete lyrics", true, move |s: &mut Ui, _: &mut Tx| {
                s.open_studio_dialog(StudioDialog::Confirm(delete.clone()))
            }).key("studio-lyrics-delete"));
        }
        // Transcribing would replace what is typed here, so it is offered for an empty editor.
        _ => {
            let ready = track.status == FileStatus::Ready && studio.form.lyrics.text.trim().is_empty();
            let transcribe = Change::Transcribe { release, id, failed: saved.map(|lyrics| lyrics.id.clone()) };
            actions = actions.child(secondary_button(p, "Transcribe with TIDAL", ready, move |s: &mut Ui, _: &mut Tx| {
                s.studio_change(transcribe.clone())
            }).key("studio-lyrics-transcribe"));
        }
    }
    let save = primary(p, "Save", edit.is_ok(), "studio-form-submit", |s: &mut Ui| s.submit_studio_form());
    let actions = actions
        .child(el().grow(1.0))
        .child(secondary_button(p, "Cancel", true, |s: &mut Ui, _: &mut Tx| s.close_dialog()))
        .child(save);
    card_sized(p, "studio-lyrics-dialog", "Lyrics", 560.0, body, actions)
}

fn folder(s: &Ui, p: Palette, rename: bool) -> El {
    let form = &s.studio.form;
    let (title, label) = if rename { ("Rename folder", "Rename") } else { ("New folder", "Create") };
    let body = field(p, "Name", "studio-form-title", &form.title, "Folder name", |s| &mut s.studio.form.title);
    let named = !form.title.text.trim().is_empty();
    let save = primary(p, label, named, "studio-form-submit", |s: &mut Ui| s.submit_studio_form());
    card(p, "studio-folder-dialog", title, body, footer(p, save))
}

/// The folders beside the item, and the top when a folder is open.
fn move_to(s: &Ui, p: Palette, item: &str, title: &str) -> El {
    let studio = &s.studio;
    let mut places: Vec<(String, String)> = Vec::new();
    if !studio.at_root() {
        places.push((ROOT_FOLDER.to_owned(), "Studio (top level)".to_owned()));
    }
    places.extend(studio.entries.iter().filter(|entry| entry.item != item).filter_map(|entry| match &entry.subject {
        Subject::Folder(folder) => Some((folder.id.clone(), folder.name.clone())),
        Subject::Release(_) => None,
    }));
    let mut body = col().w_full().gap(4.0).child(paragraph(p, format!("Move “{title}” to:")));
    if places.is_empty() {
        body = body.child(paragraph(p, "There are no other folders here. Create one first."));
    }
    let mut list = col().w_full().gap(2.0);
    for (folder, name) in places {
        let change = Change::MoveEntry { item: item.to_owned(), folder: folder.clone() };
        list = list.child(
            row().key(format!("studio-place-{folder}")).role("button").label(name.clone())
                .w_full().h(40.0).px(10.0).gap(10.0).center_y().radius(6.0).hover(p.card_hover).focusable(true)
                .on_press(move |s: &mut Ui| s.studio_change(change.clone()))
                .child(icon(&ICON_FOLDER, 16.0).color(p.dim))
                .child(text(name).font(TRACK).color(p.text).truncate()),
        );
    }
    body = body.child(col().w_full().max_h(260.0).shrink().min_h(0.0).scroll(ScrollSpec { stick_bottom: false }).child(list));
    let close = row().w_full().items_end()
        .child(el().grow(1.0))
        .child(secondary_button(p, "Cancel", true, |s: &mut Ui, _: &mut Tx| s.close_dialog()));
    card(p, "studio-move-dialog", "Move to folder", body, close)
}

fn confirm(s: &Ui, p: Palette, change: &Change) -> El {
    let studio = &s.studio;
    let release = studio.detail.as_ref().map(|detail| detail.release.title.as_str()).unwrap_or_default();
    let paid = studio.detail.as_ref().is_some_and(|detail| detail.release.paid);
    let (title, label, body, sold) = match change {
        Change::DeleteRelease(_) => (
            "Delete release",
            "Delete",
            format!("This permanently deletes “{release}” and every track on it from TIDAL. It can't be undone."),
            paid,
        ),
        Change::DeleteTrack { id, .. } => (
            "Delete track",
            "Delete",
            format!(
                "This permanently deletes “{}” from TIDAL. It can't be undone.",
                studio.track(*id).map(|track| track.title.as_str()).unwrap_or_default()
            ),
            paid,
        ),
        Change::DeleteLyrics { id, .. } => (
            "Delete lyrics",
            "Delete",
            format!(
                "This deletes the lyrics of “{}” from TIDAL, with their timing. It can't be undone.",
                studio.track(*id).map(|track| track.title.as_str()).unwrap_or_default()
            ),
            false,
        ),
        // TIDAL deletes what is inside along with the folder.
        Change::DeleteFolder(_) => (
            "Delete folder and its contents",
            "Delete everything",
            format!(
                "Everything in “{}” is deleted from TIDAL too, including its releases{}. It can't be undone. \
                 To keep them, move them out first.",
                studio.folder_name.as_deref().unwrap_or("this folder"),
                match studio.entries.len() {
                    0 => String::new(),
                    1 => " (1 item)".to_owned(),
                    count => format!(" ({count} items)"),
                }
            ),
            studio.entries.iter().any(|entry| match entry.subject {
                Subject::Release(id) => studio.releases.iter().any(|release| release.id == id && release.paid),
                Subject::Folder(_) => false,
            }),
        ),
        _ => (
            "Unpublish release",
            "Unpublish",
            format!("“{release}” won't be available to everyone on TIDAL anymore. It goes back to being a draft."),
            false,
        ),
    };
    let mut content = col().w_full().gap(12.0).child(paragraph(p, body));
    if sold {
        content = content.child(paragraph(p, "People who bought it won't be able to stream or download it again."));
    }
    let change = change.clone();
    let action = danger_button(p, label, true, "studio-confirm", move |s: &mut Ui| s.studio_change(change.clone()));
    card(p, "studio-confirm-dialog", title, content, footer(p, action))
}

fn publish(s: &Ui, p: Palette) -> El {
    let Some(detail) = &s.studio.detail else { return el() };
    let (id, paid) = (detail.release.id, detail.release.paid);
    let blocker = detail.publish_blocker();
    let mut body = col().w_full().gap(12.0)
        .child(text(detail.release.title.clone()).font(TRACK).color(p.text).wrap_anywhere());
    body = match blocker {
        Some(blocker) => body.children(problem(p, Some(blocker))),
        None if paid => body.child(paragraph(p, "Your release will be public on TIDAL. People pay to listen.")),
        None => body.child(paragraph(p, "Your release will be public on TIDAL. People can listen for free.")),
    };
    let action = primary(p, "Publish on TIDAL", blocker.is_none(), "studio-publish-submit", move |s: &mut Ui| {
        s.studio_change(Change::Publish { id, free: !paid })
    });
    card(p, "studio-publish-dialog", "Publish on TIDAL", body, footer(p, action))
}
