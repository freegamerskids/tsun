//! Studio's state and actions: the user's own releases and folders, the open release, the
//! insights, the uploads in flight and the fields of the Studio dialogs. The pages are drawn by
//! [`crate::ui::studio_pages`] and the dialogs by [`crate::ui::studio_dialogs`]; the requests are
//! [`crate::studio`]'s, run on the worker.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use rune::{TextEdit, Tx, Waker};

use crate::app::{Cmd, Notice, Page, SearchState, Ui};
use crate::history::Route;
use crate::local;
use crate::studio::{
    Change, Entry, Event, Genre, Insights, LyricsStatus, LyricsText, MAX_GENRES, ROOT_FOLDER, Release,
    ReleaseDetail, ReleaseEdit, ReleaseKind, Request, StudioTrack, Subject, TrackEdit, Window,
};
use crate::studio_upload::{Batch, IMAGE_EXTENSIONS, Progress, Source, Stage, Target, Uploader};
use crate::ui::dialogs::Dialog;

const WORKER_GONE: &str = "The TIDAL worker is not running.";
/// How often an open release is asked for again while TIDAL processes its tracks, in seconds,
/// and how many times: a draft whose upload was abandoned never becomes ready.
const RECHECK_SECS: f64 = 5.0;
const RECHECKS: u32 = 120;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum StudioTab {
    #[default]
    Uploads,
    Insights,
}

/// Which releases the uploads grid shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum Shown {
    /// The open folder, as it is organised.
    #[default]
    All,
    /// Every published release, whatever folder it is in.
    Published,
    /// Every unpublished one.
    Drafts,
}

impl Shown {
    pub(crate) const ALL: [Shown; 3] = [Shown::All, Shown::Published, Shown::Drafts];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Shown::All => "All",
            Shown::Published => "Published",
            Shown::Drafts => "Drafts",
        }
    }
}

/// One card of the uploads grid, as indices into the state's lists. `entry` is the card's place
/// in the open folder, when that is what is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Card {
    Folder { entry: usize },
    Release { release: usize, entry: Option<usize> },
}

/// One batch of files on its way to TIDAL, as the page lists it.
pub(crate) struct Upload {
    pub(crate) id: u64,
    pub(crate) title: String,
    /// The release the files go to, once it exists.
    pub(crate) release: Option<u64>,
    pub(crate) items: Vec<(Source, Stage)>,
    pub(crate) finished: bool,
    pub(crate) error: Option<String>,
    /// Whether the batch brings a cover too.
    cover: bool,
    cancel: Arc<AtomicBool>,
}

impl Upload {
    pub(crate) fn done(&self) -> usize {
        self.items.iter().filter(|(_, stage)| *stage == Stage::Done).count()
    }

    fn clean(&self) -> bool {
        self.error.is_none() && self.done() == self.items.len()
    }
}

/// An open Studio dialog. The fields it edits are in [`StudioState::form`] and
/// [`StudioState::draft`].
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum StudioDialog {
    /// Picks files for a new release, or for the release named here.
    Upload { release: Option<u64> },
    EditRelease,
    EditTrack { id: u64 },
    Lyrics { id: u64 },
    /// Names a new folder, or renames the open one.
    Folder { rename: bool },
    Move { item: String, title: String },
    /// Asks before `change` is made.
    Confirm(Change),
    Publish,
}

/// The files and fields of the upload dialog.
#[derive(Default)]
pub(crate) struct Draft {
    pub(crate) files: Vec<Source>,
    /// `None` follows the number of files, as TIDAL's own uploader does.
    pub(crate) kind: Option<ReleaseKind>,
    pub(crate) cover: Option<PathBuf>,
}

impl Draft {
    pub(crate) fn kind(&self) -> ReleaseKind {
        self.kind.unwrap_or_else(|| ReleaseKind::for_tracks(self.files.len()))
    }
}

/// The text fields the Studio dialogs share.
pub(crate) struct Form {
    pub(crate) title: TextEdit,
    pub(crate) date: TextEdit,
    /// A release's UPC or a track's ISRC.
    pub(crate) code: TextEdit,
    pub(crate) bpm: TextEdit,
    pub(crate) kind: ReleaseKind,
    pub(crate) explicit: bool,
    /// The ids of the genres picked for a track.
    pub(crate) genres: Vec<String>,
    pub(crate) lyrics: TextEdit,
}

impl Default for Form {
    fn default() -> Self {
        Form {
            title: TextEdit::new(""),
            date: TextEdit::new(""),
            code: TextEdit::new(""),
            bpm: TextEdit::new(""),
            kind: ReleaseKind::default(),
            explicit: false,
            genres: Vec::new(),
            lyrics: TextEdit::new(""),
        }
    }
}

#[derive(Default)]
pub(crate) struct StudioState {
    /// Bumped whenever a list a page draws changes: the pages' row version.
    pub(crate) rev: u64,
    pub(crate) tab: StudioTab,
    pub(crate) shown: Shown,
    pub(crate) releases: Vec<Release>,
    pub(crate) releases_state: SearchState,
    /// The open folder ([`ROOT_FOLDER`] at the top), its name and what it holds.
    pub(crate) folder: String,
    pub(crate) folder_name: Option<String>,
    pub(crate) entries: Vec<Entry>,
    pub(crate) entries_state: SearchState,
    /// The grid's cards, derived from the lists above.
    pub(crate) cards: Rc<[Card]>,
    /// The release whose page is open.
    pub(crate) open: Option<u64>,
    pub(crate) detail: Option<ReleaseDetail>,
    pub(crate) detail_state: SearchState,
    pub(crate) insights: Vec<Insights>,
    pub(crate) insights_state: SearchState,
    pub(crate) window: Window,
    /// The genres a track can be given, once a track was edited.
    pub(crate) genres: Vec<Genre>,
    pub(crate) uploads: Vec<Upload>,
    pub(crate) draft: Draft,
    pub(crate) form: Form,
    uploader: Option<Uploader>,
    progress: Option<Receiver<Progress>>,
    next_id: u64,
    /// A link for the clipboard, which only `poll` can reach.
    copy: Option<String>,
    recheck_at: Option<f64>,
    rechecks: u32,
    /// The release a cover was just uploaded for: TIDAL shows none until it has processed it.
    new_cover: Option<u64>,
}

