//! The Studio uploader: one thread that hashes the user's files and sends them to TIDAL's
//! storage, one after another, so neither the window nor the worker thread (which owns playback
//! and auto-advance) ever waits for a transfer.
//!
//! TIDAL hands out a pre-signed storage URL per file, so the transfer itself needs no session.
//! The authenticated steps around it — creating the release and its tracks, asking for the URL —
//! are short requests the thread sends to the worker, waiting on a reply channel.
//!
//! An upload never leaves half a release behind: a track whose transfer fails or is cancelled is
//! deleted again, and so is a new release none of whose files made it.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::Duration;

use rune::Waker;

use crate::app::Cmd;
use crate::studio::{Change, Fingerprint, ReleaseKind, Request, Ticket};

/// The largest audio file TIDAL accepts.
const MAX_AUDIO: u64 = 5_000_000_000;
/// The largest cover TIDAL's own uploader accepts.
const MAX_IMAGE: u64 = 10_000_000;
/// How much of a file is read at a time while hashing.
const CHUNK: usize = 1 << 20;
/// How long the storage may accept no bytes at all before the transfer counts as dead. There is
/// no limit on a whole transfer: a large file on a slow line takes as long as it takes.
const STALL: Duration = Duration::from_secs(60);
const CANCELLED: &str = "Cancelled";
const WORKER_GONE: &str = "The TIDAL worker is not running.";

/// The image types a cover may be.
pub(crate) const IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png"];

/// One "upload these" from the user.
pub(crate) struct Batch {
    pub(crate) id: u64,
    pub(crate) target: Target,
    pub(crate) files: Vec<Source>,
    pub(crate) cover: Option<PathBuf>,
    /// Set by the UI to stop the batch; checked between steps and while a file is sent.
    pub(crate) cancel: Arc<AtomicBool>,
}

pub(crate) enum Target {
    New { title: String, kind: ReleaseKind, folder: String },
    Existing(u64),
}

/// One audio file and the title its track gets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Source {
    pub(crate) item: u64,
    pub(crate) path: PathBuf,
    pub(crate) title: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) enum Stage {
    #[default]
    Waiting,
    /// Reading the file to fingerprint it.
    Preparing,
    /// Percent of the file sent.
    Uploading(u8),
    Done,
    Failed(String),
}

pub(crate) enum Progress {
    /// The release the batch goes to, as soon as it exists.
    Release { batch: u64, release: u64 },
    Item { batch: u64, item: u64, stage: Stage },
    /// The batch is over. `error` is a problem that belongs to no single file.
    Finished { batch: u64, error: Option<String> },
}

/// The handle to the uploader thread, which ends when this is dropped.
pub(crate) struct Uploader {
    batches: Sender<Batch>,
}

impl Uploader {
    /// `progress` is the uploader's own channel: a clone of the worker's would keep that one
    /// open after the worker died, and the UI tells its death by the channel closing.
    pub(crate) fn start(worker: Sender<Cmd>, progress: Sender<Progress>, waker: Waker) -> Self {
        let (batches, queue) = mpsc::channel();
        thread::spawn(move || run(queue, Link { worker, progress, waker }));
        Uploader { batches }
    }

    /// Queues `batch` behind whatever is uploading. `false` when the thread is gone.
    pub(crate) fn upload(&self, batch: Batch) -> bool {
        self.batches.send(batch).is_ok()
    }
}

/// The uploader's way to the worker and the UI.
struct Link {
    worker: Sender<Cmd>,
    progress: Sender<Progress>,
    waker: Waker,
}

impl Link {
    fn report(&self, progress: Progress) {
        let _ = self.progress.send(progress);
        self.waker.as_ref()();
    }

    /// Asks the worker for one authenticated step and waits for its answer.
    fn ask<T>(&self, request: impl FnOnce(Sender<Result<T, String>>) -> Request) -> Result<T, String> {
        let (reply, answer) = mpsc::channel();
        self.worker.send(Cmd::Studio(request(reply))).map_err(|_| WORKER_GONE.to_owned())?;
        answer.recv().map_err(|_| WORKER_GONE.to_owned())?
    }
}

