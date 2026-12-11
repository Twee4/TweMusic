//! The local music library: songs imported from this computer into one folder, plus the
//! categories the user makes for them. Saved as `local.json` next to the other library files.
//!
//! Importing *moves* the files into the managed folder (a rename, or a copy and delete when the
//! file is on another disk), so everything lives in one place.

use std::{
    borrow::Cow,
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::models::{Track, TrackId};

/// File types that are imported.
pub const EXTENSIONS: &[&str] = &["mp3", "flac", "ogg", "opus", "m4a", "aac", "wav", "wma"];
/// How deep folders are searched when a folder is imported.
const MAX_DEPTH: usize = 8;
const UNKNOWN_ARTIST: &str = "Unknown artist";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalSong {
    /// File name inside the music folder. Unique, and the song's identity.
    pub file: String,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub duration_secs: u64,
    /// File name of the cover picture in the covers folder, taken from the song's tags.
    #[serde(default)]
    pub cover: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Category {
    pub name: String,
    /// File names of the songs in it.
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalLibrary {
    pub songs: Vec<LocalSong>,
    pub categories: Vec<Category>,
    /// True once songs imported before covers existed have been checked for one.
    pub covers_scanned: bool,
    /// Where cover pictures are kept; not saved. Without it no covers are read.
    #[serde(skip)]
    pub covers_dir: Option<PathBuf>,
}

/// What a local song's `thumbnail_url` starts with: the rest is a file in the covers folder.
pub const COVER_PREFIX: &str = "local-cover:";

/// `covers`, next to `local.json`.
pub fn default_covers_dir() -> Option<PathBuf> {
    default_path().map(|path| path.with_file_name("covers"))
}

/// The file behind a `local-cover:` name, or `None` for a name that is not a plain file name.
pub fn cover_path(name: &str) -> Option<PathBuf> {
    is_plain_file_name(name)
        .then(|| default_covers_dir().map(|dir| dir.join(name)))
        .flatten()
}

/// Saves the picture embedded in `path`'s tags into `covers` and returns its file name.
/// Pictures are named by their content, so an album's songs share one file.
fn extract_cover(path: &Path, covers: &Path) -> Option<String> {
    use lofty::{file::TaggedFileExt, picture::PictureType};
    use std::hash::{Hash, Hasher};
    let tagged = lofty::read_from_path(path).ok()?;
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag())?;
    let picture = tag
        .pictures()
        .iter()
        .find(|picture| picture.pic_type() == PictureType::CoverFront)
        .or_else(|| tag.pictures().first())?;
    let data = picture.data();
    // Only formats the app can show, and nothing absurd.
    let extension = if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "jpg"
    } else if data.starts_with(&[0x89, b'P', b'N', b'G']) {
        "png"
    } else if data.len() > 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        "webp"
    } else {
        return None;
    };
    if data.is_empty() || data.len() > 20 * 1024 * 1024 {
        return None;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    data.hash(&mut hasher);
    let name = format!("{:016x}.{extension}", hasher.finish());
    let target = covers.join(&name);
    if !target.exists() {
        fs::create_dir_all(covers).ok()?;
        let temp = covers.join(format!("{name}.tmp"));
        fs::write(&temp, data).ok()?;
        fs::rename(&temp, &target).ok()?;
    }
    Some(name)
}

/// Looks for covers in the given songs' files (run this on a worker thread). Returns the file
/// name and cover of each song that has one.
pub fn scan_covers(dir: &Path, covers: &Path, files: &[String]) -> Vec<(String, String)> {
    files
        .iter()
        .filter(|file| is_plain_file_name(file))
        .filter_map(|file| extract_cover(&dir.join(file), covers).map(|cover| (file.clone(), cover)))
        .collect()
}

/// What an import did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub added: usize,
    /// Files that could not be moved, each with the reason.
    pub failed: Vec<String>,
}

/// `~/Music/TweMusic`, where imported songs are kept.
pub fn default_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Music").join("TweMusic"))
}

/// `local.json`, next to `library.json`.
pub fn default_path() -> Option<PathBuf> {
    crate::library::default_path().map(|path| path.with_file_name("local.json"))
}

pub fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            EXTENSIONS
                .iter()
                .any(|known| known.eq_ignore_ascii_case(extension))
        })
}

/// A file name that is safe to join onto the music folder (no folders, nothing hidden or odd).
fn is_plain_file_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0'])
}

