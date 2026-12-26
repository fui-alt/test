//! Explicit local music lists; source imports are read-only. Never stores sessions, account identifiers,
//! stream URLs, artwork URLs, or playlist edit tokens.

use std::collections::{HashSet, VecDeque};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

use serde::{Deserialize, Serialize};

use crate::backend::{Collection, LinkTo, LinkUse, Req, local_album_id, local_import_id};
use crate::link::Link;
use crate::model::{Target, Track};
use super::{Action, App, Page};

const FILE: &str = "local-library-v1.json";
const MAX_BYTES: u64 = 16 * 1024 * 1024;
const MAX_LISTS: usize = 1000;
const MAX_TRACKS: usize = 20000;
const MAX_TITLE_CHARS: usize = 256;
const SONG_PAGE_SIZE: usize = 50;
const LIST_PAGE_SIZE: usize = 24;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Song {
    id: String,
    title: String,
    artists: Vec<String>,
    duration: Option<u32>,
    explicit: bool,
    video: bool,
    music_video: bool,
}

fn valid_id(id: &str) -> bool {
    id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

impl Song {
    fn to_track(&self) -> Track {
        Track {
            id: self.id.clone(),
            title: self.title.clone(),
            artists: self.artists.iter().map(|name| crate::model::Link { name: name.clone(), id: None }).collect(),
            duration: self.duration,
            explicit: self.explicit,
            video: self.video,
            music_video: self.music_video,
            ..Track::default()
        }
    }

    fn matches(&self, query: &str) -> bool {
        query.is_empty() || self.title.to_lowercase().contains(query) || self.artists.iter().any(|name| name.to_lowercase().contains(query))
    }

    fn from_track(track: &Track) -> anyhow::Result<Self> {
        anyhow::ensure!(valid_id(&track.id), "invalid or unsupported song identifier");
        Ok(Self {
            id: track.id.clone(),
            title: track.title.clone(),
            artists: track.artists.iter().map(|artist| artist.name.clone()).collect(),
            duration: track.duration,
            explicit: track.explicit,
            video: track.video,
            music_video: track.music_video,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Playlist {
    title: String,
    songs: Vec<Song>,
}

// User-selected file references are kept separate from YouTube IDs. They never
// become Tracks or enter online playback, search, lyrics or account requests.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct LocalFile {
    path: String,
}

impl LocalFile {
    fn valid_path(path: &Path) -> bool {
        if !path.is_absolute() || path.to_str().is_none_or(|s| s.len() > 4096 || s.chars().any(char::is_control)) {
            return false;
        }
        #[cfg(windows)]
        if !matches!(path.components().next(), Some(std::path::Component::Prefix(p))
            if matches!(p.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_))) {
            return false;
        }
        path.extension().and_then(|s| s.to_str()).is_some_and(|ext|
            ["mp3", "m4a", "opus"].iter().any(|allowed| ext.eq_ignore_ascii_case(allowed)))
    }

    fn from_path(path: &Path) -> Option<Self> {
        if !Self::valid_path(path) {
            return None;
        }
        let path = path.canonicalize().ok()?;
        if !Self::valid_path(&path) || !path.metadata().ok().is_some_and(|m| m.is_file() && m.len() > 0) {
            return None;
        }
        if !Self::probe_audio(&path) {
            return None;
        }
        Some(Self { path: path.to_str()?.to_owned() })
    }

    // Check the actual container, not just its suffix. No tag or artwork reads,
    // no writes, and no network requests. Also require at least one decoded sample.
    fn probe_audio(path: &Path) -> bool {
        use lofty::{config::ParseOptions, file::{AudioFile, FileType}, probe::Probe};
        let Some(ext) = path.extension().and_then(|s| s.to_str()) else { return false };
        let expected = match ext.to_ascii_lowercase().as_str() {
            "mp3" => FileType::Mpeg,
            "m4a" => FileType::Mp4,
            "opus" => FileType::Opus,
            _ => return false,
        };
        let Ok(mut file) = std::fs::File::open(path) else { return false };
        let Ok(probe) = Probe::new(std::io::BufReader::new(&mut file))
            .options(ParseOptions::new().read_tags(false))
            .guess_file_type() else { return false };
        if probe.file_type() != Some(expected) {
            return false;
        }
        let Ok(parsed) = probe.read() else { return false };
        let duration_ms = parsed.properties().duration().as_millis() as u64;
        crate::stream::local_file_decoder(file, expected == FileType::Opus, duration_ms)
            .is_ok_and(|mut decoder| decoder.next().is_some())
    }

    fn name(&self) -> &str {
        Path::new(&self.path).file_name().and_then(|s| s.to_str()).unwrap_or("Audio file")
    }
}

struct FileSelection {
    files: Vec<LocalFile>,
    skipped: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Library {
    version: u32,
    playlists: Vec<Playlist>,
    #[serde(default)]
    songs: Vec<Song>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    files: Vec<LocalFile>,
}

impl Default for Library {
    fn default() -> Self {
        Self { version: 1, playlists: Vec::new(), songs: Vec::new(), files: Vec::new() }
    }
}

#[derive(Default)]
pub(super) struct Editor {
    new_title: String,
    active: Option<usize>,
    rename: String,
    add_query: String,
    file_picker: Option<Receiver<Option<FileSelection>>>,
    copy_pending: Option<(u64, u64)>,
    playback: Option<LocalPlayback>,
}

type OpenedAudio = (crate::stream::TrackDecoder, Arc<crate::stream::Shared>);

struct LocalQueue {
    current: LocalFile,
    previous: Vec<LocalFile>,
    remaining: VecDeque<LocalFile>,
    repeat: super::Repeat,
}

impl LocalQueue {
    fn new(current: LocalFile) -> Self {
        Self { current, previous: Vec::new(), remaining: VecDeque::new(), repeat: super::Repeat::Off }
    }

    fn can_add(&self) -> bool {
        self.previous.len() + self.remaining.len() < MAX_LISTS
    }

    fn add(&mut self, file: LocalFile) {
        if self.can_add() {
            self.remaining.push_back(file);
        }
    }

    fn advance(&mut self, remember: bool) -> bool {
        let Some(next) = self.remaining.pop_front() else { return false };
        let old = std::mem::replace(&mut self.current, next);
        if remember {
            self.previous.push(old);
        }
        true
    }

    // Only successful completion can wrap or repeat; an unreadable file must
    // never cause an automatic infinite retry, even on Repeat One.
    fn finished(&mut self) -> bool {
        match self.repeat {
            super::Repeat::One => true,
            super::Repeat::All if self.remaining.is_empty() => {
                if self.previous.is_empty() {
                    return true;
                }
                self.remaining.extend(self.previous.drain(..));
                self.remaining.push_back(self.current.clone());
                self.advance(false)
            }
            _ => self.advance(true),
        }
    }

    fn shuffle_upcoming(&mut self) {
        // Shuffle only future entries; history and the playing file stay put.
        // Generate random indices before changing the order, so failure is atomic.
        let mut swaps = Vec::with_capacity(self.remaining.len().saturating_sub(1));
        for i in (1..self.remaining.len()).rev() {
            let mut bytes = [0u8; 8];
            if getrandom::fill(&mut bytes).is_err() { return; }
            swaps.push((i, (u64::from_le_bytes(bytes) % (i as u64 + 1)) as usize));
        }
        for (i, j) in swaps {
            self.remaining.swap(i, j);
        }
    }

    fn back(&mut self) -> bool {
        let Some(prev) = self.previous.pop() else { return false };
        self.remaining.push_front(std::mem::replace(&mut self.current, prev));
        true
    }
}

struct LocalPlayback {
    queue: LocalQueue,
    generation: u64,
    opening: Option<Receiver<Option<OpenedAudio>>>,
    ctx: egui::Context,
}

fn open_local_audio(file: &LocalFile) -> Option<OpenedAudio> {
    use lofty::{config::ParseOptions, file::{AudioFile, FileType}, probe::Probe};
    let path = Path::new(&file.path);
    if !LocalFile::valid_path(path) { return None; }
    let canonical = path.canonicalize().ok()?;
    if canonical != path || !LocalFile::valid_path(&canonical) { return None; }
    let mut input = std::fs::File::open(canonical).ok()?;
    if !input.metadata().ok().is_some_and(|m| m.is_file() && m.len() > 0) { return None; }
    let expected = match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "mp3" => FileType::Mpeg,
        "m4a" => FileType::Mp4,
        "opus" => FileType::Opus,
        _ => return None,
    };
    let probe = Probe::new(std::io::BufReader::new(&mut input))
        .options(ParseOptions::new().read_tags(false)).guess_file_type().ok()?;
    if probe.file_type() != Some(expected) { return None; }
    let duration = probe.read().ok()?.properties().duration().as_millis() as u64;
    let shared = crate::stream::Shared::from_local_file(input, expected == FileType::Opus, duration).ok()?;
    let decoder = crate::stream::decoder(shared.clone(), true).ok()?;
    Some((decoder, shared))
}

pub(super) fn local_playing(app: &App) -> bool {
    app.local_editor.playback.is_some()
}

// The first local playback mode has no online queue, radio, jam or network speakers.
fn local_allowed(app: &App) -> bool {
    app.queue.entries.is_empty() && !app.jam.active() && !app.destination.is_remote()
        && !app.buffering
}

pub(super) fn stop_local(app: &mut App) {
    if app.local_editor.playback.take().is_some() {
        app.generation = app.alloc_generation();
        app.audio.status.wanted_gen.store(app.generation, Ordering::Relaxed);
        app.audio.send(crate::audio::AudioCmd::Stop);
        app.audio.status.duration_ms.store(0, Ordering::Relaxed);
    }
}

pub(super) fn toggle_local(app: &mut App) -> bool {
    let Some(local) = &app.local_editor.playback else { return false };
    if local.opening.is_none() {
        app.audio.send(if app.playing() { crate::audio::AudioCmd::Pause } else { crate::audio::AudioCmd::Resume });
    }
    true
}

pub(super) fn finish_local(app: &mut App, generation: u64) -> bool {
    if app.local_editor.playback.as_ref().is_some_and(|local| local.generation == generation) {
        if app.sleep == Some(super::Sleep::SongEnd) {
            app.set_sleep(None);
            stop_local(app);
        } else if app.local_editor.playback.as_mut().is_some_and(|local| local.queue.finished()) {
            restart_local(app);
        } else {
            stop_local(app);
        }
        return true;
    }
    false
}

pub(super) fn next_local(app: &mut App) -> bool {
    let Some(local) = &app.local_editor.playback else { return false };
    if !local.queue.remaining.is_empty() {
        let remember = local.opening.is_none();
        advance_local(app, remember);
    }
    true
}

pub(super) fn prev_local(app: &mut App) -> bool {
    let Some(local) = &mut app.local_editor.playback else { return false };
    if local.opening.is_none() && app.audio.status.position() > std::time::Duration::from_secs(3) {
        app.audio.send(crate::audio::AudioCmd::Seek(std::time::Duration::ZERO));
    } else if local.queue.back() {
        restart_local(app);
    } else if local.opening.is_none() {
        app.audio.send(crate::audio::AudioCmd::Seek(std::time::Duration::ZERO));
    }
    true
}

fn restart_local(app: &mut App) {
    if !local_allowed(app) {
        stop_local(app);
        return;
    }
    if let Some(local) = app.local_editor.playback.take() {
        begin_local_queue(app, local.queue, &local.ctx);
    }
}

fn advance_local(app: &mut App, remember: bool) {
    let Some(local) = &mut app.local_editor.playback else { return };
    if local.queue.advance(remember) {
        restart_local(app);
    } else {
        stop_local(app);
    }
}

fn begin_local(app: &mut App, file: LocalFile, ctx: &egui::Context) {
    begin_local_queue(app, LocalQueue::new(file), ctx);
}

fn begin_local_queue(app: &mut App, queue: LocalQueue, ctx: &egui::Context) {
    if !local_allowed(app) { return; }
    stop_local(app);
    app.drop_pending_play();
    app.clear_staged();
    app.left_from = None;
    app.resume_at = None;
    app.ab_loop = None;
    app.lyrics = None;
    app.segments = None;
    app.generation = app.alloc_generation();
    app.audio.status.wanted_gen.store(app.generation, Ordering::Relaxed);
    app.audio.send(crate::audio::AudioCmd::Stop);
    let (tx, rx) = mpsc::channel();
    let file = queue.current.clone();
    app.local_editor.playback = Some(LocalPlayback {
        queue, generation: app.generation, opening: Some(rx), ctx: ctx.clone(),
    });
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let _ = tx.send(open_local_audio(&file));
        ctx.request_repaint();
    });
}

pub(super) fn poll_local(app: &mut App) {
    if !local_allowed(app) {
        stop_local(app);
        return;
    }
    let Some(local) = &mut app.local_editor.playback else { return };
    let Some(rx) = &local.opening else { return };
    let result = match rx.try_recv() {
        Ok(result) => result,
        Err(TryRecvError::Empty) => return,
        Err(TryRecvError::Disconnected) => None,
    };
    let generation = local.generation;
    local.opening = None;
    if generation != app.generation {
        app.local_editor.playback = None;
        return;
    }
    if let Some((decoder, shared)) = result {
        app.audio.status.duration_ms.store(shared.duration_ms, Ordering::Relaxed);
        app.audio.send(crate::audio::AudioCmd::Start { generation, decoder, shared, at: std::time::Duration::ZERO });
    } else {
        advance_local(app, false);
        app.toast("Could not open local audio. Check the file and its format.");
    }
}

enum Change {
    Create(String),
    Rename(usize, String),
    Add(usize, Song),
    RemoveEntry(usize, usize),
    MoveEntry(usize, usize, usize),
    RemoveList(usize),
    RemoveSong(usize),
    RemoveFile(usize),
}

fn edit_title(title: &str) -> anyhow::Result<String> {
    let title = title.trim();
    anyhow::ensure!(!title.is_empty() && title.chars().count() <= MAX_TITLE_CHARS
        && !title.chars().any(char::is_control), "invalid playlist title");
    Ok(title.to_owned())
}

impl Library {
    fn unique_title(&self, title: &str, except: Option<usize>) -> bool {
        let key = title.trim().to_lowercase();
        !self.playlists.iter().enumerate().any(|(i, list)| Some(i) != except && list.title.trim().to_lowercase() == key)
    }

    /// All manual edits are staged on a copy, validated and saved before publication.
    fn edit(&mut self, dir: &Path, change: Change) -> anyhow::Result<()> {
        let mut next = self.clone();
        match change {
            Change::Create(title) => {
                let title = edit_title(&title)?;
                anyhow::ensure!(next.unique_title(&title, None), "playlist title already exists");
                next.playlists.push(Playlist { title, songs: Vec::new() });
            }
            Change::Rename(index, title) => {
                let title = edit_title(&title)?;
                let list = next.playlists.get(index).ok_or_else(|| anyhow::anyhow!("unknown local playlist"))?;
                if list.title == title {
                    return Ok(());
                }
                anyhow::ensure!(next.unique_title(&title, Some(index)), "playlist title already exists");
                next.playlists[index].title = title;
            }
            Change::Add(index, song) => {
                let list = next.playlists.get_mut(index).ok_or_else(|| anyhow::anyhow!("unknown local playlist"))?;
                anyhow::ensure!(valid_id(&song.id) && !list.songs.iter().any(|s| s.id == song.id), "invalid or duplicate song");
                list.songs.push(song);
            }
            Change::RemoveEntry(index, row) => {
                let list = next.playlists.get_mut(index).ok_or_else(|| anyhow::anyhow!("unknown local playlist"))?;
                anyhow::ensure!(row < list.songs.len(), "unknown playlist entry");
                list.songs.remove(row);
            }
            Change::MoveEntry(index, from, to) => {
                let list = next.playlists.get_mut(index).ok_or_else(|| anyhow::anyhow!("unknown local playlist"))?;
                anyhow::ensure!(from < list.songs.len() && to < list.songs.len(), "invalid entry position");
                if from == to {
                    return Ok(());
                }
                let song = list.songs.remove(from);
                list.songs.insert(to, song);
            }
            Change::RemoveList(index) => return self.remove(dir, index),
            Change::RemoveSong(index) => return self.remove_song(dir, index),
            Change::RemoveFile(index) => {
                anyhow::ensure!(index < next.files.len(), "unknown local file");
                next.files.remove(index);
            }
        }
        next.store(dir)?;
        *self = next;
        Ok(())
    }

    pub(super) fn load(dir: &Path) -> anyhow::Result<Self> {
        let file = match std::fs::File::open(dir.join(FILE)) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        };
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        anyhow::ensure!(bytes.len() as u64 <= MAX_BYTES, "local library too large");
        let library: Self = serde_json::from_slice(&bytes)?;
        library.validate()?;
        Ok(library)
    }

    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.version == 1 && self.playlists.len() <= MAX_LISTS, "unsupported local library");
        anyhow::ensure!(self.songs.len() <= MAX_TRACKS && self.songs.iter().all(|song| valid_id(&song.id)), "invalid local songs");
        let mut paths = HashSet::new();
        anyhow::ensure!(self.files.len() <= MAX_TRACKS && self.files.iter().all(|file|
            LocalFile::valid_path(Path::new(&file.path)) && paths.insert(&file.path)), "invalid local file references");
        for list in &self.playlists {
            anyhow::ensure!(!list.title.trim().is_empty() && list.songs.len() <= MAX_TRACKS, "invalid local playlist");
            anyhow::ensure!(list.songs.iter().all(|song| valid_id(&song.id)), "invalid local song identifier");
        }
        Ok(())
    }

    // Write a new file and replace only on success. A failed import leaves both the
    // in-memory library and the last saved copy unchanged.
    fn store(&self, dir: &Path) -> anyhow::Result<()> {
        self.validate()?;
        let bytes = serde_json::to_vec(self)?;
        anyhow::ensure!(bytes.len() as u64 <= MAX_BYTES, "local library too large");
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join(format!("local-library-{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| -> anyhow::Result<()> {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts.open(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, dir.join(FILE))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(tmp);
        }
        result
    }

    fn import(&mut self, dir: &Path, title: &str, tracks: &[Track]) -> anyhow::Result<bool> {
        anyhow::ensure!(!title.trim().is_empty() && tracks.len() <= MAX_TRACKS, "invalid local playlist");
        let songs = tracks.iter().map(Song::from_track).collect::<anyhow::Result<Vec<_>>>()?;
        // Repeated entries within the original playlist are intentional. Reimporting
        // an identical list is a no-op, even when its display metadata changed.
        if self.playlists.iter().any(|list| list.title == title
            && list.songs.iter().map(|song| &song.id).eq(songs.iter().map(|song| &song.id))) {
            return Ok(false);
        }
        let mut next = self.clone();
        next.playlists.push(Playlist { title: title.to_owned(), songs });
        next.store(dir)?;
        *self = next;
        Ok(true)
    }

    // Save selected references as one transaction, without writing to the audio files.
    fn import_files(&mut self, dir: &Path, files: Vec<LocalFile>) -> anyhow::Result<usize> {
        let mut next = self.clone();
        let mut seen: HashSet<_> = next.files.iter().map(|f| f.path.clone()).collect();
        let before = next.files.len();
        next.files.extend(files.into_iter().filter(|f| seen.insert(f.path.clone())));
        let added = next.files.len() - before;
        if added > 0 {
            next.store(dir)?;
            *self = next;
        }
        Ok(added)
    }

    fn import_song(&mut self, dir: &Path, track: &Track) -> anyhow::Result<bool> {
        let song = Song::from_track(track)?;
        if self.songs.iter().any(|s| s.id == song.id) {
            return Ok(false);
        }
        let mut next = self.clone();
        next.songs.push(song);
        next.store(dir)?;
        *self = next;
        Ok(true)
    }

    fn remove_song(&mut self, dir: &Path, index: usize) -> anyhow::Result<()> {
        anyhow::ensure!(index < self.songs.len(), "unknown local song");
        let mut next = self.clone();
        next.songs.remove(index);
        next.store(dir)?;
        *self = next;
        Ok(())
    }

    fn remove(&mut self, dir: &Path, index: usize) -> anyhow::Result<()> {
        anyhow::ensure!(index < self.playlists.len(), "unknown local playlist");
        let mut next = self.clone();
        next.playlists.remove(index);
        next.store(dir)?;
        *self = next;
        Ok(())
    }
}

