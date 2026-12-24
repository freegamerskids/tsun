//! TIDAL Studio: the signed-in user's own uploads — releases, their tracks, the folders they
//! are kept in, share links and streaming insights.
//!
//! Everything here talks to TIDAL's JSON:API gateway (`openapi.tidal.com/v2`) with the session
//! tsun already has. The calls are short and run on the worker thread through [`handle`], like
//! every other request; the long part of an upload (hashing a file and sending it to storage)
//! runs on its own thread in [`crate::studio_upload`], which asks for the few authenticated
//! steps it needs with the [`Request`]s that carry a reply channel.
//!
//! A release is an `albums` resource the user owns. It starts as an unlisted draft
//! (`published: false`) and becomes public only through [`Request::Publish`].

use std::collections::HashMap;
use std::sync::mpsc::Sender;

use serde_json::{Map, Value, json};
use ureq::http::Method;

use crate::tidal::{Client, Track, percent_decode};

const NOT_READY: &str = "The TIDAL client is not ready.";
/// Bounds a cursor walk, so a server that keeps answering a next page cannot loop forever.
const MAX_PAGES: usize = 100;
/// The folder id TIDAL accepts for the top of the user's own uploads.
pub(crate) const ROOT_FOLDER: &str = "me";

// ---------------------------------------------------------------------------------------------
// Types

/// What kind of release an upload is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum ReleaseKind {
    #[default]
    Single,
    Ep,
    Album,
}

impl ReleaseKind {
    pub(crate) const ALL: [ReleaseKind; 3] = [ReleaseKind::Single, ReleaseKind::Ep, ReleaseKind::Album];

    pub(crate) fn label(self) -> &'static str {
        match self {
            ReleaseKind::Single => "Single",
            ReleaseKind::Ep => "EP",
            ReleaseKind::Album => "Album",
        }
    }

    fn tag(self) -> &'static str {
        match self {
            ReleaseKind::Single => "SINGLE",
            ReleaseKind::Ep => "EP",
            ReleaseKind::Album => "ALBUM",
        }
    }

    fn parse(tag: &str) -> Self {
        match tag {
            "ALBUM" => ReleaseKind::Album,
            "EP" => ReleaseKind::Ep,
            _ => ReleaseKind::Single,
        }
    }

    /// The kind TIDAL's own uploader picks for this many tracks.
    pub(crate) fn for_tracks(count: usize) -> Self {
        match count {
            0..=2 => ReleaseKind::Single,
            3..=6 => ReleaseKind::Ep,
            _ => ReleaseKind::Album,
        }
    }
}

/// One of the user's releases.
#[derive(Clone, Debug, PartialEq, Default)]
pub(crate) struct Release {
    pub(crate) id: u64,
    pub(crate) title: String,
    pub(crate) artist: String,
    pub(crate) artist_id: Option<u64>,
    pub(crate) kind: ReleaseKind,
    pub(crate) cover: Option<String>,
    pub(crate) published: bool,
    /// Listeners pay for it (set up on tidal.com, which owns the payout account).
    pub(crate) paid: bool,
    pub(crate) explicit: bool,
    /// `YYYY-MM-DD`.
    pub(crate) release_date: Option<String>,
    pub(crate) upc: Option<String>,
    pub(crate) tracks: u32,
    pub(crate) duration: Option<u64>,
    pub(crate) plays: Option<u64>,
    pub(crate) listeners: Option<u64>,
}

/// Where a track's audio is in TIDAL's processing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum FileStatus {
    /// No audio has arrived: the file is still uploading, or its upload was abandoned.
    #[default]
    Missing,
    Processing,
    Ready,
    /// TIDAL's copyright check stopped it.
    Flagged,
    /// TIDAL detected AI-generated audio, which cannot be published.
    Ai,
    Failed,
}

impl FileStatus {
    /// The status as a row shows it; a ready track needs no label.
    pub(crate) fn label(self) -> Option<&'static str> {
        match self {
            FileStatus::Missing => Some("No audio yet"),
            FileStatus::Processing => Some("Processing"),
            FileStatus::Ready => None,
            FileStatus::Flagged => Some("Copyright flag"),
            FileStatus::Ai => Some("AI content"),
            FileStatus::Failed => Some("Failed"),
        }
    }

    /// Whether TIDAL is still working on it, so asking again later makes sense.
    pub(crate) fn pending(self) -> bool {
        matches!(self, FileStatus::Missing | FileStatus::Processing)
    }
}

/// One track of a release.
#[derive(Clone, Debug, PartialEq, Default)]
pub(crate) struct StudioTrack {
    pub(crate) id: u64,
    pub(crate) title: String,
    pub(crate) duration: Option<u64>,
    pub(crate) explicit: bool,
    pub(crate) isrc: Option<String>,
    pub(crate) bpm: Option<f64>,
    pub(crate) genres: Vec<Genre>,
    pub(crate) lyrics: Option<Lyrics>,
    pub(crate) status: FileStatus,
    pub(crate) plays: Option<u64>,
}

impl StudioTrack {
    /// Whether TIDAL is still working on the track, so asking again later makes sense.
    pub(crate) fn pending(&self) -> bool {
        self.status.pending() || self.lyrics.as_ref().is_some_and(|lyrics| lyrics.status == LyricsStatus::Working)
    }
}

/// How many genres TIDAL lets a track have.
pub(crate) const MAX_GENRES: usize = 3;

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) struct Genre {
    pub(crate) id: String,
    pub(crate) name: String,
}

/// A track's lyrics on TIDAL.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) struct Lyrics {
    pub(crate) id: String,
    /// What the editor shows: the timed lines (`[00:12.50]words`) when the lyrics are synced,
    /// else the plain text.
    pub(crate) body: String,
    pub(crate) status: LyricsStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum LyricsStatus {
    #[default]
    Ready,
    /// TIDAL is transcribing the audio.
    Working,
    /// The transcription found nothing it could use.
    Failed,
}

/// The longest lyrics TIDAL accepts, in characters.
const MAX_LYRICS: usize = 10_000;

/// Lyrics as TIDAL takes them: timed or plain, never both. Sending plain text to synced lyrics
/// drops their timing, and timed lines set the plain text too.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LyricsText {
    Plain(String),
    Synced(String),
}

impl LyricsText {
    /// Reads what the user typed: synced as soon as one line starts with a time, and then every
    /// line needs one, or the untimed words would be lost.
    pub(crate) fn parse(text: &str) -> Result<Self, &'static str> {
        let text = text.trim();
        if text.is_empty() {
            return Err("Write or paste the lyrics.");
        }
        let lines: Vec<&str> = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
        let timed: Vec<&str> = lines.iter().filter_map(|line| after_time(line)).collect();
        // The limit is on the words: the times do not count.
        let (length, lyrics) = if timed.is_empty() {
            (text.chars().count(), LyricsText::Plain(text.to_owned()))
        } else if timed.len() == lines.len() {
            if timed.iter().all(|words| words.trim().is_empty()) {
                return Err("Write or paste the lyrics.");
            }
            let words: usize = timed.iter().map(|words| words.chars().count()).sum();
            (words + timed.len() - 1, LyricsText::Synced(lines.join("\n")))
        } else {
            return Err("Start every line with a time like [00:12.50], or none of them.");
        };
        if length > MAX_LYRICS {
            return Err("Lyrics can have at most 10,000 characters.");
        }
        Ok(lyrics)
    }

    /// The lyrics without their timing.
    fn words(&self) -> String {
        match self {
            LyricsText::Plain(text) => text.clone(),
            LyricsText::Synced(text) => {
                text.lines().map(|line| after_time(line).unwrap_or(line)).collect::<Vec<_>>().join("\n")
            }
        }
    }

    fn attributes(self) -> Map<String, Value> {
        let (name, text) = match self {
            LyricsText::Plain(text) => ("text", text),
            LyricsText::Synced(text) => ("lrcText", text),
        };
        Map::from_iter([(name.to_owned(), text.into())])
    }
}

/// The rest of a line that starts with an LRC time (`[mm:ss.xx]`), or `None` when it has none.
fn after_time(line: &str) -> Option<&str> {
    let (time, rest) = line.strip_prefix('[')?.split_once(']')?;
    let (minutes, seconds) = time.split_once(':')?;
    let (seconds, fraction) = seconds.split_once('.')?;
    let digits = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit());
    let shaped = minutes.len() == 2 && seconds.len() == 2 && matches!(fraction.len(), 2 | 3);
    (shaped && digits(minutes) && digits(seconds) && digits(fraction)).then_some(rest)
}