fn run(queue: Receiver<Batch>, link: Link) {
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_per_write(Some(STALL))
        .timeout_recv_response(Some(Duration::from_secs(300)))
        .build();
    let agent = ureq::Agent::new_with_config(config);
    while let Ok(batch) = queue.recv() {
        let error = upload(&agent, &link, &batch).err();
        link.report(Progress::Finished { batch: batch.id, error });
    }
}

/// Runs one batch. The error is one that belongs to no single file; each file reports its own.
fn upload(agent: &ureq::Agent, link: &Link, batch: &Batch) -> Result<(), String> {
    let stopped = || batch.cancel.load(Ordering::Relaxed);
    if stopped() {
        return Err(CANCELLED.to_owned());
    }
    let artist = link.ask(|reply| Request::Uploader { reply })?;
    let release = match &batch.target {
        Target::Existing(id) => *id,
        Target::New { title, kind, folder } => link.ask(|reply| Request::NewRelease {
            title: title.clone(),
            kind: *kind,
            artist,
            folder: folder.clone(),
            reply,
        })?,
    };
    link.report(Progress::Release { batch: batch.id, release });

    let mut sent = 0;
    for source in &batch.files {
        let stage = |stage| link.report(Progress::Item { batch: batch.id, item: source.item, stage });
        let result = if stopped() {
            Err(CANCELLED.to_owned())
        } else {
            track(agent, link, batch, release, artist, source, &stage)
        };
        match result {
            Ok(()) => {
                sent += 1;
                stage(Stage::Done);
            }
            Err(error) => stage(Stage::Failed(error)),
        }
    }
    if sent == 0 && matches!(batch.target, Target::New { .. }) {
        link.ask(|reply| Request::Discard { change: Change::DeleteRelease(release), reply })
            .map_err(|error| format!("The empty release could not be removed: {error}"))?;
        return Err(if stopped() { CANCELLED } else { "No track could be uploaded." }.to_owned());
    }
    match &batch.cover {
        Some(cover) if !stopped() => {
            artwork(agent, link, batch, release, cover).map_err(|error| format!("The cover was not uploaded: {error}"))
        }
        _ => Ok(()),
    }
}

fn track(
    agent: &ureq::Agent,
    link: &Link,
    batch: &Batch,
    release: u64,
    artist: u64,
    source: &Source,
    stage: &dyn Fn(Stage),
) -> Result<(), String> {
    stage(Stage::Preparing);
    let file = fingerprint(&source.path, MAX_AUDIO, &batch.cancel)?;
    let size = file.size;
    let ticket = link.ask(|reply| Request::NewTrack {
        release,
        artist,
        title: source.title.clone(),
        file,
        reply,
    })?;
    let mut shown = None;
    let result = send(agent, &ticket, &source.path, size, &batch.cancel, &mut |sent| {
        let percent = (sent * 100 / size) as u8;
        if shown != Some(percent) {
            shown = Some(percent);
            stage(Stage::Uploading(percent));
        }
    });
    if result.is_err()
        && let Ok(id) = ticket.id.parse()
    {
        // The transfer's own error is what the user needs to see.
        let _ = link.ask(|reply| Request::Discard { change: Change::DeleteTrack { release, id }, reply });
    }
    result
}

fn artwork(agent: &ureq::Agent, link: &Link, batch: &Batch, release: u64, path: &Path) -> Result<(), String> {
    let file = fingerprint(path, MAX_IMAGE, &batch.cancel)?;
    let size = file.size;
    let ticket = link.ask(|reply| Request::NewArtwork { file, reply })?;
    send(agent, &ticket, path, size, &batch.cancel, &mut |_| {})?;
    link.ask(|reply| Request::SetCover { release, artwork: ticket.id, reply })
}