/// Every audio file among `paths`; folders are searched, links are not followed.
pub fn collect_audio(paths: &[PathBuf]) -> Vec<PathBuf> {
    fn walk(path: &Path, depth: usize, found: &mut Vec<PathBuf>) {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if meta.is_file() {
            if is_audio(path) {
                found.push(path.to_path_buf());
            }
        } else if meta.is_dir() && depth < MAX_DEPTH {
            let Ok(entries) = fs::read_dir(path) else {
                return;
            };
            let mut children: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
            children.sort();
            for child in children {
                walk(&child, depth + 1, found);
            }
        }
    }
    let mut found = Vec::new();
    for path in paths {
        walk(path, 0, &mut found);
    }
    found
}

fn group_name(song: &LocalSong, by_artist: bool) -> String {
    if by_artist {
        song.artist.clone()
    } else {
        song.album
            .clone()
            .unwrap_or_else(|| "Unknown album".to_owned())
    }
}

fn clean(value: Option<Cow<'_, str>>) -> Option<String> {
    value
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// Title, artist, album and length from the file's tags; what is missing stays `None` / 0.
fn read_tags(path: &Path) -> (Option<String>, Option<String>, Option<String>, u64) {
    use lofty::{
        file::{AudioFile, TaggedFileExt},
        tag::Accessor,
    };
    let Ok(tagged) = lofty::read_from_path(path) else {
        return (None, None, None, 0);
    };
    let seconds = tagged.properties().duration().as_secs();
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag());
    match tag {
        Some(tag) => (
            clean(tag.title()),
            clean(tag.artist()),
            clean(tag.album()),
            seconds,
        ),
        None => (None, None, None, seconds),
    }
}

/// Describes the song in `path`, which is stored under `file`.
fn read_song(path: &Path, file: &str, covers: Option<&Path>) -> LocalSong {
    let (title, artist, album, duration_secs) = read_tags(path);
    let cover = covers.and_then(|covers| extract_cover(path, covers));
    let stem = Path::new(file)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(file);
    LocalSong {
        file: file.to_owned(),
        title: title.unwrap_or_else(|| stem.to_owned()),
        artist: artist.unwrap_or_else(|| UNKNOWN_ARTIST.to_owned()),
        album,
        duration_secs,
        cover,
    }
}

/// A name for `wanted` that is free in `dir` ("Song.mp3", then "Song (2).mp3", ...).
fn free_name(dir: &Path, wanted: &str, taken: &dyn Fn(&str) -> bool) -> String {
    let path = Path::new(wanted);
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(wanted);
    let extension = path.extension().and_then(|extension| extension.to_str());
    let mut name = wanted.to_owned();
    let mut number = 2;
    while taken(&name) || dir.join(&name).exists() {
        name = match extension {
            Some(extension) => format!("{stem} ({number}).{extension}"),
            None => format!("{stem} ({number})"),
        };
        number += 1;
    }
    name
}

/// Moves a file; across disks that is a copy followed by deleting the original.
fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    if fs::rename(from, to).is_ok() {
        return Ok(());
    }
    fs::copy(from, to)?;
    if let Err(error) = fs::remove_file(from) {
        // Keep one copy rather than two: the new one is complete, so undo the copy.
        let _ = fs::remove_file(to);
        return Err(error);
    }
    Ok(())
}