/// A release with its tracks, as its own page shows it.
#[derive(Clone, Debug, PartialEq, Default)]
pub(crate) struct ReleaseDetail {
    pub(crate) release: Release,
    pub(crate) tracks: Vec<StudioTrack>,
}

impl ReleaseDetail {
    /// The tracks as the player and queue take them: the ones whose audio is ready.
    pub(crate) fn playable(&self) -> Vec<Track> {
        self.tracks
            .iter()
            .enumerate()
            .filter(|(_, track)| track.status == FileStatus::Ready)
            .map(|(index, track)| Track {
                id: track.id,
                title: track.title.clone(),
                artist: self.release.artist.clone(),
                album: self.release.title.clone(),
                cover: self.release.cover.clone(),
                duration: track.duration,
                album_id: Some(self.release.id),
                artist_id: self.release.artist_id,
                explicit: track.explicit,
                quality: None,
                track_number: u32::try_from(index + 1).ok(),
            })
            .collect()
    }

    /// Why the release cannot be published yet, or `None` when it can: the rules, and their
    /// order, of TIDAL's own publish dialog.
    pub(crate) fn publish_blocker(&self) -> Option<&'static str> {
        let any = |wanted: FileStatus| self.tracks.iter().any(|track| track.status == wanted);
        if self.tracks.is_empty() {
            Some("Add at least one track to publish this release.")
        } else if any(FileStatus::Ai) {
            Some("AI-generated content can't be published. Remove it to publish this release.")
        } else if any(FileStatus::Flagged) {
            Some("Copyrighted content can't be published. Remove it to publish this release.")
        } else if any(FileStatus::Failed) {
            Some("This release has upload errors. Remove or re-upload the affected tracks.")
        } else if self.tracks.iter().any(|track| track.status.pending()) {
            Some("All tracks must finish processing before you can publish.")
        } else {
            None
        }
    }
}

/// One thing a folder holds. `item` is the id of its place in the folder, which is what moves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) item: String,
    pub(crate) subject: Subject,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Subject {
    Folder(Folder),
    Release(u64),
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) struct Folder {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) count: Option<u64>,
}

/// A folder's contents. `name` is `None` for the top, which has no name of its own.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) struct Listing {
    pub(crate) name: Option<String>,
    pub(crate) entries: Vec<Entry>,
}

/// The artist's streaming numbers over one reporting window.
#[derive(Clone, Debug, PartialEq, Default)]
pub(crate) struct Insights {
    pub(crate) window: Window,
    pub(crate) start: String,
    pub(crate) end: String,
    pub(crate) plays: u64,
    /// The plays of the window before this one.
    pub(crate) previous: Option<u64>,
    /// `None` when TIDAL withholds the number (too few listeners).
    pub(crate) listeners: Option<u64>,
    pub(crate) followers: Option<u64>,
    pub(crate) saves: Option<u64>,
    /// `(first day of the bucket, plays)`, oldest first.
    pub(crate) series: Vec<(String, u64)>,
    /// `(source, plays)`, largest first.
    pub(crate) sources: Vec<(String, u64)>,
    /// `(country code, listeners)`, largest first.
    pub(crate) countries: Vec<(String, u64)>,
    /// `(track id, title, plays)`, by rank.
    pub(crate) top_tracks: Vec<(u64, String, u64)>,
}

/// The reporting windows TIDAL publishes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum Window {
    Week,
    #[default]
    Month,
    Year,
}

impl Window {
    pub(crate) const ALL: [Window; 3] = [Window::Week, Window::Month, Window::Year];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Window::Week => "7 days",
            Window::Month => "28 days",
            Window::Year => "12 months",
        }
    }

    fn parse(tag: &str) -> Option<Self> {
        match tag {
            "P7D" => Some(Window::Week),
            "P28D" => Some(Window::Month),
            "P12M" => Some(Window::Year),
            _ => None,
        }
    }
}

/// A change to a release: only the fields that are `Some` are sent. An empty UPC clears it.
#[derive(Clone, Debug, PartialEq, Default)]
pub(crate) struct ReleaseEdit {
    pub(crate) title: Option<String>,
    pub(crate) kind: Option<ReleaseKind>,
    pub(crate) release_date: Option<String>,
    pub(crate) upc: Option<String>,
}

impl ReleaseEdit {
    pub(crate) fn is_empty(&self) -> bool {
        *self == ReleaseEdit::default()
    }

    fn attributes(self) -> Map<String, Value> {
        let mut attributes = Map::new();
        if let Some(title) = self.title {
            attributes.insert("title".to_owned(), title.into());
        }
        if let Some(kind) = self.kind {
            attributes.insert("albumType".to_owned(), kind.tag().into());
        }
        if let Some(date) = self.release_date {
            attributes.insert("releaseDate".to_owned(), date.into());
        }
        if let Some(upc) = self.upc {
            attributes.insert("barcodeId".to_owned(), upc.into());
        }
        attributes
    }
}

/// A change to a track: only the fields that are `Some` are sent. An empty ISRC clears it.
#[derive(Clone, Debug, PartialEq, Default)]
pub(crate) struct TrackEdit {
    pub(crate) title: Option<String>,
    pub(crate) explicit: Option<bool>,
    pub(crate) isrc: Option<String>,
    pub(crate) bpm: Option<f64>,
    /// The ids of all the track's genres, at most [`MAX_GENRES`].
    pub(crate) genres: Option<Vec<String>>,
}

impl TrackEdit {
    pub(crate) fn is_empty(&self) -> bool {
        *self == TrackEdit::default()
    }

    /// The `tracks` resource of the update.
    fn resource(mut self, id: u64) -> Value {
        let genres = self.genres.take();
        let mut data = json!({ "type": "tracks", "id": id.to_string(), "attributes": self.attributes() });
        if let Some(genres) = genres {
            let links: Vec<Value> = genres.iter().map(|id| json!({ "id": id, "type": "genres" })).collect();
            data["relationships"] = json!({ "genres": { "data": links } });
        }
        data
    }

    fn attributes(self) -> Map<String, Value> {
        let mut attributes = Map::new();
        if let Some(title) = self.title {
            attributes.insert("title".to_owned(), title.into());
        }
        if let Some(explicit) = self.explicit {
            attributes.insert("explicit".to_owned(), explicit.into());
        }
        if let Some(isrc) = self.isrc {
            attributes.insert("isrc".to_owned(), isrc.into());
        }
        if let Some(bpm) = self.bpm {
            attributes.insert("bpm".to_owned(), bpm.into());
        }
        attributes
    }
}

/// A file's fingerprint, which TIDAL signs into the upload it hands out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Fingerprint {
    pub(crate) md5: String,
    pub(crate) size: u64,
}

/// Where and how to send one file: a pre-signed storage URL and the headers it was signed with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Ticket {
    /// The track or artwork the file belongs to.
    pub(crate) id: String,
    pub(crate) url: String,
    pub(crate) headers: Vec<(String, String)>,
}

// ---------------------------------------------------------------------------------------------
// Worker protocol

type Reply<T> = Sender<Result<T, String>>;

/// What the UI and the uploader ask the worker for.
pub(crate) enum Request {
    /// Every release the user owns.
    Releases,
    /// What a folder holds ([`ROOT_FOLDER`] for the top).
    Folder(String),
    Release(u64),
    Insights,
    /// The genres a track can be given.
    Genres,
    Change(Change),
    /// A link that lets people without access to a draft listen to it.
    ShareLink(u64),

    // The uploader's steps. Each answers on its own channel.
    /// The artist uploads are released under, once the account may upload at all.
    Uploader { reply: Reply<u64> },
    NewRelease { title: String, kind: ReleaseKind, artist: u64, folder: String, reply: Reply<u64> },
    NewTrack { release: u64, artist: u64, title: String, file: Fingerprint, reply: Reply<Ticket> },
    NewArtwork { file: Fingerprint, reply: Reply<Ticket> },
    SetCover { release: u64, artwork: String, reply: Reply<()> },
    /// Removes a track or release an upload created but could not finish.
    Discard { change: Change, reply: Reply<()> },
}