impl StudioState {
    pub(crate) fn start(&mut self, worker: Sender<Cmd>, waker: Waker) {
        let (tx, rx) = mpsc::channel();
        self.uploader = Some(Uploader::start(worker, tx, waker));
        self.progress = Some(rx);
    }

    /// Forgets the account: everything loaded, and every upload still running.
    pub(crate) fn reset(&mut self) {
        for upload in &self.uploads {
            upload.cancel.store(true, Ordering::Relaxed);
        }
        *self = StudioState {
            uploader: self.uploader.take(),
            progress: self.progress.take(),
            next_id: self.next_id,
            rev: self.rev.wrapping_add(1),
            ..StudioState::default()
        };
    }

    fn fresh_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Rebuilds the grid after a list or the filter changed. Folders come first; inside each
    /// group TIDAL's order (newest first) stays.
    fn rebuild(&mut self) {
        self.rev = self.rev.wrapping_add(1);
        self.cards = match self.shown {
            Shown::All => {
                let folders = self.entries.iter().enumerate().filter_map(|(entry, item)| {
                    matches!(item.subject, Subject::Folder(_)).then_some(Card::Folder { entry })
                });
                let releases = self.entries.iter().enumerate().filter_map(|(entry, item)| {
                    let Subject::Release(id) = item.subject else { return None };
                    let release = self.releases.iter().position(|release| release.id == id)?;
                    Some(Card::Release { release, entry: Some(entry) })
                });
                folders.chain(releases).collect()
            }
            Shown::Published | Shown::Drafts => {
                let published = self.shown == Shown::Published;
                (0..self.releases.len())
                    .filter(|&release| self.releases[release].published == published)
                    .map(|release| Card::Release { release, entry: None })
                    .collect()
            }
        };
    }

    pub(crate) fn at_root(&self) -> bool {
        self.folder == ROOT_FOLDER
    }

    /// Whether TIDAL is still processing something the open release shows.
    fn processing(&self) -> bool {
        self.detail.as_ref().is_some_and(|detail| {
            detail.tracks.iter().any(StudioTrack::pending)
                || (detail.release.cover.is_none() && self.new_cover == Some(detail.release.id))
        })
    }

    /// The open release's track with `id`.
    pub(crate) fn track(&self, id: u64) -> Option<&StudioTrack> {
        self.detail.as_ref()?.tracks.iter().find(|track| track.id == id)
    }

    pub(crate) fn insight(&self) -> Option<&Insights> {
        self.insights.iter().find(|insights| insights.window == self.window)
    }

    /// The change the release form describes, or what is wrong with it.
    pub(crate) fn release_edit(&self) -> Result<ReleaseEdit, &'static str> {
        let Some(detail) = &self.detail else { return Err("The release is not loaded.") };
        let release = &detail.release;
        let title = required_title(&self.form.title.text)?;
        let date = self.form.date.text.trim();
        if !date.is_empty() && !valid_date(date) {
            return Err("The release date must be a real date, written YYYY-MM-DD.");
        }
        let upc = self.form.code.text.trim();
        if !upc.is_empty() && !(matches!(upc.len(), 12 | 13) && upc.bytes().all(|byte| byte.is_ascii_digit())) {
            return Err("A UPC is 12 or 13 digits.");
        }
        Ok(ReleaseEdit {
            title: changed(title, &release.title),
            kind: (self.form.kind != release.kind).then_some(self.form.kind),
            release_date: changed(date, release.release_date.as_deref().unwrap_or_default())
                .filter(|date| !date.is_empty()),
            upc: changed(upc, release.upc.as_deref().unwrap_or_default()),
        })
    }

    /// The change the track form describes, or what is wrong with it.
    pub(crate) fn track_edit(&self, id: u64) -> Result<TrackEdit, &'static str> {
        let Some(track) = self.track(id) else { return Err("The track is gone.") };
        let title = required_title(&self.form.title.text)?;
        let isrc = self.form.code.text.trim().to_ascii_uppercase();
        if !isrc.is_empty() && !valid_isrc(&isrc) {
            return Err("An ISRC looks like USRC17607839: 2 letters, 3 letters or digits, 7 digits.");
        }
        let bpm = match self.form.bpm.text.trim() {
            "" => None,
            text => match text.parse::<f64>() {
                Ok(bpm) if (1.0..1000.0).contains(&bpm) => Some(bpm),
                _ => return Err("The BPM must be a number between 1 and 999."),
            },
        };
        Ok(TrackEdit {
            title: changed(title, &track.title),
            explicit: (self.form.explicit != track.explicit).then_some(self.form.explicit),
            isrc: changed(&isrc, track.isrc.as_deref().unwrap_or_default()),
            bpm: bpm.filter(|&bpm| track.bpm != Some(bpm)),
            genres: {
                let same = self.form.genres.len() == track.genres.len()
                    && track.genres.iter().all(|genre| self.form.genres.contains(&genre.id));
                (!same).then(|| self.form.genres.clone())
            },
        })
    }

    /// The lyrics the editor holds, `None` when they are what the track already has, or what is
    /// wrong with them.
    pub(crate) fn lyrics_edit(&self, id: u64) -> Result<Option<LyricsText>, &'static str> {
        let Some(track) = self.track(id) else { return Err("The track is gone.") };
        let text = LyricsText::parse(&self.form.lyrics.text)?;
        let saved = track.lyrics.as_ref().map(|lyrics| LyricsText::parse(&lyrics.body));
        Ok((saved != Some(Ok(text.clone()))).then_some(text))
    }

    /// The upload the dialog describes, or what it still needs.
    pub(crate) fn upload_ready(&self, release: Option<u64>) -> Result<(), &'static str> {
        if self.draft.files.is_empty() {
            return Err("Add at least one audio file.");
        }
        if release.is_none() {
            required_title(&self.form.title.text)?;
        }
        if self.draft.files.iter().any(|file| file.title.chars().count() > 255) {
            return Err("A file's title is longer than TIDAL's 255 characters.");
        }
        Ok(())
    }
}