impl LocalLibrary {
    /// A missing or unreadable file gives an empty library.
    pub fn load_from(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Self>(&text).ok())
            .map(|mut library| {
                library.songs.retain(|song| is_plain_file_name(&song.file));
                library
            })
            .unwrap_or_default()
    }

    /// Writes atomically (temp file, then rename).
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        let temp = path.with_extension("json.tmp");
        fs::write(&temp, json)?;
        fs::rename(&temp, path)
    }

    pub fn song(&self, file: &str) -> Option<&LocalSong> {
        self.songs.iter().find(|song| song.file == file)
    }

    /// Moves the audio files in `sources` (files or folders) into `dir` and adds them.
    pub fn import(&mut self, dir: &Path, sources: &[PathBuf]) -> ImportReport {
        let mut report = ImportReport::default();
        if let Err(error) = fs::create_dir_all(dir) {
            report.failed.push(format!("{}: {error}", dir.display()));
            return report;
        }
        for source in collect_audio(sources) {
            let Some(name) = source
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|name| is_plain_file_name(name))
            else {
                report
                    .failed
                    .push(format!("{}: unusable file name", source.display()));
                continue;
            };
            // A file already in the music folder is only registered, never moved onto itself.
            let already_inside = source.parent().is_some_and(|parent| parent == dir);
            let file = if already_inside {
                if self.song(name).is_some() {
                    continue;
                }
                name.to_owned()
            } else {
                let file = free_name(dir, name, &|candidate| self.song(candidate).is_some());
                if let Err(error) = move_file(&source, &dir.join(&file)) {
                    report.failed.push(format!("{}: {error}", source.display()));
                    continue;
                }
                file
            };
            let song = read_song(&dir.join(&file), &file, self.covers_dir.as_deref());
            self.songs.push(song);
            report.added += 1;
        }
        report
    }

    /// Changes a song's title and artist (blank values are ignored).
    pub fn edit(&mut self, file: &str, title: &str, artist: &str) {
        if let Some(song) = self.songs.iter_mut().find(|song| song.file == file) {
            if !title.trim().is_empty() {
                song.title = title.trim().to_owned();
            }
            if !artist.trim().is_empty() {
                song.artist = artist.trim().to_owned();
            }
        }
    }

    /// Takes a song out of the library and every category. With `delete_from` the file is
    /// deleted from that folder too.
    pub fn remove_song(&mut self, file: &str, delete_from: Option<&Path>) -> io::Result<()> {
        if let Some(dir) = delete_from.filter(|_| is_plain_file_name(file)) {
            match fs::remove_file(dir.join(file)) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        self.songs.retain(|song| song.file != file);
        for category in &mut self.categories {
            category.files.retain(|name| name != file);
        }
        Ok(())
    }

    /// Makes a category; returns its index, or `None` for a blank or repeated name.
    pub fn create_category(&mut self, name: &str) -> Option<usize> {
        let name = name.trim();
        if name.is_empty()
            || self
                .categories
                .iter()
                .any(|category| category.name.eq_ignore_ascii_case(name))
        {
            return None;
        }
        self.categories.push(Category {
            name: name.to_owned(),
            files: Vec::new(),
        });
        Some(self.categories.len() - 1)
    }

    pub fn rename_category(&mut self, index: usize, name: &str) -> bool {
        let name = name.trim();
        let taken =
            self.categories.iter().enumerate().any(|(other, category)| {
                other != index && category.name.eq_ignore_ascii_case(name)
            });
        match self.categories.get_mut(index) {
            Some(category) if !name.is_empty() && !taken => {
                category.name = name.to_owned();
                true
            }
            _ => false,
        }
    }

    /// Which categories hold the song, in category order.
    pub fn categories_of(&self, file: &str) -> Vec<bool> {
        self.categories.iter().map(|category| category.files.iter().any(|name| name == file)).collect()
    }

    /// Puts the song in the category, or takes it out if it is already there.
    pub fn toggle_in_category(&mut self, index: usize, file: &str) {
        let inside = self.categories.get(index).is_some_and(|category| category.files.iter().any(|name| name == file));
        if inside {
            self.remove_from_category(index, file);
        } else {
            self.add_to_category(index, file);
        }
    }

    /// Deletes the category only; its songs stay in the library.
    pub fn delete_category(&mut self, index: usize) -> bool {
        if index < self.categories.len() {
            self.categories.remove(index);
            true
        } else {
            false
        }
    }

    pub fn add_to_category(&mut self, index: usize, file: &str) -> bool {
        if self.song(file).is_none() {
            return false;
        }
        match self.categories.get_mut(index) {
            Some(category) if !category.files.iter().any(|name| name == file) => {
                category.files.push(file.to_owned());
                true
            }
            _ => false,
        }
    }

    pub fn remove_from_category(&mut self, index: usize, file: &str) {
        if let Some(category) = self.categories.get_mut(index) {
            category.files.retain(|name| name != file);
        }
    }

    /// Albums (or artists) with how many songs each has, sorted by name.
    pub fn groups(&self, by_artist: bool) -> Vec<(String, usize)> {
        let mut groups: Vec<(String, usize)> = Vec::new();
        for song in &self.songs {
            let name = group_name(song, by_artist);
            match groups.iter_mut().find(|(existing, _)| *existing == name) {
                Some((_, count)) => *count += 1,
                None => groups.push((name, 1)),
            }
        }
        groups.sort_by_key(|(name, _)| name.to_lowercase());
        groups
    }

    /// What the Local page lists: tab 0 every song by title, tab 1 or 2 the songs of one album
    /// or artist (`group` indexes `groups`), tab 3 the songs of one category in the order they
    /// were added.
    pub fn view(&self, tab: u8, group: Option<usize>) -> Vec<&LocalSong> {
        if tab == 3 {
            return group.map(|index| self.category_songs(index)).unwrap_or_default();
        }
        let mut songs: Vec<&LocalSong> = match (tab, group) {
            (1 | 2, Some(group)) => {
                let by_artist = tab == 2;
                match self.groups(by_artist).get(group) {
                    Some((name, _)) => self
                        .songs
                        .iter()
                        .filter(|song| group_name(song, by_artist) == *name)
                        .collect(),
                    None => Vec::new(),
                }
            }
            (1 | 2, None) => Vec::new(),
            _ => self.songs.iter().collect(),
        };
        songs.sort_by_key(|song| song.title.to_lowercase());
        songs
    }

    /// The songs of one category, in the order they were added.
    pub fn category_songs(&self, index: usize) -> Vec<&LocalSong> {
        self.categories
            .get(index)
            .map(|category| {
                category
                    .files
                    .iter()
                    .filter_map(|file| self.song(file))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// The identity of a local song, stable between runs.
pub fn track_id(file: &str) -> TrackId {
    TrackId(crate::ytmusic::stable_id(&format!("local:{file}")))
}

impl LocalSong {
    /// Where the song's file is, or `None` for a name that is not a plain file name.
    pub fn path_in(&self, dir: &Path) -> Option<PathBuf> {
        is_plain_file_name(&self.file).then(|| dir.join(&self.file))
    }

    /// A track the queue can hold. It has no video ID, which is how local songs are told apart.
    pub fn to_track(&self) -> Track {
        Track {
            id: track_id(&self.file),
            title: self.title.clone(),
            artist: self.artist.clone(),
            album: self.album.clone(),
            duration: Duration::from_secs(self.duration_secs),
            video_id: Some(format!("{}{}", crate::models::LOCAL_PREFIX, self.file)),
            thumbnail_url: self
                .cover
                .as_ref()
                .filter(|cover| is_plain_file_name(cover))
                .map(|cover| format!("{COVER_PREFIX}{cover}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("twe_local_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn recognises_audio_files() {
        assert!(is_audio(Path::new("a/b.MP3")));
        assert!(is_audio(Path::new("song.flac")));
        assert!(!is_audio(Path::new("notes.txt")));
        assert!(!is_audio(Path::new("noextension")));
    }

    #[test]
    fn import_moves_files_into_one_folder() {
        let root = scratch("import");
        let music = root.join("music");
        let inbox = root.join("inbox");
        fs::create_dir_all(inbox.join("album")).unwrap();
        fs::write(inbox.join("one.mp3"), b"x").unwrap();
        fs::write(inbox.join("album/two.ogg"), b"x").unwrap();
        fs::write(inbox.join("readme.txt"), b"x").unwrap();

        let mut library = LocalLibrary::default();
        let report = library.import(&music, &[inbox.clone()]);
        assert_eq!(report.added, 2);
        assert!(report.failed.is_empty());
        assert!(music.join("one.mp3").exists() && music.join("two.ogg").exists());
        assert!(
            !inbox.join("one.mp3").exists(),
            "the original is moved, not copied"
        );
        assert!(
            inbox.join("readme.txt").exists(),
            "other files are left alone"
        );
        // Without tags the file name is the title.
        assert_eq!(library.song("one.mp3").unwrap().title, "one");
        assert_eq!(library.song("one.mp3").unwrap().artist, UNKNOWN_ARTIST);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn same_name_gets_a_number_not_overwritten() {
        let root = scratch("names");
        let music = root.join("music");
        let inbox = root.join("inbox");
        fs::create_dir_all(&inbox).unwrap();
        let mut library = LocalLibrary::default();
        fs::write(inbox.join("a.mp3"), b"first").unwrap();
        library.import(&music, &[inbox.join("a.mp3")]);
        fs::write(inbox.join("a.mp3"), b"second").unwrap();
        library.import(&music, &[inbox.join("a.mp3")]);
        assert_eq!(fs::read(music.join("a.mp3")).unwrap(), b"first");
        assert_eq!(fs::read(music.join("a (2).mp3")).unwrap(), b"second");
        assert_eq!(library.songs.len(), 2);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn categories_and_removal() {
        let root = scratch("cats");
        let music = root.join("music");
        fs::create_dir_all(&music).unwrap();
        fs::write(music.join("a.mp3"), b"x").unwrap();
        fs::write(music.join("b.mp3"), b"x").unwrap();
        let mut library = LocalLibrary::default();
        assert_eq!(library.import(&music, &[music.clone()]).added, 2);

        assert_eq!(library.create_category("  Study "), Some(0));
        assert_eq!(
            library.create_category("study"),
            None,
            "names are unique ignoring case"
        );
        assert_eq!(library.create_category("  "), None);
        assert!(library.add_to_category(0, "a.mp3"));
        assert!(!library.add_to_category(0, "a.mp3"), "no duplicates");
        assert!(!library.add_to_category(0, "missing.mp3"));
        assert_eq!(library.category_songs(0).len(), 1);

        assert!(library.rename_category(0, "Focus"));
        assert!(library.delete_category(0));
        assert_eq!(
            library.songs.len(),
            2,
            "deleting a category keeps its songs"
        );

        library.create_category("Again");
        library.add_to_category(0, "b.mp3");
        library.remove_song("b.mp3", Some(&music)).unwrap();
        assert!(!music.join("b.mp3").exists());
        assert!(library.category_songs(0).is_empty());
        library.remove_song("a.mp3", None).unwrap();
        assert!(
            music.join("a.mp3").exists(),
            "without a folder the file stays"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn groups_and_views() {
        let song = |file: &str, title: &str, artist: &str, album: Option<&str>| LocalSong {
            file: file.into(),
            title: title.into(),
            artist: artist.into(),
            album: album.map(str::to_owned),
            duration_secs: 1,
            cover: None,
        };
        let library = LocalLibrary {
            covers_scanned: false,
            covers_dir: None,
            songs: vec![
                song("b.mp3", "Beta", "Y", Some("Two")),
                song("a.mp3", "alpha", "X", Some("One")),
                song("c.mp3", "Gamma", "X", None),
            ],
            categories: Vec::new(),
        };
        let titles = |tab, group| {
            library
                .view(tab, group)
                .iter()
                .map(|song| song.title.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(titles(0, None), ["alpha", "Beta", "Gamma"]);
        assert_eq!(
            library.groups(true),
            [("X".to_owned(), 2), ("Y".to_owned(), 1)]
        );
        assert_eq!(
            library
                .groups(false)
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["One", "Two", "Unknown album"]
        );
        assert_eq!(titles(2, Some(0)), ["alpha", "Gamma"]);
        assert_eq!(titles(1, Some(2)), ["Gamma"]);
        assert!(titles(1, None).is_empty());
        assert!(library.songs[0].to_track().is_local());
        let mut library = library;
        library.create_category("Mix");
        library.toggle_in_category(0, "c.mp3");
        library.toggle_in_category(0, "a.mp3");
        assert_eq!(library.categories_of("c.mp3"), [true]);
        assert_eq!(library.categories_of("b.mp3"), [false]);
        assert_eq!(library.view(3, Some(0)).iter().map(|song| song.file.as_str()).collect::<Vec<_>>(), ["c.mp3", "a.mp3"]);
        library.toggle_in_category(0, "c.mp3");
        assert_eq!(library.view(3, Some(0)).len(), 1);
        assert!(library.view(3, None).is_empty());
        assert_eq!(library.songs[0].to_track().local_file(), Some("b.mp3"));
    }

    #[test]
    fn hand_edited_names_cannot_leave_the_folder() {
        let song = LocalSong {
            file: "../evil.mp3".into(),
            title: "t".into(),
            artist: "a".into(),
            album: None,
            duration_secs: 1,
            cover: None,
        };
        assert!(song.path_in(Path::new("/music")).is_none());
        let ok = LocalSong {
            file: "fine.mp3".into(),
            ..song
        };
        assert_eq!(
            ok.path_in(Path::new("/music")),
            Some(PathBuf::from("/music/fine.mp3"))
        );
    }

    #[test]
    fn saves_and_loads() {
        let root = scratch("save");
        let path = root.join("local.json");
        let mut library = LocalLibrary::default();
        library.songs.push(LocalSong {
            file: "a.mp3".into(),
            title: "A".into(),
            artist: "B".into(),
            album: None,
            duration_secs: 3,
            cover: Some("x.jpg".into()),
        });
        library.create_category("X");
        assert_eq!(library.songs[0].to_track().thumbnail_url.as_deref(), Some("local-cover:x.jpg"));
        library.save_to(&path).unwrap();
        let loaded = LocalLibrary::load_from(&path);
        assert_eq!(loaded.songs, library.songs);
        assert_eq!(loaded.categories, library.categories);
        let _ = fs::remove_dir_all(&root);
    }
}