/// A write whose only answer is whether it worked.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Change {
    EditRelease { id: u64, edit: ReleaseEdit },
    /// Makes a release public. `free` also sets it free to stream, which a new draft needs; a
    /// release set up as paid keeps its price.
    Publish { id: u64, free: bool },
    Unpublish(u64),
    DeleteRelease(u64),
    EditTrack { release: u64, id: u64, edit: TrackEdit },
    DeleteTrack { release: u64, id: u64 },
    /// Moves a track to the 1-based `position` of its release.
    MoveTrack { release: u64, id: u64, position: usize },
    /// Writes track `id`'s lyrics; `lyrics` is the id of the ones it already has.
    SaveLyrics { release: u64, id: u64, lyrics: Option<String>, text: LyricsText },
    /// Has TIDAL transcribe track `id`; `failed` is an earlier transcription that found nothing.
    Transcribe { release: u64, id: u64, failed: Option<String> },
    DeleteLyrics { release: u64, id: u64, lyrics: String },
    CreateFolder { name: String, parent: String },
    RenameFolder { id: String, name: String },
    DeleteFolder(String),
    /// Moves a folder entry into another folder.
    MoveEntry { item: String, folder: String },
}

impl Change {
    /// The notice a finished change leaves; a reorder shows for itself.
    pub(crate) fn done(&self) -> Option<&'static str> {
        Some(match self {
            Change::EditRelease { .. } => "Release updated",
            Change::Publish { .. } => "Published on TIDAL",
            Change::Unpublish(_) => "Release unpublished",
            Change::DeleteRelease(_) => "Release deleted",
            Change::EditTrack { .. } => "Track updated",
            Change::DeleteTrack { .. } => "Track deleted",
            Change::MoveTrack { .. } => return None,
            Change::SaveLyrics { .. } => "Lyrics saved",
            Change::Transcribe { .. } => "TIDAL is transcribing the lyrics. This can take a few minutes.",
            Change::DeleteLyrics { .. } => "Lyrics deleted",
            Change::CreateFolder { .. } => "Folder created",
            Change::RenameFolder { .. } => "Folder renamed",
            Change::DeleteFolder(_) => "Folder deleted",
            Change::MoveEntry { .. } => "Moved",
        })
    }

    /// What the change was doing, for the notice of one that failed.
    pub(crate) fn verb(&self) -> &'static str {
        match self {
            Change::EditRelease { .. } => "update the release",
            Change::Publish { .. } => "publish the release",
            Change::Unpublish(_) => "unpublish the release",
            Change::DeleteRelease(_) => "delete the release",
            Change::EditTrack { .. } => "update the track",
            Change::DeleteTrack { .. } => "delete the track",
            Change::MoveTrack { .. } => "reorder the tracks",
            Change::SaveLyrics { .. } => "save the lyrics",
            Change::Transcribe { .. } => "transcribe the lyrics",
            Change::DeleteLyrics { .. } => "delete the lyrics",
            Change::CreateFolder { .. } => "create the folder",
            Change::RenameFolder { .. } => "rename the folder",
            Change::DeleteFolder(_) => "delete the folder",
            Change::MoveEntry { .. } => "move it",
        }
    }
}

/// What comes back to the UI.
pub(crate) enum Event {
    Releases(Result<Vec<Release>, String>),
    Folder { id: String, result: Result<Listing, String> },
    Release { id: u64, result: Result<ReleaseDetail, String> },
    Insights(Result<Vec<Insights>, String>),
    Genres(Result<Vec<Genre>, String>),
    Changed { change: Change, result: Result<(), String> },
    ShareLink(Result<String, String>),
}

/// Runs one request on the worker thread. `None` when the answer went to a reply channel.
pub(crate) fn handle(client: Option<&mut Client>, request: Request) -> Option<Event> {
    let mut client = client.ok_or_else(|| NOT_READY.to_owned());
    // Runs `call` with the client, or answers why there is none.
    macro_rules! with {
        ($client:ident => $call:expr) => {
            match client.as_mut() {
                Ok($client) => $call,
                Err(error) => Err(error.clone()),
            }
        };
    }
    // The uploader may have been dropped while its request waited; its answer is then moot.
    match request {
        Request::Releases => return Some(Event::Releases(with!(c => releases(c)))),
        Request::Folder(id) => {
            let result = with!(c => folder(c, &id));
            return Some(Event::Folder { id, result });
        }
        Request::Release(id) => {
            return Some(Event::Release { id, result: with!(c => release(c, id)) });
        }
        Request::Insights => return Some(Event::Insights(with!(c => insights(c)))),
        Request::Genres => return Some(Event::Genres(with!(c => genres(c)))),
        Request::Change(change) => {
            let result = with!(c => apply(c, change.clone()));
            return Some(Event::Changed { change, result });
        }
        Request::ShareLink(id) => return Some(Event::ShareLink(with!(c => share_link(c, id)))),
        Request::Uploader { reply } => {
            let _ = reply.send(with!(c => uploader_artist(c)));
        }
        Request::NewRelease { title, kind, artist, folder, reply } => {
            let _ = reply.send(with!(c => new_release(c, &title, kind, artist, &folder)));
        }
        Request::NewTrack { release, artist, title, file, reply } => {
            let _ = reply.send(with!(c => new_track(c, release, artist, &title, &file)));
        }
        Request::NewArtwork { file, reply } => {
            let _ = reply.send(with!(c => new_artwork(c, &file)));
        }
        Request::SetCover { release, artwork, reply } => {
            let body = json!({ "data": [{ "id": artwork, "type": "artworks" }] });
            let path = format!("/albums/{release}/relationships/coverArt");
            let _ = reply.send(with!(c => c.openapi_send(Method::PATCH, &path, &body).map(drop)));
        }
        Request::Discard { change, reply } => {
            let _ = reply.send(with!(c => apply(c, change)));
        }
    }
    None
}

// ---------------------------------------------------------------------------------------------
// Reads

/// Every page of a JSON:API collection, following TIDAL's cursor.
fn pages(client: &mut Client, path: &str, query: &[(&str, String)]) -> Result<Vec<Value>, String> {
    let mut documents = Vec::new();
    let mut query = query.to_vec();
    let base = query.len();
    for _ in 0..MAX_PAGES {
        let document = client.openapi_get(path, &query)?;
        let cursor = document
            .pointer("/links/meta/nextCursor")
            .and_then(Value::as_str)
            .filter(|cursor| !cursor.is_empty())
            .map(percent_decode);
        documents.push(document);
        let Some(cursor) = cursor else { break };
        query.truncate(base);
        query.push(("page[cursor]", cursor));
    }
    Ok(documents)
}

fn releases(client: &mut Client) -> Result<Vec<Release>, String> {
    let mut query = client.country_params();
    query.push(("filter[owners.id]", ROOT_FOLDER.to_owned()));
    query.push(("include", RELEASE_INCLUDE.to_owned()));
    let documents = pages(client, "/albums", &query)?;
    Ok(documents.iter().flat_map(parse_releases).collect())
}

fn folder(client: &mut Client, id: &str) -> Result<Listing, String> {
    let mut query = vec![("include", "subject".to_owned())];
    let mut name = None;
    if id == ROOT_FOLDER {
        query.push(("filter[parent.isRoot]", "true".to_owned()));
        query.push(("filter[parent.owners.id]", ROOT_FOLDER.to_owned()));
        // Other people's uploads that were shared with the user are listed here too; only the
        // user's own can be managed.
        query.push(("filter[subject.owners.id]", ROOT_FOLDER.to_owned()));
    } else {
        let document = client.openapi_get(&format!("/folders/{id}"), &[])?;
        name = document.get("data").and_then(|folder| string(folder, "name"));
        query.push(("filter[parent.id]", id.to_owned()));
    }
    let documents = pages(client, "/folderItems", &query)?;
    Ok(Listing { name, entries: documents.iter().flat_map(parse_entries).collect() })
}

fn release(client: &mut Client, id: u64) -> Result<ReleaseDetail, String> {
    let mut query = client.country_params();
    query.push(("include", RELEASE_INCLUDE.to_owned()));
    let document = client.openapi_get(&format!("/albums/{id}"), &query)?;
    let release = parse_releases(&document)
        .pop()
        .ok_or_else(|| "TIDAL returned an invalid release".to_owned())?;
    let mut query = client.country_params();
    query.push(("include", "items,items.sourceFile,items.trackStatistics,items.genres,items.lyrics".to_owned()));
    let documents = pages(client, &format!("/albums/{id}/relationships/items"), &query)?;
    let tracks = documents.iter().flat_map(parse_tracks).collect();
    Ok(ReleaseDetail { release, tracks })
}