fn required_title(text: &str) -> Result<&str, &'static str> {
    let title = text.trim();
    match title.chars().count() {
        0 => Err("A title is required."),
        1..=255 => Ok(title),
        _ => Err("A title can have at most 255 characters."),
    }
}

fn changed(new: &str, old: &str) -> Option<String> {
    (new != old).then(|| new.to_owned())
}

/// Whether `text` is a calendar date written `YYYY-MM-DD`.
fn valid_date(text: &str) -> bool {
    let shaped = text.len() == 10
        && text.bytes().enumerate().all(|(index, byte)| match index {
            4 | 7 => byte == b'-',
            _ => byte.is_ascii_digit(),
        });
    if !shaped {
        return false;
    }
    let number = |range: std::ops::Range<usize>| text[range].parse::<u32>().unwrap_or(0);
    let (year, month, day) = (number(0..4), number(5..7), number(8..10));
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => 0,
    };
    year > 0 && (1..=days).contains(&day)
}

fn valid_isrc(text: &str) -> bool {
    text.len() == 12
        && text.bytes().enumerate().all(|(index, byte)| match index {
            0 | 1 => byte.is_ascii_uppercase(),
            2..=4 => byte.is_ascii_uppercase() || byte.is_ascii_digit(),
            _ => byte.is_ascii_digit(),
        })
}

/// Whether `path` is an image TIDAL takes as a cover.
fn is_image(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| IMAGE_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str()))
}

impl Ui {
    // -----------------------------------------------------------------------------------------
    // Loading

    fn studio_send(&mut self, request: Request) -> bool {
        let sent = self.cmd_tx.send(Cmd::Studio(request)).is_ok();
        if !sent {
            self.notice = Some(Notice::error(WORKER_GONE));
        }
        sent
    }

    /// Loads the uploads page at `folder`, keeping what is already shown while it refreshes.
    pub(crate) fn load_studio(&mut self, folder: &str) {
        let studio = &mut self.studio;
        if studio.folder != folder {
            // The name is known when the folder was opened from its card.
            studio.folder_name = studio.entries.iter().find_map(|entry| match &entry.subject {
                Subject::Folder(known) if known.id == folder => Some(known.name.clone()),
                _ => None,
            });
            studio.folder = folder.to_owned();
            studio.entries.clear();
            studio.entries_state = SearchState::Idle;
            studio.shown = Shown::All;
            studio.rebuild();
        }
        if folder != ROOT_FOLDER {
            studio.tab = StudioTab::Uploads;
        }
        if studio.entries_state != SearchState::Done {
            studio.entries_state = SearchState::Searching;
        }
        if studio.releases_state != SearchState::Done {
            studio.releases_state = SearchState::Searching;
        }
        let insights = studio.tab == StudioTab::Insights;
        if self.studio_send(Request::Releases) {
            self.studio_send(Request::Folder(folder.to_owned()));
            if insights {
                self.load_insights();
            }
        }
    }

    pub(crate) fn load_studio_release(&mut self, id: u64) {
        let studio = &mut self.studio;
        if studio.open != Some(id) {
            studio.open = Some(id);
            // The header fills in from the grid's own copy at once.
            studio.detail = studio
                .releases
                .iter()
                .find(|release| release.id == id)
                .map(|release| ReleaseDetail { release: release.clone(), tracks: Vec::new() });
            studio.detail_state = SearchState::Searching;
            studio.rev = studio.rev.wrapping_add(1);
        } else if studio.detail_state != SearchState::Done {
            studio.detail_state = SearchState::Searching;
        }
        studio.recheck_at = None;
        studio.rechecks = 0;
        self.studio_send(Request::Release(id));
    }

    fn load_insights(&mut self) {
        if self.studio.insights_state != SearchState::Done {
            self.studio.insights_state = SearchState::Searching;
        }
        self.studio_send(Request::Insights);
    }

    /// Re-fetches whichever Studio page is open.
    pub(crate) fn refresh_studio(&mut self) {
        match (self.page, self.studio.open) {
            (Page::StudioRelease, Some(id)) => self.load_studio_release(id),
            (Page::Studio, _) => {
                let folder = self.studio.folder.clone();
                self.load_studio(&folder);
            }
            _ => {}
        }
    }

    pub(crate) fn set_studio_tab(&mut self, tab: StudioTab) {
        self.studio.tab = tab;
        self.studio.rev = self.studio.rev.wrapping_add(1);
        if tab == StudioTab::Insights {
            self.load_insights();
        }
    }

    pub(crate) fn set_studio_shown(&mut self, shown: Shown) {
        self.studio.shown = shown;
        self.studio.rebuild();
    }

    pub(crate) fn set_studio_window(&mut self, window: Window) {
        self.studio.window = window;
        self.studio.rev = self.studio.rev.wrapping_add(1);
    }

    // -----------------------------------------------------------------------------------------
    // Answers