pub(super) fn import_button(app: &mut App, ui: &mut egui::Ui, id: &str, title: Option<&str>) {
    let Some(opened) = app.lists.get(id) else { return };
    let supported = if opened.c.is_album { local_album_id(id) } else { local_import_id(id) && (title.is_some() || !opened.c.is_show()) };
    if !supported {
        return;
    }
    let ready = opened.complete && !app.lists.loading(id) && !app.lists.moving(id)
        && !app.sorting.contains_key(id) && app.local_library.is_some()
        && import_scope_current(app);
    let clicked = ui.add_enabled(ready, egui::Button::new("Import to Local Library"))
        .on_hover_text("Copy the loaded list to this device. It stays after sign-out. No audio is downloaded.").clicked();
    if !clicked {
        return;
    }
    let title = title.unwrap_or(&opened.c.title);
    let count = opened.c.tracks.len();
    let unavailable = opened.c.count.unwrap_or(count as u64).saturating_sub(count as u64);
    let result = app.local_library.as_mut().expect("enabled only with loaded local library")
        .import(app.backend.data_dir(), title, &opened.c.tracks);
    match result {
        Ok(true) if unavailable > 0 => app.toast(format!("Imported {count} available songs; {unavailable} not listed by the source")),
        Ok(true) => app.toast(format!("Imported {count} songs to Local Library")),
        Ok(false) => app.toast("This list is already in Local Library"),
        Err(_) => app.toast("Local import failed; the saved library was not changed"),
    }
}