fn insights(client: &mut Client) -> Result<Vec<Insights>, String> {
    let Some(artist) = own_artist(client)? else { return Ok(Vec::new()) };
    let query = [("filter[artist.id]", artist.to_string()), ("include", "topTracks".to_owned())];
    let document = client.openapi_get("/artistStreamsStatistics", &query)?;
    Ok(parse_insights(&document))
}

/// The genres TIDAL offers for uploads, by name.
fn genres(client: &mut Client) -> Result<Vec<Genre>, String> {
    let documents = pages(client, "/genres", &[("filter[id]", "USER_SELECTABLE".to_owned())])?;
    let mut genres: Vec<Genre> = documents.iter().flat_map(items).filter_map(parse_genre).collect();
    genres.sort_by_cached_key(|genre| genre.name.to_lowercase());
    Ok(genres)
}

/// The artist profile of the signed-in user, when they have set one up.
fn own_artist(client: &mut Client) -> Result<Option<u64>, String> {
    let document = client.openapi_get("/users/me", &[("include", "artist".to_owned())])?;
    Ok(document
        .pointer("/data/relationships/artist/data/id")
        .and_then(Value::as_str)
        .and_then(|id| id.parse().ok()))
}

// ---------------------------------------------------------------------------------------------
// Writes

fn uploader_artist(client: &mut Client) -> Result<u64, String> {
    if !client.upload_terms_accepted()? {
        return Err("Accept TIDAL's upload terms once at tidal.com/upload, then try again.".to_owned());
    }
    own_artist(client)?.ok_or_else(|| {
        "Set your profile name at tidal.com/studio first: uploads are released under it.".to_owned()
    })
}

fn new_release(
    client: &mut Client,
    title: &str,
    kind: ReleaseKind,
    artist: u64,
    folder: &str,
) -> Result<u64, String> {
    let mut relationships =
        json!({ "artists": { "data": [{ "id": artist.to_string(), "type": "artists" }] } });
    if folder != ROOT_FOLDER {
        relationships["location"] = json!({ "data": { "id": folder, "type": "folders" } });
    }
    let body = json!({ "data": {
        "type": "albums",
        "attributes": { "title": title, "albumType": kind.tag() },
        "relationships": relationships,
    } });
    let document = client.openapi_send(Method::POST, "/albums", &body)?;
    created_id(&document)?.parse().map_err(|_| "TIDAL returned an invalid release id".to_owned())
}

/// Creates an empty track and asks where its audio goes. A track whose upload cannot even
/// start is removed again, so a refused file leaves nothing behind.
fn new_track(
    client: &mut Client,
    release: u64,
    artist: u64,
    title: &str,
    file: &Fingerprint,
) -> Result<Ticket, String> {
    let body = json!({ "data": {
        "type": "tracks",
        "attributes": { "title": title, "accessType": "UNLISTED" },
        "relationships": {
            "albums": { "data": [{ "id": release.to_string(), "type": "albums" }] },
            "artists": { "data": [{ "id": artist.to_string(), "type": "artists" }] },
        },
    } });
    let document = client.openapi_send(Method::POST, "/tracks", &body)?;
    let id = created_id(&document)?.to_owned();
    let body = json!({ "data": {
        "type": "trackSourceFiles",
        "attributes": { "md5Hash": file.md5, "size": file.size },
        "relationships": { "track": { "data": { "id": id, "type": "tracks" } } },
    } });
    let ticket = client
        .openapi_send(Method::POST, "/trackSourceFiles", &body)
        .and_then(|document| parse_ticket(&document, "/data/attributes/uploadLink", id.clone()));
    if ticket.is_err() {
        let _ = client.openapi_send(Method::DELETE, &format!("/tracks/{id}"), &Value::Null);
    }
    ticket
}

fn new_artwork(client: &mut Client, file: &Fingerprint) -> Result<Ticket, String> {
    let body = json!({ "data": {
        "type": "artworks",
        "attributes": {
            "mediaType": "IMAGE",
            "sourceFile": { "md5Hash": file.md5, "size": file.size },
        },
    } });
    let document = client.openapi_send(Method::POST, "/artworks", &body)?;
    let id = created_id(&document)?.to_owned();
    parse_ticket(&document, "/data/attributes/sourceFile/uploadLink", id)
}

fn update(client: &mut Client, kind: &str, id: &str, attributes: Map<String, Value>) -> Result<(), String> {
    let body = json!({ "data": { "type": kind, "id": id, "attributes": attributes } });
    client.openapi_send(Method::PATCH, &format!("/{kind}/{id}"), &body).map(drop)
}

fn delete(client: &mut Client, kind: &str, id: &str) -> Result<(), String> {
    client.openapi_send(Method::DELETE, &format!("/{kind}/{id}"), &Value::Null).map(drop)
}

fn lyrics_resource(track: u64) -> Value {
    json!({
        "type": "lyrics",
        "relationships": { "track": { "data": { "id": track.to_string(), "type": "tracks" } } },
    })
}

fn set_published(client: &mut Client, id: u64, published: bool) -> Result<(), String> {
    let attributes = Map::from_iter([("published".to_owned(), published.into())]);
    update(client, "albums", &id.to_string(), attributes)
}

fn apply(client: &mut Client, change: Change) -> Result<(), String> {
    match change {
        Change::EditRelease { id, edit } => update(client, "albums", &id.to_string(), edit.attributes()),
        Change::Publish { id, free } => {
            if free {
                let body = json!({ "data": {
                    "type": "usageRules",
                    "attributes": {
                        "countryCode": "WW", "free": ["STREAM", "DJ"], "paid": [], "subscription": [],
                    },
                    "relationships": { "subject": { "data": { "id": id.to_string(), "type": "albums" } } },
                } });
                client.openapi_send(Method::POST, "/usageRules", &body)?;
            }
            set_published(client, id, true)
        }
        Change::Unpublish(id) => set_published(client, id, false),
        Change::DeleteRelease(id) => delete(client, "albums", &id.to_string()),
        Change::EditTrack { id, edit, .. } => {
            let body = json!({ "data": edit.resource(id) });
            client.openapi_send(Method::PATCH, &format!("/tracks/{id}"), &body).map(drop)
        }
        Change::SaveLyrics { id, lyrics, text, .. } => {
            let lyrics = match lyrics {
                Some(lyrics) => lyrics,
                None => {
                    // TIDAL creates lyrics from their words alone and ignores timing sent along,
                    // so synced ones get theirs in a second step.
                    let mut data = lyrics_resource(id);
                    data["attributes"] = json!({ "text": text.words() });
                    let created = client.openapi_send(Method::POST, "/lyrics", &json!({ "data": data }))?;
                    if matches!(text, LyricsText::Plain(_)) {
                        return Ok(());
                    }
                    created_id(&created)?.to_owned()
                }
            };
            update(client, "lyrics", &lyrics, text.attributes())
        }
        Change::Transcribe { id, failed, .. } => {
            // TIDAL refuses a second set of lyrics, and a failed one counts.
            if let Some(failed) = failed {
                delete(client, "lyrics", &failed)?;
            }
            let body = json!({ "data": lyrics_resource(id), "meta": { "generate": true } });
            client.openapi_send(Method::POST, "/lyrics", &body).map(drop)
        }
        Change::DeleteLyrics { lyrics, .. } => delete(client, "lyrics", &lyrics),
        Change::DeleteTrack { id, .. } => delete(client, "tracks", &id.to_string()),
        Change::MoveTrack { release, id, position } => {
            let body = json!({
                "data": [{ "id": id.to_string(), "type": "tracks" }],
                "meta": { "positionIndex": position },
            });
            let path = format!("/albums/{release}/relationships/items");
            client.openapi_send(Method::PATCH, &path, &body).map(drop)
        }
        Change::CreateFolder { name, parent } => {
            let mut data = json!({ "type": "folders", "attributes": { "name": name } });
            if parent != ROOT_FOLDER {
                data["relationships"] =
                    json!({ "location": { "data": { "id": parent, "type": "folders" } } });
            }
            client.openapi_send(Method::POST, "/folders", &json!({ "data": data })).map(drop)
        }
        Change::RenameFolder { id, name } => {
            update(client, "folders", &id, Map::from_iter([("name".to_owned(), name.into())]))
        }
        Change::DeleteFolder(id) => delete(client, "folders", &id),
        Change::MoveEntry { item, folder } => {
            let body = json!({ "data": { "id": folder, "type": "folders" } });
            let path = format!("/folderItems/{item}/relationships/parent");
            client.openapi_send(Method::PATCH, &path, &body).map(drop)
        }
    }
}