    pub(crate) fn apply_studio(&mut self, event: Event) {
        let studio = &mut self.studio;
        match event {
            Event::Releases(Ok(releases)) => {
                studio.releases = releases;
                studio.releases_state = SearchState::Done;
                studio.rebuild();
            }
            Event::Releases(Err(error)) => studio.releases_state = SearchState::Failed(error),
            Event::Folder { id, result } if id == studio.folder => match result {
                Ok(listing) => {
                    studio.folder_name = listing.name;
                    studio.entries = listing.entries;
                    studio.entries_state = SearchState::Done;
                    studio.rebuild();
                }
                Err(error) => studio.entries_state = SearchState::Failed(error),
            },
            Event::Release { id, result } if studio.open == Some(id) => match result {
                Ok(detail) => {
                    // A transcription that finishes while its editor is open fills it in; what
                    // the user typed is never replaced.
                    let transcribing = |studio: &StudioState, id| {
                        let lyrics = studio.track(id).and_then(|track| track.lyrics.as_ref());
                        lyrics.is_some_and(|lyrics| lyrics.status == LyricsStatus::Working)
                    };
                    let waiting = match self.dialog {
                        Some(Dialog::Studio(StudioDialog::Lyrics { id })) if transcribing(studio, id) => Some(id),
                        _ => None,
                    };
                    studio.detail = Some(detail);
                    if let Some(id) = waiting
                        && let Some(lyrics) = studio.track(id).and_then(|track| track.lyrics.as_ref())
                    {
                        studio.form.lyrics = TextEdit::new(lyrics.body.clone());
                    }
                    studio.detail_state = SearchState::Done;
                    studio.rev = studio.rev.wrapping_add(1);
                }
                // A background recheck that fails keeps the page as it was.
                Err(error) if studio.detail_state != SearchState::Done => {
                    studio.detail_state = SearchState::Failed(error);
                }
                Err(_) => {}
            },
            // The page moved on while the answer was on its way.
            Event::Folder { .. } | Event::Release { .. } => {}
            Event::Insights(Ok(insights)) => {
                studio.insights = insights;
                studio.insights_state = SearchState::Done;
                studio.rev = studio.rev.wrapping_add(1);
            }
            Event::Insights(Err(error)) => studio.insights_state = SearchState::Failed(error),
            Event::Genres(Ok(genres)) => studio.genres = genres,
            Event::Genres(Err(error)) => {
                self.notice = Some(Notice::error(format!("Could not load the genres: {error}")));
            }
            Event::Changed { change, result } => self.studio_changed(change, result),
            Event::ShareLink(Ok(link)) => {
                studio.copy = Some(link);
                self.notice = Some(Notice::info(
                    "Listen link copied to the clipboard. Anyone who has it can listen.",
                ));
            }
            Event::ShareLink(Err(error)) => {
                self.notice = Some(Notice::error(format!("Could not create the link: {error}")));
            }
        }
    }

    fn studio_changed(&mut self, change: Change, result: Result<(), String>) {
        match result {
            Ok(()) => {
                if let Some(done) = change.done() {
                    self.notice = Some(Notice::info(done));
                }
            }
            Err(error) => {
                self.notice = Some(Notice::error(format!("Could not {}: {error}", change.verb())));
                // Refused lyrics go back into the editor: they may be the only copy.
                if let Change::SaveLyrics { release, id, text: LyricsText::Plain(text) | LyricsText::Synced(text), .. } = change
                    && self.dialog.is_none()
                    && self.page == Page::StudioRelease
                    && self.studio.open == Some(release)
                {
                    self.open_studio_dialog(StudioDialog::Lyrics { id });
                    self.studio.form.lyrics = TextEdit::new(text);
                }
                // A reorder already shows on the page; reading the release puts it back.
                self.refresh_studio();
                return;
            }
        }
        match &change {
            Change::MoveTrack { .. } => {}
            Change::DeleteRelease(id) => {
                self.studio.releases.retain(|release| release.id != *id);
                self.studio.rebuild();
                self.leave_deleted(self.page == Page::StudioRelease && self.studio.open == Some(*id));
            }
            Change::DeleteFolder(id) => {
                self.leave_deleted(self.page == Page::Studio && self.studio.folder == *id);
            }
            _ => self.refresh_studio(),
        }
    }

    /// After a deletion: away from the page of what is gone, else refresh the one that is open.
    fn leave_deleted(&mut self, gone: bool) {
        if gone {
            self.studio.open = None;
            self.studio.detail = None;
            self.navigate(Route::Studio);
        } else {
            self.refresh_studio();
        }
    }

    // -----------------------------------------------------------------------------------------
    // Changes

    /// Sends `change` and closes the dialog that asked for it.
    pub(crate) fn studio_change(&mut self, change: Change) {
        if self.studio_send(Request::Change(change)) {
            self.close_dialog();
        }
    }

    pub(crate) fn studio_share(&mut self, id: u64) {
        self.studio_send(Request::ShareLink(id));
    }

    /// Moves the open release's track `id` one place up or down, at once on the page and then
    /// on TIDAL; a refusal re-reads the release.
    pub(crate) fn studio_move_track(&mut self, id: u64, down: bool) {
        let Some(detail) = &mut self.studio.detail else { return };
        let Some(from) = detail.tracks.iter().position(|track| track.id == id) else { return };
        let to = if down { from + 1 } else { from.wrapping_sub(1) };
        if to >= detail.tracks.len() {
            return;
        }
        detail.tracks.swap(from, to);
        let release = detail.release.id;
        self.studio.rev = self.studio.rev.wrapping_add(1);
        self.studio_send(Request::Change(Change::MoveTrack { release, id, position: to + 1 }));
    }

    /// Plays the open release from track `id` (or from the top).
    pub(crate) fn studio_play(&mut self, id: Option<u64>) {
        let Some(detail) = &self.studio.detail else { return };
        let tracks = detail.playable();
        let start = id.and_then(|id| tracks.iter().position(|track| track.id == id)).unwrap_or(0);
        self.play_tracks(tracks, start);
    }

    // -----------------------------------------------------------------------------------------
    // Dialogs

    pub(crate) fn open_studio_dialog(&mut self, dialog: StudioDialog) {
        self.menu = None;
        let studio = &mut self.studio;
        let mut form = Form::default();
        match &dialog {
            StudioDialog::Upload { .. } => studio.draft = Draft::default(),
            StudioDialog::EditRelease => {
                let Some(detail) = &studio.detail else { return };
                let release = &detail.release;
                form.title = TextEdit::new(release.title.clone());
                form.date = TextEdit::new(release.release_date.clone().unwrap_or_default());
                form.code = TextEdit::new(release.upc.clone().unwrap_or_default());
                form.kind = release.kind;
            }
            StudioDialog::EditTrack { id } => {
                let Some(track) = studio.track(*id) else { return };
                form.title = TextEdit::new(track.title.clone());
                form.code = TextEdit::new(track.isrc.clone().unwrap_or_default());
                form.bpm = TextEdit::new(track.bpm.map(|bpm| bpm.to_string()).unwrap_or_default());
                form.explicit = track.explicit;
                form.genres = track.genres.iter().map(|genre| genre.id.clone()).collect();
                if studio.genres.is_empty() {
                    let _ = self.cmd_tx.send(Cmd::Studio(Request::Genres));
                }
            }
            StudioDialog::Lyrics { id } => {
                let Some(track) = studio.track(*id) else { return };
                let body = track.lyrics.as_ref().map(|lyrics| lyrics.body.clone()).unwrap_or_default();
                form.lyrics = TextEdit::new(body);
                form.lyrics.focused = true;
            }
            StudioDialog::Folder { rename: true } => {
                form.title = TextEdit::new(studio.folder_name.clone().unwrap_or_default());
            }
            _ => {}
        }
        form.title.focused = !matches!(dialog, StudioDialog::Upload { .. } | StudioDialog::Lyrics { .. });
        studio.form = form;
        self.dialog = Some(Dialog::Studio(dialog));
    }