/// The MD5 and size TIDAL signs into the upload URL.
fn fingerprint(path: &Path, limit: u64, cancel: &AtomicBool) -> Result<Fingerprint, String> {
    let unreadable = |error: io::Error| format!("Could not read the file: {error}");
    let mut file = File::open(path).map_err(unreadable)?;
    let expected = file.metadata().map_err(unreadable)?.len();
    if expected == 0 {
        return Err("The file is empty.".to_owned());
    }
    if expected > limit {
        return Err(format!("The file is too large: TIDAL accepts up to {}.", megabytes(limit)));
    }
    let mut hasher = md5::Context::new();
    let mut buffer = vec![0; CHUNK];
    let mut size = 0;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.to_owned());
        }
        let read = file.read(&mut buffer).map_err(unreadable)?;
        if read == 0 {
            break;
        }
        hasher.consume(&buffer[..read]);
        size += read as u64;
    }
    Ok(Fingerprint { md5: format!("{:x}", hasher.finalize()), size })
}

fn megabytes(bytes: u64) -> String {
    if bytes >= 1_000_000_000 { format!("{} GB", bytes / 1_000_000_000) } else { format!("{} MB", bytes / 1_000_000) }
}

/// A file that reports how much of it has been read, and stops when the user cancels.
struct Metered<'a> {
    file: io::Take<File>,
    sent: u64,
    cancel: &'a AtomicBool,
    progress: &'a mut dyn FnMut(u64),
}

impl Read for Metered<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other(CANCELLED));
        }
        let read = self.file.read(buffer)?;
        self.sent += read as u64;
        (self.progress)(self.sent);
        Ok(read)
    }
}

/// Streams the file to the URL TIDAL signed for it. The signature covers the length and the
/// MD5, so a file that changed since it was fingerprinted is refused rather than half-accepted.
fn send(
    agent: &ureq::Agent,
    ticket: &Ticket,
    path: &Path,
    size: u64,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64),
) -> Result<(), String> {
    let file = File::open(path).map_err(|error| format!("Could not read the file: {error}"))?;
    let mut body = Metered { file: file.take(size), sent: 0, cancel, progress };
    let mut request = agent
        .put(&ticket.url)
        .header("Content-Type", content_type(path))
        .header("Content-Length", size.to_string());
    for (name, value) in &ticket.headers {
        if !name.eq_ignore_ascii_case("content-length") {
            request = request.header(name, value);
        }
    }
    let response = request.send(ureq::SendBody::from_reader(&mut body));
    if cancel.load(Ordering::Relaxed) {
        return Err(CANCELLED.to_owned());
    }
    // The URL is a credential, and ureq names it in some errors: report the kind only.
    let status = response.map_err(|error| match error {
        ureq::Error::Io(error) => format!("The upload was interrupted: {error}"),
        ureq::Error::Timeout(_) => "The upload stalled.".to_owned(),
        _ => "The upload could not be sent.".to_owned(),
    })?.status();
    if status.is_success() {
        Ok(())
    } else {
        Err(format!("TIDAL's storage refused the file (HTTP {}).", status.as_u16()))
    }
}