/// The release's listen link: one it already has, else a new one.
fn share_link(client: &mut Client, id: u64) -> Result<String, String> {
    let query = [("filter[self][appliesTo]", format!("albums:{id}"))];
    let existing = client.openapi_get("/shares", &query)?;
    if let Some(link) = items(&existing).iter().find_map(|share| parse_share(share)) {
        return Ok(link);
    }
    let body = json!({ "data": {
        "type": "shares",
        "attributes": { "role": "VIEWER" },
        "relationships": {
            "sharedResources": { "data": [{ "id": id.to_string(), "type": "albums" }] },
        },
    } });
    let created = client.openapi_send(Method::POST, "/shares", &body)?;
    created
        .get("data")
        .and_then(parse_share)
        .ok_or_else(|| "TIDAL returned no link for this release".to_owned())
}

// ---------------------------------------------------------------------------------------------
// JSON:API parsing

const RELEASE_INCLUDE: &str = "albumStatistics,artists,coverArt,usageRules";

/// The primary resources of a document: its `data` array, or the one object it holds.
fn items(document: &Value) -> &[Value] {
    match document.get("data") {
        Some(Value::Array(items)) => items,
        Some(item @ Value::Object(_)) => std::slice::from_ref(item),
        _ => &[],
    }
}

/// A document's `included` resources by type and id.
struct Included<'a>(HashMap<(&'a str, &'a str), &'a Value>);

impl<'a> Included<'a> {
    fn of(document: &'a Value) -> Self {
        let included = document.get("included").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
        Included(included.iter().filter_map(|item| Some((identity(item)?, item))).collect())
    }

    /// The first resource `item` relates to as `name`, when the document includes it.
    fn related(&self, item: &Value, name: &str) -> Option<&'a Value> {
        self.all(item, name).next()
    }

    /// Every included resource `item` relates to as `name`, in TIDAL's order.
    fn all<'s>(&'s self, item: &'s Value, name: &str) -> impl Iterator<Item = &'a Value> + 's {
        let links = match item.get("relationships").and_then(|all| all.get(name)?.get("data")) {
            Some(Value::Array(links)) => links.as_slice(),
            Some(link) => std::slice::from_ref(link),
            None => &[],
        };
        links.iter().filter_map(|link| self.0.get(&identity(link)?).copied())
    }
}

fn identity(item: &Value) -> Option<(&str, &str)> {
    Some((item.get("type")?.as_str()?, item.get("id")?.as_str()?))
}

fn numeric_id(item: &Value) -> Option<u64> {
    item.get("id")?.as_str()?.parse().ok()
}

fn attribute<'a>(item: &'a Value, name: &str) -> Option<&'a Value> {
    item.get("attributes")?.get(name)
}

fn string(item: &Value, name: &str) -> Option<String> {
    attribute(item, name)?.as_str().filter(|text| !text.is_empty()).map(str::to_owned)
}

fn flag(item: &Value, name: &str) -> bool {
    attribute(item, name).and_then(Value::as_bool).unwrap_or(false)
}

fn number(item: &Value, name: &str) -> Option<u64> {
    attribute(item, name)?.as_u64()
}

fn created_id(document: &Value) -> Result<&str, String> {
    document
        .pointer("/data/id")
        .and_then(Value::as_str)
        .ok_or_else(|| "TIDAL did not return the new item's id".to_owned())
}

/// A UPC or ISRC the user set. TIDAL fills in placeholders (all zeros, `UPL…`) for uploads
/// without one, which are not real codes and must not be offered for editing.
fn industry_code(code: Option<String>) -> Option<String> {
    code.filter(|code| !code.starts_with("UPL") && code.bytes().any(|byte| byte != b'0'))
}

fn parse_releases(document: &Value) -> Vec<Release> {
    let included = Included::of(document);
    items(document)
        .iter()
        .filter_map(|item| {
            let artist = included.related(item, "artists");
            let statistics = included.related(item, "albumStatistics");
            let paid = included
                .related(item, "usageRules")
                .and_then(|rules| attribute(rules, "paid"))
                .and_then(Value::as_array)
                .is_some_and(|uses| !uses.is_empty());
            Some(Release {
                id: numeric_id(item)?,
                title: string(item, "title").unwrap_or_default(),
                artist: artist.and_then(|artist| string(artist, "name")).unwrap_or_default(),
                artist_id: artist.and_then(numeric_id),
                kind: ReleaseKind::parse(&string(item, "albumType").unwrap_or_default()),
                cover: included.related(item, "coverArt").and_then(parse_cover),
                published: flag(item, "published"),
                paid,
                explicit: flag(item, "explicit"),
                release_date: string(item, "releaseDate"),
                upc: industry_code(string(item, "barcodeId")),
                tracks: number(item, "numberOfTrackItems").and_then(|count| u32::try_from(count).ok()).unwrap_or(0),
                duration: string(item, "duration").as_deref().and_then(parse_duration),
                plays: statistics.and_then(|statistics| number(statistics, "totalPlaybacks")),
                listeners: statistics.and_then(|statistics| number(statistics, "uniqueListeners")),
            })
        })
        .collect()
}

fn parse_tracks(document: &Value) -> Vec<StudioTrack> {
    let included = Included::of(document);
    items(document)
        .iter()
        .filter_map(|link| {
            let track = *included.0.get(&identity(link)?)?;
            if track.get("type")?.as_str()? != "tracks" {
                return None;
            }
            Some(StudioTrack {
                id: numeric_id(track)?,
                title: string(track, "title").unwrap_or_default(),
                duration: string(track, "duration").as_deref().and_then(parse_duration).filter(|&secs| secs > 0),
                explicit: flag(track, "explicit"),
                isrc: industry_code(string(track, "isrc")),
                bpm: attribute(track, "bpm").and_then(Value::as_f64),
                genres: included.all(track, "genres").filter_map(parse_genre).collect(),
                lyrics: included.related(track, "lyrics").and_then(parse_lyrics),
                status: parse_status(included.related(track, "sourceFile")),
                plays: included
                    .related(track, "trackStatistics")
                    .and_then(|statistics| number(statistics, "totalPlaybacks")),
            })
        })
        .collect()
}

fn parse_genre(genre: &Value) -> Option<Genre> {
    Some(Genre { id: genre.get("id")?.as_str()?.to_owned(), name: string(genre, "genreName")? })
}

fn parse_lyrics(lyrics: &Value) -> Option<Lyrics> {
    Some(Lyrics {
        id: lyrics.get("id")?.as_str()?.to_owned(),
        body: string(lyrics, "lrcText").or_else(|| string(lyrics, "text")).unwrap_or_default(),
        status: match string(lyrics, "technicalStatus").as_deref() {
            Some("PENDING" | "PROCESSING") => LyricsStatus::Working,
            Some("ERROR") => LyricsStatus::Failed,
            _ => LyricsStatus::Ready,
        },
    })
}

/// TIDAL runs three checks on a file; the worst answer wins, as in its own uploader.
fn parse_status(source: Option<&Value>) -> FileStatus {
    let Some(status) = source.and_then(|source| attribute(source, "status")) else {
        return FileStatus::Missing;
    };
    let check = |name: &str| status.get(name).and_then(Value::as_str);
    let technical = check("technicalFileStatus");
    let moderation = check("moderationFileStatus");
    let ai = check("aiScanningFileStatus");
    if ai == Some("IS_AI") {
        FileStatus::Ai
    } else if matches!(moderation, Some("FLAGGED" | "TAKEN_DOWN")) {
        FileStatus::Flagged
    } else if matches!(technical, Some("ERROR" | "DELETED")) || moderation == Some("ERROR") || ai == Some("ERROR") {
        FileStatus::Failed
    } else if technical == Some("UPLOAD_REQUESTED") {
        FileStatus::Missing
    } else if technical == Some("OK") && moderation == Some("OK") && matches!(ai, None | Some("NOT_AI")) {
        FileStatus::Ready
    } else {
        FileStatus::Processing
    }
}

