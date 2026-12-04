//! Explicit, read-only copies of music lists. Never stores sessions, account identifiers,
//! stream URLs, artwork URLs, or playlist edit tokens.

use std::io::{Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::backend::{LinkTo, LinkUse, Req};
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

pub(super) fn panel(app: &mut App, ui: &mut egui::Ui) {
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
                import = ui.button("Import link").clicked();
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