fn content_type(path: &Path) -> &'static str {
    let extension = path.extension().and_then(|extension| extension.to_str()).unwrap_or_default();
    match extension.to_ascii_lowercase().as_str() {
        "flac" => "audio/flac",
        "mp3" => "audio/mpeg",
        "m4a" | "mp4" => "audio/mp4",
        "aac" => "audio/aac",
        "ogg" | "oga" => "audio/ogg",
        "wav" => "audio/wav",
        "aif" | "aiff" => "audio/aiff",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    /// A storage server that answers each PUT with the next of `statuses`, and hands back the
    /// headers and body it got.
    fn storage(statuses: Vec<u16>) -> (String, Receiver<(String, Vec<u8>)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/file?signature=secret", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for status in statuses {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream);
                let mut head = String::new();
                while reader.read_line(&mut head).unwrap() > 2 {}
                let head = head.to_ascii_lowercase();
                let length = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .map_or(0, |length| length.trim().parse().unwrap());
                let mut body = vec![0; length];
                // A cancelled upload ends early: that is what the test is about.
                let complete = reader.read_exact(&mut body).is_ok();
                let _ = write!(
                    reader.get_mut(),
                    "HTTP/1.1 {status} x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                if complete {
                    let _ = tx.send((head, body));
                }
            }
        });
        (url, rx)
    }

    /// A worker that grants everything and logs what it was asked.
    fn worker(url: String) -> (Sender<Cmd>, Receiver<String>) {
        let (tx, rx) = mpsc::channel();
        let (log_tx, log) = mpsc::channel();
        thread::spawn(move || {
            let mut next = 100;
            while let Ok(Cmd::Studio(request)) = rx.recv() {
                next += 1;
                let ticket = |file: &Fingerprint| Ticket {
                    id: next.to_string(),
                    url: url.clone(),
                    headers: vec![
                        ("content-length".to_owned(), file.size.to_string()),
                        ("content-md5".to_owned(), file.md5.clone()),
                    ],
                };
                let line = match request {
                    Request::Uploader { reply } => {
                        reply.send(Ok(7)).unwrap();
                        continue;
                    }
                    Request::NewRelease { title, reply, .. } => {
                        reply.send(Ok(1)).unwrap();
                        format!("release {title}")
                    }
                    Request::NewTrack { release, title, file, reply, .. } => {
                        reply.send(Ok(ticket(&file))).unwrap();
                        format!("track {title} in {release}")
                    }
                    Request::NewArtwork { file, reply } => {
                        reply.send(Ok(ticket(&file))).unwrap();
                        "artwork".to_owned()
                    }
                    Request::SetCover { release, reply, .. } => {
                        reply.send(Ok(())).unwrap();
                        format!("cover of {release}")
                    }
                    Request::Discard { change, reply } => {
                        reply.send(Ok(())).unwrap();
                        format!("{change:?}")
                    }
                    _ => panic!("not an uploader step"),
                };
                let _ = log_tx.send(line);
            }
        });
        (tx, log)
    }

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("tsun-upload-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            Dir(path)
        }

        fn file(&self, item: u64, name: &str, bytes: &[u8]) -> Source {
            let path = self.0.join(name);
            std::fs::write(&path, bytes).unwrap();
            Source { item, path, title: name.to_owned() }
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Runs `batch` to its end: each item's last stage, and the batch's own error.
    fn finish(url: String, batch: Batch) -> (Vec<(u64, Stage)>, Option<String>, Vec<String>) {
        let (cmd_tx, log) = worker(url);
        let (ev_tx, ev_rx) = mpsc::channel();
        let uploader = Uploader::start(cmd_tx, ev_tx, Arc::new(|| {}));
        assert!(uploader.upload(batch));
        let mut stages: Vec<(u64, Stage)> = Vec::new();
        loop {
            match ev_rx.recv().expect("the uploader is alive") {
                Progress::Release { .. } => {}
                Progress::Item { item, stage, .. } => match stages.iter_mut().find(|(id, _)| *id == item) {
                    Some(entry) => entry.1 = stage,
                    None => stages.push((item, stage)),
                },
                Progress::Finished { error, .. } => return (stages, error, log.try_iter().collect()),
            }
        }
    }

    fn new_release() -> Target {
        Target::New { title: "R".to_owned(), kind: ReleaseKind::Single, folder: "me".to_owned() }
    }

    fn batch(target: Target, files: Vec<Source>, cover: Option<PathBuf>) -> Batch {
        Batch { id: 1, target, files, cover, cancel: Arc::default() }
    }

    #[test]
    fn a_file_is_sent_whole_with_the_headers_it_was_signed_for() {
        let dir = Dir::new("whole");
        let bytes: Vec<u8> = (0..3_000_000u32).map(|n| n as u8).collect();
        let (url, received) = storage(vec![200, 200]);
        let cover = dir.file(9, "cover.png", b"image").path;
        let source = dir.file(1, "a.flac", &bytes);
        let (stages, error, log) = finish(url, batch(new_release(), vec![source], Some(cover)));
        assert_eq!((stages, error), (vec![(1, Stage::Done)], None));
        assert_eq!(log, ["release R", "track a.flac in 1", "artwork", "cover of 1"]);
        let (head, body) = received.recv().unwrap();
        assert!(body == bytes, "the storage got the file as it is on disk");
        assert!(head.starts_with("put /file?signature=secret "), "{head}");
        assert_eq!(head.matches("content-length: 3000000").count(), 1, "{head}");
        assert!(!head.contains("transfer-encoding"), "a signed upload cannot be chunked: {head}");
        assert!(head.contains(&format!("content-md5: {:x}", md5::compute(&bytes))), "{head}");
        assert!(head.contains("content-type: audio/flac"), "{head}");
        assert!(received.recv().unwrap().0.contains("content-type: image/png"));
    }

    /// One bad file does not take the rest with it, and its empty track is removed.
    #[test]
    fn a_refused_file_is_removed_and_the_rest_go_on() {
        let dir = Dir::new("refused");
        let (url, _received) = storage(vec![403, 200]);
        let files = vec![dir.file(1, "a.wav", b"one"), dir.file(2, "b.wav", b"two"), dir.file(3, "c.wav", b"")];
        let (stages, error, log) = finish(url, batch(Target::Existing(5), files, None));
        assert_eq!(error, None);
        assert!(matches!(&stages[0], (1, Stage::Failed(error)) if error.contains("403") && !error.contains("secret")));
        assert_eq!(stages[1], (2, Stage::Done));
        assert!(matches!(&stages[2], (3, Stage::Failed(error)) if error.contains("empty")));
        assert_eq!(log[0], "track a.wav in 5");
        assert!(log[1].starts_with("DeleteTrack { release: 5,"), "{log:?}");
        assert_eq!(log[2..], ["track b.wav in 5"], "an existing release is never deleted");
    }

    #[test]
    fn a_new_release_with_no_track_is_removed() {
        let dir = Dir::new("none");
        let (url, _received) = storage(vec![500]);
        let (stages, error, log) = finish(url, batch(new_release(), vec![dir.file(1, "a.wav", b"one")], None));
        assert!(matches!(stages[0].1, Stage::Failed(_)));
        assert!(error.is_some());
        assert_eq!(log.last().unwrap(), "DeleteRelease(1)");
    }

    /// Cancelling mid-transfer stops it, and takes back the track and the new release.
    #[test]
    fn cancelling_stops_the_transfer_and_cleans_up() {
        let dir = Dir::new("cancel");
        let source = dir.file(1, "a.wav", &vec![1; 64 << 20]);
        let (url, received) = storage(vec![200]);
        let (cmd_tx, log) = worker(url);
        let (ev_tx, ev_rx) = mpsc::channel();
        let uploader = Uploader::start(cmd_tx, ev_tx, Arc::new(|| {}));
        let batch = batch(new_release(), vec![source], None);
        let cancel = Arc::clone(&batch.cancel);
        uploader.upload(batch);
        let mut last = Stage::Waiting;
        loop {
            match ev_rx.recv().unwrap() {
                Progress::Item { stage, .. } => {
                    if matches!(stage, Stage::Uploading(_)) {
                        cancel.store(true, Ordering::Relaxed);
                    }
                    last = stage;
                }
                Progress::Finished { error, .. } => {
                    assert_eq!(error.as_deref(), Some(CANCELLED));
                    break;
                }
                Progress::Release { .. } => {}
            }
        }
        assert_eq!(last, Stage::Failed(CANCELLED.to_owned()));
        assert!(received.try_recv().is_err(), "the whole file never arrived");
        let log: Vec<String> = log.try_iter().collect();
        assert!(log.iter().any(|line| line.starts_with("DeleteTrack")), "{log:?}");
        assert_eq!(log.last().unwrap(), "DeleteRelease(1)");
    }
}