fn parse_entries(document: &Value) -> Vec<Entry> {
    let included = Included::of(document);
    items(document)
        .iter()
        .filter(|item| string(item, "itemStatus").as_deref() == Some("OK"))
        .filter_map(|item| {
            let link = item.pointer("/relationships/subject/data")?;
            let (kind, id) = identity(link)?;
            let subject = match kind {
                "albums" => Subject::Release(id.parse().ok()?),
                "folders" => {
                    let folder = included.related(item, "subject");
                    Subject::Folder(Folder {
                        id: id.to_owned(),
                        name: folder.and_then(|folder| string(folder, "name")).unwrap_or_default(),
                        count: folder.and_then(|folder| number(folder, "numberOfChildren")),
                    })
                }
                _ => return None,
            };
            Some(Entry { item: item.get("id")?.as_str()?.to_owned(), subject })
        })
        .collect()
}

fn parse_insights(document: &Value) -> Vec<Insights> {
    let included = Included::of(document);
    // A count TIDAL withholds has a status other than `OK` and no value.
    let count = |item: &Value, name: &str| attribute(item, name)?.get("value")?.as_u64();
    let ranked = |item: &Value, group: &str, label: &str, value: &str| -> Vec<(String, u64)> {
        attribute(item, group)
            .and_then(|group| group.get("items"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|entry| Some((entry.get(label)?.as_str()?.to_owned(), entry.get(value)?.as_u64()?)))
            .collect()
    };
    items(document)
        .iter()
        .filter_map(|item| {
            let top_tracks = item
                .pointer("/relationships/topTracks/data")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|link| {
                    let track = included.0.get(&identity(link)?)?;
                    let plays = link.pointer("/meta/plays").and_then(Value::as_u64)?;
                    Some((numeric_id(track)?, string(track, "title")?, plays))
                })
                .collect();
            Some(Insights {
                window: Window::parse(attribute(item, "windowPeriod")?.as_str()?)?,
                start: string(item, "startDate").unwrap_or_default(),
                end: string(item, "endDate").unwrap_or_default(),
                plays: count(item, "plays").unwrap_or(0),
                previous: attribute(item, "plays").and_then(|plays| plays.get("previous")).and_then(Value::as_u64),
                listeners: count(item, "listeners"),
                followers: count(item, "newFollowers"),
                saves: count(item, "saves"),
                series: attribute(item, "series")
                    .and_then(|series| series.get("points"))
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|point| Some((point.get("date")?.as_str()?.to_owned(), point.get("plays")?.as_u64()?)))
                    .collect(),
                sources: ranked(item, "playsBySource", "source", "plays"),
                countries: ranked(item, "topCountries", "countryCode", "listeners"),
                top_tracks,
            })
        })
        .collect()
}

fn parse_ticket(document: &Value, link: &str, id: String) -> Result<Ticket, String> {
    let link = document.pointer(link);
    let url = link
        .and_then(|link| link.get("href"))
        .and_then(Value::as_str)
        .ok_or_else(|| "TIDAL did not return an upload address".to_owned())?;
    let headers = link
        .and_then(|link| link.pointer("/meta/headers"))
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
        .collect();
    Ok(Ticket { id, url: url.to_owned(), headers })
}

/// The public link of a share anyone can open: not password-protected, not a collaborator
/// invite, and not used up.
fn parse_share(share: &Value) -> Option<String> {
    let used_up = number(share, "maxUses")
        .is_some_and(|limit| number(share, "useCount").unwrap_or(0) >= limit);
    if string(share, "role").as_deref() != Some("VIEWER") || flag(share, "passwordProtected") || used_up {
        return None;
    }
    attribute(share, "externalLinks")?
        .as_array()?
        .iter()
        .find(|link| link.pointer("/meta/type").and_then(Value::as_str) == Some("TIDAL_USER_SHARING"))?
        .get("href")?
        .as_str()
        .map(str::to_owned)
}

/// The image UUID the rest of tsun draws covers by, from an artwork's file URL
/// (`…/images/01234567/89ab/cdef/0123/456789abcdef/1280x1280.png`). `None` while TIDAL is
/// still processing the image.
fn parse_cover(artwork: &Value) -> Option<String> {
    let href = attribute(artwork, "files")?.as_array()?.first()?.get("href")?.as_str()?;
    let (_, path) = href.split_once("/images/")?;
    let parts: Vec<&str> = path.split('/').take(5).collect();
    let id = parts.join("-");
    (parts.len() == 5 && id.len() == 36).then_some(id)
}