/// Accept songs, regular playlists and explicit album IDs, including shared album
/// playlist links. Never resolve arbitrary URLs, channels, jam links or radio/mix lists.
fn shared_album_url(url: &str) -> bool {
    url.strip_prefix("https://music.youtube.com/playlist?list=OLAK5uy_").is_some_and(|id| {
        !id.is_empty() && id.len() <= 120
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    })
}

fn import_link(text: &str) -> Option<Link> {
    if text.len() > 4096 {
        return None;
    }
    match crate::link::parse(text)? {
        Link::Song { id, .. } if valid_id(&id) => Some(Link::Song { id, list: None, start: None }),
        Link::Page(Target::Playlist(id)) if id.starts_with("PL") && local_import_id(&id) => Some(Link::Page(Target::Playlist(id))),
        Link::Page(Target::Album(id)) if local_album_id(&id) => Some(Link::Page(Target::Album(id))),
        Link::Resolve(url) if shared_album_url(&url) => Some(Link::Resolve(url)),
        _ => None,
    }
}

fn import_scope_current(app: &App) -> bool {
    app.switching_to.is_none()
        && app.backend.playlist_cache_scope() == app.offline_playlist_scope
}

/// A terminal reply may clear only its own pending operation. Never accept
/// metadata after cancellation, an account change or the start of a switch.
fn take_song_reply(pending: &mut Option<(u64, u64)>, round: u64, epoch: u64, scope_current: bool) -> bool {
    if !pending.is_some_and(|(asked, _)| asked == round) {
        return false;
    }
    pending.take() == Some((round, epoch)) && scope_current
}

pub(super) fn finish_song_import(app: &mut App, round: u64, found: Result<LinkTo, String>) {
    let epoch = app.backend.api().epoch();
    let scope_current = import_scope_current(app);
    if !take_song_reply(&mut app.local_import_pending, round, epoch, scope_current) {
        return;
    }
    let track = match found {
        Ok(LinkTo::Song(track)) => track,
        Ok(LinkTo::Page(Target::Album(id))) if local_album_id(&id) => {
            app.local_import_url.clear();
            app.go(Page::Album(id));
            app.toast("Once the album loads, choose Import to Local Library");
            return;
        }
        _ => {
            app.toast("Could not read song or album metadata");
            return;
        }
    };
    let Some(library) = &mut app.local_library else { return };
    match library.import_song(app.backend.data_dir(), &track) {
        Ok(true) => {
            app.local_import_url.clear();
            app.toast("Song imported to Local Songs");
        }
        Ok(false) => app.toast("Song is already in Local Songs"),
        Err(_) => app.toast("Local import failed; the saved library was not changed"),
    }
}

// Multiple links must all identify regular playlists; never silently import just
// the first link or interpret a song, album, mix or account-relative list as one.
fn shared_playlist_choices(text: &str) -> Option<Vec<Choice>> {
    if text.len() > 4096 {
        return None;
    }
    let mut seen = HashSet::new();
    let mut choices = Vec::new();
    for word in text.split_whitespace() {
        let Link::Page(Target::Playlist(id)) = import_link(word)? else { return None };
        if seen.insert(id.clone()) {
            choices.push(Choice { id, title: format!("Shared playlist {}", choices.len() + 1) });
        }
    }
    (!choices.is_empty() && choices.len() <= MAX_LISTS).then_some(choices)
}

fn begin_import(app: &mut App) {
    if !import_scope_current(app) {
        app.toast("Wait for the account change to finish before importing");
        return;
    }
    if app.local_batch.running() || app.local_import_pending.is_some() {
        return;
    }
    if let Some(choices) = shared_playlist_choices(&app.local_import_url) {
        // Ownership is not required; the service decides whether access is allowed.
        if !batch_current(app) {
            app.toast("Sign in to import shared playlists");
            return;
        }
        app.local_batch.prepare(choices, app.backend.api().epoch());
        app.local_batch.shared_links = true;
        advance_batch(app);
        // Keep the links for retry if a source is unavailable.
        return;
    }
    if app.local_import_url.split_whitespace().count() > 1 {
        app.toast("For multiple imports, paste only regular playlist links, one per line");
        return;
    }
    match import_link(&app.local_import_url) {
        Some(Link::Page(Target::Album(id))) => {
            app.local_import_url.clear();
            app.go(Page::Album(id));
            app.toast("Once the album loads, choose Import to Local Library");
        }
        Some(link @ (Link::Song { .. } | Link::Resolve(_))) => {
            app.local_import_round = app.local_import_round.wrapping_add(1);
            let round = app.local_import_round;
            app.local_import_pending = Some((round, app.backend.api().epoch()));
            app.backend.request(Req::Link { link, to: LinkUse::LocalImport(round) });
        }
        _ => app.toast("Enter a YouTube Music song, regular playlist or album link"),
    }
}

#[derive(Clone, Default)]
struct PageCursor {
    query: String,
    page: usize,
}