    /// Picks genre `id` for the track being edited, or drops it; a fourth is not taken.
    pub(crate) fn toggle_studio_genre(&mut self, id: &str) {
        let genres = &mut self.studio.form.genres;
        if let Some(index) = genres.iter().position(|picked| picked == id) {
            genres.remove(index);
        } else if genres.len() < MAX_GENRES {
            genres.push(id.to_owned());
        }
    }

    /// The submit button (or Enter) of the edit and folder dialogs. A form that is not valid
    /// stays open; one that changes nothing just closes.
    pub(crate) fn submit_studio_form(&mut self) {
        let Some(Dialog::Studio(dialog)) = &self.dialog else { return };
        let change = match dialog {
            StudioDialog::EditRelease => {
                let (Ok(edit), Some(id)) = (self.studio.release_edit(), self.studio.open) else { return };
                (!edit.is_empty()).then_some(Change::EditRelease { id, edit })
            }
            StudioDialog::EditTrack { id } => {
                let (Ok(edit), Some(release)) = (self.studio.track_edit(*id), self.studio.open) else { return };
                (!edit.is_empty()).then_some(Change::EditTrack { release, id: *id, edit })
            }
            StudioDialog::Lyrics { id } => {
                let (Ok(text), Some(release)) = (self.studio.lyrics_edit(*id), self.studio.open) else { return };
                let lyrics = self.studio.track(*id).and_then(|track| track.lyrics.as_ref());
                let lyrics = lyrics.map(|lyrics| lyrics.id.clone());
                text.map(|text| Change::SaveLyrics { release, id: *id, lyrics, text })
            }
            StudioDialog::Folder { rename } => {
                let Ok(name) = required_title(&self.studio.form.title.text) else { return };
                let (name, folder) = (name.to_owned(), self.studio.folder.clone());
                Some(match rename {
                    true => Change::RenameFolder { id: folder, name },
                    false => Change::CreateFolder { name, parent: folder },
                })
            }
            _ => return,
        };
        match change {
            Some(change) => self.studio_change(change),
            None => self.close_dialog(),
        }
    }

    // -----------------------------------------------------------------------------------------
    // Uploading

    /// Whether files dropped on the window are meant for Studio rather than the player.
    pub(crate) fn studio_takes_drops(&self) -> bool {
        matches!(self.page, Page::Studio | Page::StudioRelease)
            && matches!(self.login, crate::app::Login::LoggedIn)
    }

    /// Files dropped on a Studio page: into the open upload dialog, else into a new one.
    pub(crate) fn studio_drop(&mut self, paths: &[PathBuf]) {
        if !matches!(self.dialog, Some(Dialog::Studio(StudioDialog::Upload { .. }))) {
            let release = self.studio.open.filter(|_| self.page == Page::StudioRelease);
            self.open_studio_dialog(StudioDialog::Upload { release });
        }
        if let [path] = paths
            && is_image(path)
        {
            self.studio.draft.cover = Some(path.clone());
            return;
        }
        self.studio_add_files(paths);
    }

    /// Adds audio files, and the audio files in folders, to the upload dialog. A folder's files
    /// go in album order; titles come from the tags.
    pub(crate) fn studio_add_files(&mut self, paths: &[PathBuf]) {
        let mut added = Vec::new();
        for path in paths {
            if path.is_dir() {
                let mut tracks: Vec<_> = local::music_files(path)
                    .into_iter()
                    .map(|path| (local::describe(&path), path))
                    .collect();
                tracks.sort_by_cached_key(|(tags, path)| {
                    let place = tags.as_ref().map(|tags| (tags.disc_number, tags.track_number));
                    (place, path.clone())
                });
                added.extend(tracks);
            } else if local::is_music_file(path) {
                added.push((local::describe(path), path.clone()));
            }
        }
        if added.is_empty() {
            self.notice = Some(Notice::error("No audio files there that TIDAL accepts."));
            return;
        }
        for (tags, path) in added {
            if self.studio.draft.files.iter().any(|file| file.path == path) {
                continue;
            }
            let stem = path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
            let title = tags.as_ref().map(|tags| tags.title.trim()).filter(|title| !title.is_empty());
            let title = title.map_or(stem, str::to_owned);
            if self.studio.form.title.text.trim().is_empty() {
                self.studio.form.title = TextEdit::new(title.clone());
            }
            let item = self.studio.fresh_id();
            self.studio.draft.files.push(Source { item, path, title });
        }
    }

    pub(crate) fn studio_set_cover(&mut self, path: PathBuf) {
        if is_image(&path) {
            self.studio.draft.cover = Some(path);
        } else {
            self.notice = Some(Notice::error("A cover must be a JPEG or PNG image."));
        }
    }

    /// The upload dialog's button.
    pub(crate) fn submit_studio_upload(&mut self) {
        let Some(Dialog::Studio(StudioDialog::Upload { release })) = self.dialog else { return };
        if self.studio.upload_ready(release).is_err() {
            return;
        }
        let kind = self.studio.draft.kind();
        let draft = std::mem::take(&mut self.studio.draft);
        let (title, target) = match release {
            Some(id) => {
                let title = self.studio.detail.as_ref().map(|detail| detail.release.title.clone());
                (title.unwrap_or_default(), Target::Existing(id))
            }
            None => {
                let title = self.studio.form.title.text.trim().to_owned();
                let folder = self.studio.folder.clone();
                (title.clone(), Target::New { title, kind, folder })
            }
        };
        self.start_upload(title, target, draft.files, draft.cover);
        self.close_dialog();
    }