/// Whole seconds of an ISO 8601 duration (`PT1H2M3.5S`).
fn parse_duration(text: &str) -> Option<u64> {
    let mut seconds = 0.0;
    let mut digits = String::new();
    for c in text.strip_prefix("PT")?.chars() {
        let scale = match c {
            'H' => 3600.0,
            'M' => 60.0,
            'S' => 1.0,
            _ => {
                digits.push(c);
                continue;
            }
        };
        seconds += digits.parse::<f64>().ok()? * scale;
        digits.clear();
    }
    Some(seconds as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_parse_every_unit() {
        assert_eq!(parse_duration("PT5M8S"), Some(308));
        assert_eq!(parse_duration("PT5M8.9S"), Some(308));
        assert_eq!(parse_duration("PT1H2M3S"), Some(3723));
        assert_eq!(parse_duration("PT0S"), Some(0));
        assert_eq!(parse_duration("5:08"), None);
        assert_eq!(parse_duration("PTxS"), None);
    }

    #[test]
    fn a_release_reads_its_included_resources() {
        let document = json!({
            "data": [{
                "id": "1001", "type": "albums",
                "attributes": {
                    "title": "Draft", "barcodeId": "000000000000", "numberOfTrackItems": 1,
                    "duration": "PT5M8S", "explicit": false, "releaseDate": "2026-12-24",
                    "published": false, "albumType": "EP",
                },
                "relationships": {
                    "artists": { "data": [{ "id": "7", "type": "artists" }] },
                    "coverArt": { "data": [{ "id": "a", "type": "artworks" }] },
                    "albumStatistics": { "data": null },
                    "usageRules": { "data": { "id": "u", "type": "usageRules" } },
                },
            }],
            "included": [
                { "id": "7", "type": "artists", "attributes": { "name": "Someone" } },
                { "id": "u", "type": "usageRules", "attributes": { "paid": ["STREAM"], "free": [] } },
                { "id": "a", "type": "artworks", "attributes": { "files": [
                    { "href": "https://resources.tidal.com/images/01234567/89ab/cdef/0123/456789abcdef/1280x1280.png" },
                ] } },
            ],
        });
        let release = parse_releases(&document).pop().unwrap();
        assert_eq!(release.artist, "Someone");
        assert_eq!(release.artist_id, Some(7));
        assert_eq!(release.kind, ReleaseKind::Ep);
        assert_eq!(release.cover.as_deref(), Some("01234567-89ab-cdef-0123-456789abcdef"));
        assert_eq!(release.upc, None, "TIDAL's all-zero placeholder is not a UPC");
        assert_eq!(release.plays, None, "a release nobody played has no statistics");
        assert!(release.paid && !release.published);
    }

    fn source(technical: &str, moderation: &str, ai: Option<&str>) -> Value {
        let mut status = json!({ "technicalFileStatus": technical, "moderationFileStatus": moderation });
        if let Some(ai) = ai {
            status["aiScanningFileStatus"] = ai.into();
        }
        json!({ "attributes": { "status": status } })
    }

    #[test]
    fn the_worst_file_check_decides_the_status() {
        let status = |technical, moderation, ai| parse_status(Some(&source(technical, moderation, ai)));
        assert_eq!(parse_status(None), FileStatus::Missing);
        assert_eq!(status("UPLOAD_REQUESTED", "NOT_MODERATED", None), FileStatus::Missing);
        assert_eq!(status("PROCESSING", "NOT_MODERATED", None), FileStatus::Processing);
        assert_eq!(status("OK", "SCANNING", Some("NOT_AI")), FileStatus::Processing);
        assert_eq!(status("OK", "OK", Some("SCANNING")), FileStatus::Processing);
        assert_eq!(status("OK", "OK", None), FileStatus::Ready);
        assert_eq!(status("OK", "OK", Some("NOT_AI")), FileStatus::Ready);
        assert_eq!(status("OK", "TAKEN_DOWN", Some("NOT_AI")), FileStatus::Flagged);
        assert_eq!(status("OK", "FLAGGED", Some("IS_AI")), FileStatus::Ai);
        assert_eq!(status("ERROR", "NOT_MODERATED", None), FileStatus::Failed);
    }

    #[test]
    fn only_a_fully_processed_release_can_be_published() {
        let with = |statuses: &[FileStatus]| ReleaseDetail {
            tracks: statuses.iter().map(|&status| StudioTrack { status, ..StudioTrack::default() }).collect(),
            ..ReleaseDetail::default()
        };
        assert!(with(&[]).publish_blocker().unwrap().contains("at least one track"));
        assert!(with(&[FileStatus::Ready, FileStatus::Processing]).publish_blocker().unwrap().contains("processing"));
        assert!(with(&[FileStatus::Processing, FileStatus::Flagged]).publish_blocker().unwrap().contains("Copyrighted"));
        assert_eq!(with(&[FileStatus::Ready, FileStatus::Ready]).publish_blocker(), None);
    }

    /// An edit sends what changed and nothing else, and an emptied code is sent as empty.
    #[test]
    fn edits_send_only_what_changed() {
        let edit = ReleaseEdit { kind: Some(ReleaseKind::Ep), upc: Some(String::new()), ..ReleaseEdit::default() };
        assert_eq!(Value::Object(edit.attributes()), json!({ "albumType": "EP", "barcodeId": "" }));
        let edit = TrackEdit { explicit: Some(false), ..TrackEdit::default() };
        assert_eq!(Value::Object(edit.attributes()), json!({ "explicit": false }));
        assert!(TrackEdit::default().is_empty());
        assert_eq!(edit_genres(None).get("relationships"), None, "untouched genres are not sent");
        assert_eq!(edit_genres(Some(vec![]))["relationships"]["genres"]["data"], json!([]), "none clears them");
        assert_eq!(
            edit_genres(Some(vec!["6".to_owned()]))["relationships"]["genres"]["data"],
            json!([{ "id": "6", "type": "genres" }])
        );
    }

    fn edit_genres(genres: Option<Vec<String>>) -> Value {
        TrackEdit { genres, ..TrackEdit::default() }.resource(1)
    }

    /// Timing survives an edit or the text is refused: it is never dropped quietly.
    #[test]
    fn lyrics_are_timed_throughout_or_not_at_all() {
        let synced = |text: &str| Ok(LyricsText::Synced(text.to_owned()));
        assert_eq!(LyricsText::parse(" one\n\ntwo \n"), Ok(LyricsText::Plain("one\n\ntwo".to_owned())));
        assert_eq!(LyricsText::parse("[00:01.00]one\n\n[00:02.50]\n[00:03.120]two"), synced("[00:01.00]one\n[00:02.50]\n[00:03.120]two"));
        assert!(LyricsText::parse("[00:01.00]one\ntwo").is_err());
        assert!(LyricsText::parse("[00:01.00]\n[00:02.00]").is_err(), "times without words are no lyrics");
        assert_eq!(LyricsText::parse("[00:01.00]one\n[00:02.50]\n[00:03.12]two").unwrap().words(), "one\n\ntwo");
        assert_eq!(LyricsText::parse("[Chorus]\nla"), Ok(LyricsText::Plain("[Chorus]\nla".to_owned())));
        assert!(LyricsText::parse(" \n ").is_err());
        assert!(LyricsText::parse(&"é".repeat(10_001)).is_err());
        assert!(LyricsText::parse(&"é".repeat(10_000)).is_ok(), "characters are counted, not bytes");
        assert!(LyricsText::parse(&format!("[00:01.00]{}", "a".repeat(10_000))).is_ok(), "times do not count");
        assert!(LyricsText::parse(&format!("[00:01.00]{}", "a".repeat(10_001))).is_err());
        assert_eq!(LyricsText::Plain("a".to_owned()).attributes().keys().collect::<Vec<_>>(), ["text"]);
        assert_eq!(LyricsText::Synced("a".to_owned()).attributes().keys().collect::<Vec<_>>(), ["lrcText"]);
    }

    #[test]
    fn a_track_reads_its_genres_and_lyrics() {
        let track = |lyrics: Value| {
            let document = json!({
                "data": [{ "id": "1", "type": "tracks" }],
                "included": [
                    { "id": "1", "type": "tracks", "attributes": { "title": "T" }, "relationships": {
                        "genres": { "data": [{ "id": "6", "type": "genres" }, { "id": "1", "type": "genres" }] },
                        "lyrics": { "data": [{ "id": "l", "type": "lyrics" }] },
                    } },
                    { "id": "1", "type": "genres", "attributes": { "genreName": "Pop" } },
                    { "id": "6", "type": "genres", "attributes": { "genreName": "Hip Hop/Rap" } },
                    { "id": "l", "type": "lyrics", "attributes": lyrics },
                ],
            });
            parse_tracks(&document).pop().unwrap()
        };
        let synced = track(json!({ "text": "a", "lrcText": "[00:01.00]a", "technicalStatus": "OK" }));
        assert_eq!(synced.genres.iter().map(|genre| genre.name.as_str()).collect::<Vec<_>>(), ["Hip Hop/Rap", "Pop"]);
        assert_eq!(synced.lyrics.unwrap().body, "[00:01.00]a", "the editor gets the timed lines");
        let working = StudioTrack { status: FileStatus::Ready, ..track(json!({ "technicalStatus": "PENDING" })) };
        assert!(working.pending());
        let failed = track(json!({ "text": "", "lrcText": "", "technicalStatus": "ERROR" })).lyrics.unwrap();
        assert_eq!((failed.status, failed.body.as_str()), (LyricsStatus::Failed, ""));
    }

    #[test]
    fn a_share_link_must_be_open_to_anyone() {
        let share = |extra: Value| {
            let mut attributes = json!({
                "role": "VIEWER", "passwordProtected": false,
                "externalLinks": [{ "href": "https://tidal.com/s/x", "meta": { "type": "TIDAL_USER_SHARING" } }],
            });
            attributes.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            json!({ "attributes": attributes })
        };
        assert_eq!(parse_share(&share(json!({}))).as_deref(), Some("https://tidal.com/s/x"));
        assert_eq!(parse_share(&share(json!({ "passwordProtected": true }))), None);
        assert_eq!(parse_share(&share(json!({ "role": "COLLABORATOR" }))), None);
        assert_eq!(parse_share(&share(json!({ "maxUses": 5, "useCount": 5 }))), None);
        assert!(parse_share(&share(json!({ "maxUses": 5, "useCount": 4 }))).is_some());
    }

    /// The whole surface against the real account of tsun's own session. Creates one unlisted
    /// draft, never publishes it, and deletes it again.
    /// `cargo test -- --ignored --nocapture studio_live`
    #[test]
    #[ignore = "writes to the signed-in TIDAL account"]
    fn studio_live_round_trip() {
        use crate::app::Cmd;
        use crate::studio_upload::{Batch, Progress, Source, Stage, Target, Uploader};
        use std::sync::mpsc;

        let mut client = Client::new().unwrap();
        assert!(client.is_logged_in(), "sign in with tsun first");
        let before = releases(&mut client).unwrap();
        let root = folder(&mut client, ROOT_FOLDER).unwrap().entries;
        println!("{} releases, {} root entries", before.len(), root.len());
        let windows = insights(&mut client).unwrap();
        assert_eq!(windows.len(), 3);
        println!("insights: {:?}", windows.iter().map(|w| (w.window, w.plays, w.top_tracks.len())).collect::<Vec<_>>());

        // Two short, quiet tones and a plain cover.
        let dir = std::env::temp_dir().join(format!("tsun-studio-live-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut files = Vec::new();
        for (index, frequency) in [220.0f32, 330.0].into_iter().enumerate() {
            let path = dir.join(format!("tone {}.wav", index + 1));
            let samples: Vec<u8> = (0..44_100 * 12)
                .flat_map(|n| {
                    let phase = n as f32 / 44_100.0 * frequency * std::f32::consts::TAU;
                    ((phase.sin() * 3000.0) as i16).to_le_bytes()
                })
                .collect();
            let mut wav = Vec::new();
            wav.extend(b"RIFF");
            wav.extend((36 + samples.len() as u32).to_le_bytes());
            wav.extend(b"WAVEfmt ");
            wav.extend(16u32.to_le_bytes());
            wav.extend([1, 0, 1, 0]);
            wav.extend(44_100u32.to_le_bytes());
            wav.extend(88_200u32.to_le_bytes());
            wav.extend([2, 0, 16, 0]);
            wav.extend(b"data");
            wav.extend((samples.len() as u32).to_le_bytes());
            wav.extend(samples);
            std::fs::write(&path, wav).unwrap();
            files.push(Source { item: index as u64, path, title: format!("tone {}", index + 1) });
        }
        let cover = dir.join("cover.png");
        image::RgbImage::from_pixel(640, 640, image::Rgb([40, 90, 160])).save(&cover).unwrap();

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let uploader = Uploader::start(cmd_tx, ev_tx, std::sync::Arc::new(|| {}));
        uploader.upload(Batch {
            id: 1,
            target: Target::New {
                title: "tsun test draft".to_owned(),
                kind: ReleaseKind::Single,
                folder: ROOT_FOLDER.to_owned(),
            },
            files,
            cover: Some(cover),
            cancel: Default::default(),
        });
        let mut created = None;
        let finished = loop {
            while let Ok(Cmd::Studio(request)) = cmd_rx.recv_timeout(std::time::Duration::from_millis(50)) {
                handle(Some(&mut client), request);
            }
            let mut done = None;
            while let Ok(progress) = ev_rx.try_recv() {
                match progress {
                    Progress::Release { release, .. } => created = Some(release),
                    Progress::Item { item, stage, .. } => {
                        println!("item {item}: {stage:?}");
                        if let Stage::Failed(error) = &stage {
                            println!("FAILED: {error}");
                        }
                    }
                    Progress::Finished { error, .. } => done = Some(error),
                }
            }
            if let Some(error) = done {
                break error;
            }
        };
        let _ = std::fs::remove_dir_all(&dir);
        let id = created.expect("the draft was created");
        assert!(before.iter().all(|release| release.id != id), "the draft is a new release");

        // Whatever fails from here on, the draft is deleted before the test reports it.
        let checks = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert_eq!(finished, None, "the upload finished clean");
            let detail = release(&mut client, id).unwrap();
            println!("draft: {detail:#?}");
            assert!(!detail.release.published);
            let titles = |detail: &ReleaseDetail| detail.tracks.iter().map(|t| t.title.clone()).collect::<Vec<_>>();
            assert_eq!(titles(&detail), ["tone 1", "tone 2"]);

            let second = detail.tracks[1].id;
            apply(&mut client, Change::MoveTrack { release: id, id: second, position: 1 }).unwrap();
            apply(&mut client, Change::EditTrack {
                release: id,
                id: second,
                edit: TrackEdit { title: Some("renamed".to_owned()), explicit: Some(true), bpm: Some(98.0), ..TrackEdit::default() },
            }).unwrap();
            apply(&mut client, Change::EditRelease {
                id,
                edit: ReleaseEdit {
                    title: Some("tsun test draft 2".to_owned()),
                    kind: Some(ReleaseKind::Ep),
                    release_date: Some("2026-12-31".to_owned()),
                    upc: None,
                },
            }).unwrap();
            let detail = release(&mut client, id).unwrap();
            println!("edited: {detail:#?}");
            assert_eq!(titles(&detail), ["renamed", "tone 1"]);
            assert!(detail.tracks[0].explicit);
            assert_eq!(detail.release.title, "tsun test draft 2");
            assert_eq!(detail.release.kind, ReleaseKind::Ep);
            assert_eq!(detail.release.release_date.as_deref(), Some("2026-12-31"));

            // A folder, the draft in it, and back.
            let name = "tsun test folder".to_owned();
            apply(&mut client, Change::CreateFolder { name: name.clone(), parent: ROOT_FOLDER.to_owned() }).unwrap();
            let root = folder(&mut client, ROOT_FOLDER).unwrap().entries;
            let made = root
                .iter()
                .find_map(|entry| match &entry.subject {
                    Subject::Folder(folder) if folder.name == name => Some(folder.id.clone()),
                    _ => None,
                })
                .expect("the folder is listed");
            let entry = root.iter().find(|entry| entry.subject == Subject::Release(id)).expect("the draft is listed");
            let moved = apply(&mut client, Change::MoveEntry { item: entry.item.clone(), folder: made.clone() });
            let inside = folder(&mut client, &made).map(|listing| listing.entries);
            // A release made while a folder is open is created inside it.
            let artist = own_artist(&mut client).unwrap().unwrap();
            let nested = new_release(&mut client, "tsun nested draft", ReleaseKind::Single, artist, &made);
            let both = folder(&mut client, &made).map(|listing| listing.entries.len());
            if let Ok(nested) = nested {
                apply(&mut client, Change::DeleteRelease(nested)).unwrap();
            }
            let renamed = apply(&mut client, Change::RenameFolder { id: made.clone(), name: "tsun renamed".to_owned() });
            let back = inside.as_ref().ok().and_then(|entries| entries.first()).map(|entry| {
                apply(&mut client, Change::MoveEntry { item: entry.item.clone(), folder: ROOT_FOLDER.to_owned() })
            });
            let named = folder(&mut client, &made).map(|listing| (listing.name, listing.entries.len()));
            let deleted = match (&back, &named) {
                // Only an empty folder is deleted here: deleting one takes its contents along.
                (Some(Ok(())), Ok((_, 0))) => apply(&mut client, Change::DeleteFolder(made.clone())),
                _ => Err(format!("folder {made} kept: the draft did not come back out")),
            };
            moved.unwrap();
            assert_eq!(inside.unwrap()[0].subject, Subject::Release(id));
            assert_eq!(both, Ok(2), "the nested draft was created in the folder");
            renamed.unwrap();
            assert_eq!(named.unwrap().0.as_deref(), Some("tsun renamed"));
            back.unwrap().unwrap();
            deleted.unwrap();

            // Genres, and lyrics through every state: plain, synced, plain again, gone, and
            // synced from nothing.
            let offered = genres(&mut client).unwrap();
            let picked: Vec<String> = offered.iter().take(MAX_GENRES).map(|genre| genre.id.clone()).collect();
            let second_track = |client: &mut Client| {
                release(client, id).unwrap().tracks.into_iter().find(|track| track.id == second).unwrap()
            };
            for wanted in [picked, Vec::new()] {
                let edit = TrackEdit { genres: Some(wanted.clone()), ..TrackEdit::default() };
                apply(&mut client, Change::EditTrack { release: id, id: second, edit }).unwrap();
                let mut got: Vec<_> = second_track(&mut client).genres.into_iter().map(|genre| genre.id).collect();
                let mut wanted = wanted;
                got.sort();
                wanted.sort();
                assert_eq!(got, wanted);
            }
            let timed = "[00:01.00]uno\n[00:02.00]\n[00:03.50]dos";
            for body in ["one\n\ntwo", timed, "plain", "", timed] {
                let lyrics = second_track(&mut client).lyrics.map(|lyrics| lyrics.id);
                let change = match (body, lyrics) {
                    ("", Some(lyrics)) => Change::DeleteLyrics { release: id, id: second, lyrics },
                    (_, lyrics) => {
                        Change::SaveLyrics { release: id, id: second, lyrics, text: LyricsText::parse(body).unwrap() }
                    }
                };
                apply(&mut client, change).unwrap();
                assert_eq!(second_track(&mut client).lyrics.map(|lyrics| lyrics.body).unwrap_or_default(), body);
            }
            let lyrics = second_track(&mut client).lyrics.unwrap().id;
            // The path a retry takes: the old lyrics go, a transcription starts.
            apply(&mut client, Change::Transcribe { release: id, id: second, failed: Some(lyrics) }).unwrap();
            assert_ne!(second_track(&mut client).lyrics.unwrap().status, LyricsStatus::Ready);

            let link = share_link(&mut client, id).unwrap();
            println!("share link ok: {}", link.starts_with("https://"));
            assert_eq!(share_link(&mut client, id).unwrap(), link, "the link is reused");

            // TIDAL processes the audio and the cover on its own time.
            for _ in 0..24 {
                let detail = release(&mut client, id).unwrap();
                let statuses: Vec<_> = detail.tracks.iter().map(|track| track.status).collect();
                println!("{statuses:?} cover={:?}", detail.release.cover);
                if statuses.iter().all(|status| !status.pending()) && detail.release.cover.is_some() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_secs(5));
            }
        }));
        apply(&mut client, Change::DeleteRelease(id)).expect("the draft is deleted");
        if let Err(panic) = checks {
            std::panic::resume_unwind(panic);
        }
        assert_eq!(releases(&mut client).unwrap().len(), before.len(), "the account is as it was");
    }
}