fn page_bounds(total: usize, requested: usize, size: usize) -> (usize, usize, std::ops::Range<usize>) {
    let pages = total.div_ceil(size).max(1);
    let page = requested.min(pages - 1);
    let start = page * size;
    (page, pages, start..(start + size).min(total))
}

/// UI-only paging. A changed filter starts at page one; deletion cannot leave
/// the user on an out-of-bounds page. Underlying row indices remain unchanged.
fn page_controls(ui: &mut egui::Ui, query: &str, total: usize, size: usize, salt: &str) -> std::ops::Range<usize> {
    let id = ui.scope_id().with(salt);
    let mut cursor = ui.data(|d| d.get_temp::<PageCursor>(id)).unwrap_or_default();
    if cursor.query != query {
        cursor.query = query.to_owned();
        cursor.page = 0;
    }
    let (page, pages, _) = page_bounds(total, cursor.page, size);
    cursor.page = page;
    if pages > 1 {
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(cursor.page > 0, egui::Button::new("Previous")).clicked() {
                cursor.page = cursor.page.saturating_sub(1);
            }
            if ui.add_enabled(cursor.page + 1 < pages, egui::Button::new("Next")).clicked() {
                cursor.page += 1;
            }
            let (_, _, range) = page_bounds(total, cursor.page, size);
            ui.label(format!("{}–{} of {} · page {}/{}", range.start + 1, range.end, total, cursor.page + 1, pages));
        });
    } else {
        ui.label(format!("{total} results"));
    }
    let (_, _, range) = page_bounds(total, cursor.page, size);
    ui.data_mut(|d| d.insert_temp(id, cursor));
    range
}

#[derive(Clone, Copy)]
enum RowMode {
    Individual,
    Playlist(usize),
    ReadOnly,
}

fn song_rows(ui: &mut egui::Ui, songs: &[Song], query: &str, hide_explicit: bool, mode: RowMode,
    actions: &mut Vec<Action>, change: &mut Option<Change>) {
    let shown: Vec<_> = songs.iter().enumerate().filter(|(_, song)| (!hide_explicit || !song.explicit) && song.matches(query)).collect();
    if shown.is_empty() {
        ui.label("No matching songs");
        return;
    }
    if ui.button("Play all matching songs").clicked() {
        actions.push(Action::PlayFound(shown.iter().map(|(_, song)| song.to_track()).collect(), 0));
    }
    let range = page_controls(ui, query, shown.len(), SONG_PAGE_SIZE, "local-song-pages");
    for (position, (index, song)) in shown.iter().enumerate().skip(range.start).take(range.len()) {
        ui.push_id(index, |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui.button("Play").clicked() {
                    actions.push(Action::PlayFound(shown.iter().map(|(_, song)| song.to_track()).collect(), position));
                }
                ui.label(format!("{} — {}", song.title, song.artists.join(", ")));
                match mode {
                    RowMode::Individual => {
                        if ui.button("Remove").clicked() {
                            *change = Some(Change::RemoveSong(*index));
                        }
                    }
                    RowMode::Playlist(list) => {
                        // Move underlying entries, not positions in the filtered view.
                        if ui.add_enabled(*index > 0, egui::Button::new("Up")).clicked() {
                            *change = Some(Change::MoveEntry(list, *index, index.saturating_sub(1)));
                        }
                        if ui.add_enabled(*index + 1 < songs.len(), egui::Button::new("Down")).clicked() {
                            *change = Some(Change::MoveEntry(list, *index, *index + 1));
                        }
                        if ui.button("Remove from list").clicked() {
                            *change = Some(Change::RemoveEntry(list, *index));
                        }
                    }
                    RowMode::ReadOnly => {}
                }
            });
        });
    }
}

/// Search only metadata already imported. Keep the first copy of each id and
/// never offer a song already in the destination. No network or account edits.
fn add_candidates<'a>(library: &'a Library, index: usize, query: &str, hide_explicit: bool) -> Vec<&'a Song> {
    let Some(list) = library.playlists.get(index) else { return Vec::new() };
    let mut seen: HashSet<&str> = list.songs.iter().map(|s| s.id.as_str()).collect();
    library.songs.iter().chain(library.playlists.iter().flat_map(|p| p.songs.iter()))
        .filter(|s| (!hide_explicit || !s.explicit) && s.matches(query) && seen.insert(s.id.as_str()))
        .take(51).collect()
}

fn edit_panel(ui: &mut egui::Ui, library: &Library, index: usize, editor: &mut Editor, hide_explicit: bool, change: &mut Option<Change>) {
    let list = &library.playlists[index];
    if editor.active != Some(index) {
        if ui.button("Edit local playlist").clicked() {
            editor.active = Some(index);
            editor.rename = list.title.clone();
            editor.add_query.clear();
        }
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.add(egui::TextEdit::singleline(&mut editor.rename).char_limit(MAX_TITLE_CHARS));
        if ui.add_enabled(!editor.rename.trim().is_empty() && editor.rename.trim() != list.title, egui::Button::new("Rename")).clicked() {
            *change = Some(Change::Rename(index, editor.rename.clone()));
        }
        if ui.button("Done editing").clicked() {
            editor.active = None;
        }
    });
    ui.label("Move Up / Down changes the saved order, including entries hidden by filters.");
    ui.collapsing("Add imported songs", |ui| {
        ui.add(egui::TextEdit::singleline(&mut editor.add_query).hint_text("Find songs in Local Library").char_limit(256));
        let query = editor.add_query.trim().to_lowercase();
        let candidates = add_candidates(library, index, &query, hide_explicit);
        if candidates.is_empty() {
            ui.label("No other matching imported songs. Import a song or playlist first.");
        }
        egui::ScrollArea::vertical().id_salt(("local-add", index)).max_height(180.0).show(ui, |ui| {
            for song in candidates.iter().take(50) {
                ui.push_id(&song.id, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if ui.add_enabled(list.songs.len() < MAX_TRACKS, egui::Button::new("Add")).clicked() {
                            *change = Some(Change::Add(index, (*song).clone()));
                        }
                        ui.label(format!("{} — {}", song.title, song.artists.join(", ")));
                    });
                });
            }
        });
        if candidates.len() > 50 {
            ui.label("More results available; narrow the search.");
        }
    });
}

#[derive(Clone, Debug)]
struct Choice {
    id: String,
    title: String,
}

#[derive(Default)]
pub(super) struct Batch {
    selected: HashSet<String>,
    queued: VecDeque<Choice>,
    pending: Option<(u64, Choice)>,
    cancel: Option<Arc<AtomicBool>>,
    epoch: u64,
    total: usize,
    imported: usize,
    duplicates: usize,
    failed: usize,
    unavailable: u64,
    stopped: bool,
    shared_links: bool,
}

impl Batch {
    fn running(&self) -> bool {
        self.cancel.is_some()
    }

    fn stop(&mut self) {
        if let Some(flag) = self.cancel.take() {
            flag.store(true, Ordering::Release);
        }
        self.queued.clear();
        self.pending = None;
        self.stopped = true;
    }

    pub(super) fn reset(&mut self) {
        self.stop();
        *self = Self::default();
    }

    fn retain_available(&mut self, choices: Option<&[Choice]>) {
        // A failed or unavailable refresh is not evidence that a list disappeared.
        if let Some(choices) = choices {
            self.selected.retain(|id| choices.iter().any(|c| &c.id == id));
        }
    }

    fn prepare(&mut self, choices: Vec<Choice>, epoch: u64) {
        self.total = choices.len();
        self.queued = choices.into();
        self.pending = None;
        self.cancel = Some(Arc::new(AtomicBool::new(false)));
        self.epoch = epoch;
        self.imported = 0;
        self.duplicates = 0;
        self.failed = 0;
        self.unavailable = 0;
        self.stopped = false;
        self.shared_links = false;
    }
}

fn batch_choices<'a>(cards: impl IntoIterator<Item = &'a crate::model::Card>) -> Vec<Choice> {
    let mut choices = vec![
        Choice { id: super::LIKED_MUSIC.to_owned(), title: "Liked Songs".to_owned() },
        Choice { id: super::LIBRARY_SONGS.to_owned(), title: "Saved Songs".to_owned() },
    ];
    let mut seen: HashSet<_> = choices.iter().map(|c| c.id.clone()).collect();
    for card in cards {
        let id = match &card.target {
            Target::Playlist(id) if local_import_id(id) => id,
            Target::Album(id) if local_album_id(id) => id,
            _ => continue,
        };
        if seen.insert(id.clone()) {
            choices.push(Choice { id: id.clone(), title: card.title.clone() });
        }
    }
    choices
}

fn batch_current(app: &App) -> bool {
    app.logged_in && app.offline_playlist_scope.is_some() && import_scope_current(app)
}