    /// Replaces the open release's cover.
    pub(crate) fn studio_replace_cover(&mut self, path: PathBuf) {
        if !is_image(&path) {
            self.notice = Some(Notice::error("A cover must be a JPEG or PNG image."));
            return;
        }
        let Some(detail) = &self.studio.detail else { return };
        let (title, id) = (detail.release.title.clone(), detail.release.id);
        self.start_upload(title, Target::Existing(id), Vec::new(), Some(path));
    }

    fn start_upload(&mut self, title: String, target: Target, files: Vec<Source>, cover: Option<PathBuf>) {
        let id = self.studio.fresh_id();
        let cancel = Arc::new(AtomicBool::new(false));
        let upload = Upload {
            id,
            title,
            release: match target {
                Target::Existing(id) => Some(id),
                Target::New { .. } => None,
            },
            items: files.iter().map(|file| (file.clone(), Stage::Waiting)).collect(),
            finished: false,
            error: None,
            cover: cover.is_some(),
            cancel: Arc::clone(&cancel),
        };
        let batch = Batch { id, target, files, cover, cancel };
        if self.studio.uploader.as_ref().is_some_and(|uploader| uploader.upload(batch)) {
            self.studio.uploads.push(upload);
            self.studio.rev = self.studio.rev.wrapping_add(1);
        } else {
            self.notice = Some(Notice::error("The uploader is not running. Restart tsun."));
        }
    }

    /// Stops an upload that is running, or takes a finished one off the list.
    pub(crate) fn studio_dismiss_upload(&mut self, id: u64) {
        let studio = &mut self.studio;
        if let Some(index) = studio.uploads.iter().position(|upload| upload.id == id) {
            if studio.uploads[index].finished {
                studio.uploads.remove(index);
                studio.rev = studio.rev.wrapping_add(1);
            } else {
                studio.uploads[index].cancel.store(true, Ordering::Relaxed);
            }
        }
    }

