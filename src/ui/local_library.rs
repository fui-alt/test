//! Explicit, read-only copies of music lists. Never stores sessions, account identifiers,
//! stream URLs, artwork URLs, or playlist edit tokens.

use std::collections::{HashSet, VecDeque};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

use serde::{Deserialize, Serialize};

use crate::backend::{Collection, LinkTo, LinkUse, Req, local_import_id};
use crate::link::Link;
use crate::model::{Target, Track};
use super::{Action, App, Page};

const FILE: &str = "local-library-v1.json";
const MAX_BYTES: u64 = 16 * 1024 * 1024;
const MAX_LISTS: usize = 1000;
const MAX_TRACKS: usize = 20000;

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
        self.title.to_lowercase().contains(query) || self.artists.iter().any(|name| name.to_lowercase().contains(query))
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Library {
    version: u32,
    playlists: Vec<Playlist>,
    #[serde(default)]
    songs: Vec<Song>,
}

impl Default for Library {
    fn default() -> Self {
        Self { version: 1, playlists: Vec::new(), songs: Vec::new() }
    }
}

impl Library {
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
    if opened.c.is_album || (title.is_none() && opened.c.is_show()) {
        return;
    }
    let ready = opened.complete && !app.lists.loading(id) && !app.lists.moving(id)
        && !app.sorting.contains_key(id) && app.local_library.is_some()
        && app.backend.playlist_cache_scope() == app.offline_playlist_scope;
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

/// Only a song or a regular playlist is accepted. Never resolve arbitrary URLs,
/// albums, channels, jam links, or automatically generated radio/mix lists here.
fn import_link(text: &str) -> Option<Link> {
    if text.len() > 4096 {
        return None;
    }
    match crate::link::parse(text)? {
        Link::Song { id, .. } if valid_id(&id) => Some(Link::Song { id, list: None, start: None }),
        Link::Page(Target::Playlist(id)) if id.starts_with("PL") && id.len() <= 128 => Some(Link::Page(Target::Playlist(id))),
        _ => None,
    }
}

pub(super) fn finish_song_import(app: &mut App, round: u64, found: Result<LinkTo, String>) {
    let epoch = app.backend.api().epoch();
    if app.local_import_pending != Some((round, epoch)) {
        return;
    }
    app.local_import_pending = None;
    let Ok(LinkTo::Song(track)) = found else {
        app.toast("Could not import song");
        return;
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

fn begin_import(app: &mut App) {
    match import_link(&app.local_import_url) {
        Some(Link::Page(Target::Playlist(id))) => {
            // Reuse the paginated collection page and its explicit copy button.
            app.local_import_url.clear();
            app.go(Page::Playlist(id));
            app.toast("Once the playlist loads, choose Import to Local Library");
        }
        Some(link @ Link::Song { .. }) => {
            app.local_import_round = app.local_import_round.wrapping_add(1);
            let round = app.local_import_round;
            app.local_import_pending = Some((round, app.backend.api().epoch()));
            app.backend.request(Req::Link { link, to: LinkUse::LocalImport(round) });
        }
        _ => app.toast("Enter a YouTube Music song or regular playlist link"),
    }
}

fn song_rows(ui: &mut egui::Ui, songs: &[Song], query: &str, hide_explicit: bool, can_remove: bool,
    actions: &mut Vec<Action>, remove: &mut Option<usize>) {
    let shown: Vec<_> = songs.iter().enumerate().filter(|(_, song)| (!hide_explicit || !song.explicit) && song.matches(query)).collect();
    if shown.is_empty() {
        ui.label("No matching songs");
        return;
    }
    if ui.button("Play all matching songs").clicked() {
        actions.push(Action::PlayFound(shown.iter().map(|(_, song)| song.to_track()).collect(), 0));
    }
    // Bounded initial view. Search narrows large lists without changing their saved order.
    for (position, (index, song)) in shown.iter().take(100).enumerate() {
        ui.push_id(index, |ui| {
            ui.horizontal(|ui| {
                if ui.button("Play").clicked() {
                    actions.push(Action::PlayFound(shown.iter().map(|(_, song)| song.to_track()).collect(), position));
                }
                ui.label(format!("{} — {}", song.title, song.artists.join(", ")));
                if can_remove && ui.button("Remove").clicked() {
                    *remove = Some(*index);
                }
            });
        });
    }
    if shown.len() > 100 {
        ui.label(format!("{} more matching songs; use search to narrow the list", shown.len() - 100));
    }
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
    }
}

fn batch_choices(cards: &[crate::model::Card]) -> Vec<Choice> {
    let mut choices = vec![
        Choice { id: super::LIKED_MUSIC.to_owned(), title: "Liked Songs".to_owned() },
        Choice { id: super::LIBRARY_SONGS.to_owned(), title: "Saved Songs".to_owned() },
    ];
    let mut seen: HashSet<_> = choices.iter().map(|c| c.id.clone()).collect();
    for card in cards {
        if let Target::Playlist(id) = &card.target
            && local_import_id(id)
            && seen.insert(id.clone())
        {
            choices.push(Choice { id: id.clone(), title: card.title.clone() });
        }
    }
    choices
}

fn batch_current(app: &App) -> bool {
    app.logged_in && app.switching_to.is_none()
        && app.backend.playlist_cache_scope().is_some()
        && app.backend.playlist_cache_scope() == app.offline_playlist_scope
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
        app.toast("Selected library import finished; see summary");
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
    let result = found.ok().filter(|c| c.id == choice.id && !c.is_album)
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
            app.local_batch.selected.remove(&choice.id);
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
    let Some(source) = &app.library else {
        ui.label("Load your YouTube Music library to import selected lists.");
        return;
    };
    if source.playlists_failed {
        ui.label("Refresh your YouTube Music library before importing.");
        return;
    }
    let choices = batch_choices(&source.playlists);
    let mut start = false;
    let mut cancel = false;
    ui.collapsing("Import selected YouTube Music lists", |ui| {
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
            batch.selected.retain(|id| choices.iter().any(|c| &c.id == id));
            ui.horizontal(|ui| {
                if ui.button("Select all").clicked() {
                    batch.selected = choices.iter().take(MAX_LISTS).map(|c| c.id.clone()).collect();
                }
                if ui.button("Clear selection").clicked() {
                    batch.selected.clear();
                }
            });
            egui::ScrollArea::vertical().id_salt("local-batch-choices").max_height(240.0).show(ui, |ui| {
                for choice in &choices {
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
            start = ui.add_enabled(!batch.selected.is_empty() && app.local_import_pending.is_none(),
                egui::Button::new(format!("Import {} selected (or retry)", batch.selected.len()))).clicked();
        }
        if batch.total > 0 {
            ui.label(format!("{} imported · {} already saved · {} failed · {} unavailable songs{}",
                batch.imported, batch.duplicates, batch.failed, batch.unavailable,
                if batch.stopped { " · cancelled" } else { "" }));
            if !batch.running() && batch.failed > 0 {
                ui.label("Failed lists stay selected. You can retry them.");
            }
        }
    });
    if cancel {
        app.local_batch.stop();
        app.toast("Remaining imports cancelled");
    }
    if start {
        let selected = choices.into_iter().filter(|c| app.local_batch.selected.contains(&c.id)).collect();
        app.local_batch.prepare(selected, app.backend.api().epoch());
        advance_batch(app);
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
    let mut remove = None;
    let mut remove_song = None;
    let mut import = false;
    let mut cancel = false;
    ui.collapsing(format!("Local Library ({} lists, {} individual songs)", library.playlists.len(), library.songs.len()), |ui| {
        ui.label("On this device only. Imported music lists stay after sign-out.");
        ui.horizontal(|ui| {
            ui.add_enabled(app.local_import_pending.is_none(), egui::TextEdit::singleline(&mut app.local_import_url).hint_text("YouTube Music song or playlist URL").char_limit(4096));
            if app.local_import_pending.is_some() {
                ui.spinner();
                cancel = ui.button("Cancel").clicked();
            } else {
                import = ui.add_enabled(!app.local_batch.running(), egui::Button::new("Import link")).clicked();
            }
        });
        ui.add(egui::TextEdit::singleline(&mut app.local_library_search).hint_text("Search local music").char_limit(256));
        let query = app.local_library_search.trim().to_lowercase();
        ui.push_id("individual-songs", |ui| {
            ui.collapsing(format!("Local Songs ({})", library.songs.len()), |ui| {
                song_rows(ui, &library.songs, &query, app.hide_explicit, true, &mut app.actions, &mut remove_song);
            });
        });
        if library.playlists.is_empty() {
            ui.label("Open a playlist, Liked Songs or Saved Songs and choose Import to Local Library.");
        }
        for (index, list) in library.playlists.iter().enumerate() {
            if !list.title.to_lowercase().contains(&query) && !list.songs.iter().any(|s| s.matches(&query)) {
                continue;
            }
            ui.push_id(index, |ui| {
                ui.collapsing(format!("{} ({} songs)", list.title, list.songs.len()), |ui| {
                    let query = if list.title.to_lowercase().contains(&query) { "" } else { &query };
                    song_rows(ui, &list.songs, query, app.hide_explicit, false, &mut app.actions, &mut None);
                    if ui.button("Remove local copy").on_hover_text("Only removes this device's copy, not the YouTube Music playlist.").clicked() {
                        remove = Some(index);
                    }
                });
            });
        }
    });
    if cancel {
        app.local_import_pending = None;
        app.toast("Import cancelled");
    }
    if import {
        begin_import(app);
    }
    if let Some(index) = remove {
        let result = app.local_library.as_mut().expect("local library is loaded").remove(app.backend.data_dir(), index);
        app.toast(if result.is_ok() { "Local copy removed" } else { "Could not remove local copy" });
    }
    if let Some(index) = remove_song {
        let result = app.local_library.as_mut().expect("local library is loaded").remove_song(app.backend.data_dir(), index);
        app.toast(if result.is_ok() { "Local song removed" } else { "Could not remove local song" });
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
    fn import_links_accept_only_song_and_regular_playlist() {
        assert!(matches!(import_link("https://music.youtube.com/watch?v=abcdefghijk&list=PLabc"), Some(Link::Song { list: None, .. })));
        assert!(matches!(import_link("https://music.youtube.com/playlist?list=PLabc"), Some(Link::Page(Target::Playlist(_)))));
        for link in ["https://example.invalid/watch?v=abcdefghijk", "https://music.youtube.com/browse/MPREabc", "https://music.youtube.com/playlist?list=RDabc", "https://music.youtube.com/channel/UCabc"] {
            assert!(import_link(link).is_none());
        }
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