fn advance_batch(app: &mut App) {
    if !app.local_batch.running() {
        return;
    }
    if !batch_current(app) || app.backend.api().epoch() != app.local_batch.epoch {
        app.local_batch.reset();
        app.toast("Import stopped because the account changed");
        return;
    }
    let Some(choice) = app.local_batch.queued.pop_front() else {
        app.local_batch.cancel = None;
        app.toast(if app.local_batch.failed > 0 { "Import finished with failures; check sharing permissions, connection and availability" } else { "Library import finished; see summary" });
        return;
    };
    let Some(cancel) = app.local_batch.cancel.clone() else { return };
    app.local_import_round = app.local_import_round.wrapping_add(1);
    let round = app.local_import_round;
    let id = choice.id.clone();
    app.local_batch.pending = Some((round, choice));
    app.backend.request(Req::LocalPlaylist { id, round, epoch: app.local_batch.epoch, cancel });
}

pub(super) fn finish_batch_item(app: &mut App, round: u64, found: Result<Box<Collection>, String>) {
    if !app.local_batch.pending.as_ref().is_some_and(|(asked, _)| *asked == round) {
        return;
    }
    if !batch_current(app) || app.backend.api().epoch() != app.local_batch.epoch {
        app.local_batch.reset();
        return;
    }
    let Some((_, choice)) = app.local_batch.pending.take() else { return };
    let result = found.ok().filter(|c| c.id == choice.id && c.is_album == local_album_id(&choice.id))
        .and_then(|c| {
            let title = if matches!(choice.id.as_str(), super::LIKED_MUSIC | super::LIBRARY_SONGS) || c.title.trim().is_empty() {
                &choice.title
            } else {
                &c.title
            };
            let unavailable = c.count.unwrap_or(c.tracks.len() as u64).saturating_sub(c.tracks.len() as u64);
            app.local_library.as_mut()?.import(app.backend.data_dir(), title, &c.tracks).ok().map(|added| (added, unavailable))
        });
    match result {
        Some((added, unavailable)) => {
            if added {
                app.local_batch.imported += 1;
            } else {
                app.local_batch.duplicates += 1;
            }
            app.local_batch.unavailable = app.local_batch.unavailable.saturating_add(unavailable);
            if !app.local_batch.shared_links {
                app.local_batch.selected.remove(&choice.id);
            }
        }
        None => app.local_batch.failed += 1,
    }
    advance_batch(app);
}

fn batch_panel(app: &mut App, ui: &mut egui::Ui) {
    if app.local_batch.running()
        && (!batch_current(app) || app.backend.api().epoch() != app.local_batch.epoch)
    {
        app.local_batch.reset();
    }
    if !batch_current(app) {
        return;
    }
    // Keep cancellation/progress available even when a refresh of the source
    // library is in progress or fails. Do not rebuild the source choices mid-run.
    let complete = app.library.as_ref().is_some_and(|s| !s.playlists_failed && !s.albums_failed);
    let choices = if app.local_batch.running() {
        None
    } else if let Some(source) = &app.library {
        if !complete {
            ui.label("Some sources did not load. Refresh your library to see all lists and albums.");
        }
        let playlists = source.playlists.iter().filter(|_| !source.playlists_failed);
        let albums = source.albums.iter().filter(|_| !source.albums_failed);
        // Borrow source cards instead of cloning artwork and metadata on every frame.
        Some(batch_choices(playlists.chain(albums)))
    } else {
        ui.label("Load your YouTube Music library to import selected lists.");
        None
    };
    let mut start = false;
    let mut cancel = false;
    ui.collapsing("Import selected YouTube Music lists and albums", |ui| {
        ui.label("Copies music metadata to this device. No changes to your account. Copies already saved remain if you cancel.");
        let batch = &mut app.local_batch;
        if batch.running() {
            let done = batch.imported + batch.duplicates + batch.failed;
            ui.add(egui::ProgressBar::new(done as f32 / batch.total.max(1) as f32).text(format!("{done} / {}", batch.total)));
            if let Some((_, choice)) = &batch.pending {
                ui.label(format!("Reading {}", choice.title));
            }
            cancel = ui.button("Cancel remaining imports").clicked();
        } else {
            batch.retain_available(choices.as_deref().filter(|_| complete));
            if let Some(choices) = &choices {
                ui.horizontal(|ui| {
                    if ui.button("Select all").clicked() {
                        for choice in choices {
                            if batch.selected.len() >= MAX_LISTS { break; }
                            batch.selected.insert(choice.id.clone());
                        }
                    }
                    if ui.button("Clear selection").clicked() {
                        batch.selected.clear();
                    }
                });
                egui::ScrollArea::vertical().id_salt("local-batch-choices").max_height(240.0).show(ui, |ui| {
                    for choice in choices {
                        ui.push_id(&choice.id, |ui| {
                            let mut selected = batch.selected.contains(&choice.id);
                            let enabled = selected || batch.selected.len() < MAX_LISTS;
                            if ui.add_enabled(enabled, egui::Checkbox::new(&mut selected, &choice.title)).changed() {
                                if selected {
                                    batch.selected.insert(choice.id.clone());
                                } else {
                                    batch.selected.remove(&choice.id);
                                }
                            }
                        });
                    }
                });
                let available = choices.iter().filter(|c| batch.selected.contains(&c.id)).count();
                start = ui.add_enabled(available > 0 && app.local_import_pending.is_none(),
                    egui::Button::new(format!("Import {available} selected (or retry)"))).clicked();
            }
        }
        if batch.total > 0 {
            ui.label(format!("{} imported · {} already saved · {} failed · {} unavailable songs{}",
                batch.imported, batch.duplicates, batch.failed, batch.unavailable,
                if batch.stopped { " · cancelled" } else { "" }));
            if !batch.running() && batch.failed > 0 {
                ui.label(if batch.shared_links { "Retry using the original links; already saved lists are not duplicated." } else { "Failed lists stay selected. You can retry them." });
            }
        }
    });
    if cancel {
        app.local_batch.stop();
        app.toast("Remaining imports cancelled");
    }
    if start && let Some(choices) = choices {
        let selected = choices.into_iter().filter(|c| app.local_batch.selected.contains(&c.id)).collect();
        app.local_batch.prepare(selected, app.backend.api().epoch());
        advance_batch(app);
    }
}

fn pick_local_files(editor: &mut Editor, ctx: &egui::Context) {
    let (tx, rx) = mpsc::channel();
    editor.file_picker = Some(rx);
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let selection = rfd::FileDialog::new().set_title("Select local music files")
            .add_filter("Audio files", &["mp3", "m4a", "opus"]).pick_files().map(|paths| {
                let total = paths.len();
                let files: Vec<_> = paths.iter().take(MAX_LISTS).filter_map(|path| LocalFile::from_path(path)).collect();
                FileSelection { skipped: total - files.len(), files }
            });
        let _ = tx.send(selection);
        ctx.request_repaint();
    });
}

pub(super) fn finish_file_selection(app: &mut App) {
    let Some(rx) = &app.local_editor.file_picker else { return };
    match rx.try_recv() {
        Ok(selection) => {
            app.local_editor.file_picker = None;
            if let Some(selection) = selection {
                let count = selection.files.len();
                if let Some(library) = &mut app.local_library {
                    match library.import_files(app.backend.data_dir(), selection.files) {
                        Ok(added) => app.toast(format!("{added} file references added; {} duplicates or skipped", count - added + selection.skipped)),
                        Err(_) => app.toast("Could not save file references; library unchanged"),
                    }
                }
            }
        }
        Err(TryRecvError::Disconnected) => app.local_editor.file_picker = None,
        Err(TryRecvError::Empty) => {}
    }
}

pub(super) fn reset_copy(app: &mut App) {
    app.local_editor.copy_pending = None;
}

pub(super) fn finish_copy(app: &mut App, round: u64, epoch: u64, id: Option<String>, complete: bool) {
    if app.local_editor.copy_pending != Some((round, epoch)) {
        return;
    }
    reset_copy(app);
    if app.backend.api().epoch() != epoch || !batch_current(app) {
        return;
    }
    if let Some(id) = id {
        app.request_library();
        app.toast(if complete { "Private playlist created; check its song count in YouTube Music" } else { "Playlist created, but some additions are unconfirmed. Check this playlist before adding more; do not copy again blindly." });
        app.go(Page::Playlist(id));
    } else {
        app.toast("Playlist creation not confirmed. Check your account before retrying.");
    }
}