    fn studio_progress(&mut self, progress: Progress) {
        let studio = &mut self.studio;
        let batch = match &progress {
            Progress::Release { batch, .. } | Progress::Item { batch, .. } | Progress::Finished { batch, .. } => *batch,
        };
        // An upload the sign-out dropped still reports until it notices.
        let Some(index) = studio.uploads.iter().position(|upload| upload.id == batch) else { return };
        studio.rev = studio.rev.wrapping_add(1);
        let upload = &mut studio.uploads[index];
        match progress {
            Progress::Release { release, .. } => upload.release = Some(release),
            Progress::Item { item, stage, .. } => {
                let done = stage == Stage::Done;
                if let Some(entry) = upload.items.iter_mut().find(|(source, _)| source.item == item) {
                    entry.1 = stage;
                }
                if done && self.page == Page::StudioRelease && upload.release == studio.open {
                    self.refresh_studio();
                }
            }
            Progress::Finished { error, .. } => {
                upload.finished = true;
                upload.error = error;
                if upload.cover && upload.error.is_none() {
                    studio.new_cover = upload.release;
                }
                if upload.clean() {
                    let upload = studio.uploads.remove(index);
                    self.notice = Some(Notice::info(match upload.items.len() {
                        0 => format!("Updated the cover of “{}”", upload.title),
                        1 => format!("Uploaded 1 track to “{}”", upload.title),
                        count => format!("Uploaded {count} tracks to “{}”", upload.title),
                    }));
                }
                self.refresh_studio();
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Polling

    /// Takes in what the uploader reported (`true` when it did), hands a new link to the
    /// clipboard, and asks again for an open release while TIDAL is still processing its tracks.
    pub(crate) fn tick_studio(&mut self, clock: f64, tx: &mut Tx) -> bool {
        let mut changed = false;
        while let Some(progress) = self.studio.progress.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.studio_progress(progress);
            changed = true;
        }
        if let Some(link) = self.studio.copy.take() {
            tx.copy(link);
        }
        let studio = &mut self.studio;
        let waiting = self.page == Page::StudioRelease && studio.rechecks < RECHECKS && studio.processing();
        if !waiting {
            studio.recheck_at = None;
            return changed;
        }
        let at = *studio.recheck_at.get_or_insert(clock + RECHECK_SECS);
        if clock < at {
            tx.wake_after(Duration::from_secs_f64(at - clock));
            return changed;
        }
        studio.recheck_at = Some(clock + RECHECK_SECS);
        studio.rechecks += 1;
        tx.wake_after(Duration::from_secs_f64(RECHECK_SECS));
        if let Some(id) = studio.open {
            self.studio_send(Request::Release(id));
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Ev, Login, init};
    use crate::studio::{FileStatus, Folder, Listing, Lyrics};

    /// A signed-in window on the Studio page, and what it asks the worker for.
    fn studio() -> (Ui, Receiver<Cmd>) {
        let mut s = init();
        s.login = Login::LoggedIn;
        s.page = Page::Studio;
        s.studio.folder = ROOT_FOLDER.to_owned();
        let commands = s.cmd_rx.take().unwrap();
        while commands.try_recv().is_ok() {}
        (s, commands)
    }

    fn requests(commands: &Receiver<Cmd>) -> Vec<Request> {
        commands
            .try_iter()
            .filter_map(|command| match command {
                Cmd::Studio(request) => Some(request),
                _ => None,
            })
            .collect()
    }

    fn release(id: u64, published: bool) -> Release {
        Release { id, title: format!("R{id}"), artist: "A".to_owned(), published, ..Release::default() }
    }

    fn listing(entries: Vec<Subject>) -> Listing {
        let entries = entries
            .into_iter()
            .enumerate()
            .map(|(index, subject)| Entry { item: format!("item{index}"), subject })
            .collect();
        Listing { name: None, entries }
    }

    /// The window on release 1 with one track per status.
    fn on_release(statuses: &[FileStatus]) -> (Ui, Receiver<Cmd>) {
        let (mut s, commands) = studio();
        s.page = Page::StudioRelease;
        s.studio.open = Some(1);
        let tracks = statuses
            .iter()
            .enumerate()
            .map(|(index, &status)| StudioTrack {
                id: 10 + index as u64,
                title: format!("T{index}"),
                bpm: Some(120.0),
                status,
                ..StudioTrack::default()
            })
            .collect();
        s.apply_studio(Event::Release { id: 1, result: Ok(ReleaseDetail { release: release(1, false), tracks }) });
        (s, commands)
    }

    /// The top shows its folders first and only its own releases; the filters reach into every
    /// folder.
    #[test]
    fn the_grid_follows_folders_and_filters() {
        let _env = crate::settings::lock_config_env();
        let (mut s, _commands) = studio();
        // The listing can land before the releases it names.
        s.apply_studio(Event::Folder {
            id: ROOT_FOLDER.to_owned(),
            result: Ok(listing(vec![
                Subject::Release(1),
                Subject::Folder(Folder { id: "f".to_owned(), ..Folder::default() }),
                Subject::Release(2),
            ])),
        });
        assert_eq!(*s.studio.cards, [Card::Folder { entry: 1 }]);
        s.apply_studio(Event::Releases(Ok(vec![release(3, true), release(2, false), release(1, true)])));
        assert_eq!(*s.studio.cards, [
            Card::Folder { entry: 1 },
            Card::Release { release: 2, entry: Some(0) },
            Card::Release { release: 1, entry: Some(2) },
        ]);
        s.set_studio_shown(Shown::Published);
        assert_eq!(*s.studio.cards, [
            Card::Release { release: 0, entry: None },
            Card::Release { release: 2, entry: None },
        ]);
        // An answer for a folder the user has left changes nothing.
        s.apply_studio(Event::Folder { id: "f".to_owned(), result: Ok(listing(Vec::new())) });
        assert_eq!(s.studio.entries.len(), 3);
    }

    #[test]
    fn forms_send_the_difference_and_refuse_bad_fields() {
        let _env = crate::settings::lock_config_env();
        let (mut s, commands) = on_release(&[FileStatus::Ready]);
        s.open_studio_dialog(StudioDialog::EditRelease);
        assert_eq!(s.studio.release_edit(), Ok(ReleaseEdit::default()));
        s.submit_studio_form();
        assert!(s.dialog.is_none() && requests(&commands).is_empty(), "nothing changed, nothing sent");

        s.open_studio_dialog(StudioDialog::EditRelease);
        for (date, upc) in [("2026-02-29", ""), ("2026-13-01", ""), ("tomorrow", ""), ("", "123"), ("", "12345678901x")] {
            s.studio.form.date = TextEdit::new(date);
            s.studio.form.code = TextEdit::new(upc);
            assert!(s.studio.release_edit().is_err(), "{date} {upc}");
            s.submit_studio_form();
            assert!(s.dialog.is_some() && requests(&commands).is_empty(), "a bad form stays open");
        }
        s.studio.form.date = TextEdit::new("2028-02-29");
        s.studio.form.code = TextEdit::new("");
        s.studio.form.title = TextEdit::new("  New ");
        s.submit_studio_form();
        let edit = ReleaseEdit {
            title: Some("New".to_owned()),
            release_date: Some("2028-02-29".to_owned()),
            ..ReleaseEdit::default()
        };
        assert!(matches!(&requests(&commands)[..],
            [Request::Change(Change::EditRelease { id: 1, edit: sent })] if *sent == edit));

        s.open_studio_dialog(StudioDialog::EditTrack { id: 10 });
        assert_eq!(s.studio.track_edit(10), Ok(TrackEdit::default()), "the BPM reads back as it was");
        s.studio.form.code = TextEdit::new("usrc17607839");
        assert_eq!(s.studio.track_edit(10).unwrap().isrc.as_deref(), Some("USRC17607839"));
        s.studio.form.code = TextEdit::new("US-RC1-76-07839");
        assert!(s.studio.track_edit(10).is_err());
        s.studio.form.code = TextEdit::new("");
        s.studio.form.bpm = TextEdit::new("NaN");
        assert!(s.studio.track_edit(10).is_err());
    }

    #[test]
    fn a_track_takes_three_genres_and_sends_only_a_change() {
        let _env = crate::settings::lock_config_env();
        let (mut s, commands) = on_release(&[FileStatus::Ready]);
        s.studio.detail.as_mut().unwrap().tracks[0].genres =
            ["1", "2"].map(|id| Genre { id: id.to_owned(), name: id.to_owned() }).into();
        s.open_studio_dialog(StudioDialog::EditTrack { id: 10 });
        assert!(matches!(requests(&commands)[..], [Request::Genres]), "the list is loaded on first use");
        s.toggle_studio_genre("1");
        s.toggle_studio_genre("1");
        assert_eq!(s.studio.track_edit(10), Ok(TrackEdit::default()), "the order does not matter");
        s.toggle_studio_genre("3");
        s.toggle_studio_genre("4");
        assert_eq!(s.studio.track_edit(10).unwrap().genres.unwrap(), ["2", "1", "3"], "a fourth is not taken");
        for id in ["1", "2", "3"] {
            s.toggle_studio_genre(id);
        }
        assert_eq!(s.studio.track_edit(10).unwrap().genres, Some(Vec::new()));
    }

    /// Lyrics a save lost come back to the editor, and a transcription fills it only when the
    /// editor was waiting for one.
    #[test]
    fn typed_lyrics_are_never_lost() {
        let _env = crate::settings::lock_config_env();
        let (mut s, commands) = on_release(&[FileStatus::Ready, FileStatus::Processing]);
        s.open_studio_dialog(StudioDialog::Lyrics { id: 10 });
        s.submit_studio_form();
        assert!(s.dialog.is_some() && requests(&commands).is_empty(), "nothing to save yet");
        s.studio.form.lyrics = TextEdit::new("my words");
        // A recheck for the other track lands while the user types.
        let mut detail = s.studio.detail.clone().unwrap();
        s.apply_studio(Event::Release { id: 1, result: Ok(detail.clone()) });
        assert_eq!(s.studio.form.lyrics.text, "my words");
        s.submit_studio_form();
        assert!(s.dialog.is_none());
        let sent = requests(&commands);
        let [Request::Change(change @ Change::SaveLyrics { release: 1, id: 10, lyrics: None, .. })] = &sent[..] else {
            panic!("the lyrics are sent once");
        };
        s.apply_studio(Event::Changed { change: change.clone(), result: Err("offline".to_owned()) });
        assert_eq!(s.dialog.as_ref().map(|_| s.studio.form.lyrics.text.as_str()), Some("my words"));

        let mut lyrics = Lyrics { id: "l".to_owned(), status: LyricsStatus::Working, ..Lyrics::default() };
        detail.tracks[0].lyrics = Some(lyrics.clone());
        s.close_dialog();
        s.apply_studio(Event::Release { id: 1, result: Ok(detail.clone()) });
        s.open_studio_dialog(StudioDialog::Lyrics { id: 10 });
        lyrics.status = LyricsStatus::Ready;
        lyrics.body = "[00:01.00]heard".to_owned();
        detail.tracks[0].lyrics = Some(lyrics);
        s.apply_studio(Event::Release { id: 1, result: Ok(detail) });
        assert_eq!(s.studio.form.lyrics.text, "[00:01.00]heard");
        assert_eq!(s.studio.lyrics_edit(10), Ok(None), "unchanged lyrics are not sent");
    }

    /// A move shows at once, asks for the 1-based position, and stops at either end; a refusal
    /// reads the release again.
    #[test]
    fn reordering_is_optimistic_and_bounded() {
        let _env = crate::settings::lock_config_env();
        let (mut s, commands) = on_release(&[FileStatus::Ready; 3]);
        let order = |s: &Ui| s.studio.detail.as_ref().unwrap().tracks.iter().map(|track| track.id).collect::<Vec<_>>();
        s.studio_move_track(10, false);
        s.studio_move_track(12, true);
        assert!(requests(&commands).is_empty());
        s.studio_move_track(10, true);
        assert_eq!(order(&s), [11, 10, 12]);
        let sent = requests(&commands);
        let [Request::Change(change @ Change::MoveTrack { release: 1, id: 10, position: 2 })] = &sent[..] else {
            panic!("one move to the second place");
        };
        s.apply_studio(Event::Changed { change: change.clone(), result: Err("no".to_owned()) });
        assert!(s.notice.as_ref().is_some_and(|notice| notice.error));
        assert!(matches!(requests(&commands)[..], [Request::Release(1)]));
    }

    #[test]
    fn deleting_the_open_release_leaves_its_page() {
        let _env = crate::settings::lock_config_env();
        let (mut s, _commands) = on_release(&[FileStatus::Ready]);
        s.history.reset(Route::StudioRelease(1));
        s.studio.releases = vec![release(1, false), release(2, false)];
        s.apply_studio(Event::Changed { change: Change::DeleteRelease(1), result: Ok(()) });
        assert_eq!(s.page, Page::Studio);
        assert_eq!(s.studio.open, None);
        assert_eq!(s.studio.releases.len(), 1);
    }

    /// A release is asked for again while its tracks or its new cover are processed, and one
    /// that simply has no cover is not.
    #[test]
    fn processing_covers_tracks_and_a_new_cover() {
        let _env = crate::settings::lock_config_env();
        let (s, _commands) = on_release(&[FileStatus::Ready, FileStatus::Processing]);
        assert!(s.studio.processing());
        let (mut s, _commands) = on_release(&[FileStatus::Ready]);
        assert!(!s.studio.processing());
        s.studio.start(s.cmd_tx.clone(), Arc::new(|| {}));
        s.studio_replace_cover(PathBuf::from("/nowhere/cover.PNG"));
        let batch = s.studio.uploads[0].id;
        s.studio_progress(Progress::Finished { batch, error: None });
        assert!(s.studio.processing());
        s.studio.detail.as_mut().unwrap().release.cover = Some("c".to_owned());
        assert!(!s.studio.processing());
    }

    /// Tracks TIDAL has not finished with are not handed to the player.
    #[test]
    fn only_ready_tracks_play() {
        let _env = crate::settings::lock_config_env();
        let (s, _commands) = on_release(&[FileStatus::Ready, FileStatus::Processing, FileStatus::Ready]);
        let tracks = s.studio.detail.as_ref().unwrap().playable();
        assert_eq!(tracks.iter().map(|track| (track.id, track.track_number)).collect::<Vec<_>>(), [(10, Some(1)), (12, Some(3))]);
    }

    /// Signing out stops what is still uploading, and late reports from it are ignored.
    #[test]
    fn signing_out_cancels_uploads() {
        let _env = crate::settings::lock_config_env();
        let (mut s, commands) = studio();
        s.studio.start(s.cmd_tx.clone(), Arc::new(|| {}));
        let file = Source { item: 1, path: PathBuf::from("/nowhere.flac"), title: "x".to_owned() };
        s.start_upload("R".to_owned(), Target::Existing(1), vec![file], None);
        let cancel = Arc::clone(&s.studio.uploads[0].cancel);
        let batch = s.studio.uploads[0].id;
        s.apply(Ev::Ready { logged_in: false });
        assert!(cancel.load(Ordering::Relaxed));
        assert!(s.studio.uploads.is_empty());
        s.studio_progress(Progress::Finished { batch, error: None });
        assert!(s.studio.uploads.is_empty());
        drop(commands);
    }

    #[test]
    fn a_clean_upload_leaves_the_list_and_a_failed_one_stays() {
        let _env = crate::settings::lock_config_env();
        let (mut s, _commands) = studio();
        for (id, stage) in [(1, Stage::Done), (2, Stage::Failed("no".to_owned()))] {
            let source = Source { item: 5, path: PathBuf::new(), title: String::new() };
            s.studio.uploads.push(Upload {
                id,
                title: "R".to_owned(),
                release: None,
                items: vec![(source, Stage::Waiting)],
                finished: false,
                error: None,
                cover: false,
                cancel: Arc::default(),
            });
            s.studio_progress(Progress::Item { batch: id, item: 5, stage });
            s.studio_progress(Progress::Finished { batch: id, error: None });
        }
        assert_eq!(s.studio.uploads.iter().map(|upload| upload.id).collect::<Vec<_>>(), [2]);
        s.studio_dismiss_upload(2);
        assert!(s.studio.uploads.is_empty());
    }
}