pub(super) fn panel(app: &mut App, ui: &mut egui::Ui) {
    if app.local_library.is_some() {
        batch_panel(app, ui);
    }
    let Some(library) = &app.local_library else {
        ui.label("Local Library could not be read. Imports are disabled to protect the existing file.");
        return;
    };
    let scope_current = import_scope_current(app);
    let mut change = None;
    let mut import = false;
    let mut cancel = false;
    let mut copy = None;
    let mut local_start = None;
    let mut local_stop = false;
    let mut local_next = false;
    let mut local_prev = false;
    let mut local_repeat = None;
    let mut local_shuffle = false;
    let mut local_add = None;
    let mut local_toggle = false;
    let mut local_seek = None;
    let can_play_local = local_allowed(app);
    // Snapshot playback status before the UI mutably borrows editor fields.
    let playing_local = app.playing();
    let copy_ready = batch_current(app) && app.local_editor.copy_pending.is_none();
    let account_label = app.account_name.clone().unwrap_or_else(|| "current signed-in account".to_owned());
    egui::CollapsingHeader::new(format!("Local Library ({} lists, {} individual songs)", library.playlists.len(), library.songs.len()))
        .id_salt("local-library-panel").default_open(true).show(ui, |ui| {
        ui.label("On this device only. Imported music lists stay after sign-out. Paste a shared playlist link from any account you can access.");
        ui.horizontal(|ui| {
            ui.add_enabled(app.local_import_pending.is_none() && !app.local_batch.running(), egui::TextEdit::multiline(&mut app.local_import_url).desired_rows(3).hint_text("One song or album URL, or playlist URLs (one per line)").char_limit(4096));
            if app.local_import_pending.is_some() {
                ui.spinner();
                cancel = ui.button("Cancel").clicked();
            } else {
                import = ui.add_enabled(!app.local_batch.running() && scope_current, egui::Button::new("Import links")).clicked();
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.add(egui::TextEdit::singleline(&mut app.local_editor.new_title).hint_text("New local playlist").char_limit(MAX_TITLE_CHARS));
            if ui.add_enabled(!app.local_editor.new_title.trim().is_empty() && library.playlists.len() < MAX_LISTS,
                egui::Button::new("Create playlist")).clicked() {
                change = Some(Change::Create(app.local_editor.new_title.clone()));
            }
        });
        ui.add(egui::TextEdit::singleline(&mut app.local_library_search).hint_text("Search local music").char_limit(256));
        let query = app.local_library_search.trim().to_lowercase();
        egui::CollapsingHeader::new(format!("Local audio files ({})", library.files.len()))
            .id_salt("local-audio-files").show(ui, |ui| {
                ui.label("Play local files on this device. Clear the online queue and leave any listening room before starting. Removing a reference never deletes the original file.");
                if let Some(local) = &app.local_editor.playback {
                    ui.label(format!("Local: {}", local.queue.current.name()));
                    ui.horizontal(|ui| {
                        if local.opening.is_some() {
                            ui.spinner();
                        } else {
                            local_toggle = ui.button(if playing_local { "Pause" } else { "Resume" }).clicked();
                        }
                        local_stop = ui.button("Stop").clicked();
                        local_prev = ui.add_enabled(local.opening.is_none() || !local.queue.previous.is_empty(), egui::Button::new("Previous")).clicked();
                        local_next = ui.add_enabled(!local.queue.remaining.is_empty(), egui::Button::new("Next")).clicked();
                        ui.label(format!("{} queued", local.queue.remaining.len()));
                    });
                    ui.horizontal_wrapped(|ui| {
                        let (label, next) = match local.queue.repeat {
                            super::Repeat::Off => ("Repeat: Off", super::Repeat::All),
                            super::Repeat::All => ("Repeat: All", super::Repeat::One),
                            super::Repeat::One => ("Repeat: One", super::Repeat::Off),
                        };
                        if ui.button(label).clicked() { local_repeat = Some(next); }
                        local_shuffle = ui.add_enabled(local.queue.remaining.len() > 1, egui::Button::new("Shuffle upcoming")).clicked();
                    });
                    if local.opening.is_none()
                        && let Some(duration) = app.audio.status.duration()
                    {
                        let mut secs = app.audio.status.position().as_secs_f32().min(duration.as_secs_f32());
                        if ui.add(egui::Slider::new(&mut secs, 0.0..=duration.as_secs_f32()).text("seconds")).changed() {
                            local_seek = Some(std::time::Duration::from_secs_f32(secs));
                        }
                    }
                }
                if ui.add_enabled(app.local_editor.file_picker.is_none(), egui::Button::new("Add audio files")).clicked() {
                    pick_local_files(&mut app.local_editor, ui.ctx());
                }
                if app.local_editor.file_picker.is_some() {
                    ui.spinner();
                }
                let matching: Vec<_> = library.files.iter().enumerate().filter(|(_, file)|
                    query.is_empty() || file.name().to_lowercase().contains(&query)).collect();
                let range = page_controls(ui, &query, matching.len(), SONG_PAGE_SIZE, "local-file-pages");
                for &(index, file) in &matching[range] {
                    ui.push_id(index, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(file.name());
                            if ui.add_enabled(can_play_local, egui::Button::new("Play")).clicked() {
                                local_start = Some(file.clone());
                            }
                            if ui.add_enabled(app.local_editor.playback.as_ref().is_some_and(|p| p.queue.can_add()), egui::Button::new("Add to local queue")).clicked() {
                                local_add = Some(file.clone());
                            }
                            if ui.button("Remove reference").clicked() {
                                change = Some(Change::RemoveFile(index));
                            }
                        });
                    });
                }
            });
        ui.push_id("individual-songs", |ui| {
            egui::CollapsingHeader::new(format!("Local Songs ({})", library.songs.len()))
                .id_salt("local-individual-songs").show(ui, |ui| {
                song_rows(ui, &library.songs, &query, app.hide_explicit, RowMode::Individual, &mut app.actions, &mut change);
            });
        });
        if library.playlists.is_empty() {
            ui.label("Open an album, playlist, Liked Songs or Saved Songs and choose Import to Local Library.");
        }
        let matching: Vec<_> = library.playlists.iter().enumerate().filter(|(_, list)| {
            query.is_empty() || list.title.to_lowercase().contains(&query)
                || list.songs.iter().any(|s| (!app.hide_explicit || !s.explicit) && s.matches(&query))
        }).collect();
        if !library.playlists.is_empty() && matching.is_empty() {
            ui.label("No matching playlists");
        }
        let range = page_controls(ui, &query, matching.len(), LIST_PAGE_SIZE, "local-list-pages");
        for &(index, list) in &matching[range] {
            ui.push_id(index, |ui| {
                egui::CollapsingHeader::new(format!("{} ({} songs)", list.title, list.songs.len()))
                    .id_salt("local-list-header").show(ui, |ui| {
                    let query = if list.title.to_lowercase().contains(&query) { "" } else { &query };
                    edit_panel(ui, library, index, &mut app.local_editor, app.hide_explicit, &mut change);
                    let mode = if app.local_editor.active == Some(index) { RowMode::Playlist(index) } else { RowMode::ReadOnly };
                    song_rows(ui, &list.songs, query, app.hide_explicit, mode, &mut app.actions, &mut change);
                    ui.add_enabled_ui(copy_ready, |ui| {
                        ui.menu_button("Copy to YouTube Music", |ui| {
                            ui.label(format!("Create a new private playlist in {account_label}. Local copy stays unchanged."));
                            let ids: Vec<_> = list.songs.iter().filter(|s| !app.hide_explicit || !s.explicit).map(|s| s.id.clone()).collect();
                            let valid = crate::backend::valid_local_copy(&list.title, &ids);
                            ui.label("Supported: 1–1000 visible songs, in batches of 100. If interrupted, a partial private playlist may remain; no automatic retries.");
                            if ui.add_enabled(valid, egui::Button::new(format!("Confirm copy {} songs", ids.len()))).clicked() {
                                copy = Some((list.title.clone(), ids));
                                ui.close();
                            }
                        });
                    });
                    ui.menu_button("Remove local copy", |ui| {
                        if ui.button("Confirm remove local playlist").clicked() {
                            change = Some(Change::RemoveList(index));
                            ui.close();
                        }
                    });
                });
            });
        }
    });
    if local_stop { stop_local(app); }
    else if local_prev { prev_local(app); }
    else if local_next { next_local(app); }
    if let Some(file) = local_add
        && let Some(local) = &mut app.local_editor.playback
    {
        local.queue.add(file);
    }
    if let Some(local) = &mut app.local_editor.playback {
        if let Some(repeat) = local_repeat { local.queue.repeat = repeat; }
        if local_shuffle { local.queue.shuffle_upcoming(); }
    }
    if local_toggle { toggle_local(app); }
    if let Some(at) = local_seek { app.audio.send(crate::audio::AudioCmd::Seek(at)); }
    if let Some(file) = local_start { begin_local(app, file, ui.ctx()); }
    if cancel {
        app.local_import_pending = None;
        app.toast("Import cancelled");
    }
    if import {
        begin_import(app);
    }
    if let Some((title, video_ids)) = copy
        && batch_current(app) && app.local_editor.copy_pending.is_none()
    {
        app.local_import_round = app.local_import_round.wrapping_add(1);
        let round = app.local_import_round;
        let epoch = app.backend.api().epoch();
        app.local_editor.copy_pending = Some((round, epoch));
        app.backend.request(Req::CopyLocalPlaylist { title, video_ids, epoch, round });
        app.toast("Creating private playlist");
    }
    if let Some(change) = change {
        let created = matches!(&change, Change::Create(_));
        let removed_list = matches!(&change, Change::RemoveList(_));
        let result = app.local_library.as_mut().expect("local library is loaded").edit(app.backend.data_dir(), change);
        if result.is_ok() {
            if created {
                app.local_editor.new_title.clear();
            }
            if removed_list {
                // List indices may have shifted, so discard the previous editor target.
                app.local_editor.active = None;
                app.local_editor.rename.clear();
                app.local_editor.add_query.clear();
            }
            app.toast("Local library updated");
        } else {
            app.toast("Local edit failed (duplicate, invalid entry, limit or storage error); library unchanged");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(std::path::PathBuf);
    impl Temp {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("ytm-local-library-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn song(id: &str) -> Track {
        Track { id: id.to_owned(), title: "fixture".to_owned(), ..Track::default() }
    }

    #[test]
    fn local_queue_back_restores_forward_order_and_skips_failed_files() {
        let file = |name: &str| LocalFile { path: name.to_owned() };
        let mut queue = LocalQueue::new(file("a.mp3"));
        queue.add(file("b.mp3"));
        queue.add(file("c.mp3"));
        assert!(queue.advance(true));
        assert_eq!(queue.current, file("b.mp3"));
        assert!(queue.advance(false));
        assert_eq!(queue.current, file("c.mp3"));
        assert!(queue.back());
        assert_eq!(queue.current, file("a.mp3"));
        assert!(!queue.back());
        assert!(queue.advance(true));
        assert_eq!(queue.current, file("c.mp3"));
        assert!(!queue.advance(true));
    }

    #[test]
    fn local_repeat_all_preserves_cycle_and_repeat_one_keeps_queue() {
        let file = |name: &str| LocalFile { path: name.to_owned() };
        let mut q = LocalQueue::new(file("a.mp3"));
        q.add(file("b.mp3"));
        q.add(file("c.mp3"));
        q.repeat = super::super::Repeat::All;
        for expected in ["b.mp3", "c.mp3", "a.mp3", "b.mp3", "c.mp3"] {
            assert!(q.finished());
            assert_eq!(q.current, file(expected));
        }
        q.repeat = super::super::Repeat::One;
        assert!(q.finished());
        assert_eq!(q.current, file("c.mp3"));
        // Opening failure uses advance(false), not finished().
        assert!(!q.advance(false));
    }

    #[test]
    fn local_shuffle_preserves_entries_and_current() {
        let file = |name: &str| LocalFile { path: name.to_owned() };
        let mut q = LocalQueue::new(file("current.mp3"));
        for name in ["a.mp3", "b.mp3", "a.mp3", "c.mp3"] { q.add(file(name)); }
        q.shuffle_upcoming();
        let mut names: Vec<_> = q.remaining.iter().map(|f| f.path.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["a.mp3", "a.mp3", "b.mp3", "c.mp3"]);
        assert_eq!(q.current, file("current.mp3"));
        assert!(q.previous.is_empty());
    }

    #[test]
    fn local_queue_history_and_upcoming_share_one_bound() {
        let file = LocalFile { path: "fixture.mp3".to_owned() };
        let mut queue = LocalQueue::new(file.clone());
        for _ in 0..=MAX_LISTS {
            queue.add(file.clone());
        }
        assert_eq!(queue.remaining.len(), MAX_LISTS);
        assert!(queue.advance(true));
        assert!(!queue.can_add());
        assert!(queue.back());
        assert_eq!(queue.remaining.len(), MAX_LISTS);
        assert!(queue.advance(false));
        assert!(queue.can_add());
    }

    #[test]
    fn local_file_catalog_keeps_references_separate_and_never_deletes_audio() {
        let dir = Temp::new();
        let path = dir.0.join("example.MP3");
        std::fs::write(&path, b"catalog fixture").unwrap();
        // A synthetic non-audio reference exercises storage only. The actual
        // picker must reject it rather than accepting its extension.
        assert!(LocalFile::from_path(&path).is_none());
        let file = LocalFile { path: path.canonicalize().unwrap().to_str().unwrap().to_owned() };
        assert_eq!(file.name(), "example.MP3");
        let mut lib = Library::default();
        assert_eq!(lib.import_files(&dir.0, vec![file.clone(), file]).unwrap(), 1);
        assert!(lib.songs.is_empty() && lib.playlists.is_empty());
        assert_eq!(Library::load(&dir.0).unwrap(), lib);
        assert!(LocalFile::from_path(&dir.0.join("missing.mp3")).is_none());
        let other = dir.0.join("other.exe");
        std::fs::write(&other, b"fixture").unwrap();
        assert!(LocalFile::from_path(&other).is_none());
        assert!(!LocalFile::valid_path(Path::new("relative.mp3")));
        lib.edit(&dir.0, Change::RemoveFile(0)).unwrap();
        assert!(path.is_file() && Library::load(&dir.0).unwrap().files.is_empty());
    }

    #[test]
    fn round_trip_preserves_order_and_repeated_entries() {
        let dir = Temp::new();
        let mut lib = Library::load(&dir.0).unwrap();
        let tracks = [song("abcdefghijk"), song("1234567890a"), song("abcdefghijk")];
        assert!(lib.import(&dir.0, "Music", &tracks).unwrap());
        assert!(!lib.import(&dir.0, "Music", &tracks).unwrap());
        let loaded = Library::load(&dir.0).unwrap();
        assert_eq!(loaded, lib);
        assert_eq!(loaded.playlists[0].songs.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["abcdefghijk", "1234567890a", "abcdefghijk"]);
        lib.remove(&dir.0, 0).unwrap();
        assert!(Library::load(&dir.0).unwrap().playlists.is_empty());
    }

    #[test]
    fn invalid_import_does_not_change_saved_library() {
        let dir = Temp::new();
        let mut lib = Library::default();
        lib.import(&dir.0, "Good", &[song("abcdefghijk")]).unwrap();
        let before = std::fs::read(dir.0.join(FILE)).unwrap();
        assert!(lib.import(&dir.0, "Bad", &[song("https://example.invalid/")]).is_err());
        assert_eq!(std::fs::read(dir.0.join(FILE)).unwrap(), before);
        assert_eq!(lib.playlists.len(), 1);
    }

    #[test]
    fn corrupt_or_future_version_is_not_loaded_as_empty() {
        let dir = Temp::new();
        std::fs::write(dir.0.join(FILE), b"broken").unwrap();
        assert!(Library::load(&dir.0).is_err());
        std::fs::write(dir.0.join(FILE), br#"{"version":2,"playlists":[]}"#).unwrap();
        assert!(Library::load(&dir.0).is_err());
    }

    #[test]
    fn song_reply_never_accepts_cancelled_stale_or_switching_account() {
        let mut pending = Some((7, 12));
        assert!(!take_song_reply(&mut pending, 6, 12, true));
        assert_eq!(pending, Some((7, 12)));
        assert!(!take_song_reply(&mut pending, 7, 13, true));
        assert_eq!(pending, None);
        pending = Some((8, 13));
        assert!(!take_song_reply(&mut pending, 8, 13, false));
        assert_eq!(pending, None);
        assert!(!take_song_reply(&mut pending, 8, 13, true));
        pending = Some((9, 13));
        assert!(take_song_reply(&mut pending, 9, 13, true));
        assert_eq!(pending, None);
    }

    #[test]
    fn page_bounds_cover_all_rows_and_clamp_after_deletion() {
        assert_eq!(page_bounds(0, 99, 50), (0, 1, 0..0));
        assert_eq!(page_bounds(50, 1, 50), (0, 1, 0..50));
        assert_eq!(page_bounds(121, 1, 50), (1, 3, 50..100));
        assert_eq!(page_bounds(121, 99, 50), (2, 3, 100..121));
        let indices: Vec<_> = (0..3).flat_map(|page| page_bounds(121, page, 50).2).collect();
        assert_eq!(indices, (0..121).collect::<Vec<_>>());
    }

    #[test]
    fn local_playlist_edits_persist_without_changing_source_copies() {
        let dir = Temp::new();
        let mut lib = Library::default();
        lib.import(&dir.0, "Imported", &[song("abcdefghijk"), song("1234567890a")]).unwrap();
        lib.edit(&dir.0, Change::Create("  My playlist  ".into())).unwrap();
        lib.edit(&dir.0, Change::Rename(1, "Renamed".into())).unwrap();
        let candidates = add_candidates(&lib, 1, "", false);
        let first = candidates[0].clone();
        let second = candidates[1].clone();
        lib.edit(&dir.0, Change::Add(1, first)).unwrap();
        lib.edit(&dir.0, Change::Add(1, second)).unwrap();
        lib.edit(&dir.0, Change::MoveEntry(1, 0, 1)).unwrap();
        assert_eq!(lib.playlists[1].songs[0].id, "1234567890a");
        lib.edit(&dir.0, Change::RemoveEntry(1, 0)).unwrap();
        assert_eq!(lib.playlists[1].songs[0].id, "abcdefghijk");
        assert_eq!(lib.playlists[0].songs.len(), 2);
        assert_eq!(lib.playlists[0].songs[0].id, "abcdefghijk");
        assert_eq!(lib.playlists[1].title, "Renamed");
        assert_eq!(Library::load(&dir.0).unwrap(), lib);
    }

    #[test]
    fn duplicate_or_invalid_manual_edits_leave_library_unchanged() {
        let dir = Temp::new();
        let mut lib = Library::default();
        lib.import(&dir.0, "Music", &[song("abcdefghijk")]).unwrap();
        let original = lib.clone();
        let bytes = std::fs::read(dir.0.join(FILE)).unwrap();
        let duplicate = lib.playlists[0].songs[0].clone();
        for change in [Change::Create(" music ".into()), Change::Create(" ".into()),
            Change::Rename(0, "\n".into()), Change::Add(0, duplicate),
            Change::MoveEntry(0, 0, 99), Change::RemoveEntry(0, 99)] {
            assert!(lib.edit(&dir.0, change).is_err());
            assert_eq!(lib, original);
            assert_eq!(std::fs::read(dir.0.join(FILE)).unwrap(), bytes);
        }
    }

    #[test]
    fn failed_edit_write_keeps_memory_and_saved_copy() {
        let dir = Temp::new();
        let mut lib = Library::default();
        lib.edit(&dir.0, Change::Create("Original".into())).unwrap();
        let original = lib.clone();
        let not_dir = dir.0.join(FILE);
        assert!(lib.edit(&not_dir, Change::Rename(0, "Changed".into())).is_err());
        assert_eq!(lib, original);
        assert_eq!(Library::load(&dir.0).unwrap(), original);
    }

    #[test]
    fn add_candidates_deduplicate_and_respect_explicit_filter() {
        let dir = Temp::new();
        let mut lib = Library::default();
        let clean = song("abcdefghijk");
        let mut explicit = song("1234567890a");
        explicit.explicit = true;
        lib.import(&dir.0, "Source", &[clean.clone(), clean.clone(), explicit]).unwrap();
        lib.import_song(&dir.0, &clean).unwrap();
        lib.edit(&dir.0, Change::Create("Destination".into())).unwrap();
        assert_eq!(add_candidates(&lib, 1, "", true).len(), 1);
        assert_eq!(add_candidates(&lib, 1, "", false).len(), 2);
        let selected = add_candidates(&lib, 1, "", true)[0].clone();
        lib.edit(&dir.0, Change::Add(1, selected)).unwrap();
        assert!(add_candidates(&lib, 1, "", true).is_empty());
    }

    #[test]
    fn batch_only_accepts_music_collection_ids() {
        for id in ["LM", super::super::LIBRARY_SONGS, "PLabc_123-"] {
            assert!(local_import_id(id));
        }
        for id in ["PL", "SE", "RDabc", "OLAK5uy_abc", "https://example.invalid", "PLabc?token=x"] {
            assert!(!local_import_id(id));
        }
        let choices = batch_choices(&[]);
        assert_eq!(choices.len(), 2);
        assert_ne!(choices[0].id, choices[1].id);
    }

    #[test]
    fn batch_choices_include_valid_saved_albums_and_deduplicate() {
        let card = |target| crate::model::Card { title: "Fixture".into(), subtitle: String::new(), thumbs: Vec::new(), target, round: false, links: Vec::new(), album: None };
        let choices = batch_choices(&[
            card(Target::Album("MPREb_abc".into())),
            card(Target::Album("MPREb_abc".into())),
            card(Target::Album("MPRE".into())),
            card(Target::Playlist("PLabc".into())),
            card(Target::Artist("UCabc".into())),
        ]);
        assert_eq!(choices.len(), 4);
        assert_eq!(choices[2].id, "MPREb_abc");
        assert_eq!(choices[3].id, "PLabc");
    }

    #[test]
    fn cancelling_batch_invalidates_pending_work_but_retains_selection_for_retry() {
        let choices = batch_choices(&[]);
        let mut batch = Batch::default();
        batch.selected.insert(choices[0].id.clone());
        batch.prepare(choices, 7);
        let flag = batch.cancel.clone().unwrap();
        batch.pending = batch.queued.pop_front().map(|choice| (1, choice));
        batch.stop();
        assert!(flag.load(Ordering::Acquire));
        assert!(batch.pending.is_none() && batch.queued.is_empty() && !batch.running());
        assert_eq!(batch.selected.len(), 1);
        batch.reset();
        assert!(batch.selected.is_empty());
    }

    #[test]
    fn unavailable_batch_source_preserves_retry_selection() {
        let choices = batch_choices(&[]);
        let mut batch = Batch::default();
        batch.selected.insert(choices[0].id.clone());
        batch.selected.insert("PLmissing".to_owned());
        batch.retain_available(None);
        assert_eq!(batch.selected.len(), 2);
        batch.retain_available(Some(&choices));
        assert_eq!(batch.selected.len(), 1);
        assert!(batch.selected.contains(&choices[0].id));
    }

    #[test]
    fn imports_individual_songs_once_and_preserves_existing_lists() {
        let dir = Temp::new();
        let mut lib = Library::default();
        lib.import(&dir.0, "Music", &[song("1234567890a")]).unwrap();
        assert!(lib.import_song(&dir.0, &song("abcdefghijk")).unwrap());
        assert!(!lib.import_song(&dir.0, &song("abcdefghijk")).unwrap());
        let loaded = Library::load(&dir.0).unwrap();
        assert_eq!(loaded, lib);
        assert_eq!(loaded.songs[0].to_track().id, "abcdefghijk");
        lib.remove_song(&dir.0, 0).unwrap();
        assert!(Library::load(&dir.0).unwrap().songs.is_empty());
        assert_eq!(lib.playlists.len(), 1);
    }

    #[test]
    fn previous_version_without_individual_songs_loads() {
        let dir = Temp::new();
        std::fs::write(dir.0.join(FILE), br#"{"version":1,"playlists":[]}"#).unwrap();
        assert_eq!(Library::load(&dir.0).unwrap(), Library::default());
    }

    #[test]
    fn import_links_accept_song_regular_playlist_and_explicit_album() {
        assert!(matches!(import_link("https://music.youtube.com/watch?v=abcdefghijk&list=PLabc"), Some(Link::Song { list: None, .. })));
        assert!(matches!(import_link("https://music.youtube.com/playlist?list=PLabc"), Some(Link::Page(Target::Playlist(_)))));
        assert!(matches!(import_link("https://music.youtube.com/playlist?list=PLother_account-123&si=fixture"), Some(Link::Page(Target::Playlist(id))) if id == "PLother_account-123"));
        assert!(matches!(import_link("https://www.youtube.com/playlist?list=PLother_account-123"), Some(Link::Page(Target::Playlist(id))) if id == "PLother_account-123"));
        assert!(matches!(import_link("https://music.youtube.com/browse/MPREabc"), Some(Link::Page(Target::Album(_)))));
        assert!(matches!(import_link("https://music.youtube.com/playlist?list=OLAK5uy_abc&si=fixture"), Some(Link::Resolve(url)) if url == "https://music.youtube.com/playlist?list=OLAK5uy_abc"));
        assert!(import_link("https://music.youtube.com/playlist?list=OLAK5uy_").is_none());
        assert!(import_link("https://music.youtube.com/@artist").is_none());
        assert!(!shared_album_url("https://example.invalid/playlist?list=OLAK5uy_abc"));
        assert!(!shared_album_url("https://music.youtube.com/playlist?list=OLAK5uy_abc&extra=1"));
        assert!(local_album_id("MPREb_abc-123"));
        assert!(!local_album_id("MPRE"));
        assert!(!local_album_id(&format!("MPRE{}", "a".repeat(125))));
        for link in ["https://example.invalid/watch?v=abcdefghijk", "https://music.youtube.com/browse/MPRE", "https://music.youtube.com/playlist?list=RDabc", "https://music.youtube.com/channel/UCabc"] {
            assert!(import_link(link).is_none());
        }
    }

    #[test]
    fn shared_playlist_links_are_validated_and_deduplicated_in_order() {
        let a = "https://music.youtube.com/playlist?list=PLfirst";
        let b = "https://www.youtube.com/playlist?list=PLsecond&si=fixture";
        let choices = shared_playlist_choices(&format!("{a}\n{b}\n{a}")).unwrap();
        assert_eq!(choices.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["PLfirst", "PLsecond"]);
        for bad in ["https://example.invalid/playlist?list=PLbad", "https://music.youtube.com/playlist?list=LM", "https://music.youtube.com/watch?v=abcdefghijk", "https://music.youtube.com/playlist?list=RDabc"] {
            assert!(shared_playlist_choices(&format!("{a}\n{bad}")).is_none());
        }
        assert!(shared_playlist_choices("").is_none());
        assert!(shared_playlist_choices(&"x".repeat(4097)).is_none());
    }

    #[test]
    fn serializes_only_music_metadata() {
        let mut track = song("abcdefghijk");
        track.thumbs.push(crate::model::Thumb { url: "https://example.invalid/private?secret=fixture".to_owned(), width: 64, height: 64 });
        track.stands_for = Some("other-value".to_owned());
        let song = Song::from_track(&track).unwrap();
        let json = serde_json::to_string(&song).unwrap();
        assert!(!json.contains("secret"));
        assert!(!json.contains("other-value"));
        assert!(!json.contains("url"));
    }
}
