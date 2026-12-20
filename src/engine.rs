//! The app's brain without any UI: library, queue, search, today's pick and playback through mpv.
//! A front end (the Slint window) owns one `Engine`, calls `poll` and `tick` on a timer, and reads
//! the public fields to draw itself. Worker threads send their results back over channels, so
//! nothing here blocks the UI.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    process::Command,
    sync::mpsc::{self, Receiver, Sender, TryRecvError},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use souvlaki::{MediaControlEvent, MediaPosition};
use twe_innertube::Stream;

use crate::{
    dynamic_color::{self, Transition},
    import,
    library::{self, Library, SavedTrack},
    local::{self, ImportReport, LocalLibrary},
    media::Media,
    models::{Track, TrackId},
    mpv::{MpvError, MpvPlayer},
    lyrics::Lyrics,
    lyrics_net, notifications, prefetch,
    settings::{self, Settings},
    state::{AppState, PlaybackStatus},
    theme::ColorScheme,
    tray::{TrayCommand, TrayHandle},
    ytdlp, ytmusic,
};

/// How long to wait before looking for today's pick again after a failed attempt.
const PICK_RETRY: Duration = Duration::from_secs(120);
/// How long a looked-up stream address is reused (they last about six hours).
const CACHE_MAX_AGE: Duration = Duration::from_secs(4 * 60 * 60);
/// At most this many songs are looked up just because the pointer rested on them, per minute.
const HOVER_LOOKUPS_PER_MINUTE: usize = 6;
/// How many songs ahead of the playing one get their stream looked up in advance.
const LOOK_AHEAD: usize = 3;
/// How often mpv is asked for its position.
const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Things the engine asks the window to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Bring the window back (tray icon clicked).
    ShowWindow,
    /// Quit the app (tray menu).
    Quit,
}

/// The song chosen for today, why, and similar songs fetched from search.
#[derive(Clone)]
pub struct DailyPick {
    pub day: u32,
    pub why: String,
    pub track: Track,
    pub more: Vec<Track>,
}

pub struct Engine {
    pub state: AppState,
    pub library: Library,
    pub settings: Settings,
    library_path: Option<PathBuf>,
    settings_path: Option<PathBuf>,
    /// The playlist shown in the Library.
    pub selected_playlist: usize,
    import_rx: Option<Receiver<Result<(String, Vec<Track>), String>>>,
    /// The songs imported from this computer, and the folder they were moved into.
    pub local: LocalLibrary,
    local_path: Option<PathBuf>,
    pub local_dir: PathBuf,
    local_rx: Option<Receiver<(LocalLibrary, ImportReport)>>,
    /// Covers found for songs imported before covers existed (file name, cover name).
    cover_rx: Option<Receiver<Vec<(String, String)>>>,
    cover_scan_started: bool,
    /// What the Local page shows: the tab (0 all, 1 albums, 2 artists) and the chosen group.
    pub local_tab: u8,
    pub local_group: Option<usize>,
    /// The song (by file name) that the edit, category and remove dialogs are about.
    pub local_target: Option<String>,
    mpv: Option<MpvPlayer>,

    /// Transient status for the player ("Loading…", "Paused").
    pub message: Option<String>,
    pub position: Option<f64>,
    pub duration: Option<f64>,
    notices: Vec<String>,

    stream_rx: Option<Receiver<Result<Stream, String>>>,
    pending_track: Option<Track>,
    /// The song whose direct stream would not play, so it was retried through yt-dlp once.
    direct_failed: Option<TrackId>,
    /// The song whose stream was refused once and is being looked up again the direct way.
    direct_retry: Option<TrackId>,
    related_rx: Option<Receiver<Result<Vec<Track>, String>>>,
    related_for: Option<TrackId>,
    /// Songs already played this run, so shuffle does not bring them straight back.
    played_session: HashSet<TrackId>,
    /// When shuffle last asked for more songs (it waits a few seconds between tries).
    shuffle_fetched_at: Option<Instant>,
    /// When the sleep timer pauses playback, and whether it stops after the current song instead.
    sleep_deadline: Option<Instant>,
    sleep_after_song: bool,
    /// Muted from the quick tools row (not remembered between runs).
    pub muted: bool,
    /// The Shuffle play button was pressed and the first random songs are on their way.
    random_start_pending: bool,
    played_something: bool,
    loading_since: Option<Instant>,
    last_poll: Instant,
    listen_carry: f32,

    search_rx: Option<Receiver<Result<Vec<Track>, String>>>,
    pub searching: bool,

    pub today: u32,
    pub hour: u32,
    clock_read: Option<Instant>,
    pub pick: Option<DailyPick>,
    pick_rx: Option<Receiver<Result<DailyPick, String>>>,
    pick_failed: Option<Instant>,

    // Gapless playback and stream refresh.
    stream_issued: Option<Instant>,
    refresh_rx: Option<(TrackId, Receiver<Result<Stream, String>>)>,
    refresh_backoff: Option<Instant>,
    resume_at: Option<f64>,
    prefetch_rx: Option<(TrackId, Receiver<Result<Stream, String>>)>,
    prefetch_tried: Option<TrackId>,
    queued_next: Option<(TrackId, Instant)>,
    /// Streams already looked up, with when they were issued: playing one of these is instant.
    stream_cache: HashMap<TrackId, (Stream, Instant)>,
    ahead_rx: Option<(TrackId, Receiver<Result<Stream, String>>)>,
    ahead_failed: HashSet<TrackId>,
    /// A song the pointer rests on, waiting a moment before its stream is looked up.
    hover_wanted: Option<(Track, Instant)>,
    hover_rx: Option<(TrackId, Receiver<Result<Stream, String>>)>,
    /// When recent hover lookups started, to keep their number low (many quick requests are what
    /// gets a connection flagged again).
    hover_lookups: Vec<Instant>,

    /// Lyrics of the current song, once found; `lyrics_for` is the song they were asked for.
    pub lyrics: Option<Lyrics>,
    pub lyrics_for: Option<TrackId>,
    pub lyrics_loading: bool,
    lyrics_rx: Option<Receiver<Result<Option<Lyrics>, String>>>,

    // Desktop integration.
    media: Option<Media>,
    media_rx: Receiver<MediaControlEvent>,
    media_synced: Option<(Option<TrackId>, PlaybackStatus)>,
    tray: Option<TrayHandle>,
    tray_tx: Sender<TrayCommand>,
    tray_rx: Receiver<TrayCommand>,
    tray_synced: Option<(Option<TrackId>, PlaybackStatus)>,
    actions: Vec<Action>,
    /// Set by the window: true while it is hidden to the tray, so notifications make sense.
    pub window_hidden: bool,
    announced: Option<TrackId>,

    // Dynamic colour from the album art.
    scheme: Transition,
    /// Whether the dark colour scheme is the one in use (the front end sets it from the theme
    /// setting and the desktop's light or dark preference).
    pub dark: bool,
    /// The desktop's own light or dark preference, which the tray icon follows.
    system_dark: bool,
    art_url: Option<String>,
    art_rx: Option<Receiver<(String, Option<f32>)>>,
    scheme_changed: bool,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    pub fn new() -> Self {
        let library_path = library::default_path();
        let library = library_path.as_deref().map(Library::load_from).unwrap_or_else(Library::new);
        let local_path = local::default_path();
        let mut local_library = local_path.as_deref().map(LocalLibrary::load_from).unwrap_or_default();
        local_library.covers_dir = local::default_covers_dir();
        let local_dir = local::default_dir().unwrap_or_else(|| PathBuf::from("Music/TweMusic"));
        let settings_path = settings::default_path();
        let settings = settings_path.as_deref().map(Settings::load_from).unwrap_or_default();
        let (media_tx, media_rx) = mpsc::channel();
        let media = Media::new(media_tx, || {});
        let (tray_tx, tray_rx) = mpsc::channel();
        let mut state = AppState::new();
        state.shuffle = settings.shuffle;
        let mut engine = Self {
            state,
            library,
            settings,
            library_path,
            settings_path,
            selected_playlist: 0,
            import_rx: None,
            local: local_library,
            local_path,
            local_dir,
            local_rx: None,
            cover_rx: None,
            cover_scan_started: false,
            local_tab: 0,
            local_group: None,
            local_target: None,
            mpv: None,
            message: None,
            position: None,
            duration: None,
            notices: Vec::new(),
            stream_rx: None,
            pending_track: None,
            direct_failed: None,
            direct_retry: None,
            related_rx: None,
            related_for: None,
            played_session: HashSet::new(),
            shuffle_fetched_at: None,
            sleep_deadline: None,
            sleep_after_song: false,
            muted: false,
            random_start_pending: false,
            played_something: false,
            loading_since: None,
            last_poll: Instant::now(),
            listen_carry: 0.0,
            search_rx: None,
            searching: false,
            today: 0,
            hour: 12,
            clock_read: None,
            pick: None,
            pick_rx: None,
            pick_failed: None,
            stream_issued: None,
            refresh_rx: None,
            refresh_backoff: None,
            resume_at: None,
            prefetch_rx: None,
            prefetch_tried: None,
            queued_next: None,
            stream_cache: HashMap::new(),
            ahead_rx: None,
            ahead_failed: HashSet::new(),
            hover_wanted: None,
            hover_rx: None,
            hover_lookups: Vec::new(),
            lyrics: None,
            lyrics_for: None,
            lyrics_loading: false,
            lyrics_rx: None,
            media,
            media_rx,
            media_synced: None,
            tray: None,
            tray_tx,
            tray_rx,
            tray_synced: None,
            actions: Vec::new(),
            window_hidden: false,
            announced: None,
            scheme: Transition::new(),
            dark: true,
            system_dark: true,
            art_url: None,
            art_rx: None,
            scheme_changed: false,
        };
        engine.read_clock();
        engine.apply_tray();
        engine
    }

    // ---- Messages ------------------------------------------------------------------

    /// Messages for the user (errors, confirmations) since the last call.
    pub fn take_notices(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notices)
    }

    fn notify(&mut self, message: impl Into<String>) {
        self.notices.push(message.into());
    }

    fn save_library(&mut self) {
        if let Some(path) = &self.library_path {
            if let Err(error) = self.library.save_to(path) {
                self.notices.push(format!("Could not save your library: {error}"));
            }
        }
    }

    // ---- What the UI reads -----------------------------------------------------------

    pub fn liked_tracks(&self) -> Vec<Track> {
        self.library.playlists.first().map(|playlist| playlist.tracks.iter().map(SavedTrack::to_track).collect()).unwrap_or_default()
    }

    pub fn history_tracks(&self) -> Vec<Track> {
        self.library.history.iter().map(SavedTrack::to_track).collect()
    }

    pub fn current_track(&self) -> Option<&Track> {
        self.state.current_track()
    }

    /// The songs queued after the current one, for the Up next page.
    pub fn up_next_tracks(&self) -> Vec<Track> {
        self.state.up_next(40)
    }

    /// Queues a song to play right after the current one. With nothing playing it just plays.
    pub fn play_next(&mut self, track: Track) {
        if self.state.current_track.is_none() {
            self.state.play_next(track.clone());
            self.state.play_track(track.id);
            self.play_remote(&track);
            return;
        }
        self.state.play_next(track.clone());
        self.notify(format!("Playing next: {}", track.title));
    }

    /// Moves a song in the Up next list to another place in it.
    pub fn move_up_next(&mut self, from: usize, to: usize) {
        self.state.move_up_next(from, to);
    }

    /// Jumps to a song in the Up next list; the rest of the queue stays as it is.
    pub fn play_up_next(&mut self, index: usize) {
        if let Some(track) = self.up_next_tracks().get(index).cloned() {
            self.state.play_track(track.id);
            self.play_remote(&track);
        }
    }

    /// Starts shuffled playback: switches shuffle on and plays a random song from all over, with
    /// more random songs after it.
    pub fn shuffle_play(&mut self) {
        if !self.state.shuffle {
            self.state.set_shuffle(true);
            self.update_settings(|settings| settings.shuffle = true);
        }
        self.random_start_pending = true;
        self.message = Some("Finding a random song…".to_owned());
        self.spawn_random();
    }

    /// Switches shuffle on or off and remembers the choice for the next run.
    pub fn set_shuffle(&mut self, on: bool) {
        self.state.set_shuffle(on);
        self.update_settings(|settings| settings.shuffle = on);
    }

    pub fn toggle_shuffle(&mut self) {
        let on = !self.state.shuffle;
        self.set_shuffle(on);
    }

    pub fn volume(&self) -> u8 {
        self.settings.volume
    }

    /// Sets the volume (0 to 100). It is saved by `save_settings` once the slider is let go.
    pub fn set_volume(&mut self, percent: u8) {
        let percent = percent.min(100);
        if percent == self.settings.volume && !self.muted {
            return;
        }
        self.settings.volume = percent;
        let was_muted = std::mem::replace(&mut self.muted, false);
        if let Some(player) = self.mpv.as_mut() {
            let _ = player.set_volume(f64::from(percent));
            if was_muted {
                let _ = player.set_mute(false);
            }
        }
    }

    /// Writes the settings file as it is now.
    pub fn save_settings(&mut self) {
        self.update_settings(|_| {});
    }

    pub fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        if let Some(player) = self.mpv.as_mut() {
            let _ = player.set_mute(self.muted);
        }
    }

    pub fn repeat(&self) -> u8 {
        self.settings.repeat
    }

    /// Repeat: 0 off, 1 the whole queue, 2 the current song.
    pub fn set_repeat(&mut self, mode: u8) {
        let mode = mode.min(2);
        self.update_settings(|settings| settings.repeat = mode);
        // A song lined up to follow gaplessly would be the wrong one under repeat-one.
        if mode == 2 {
            if let Some(player) = self.mpv.as_mut() {
                player.clear_queued();
            }
            self.queued_next = None;
            self.prefetch_tried = None;
        }
        self.notify(match mode {
            1 => "Repeat: the whole queue",
            2 => "Repeat: this song",
            _ => "Repeat off",
        });
    }

    pub fn is_playing(&self) -> bool {
        self.state.playback == PlaybackStatus::Playing
    }

    pub fn is_loading(&self) -> bool {
        self.stream_rx.is_some() || self.loading_since.is_some()
    }

    pub fn current_is_disliked(&self) -> bool {
        self.state.current_track().is_some_and(|track| self.library.is_disliked(track))
    }

    pub fn disliked_count(&self) -> usize {
        self.library.disliked.len()
    }

    /// Takes back every dislike.
    pub fn clear_disliked(&mut self) {
        self.library.disliked.clear();
        self.save_library();
        self.notify("Dislikes cleared.");
    }

    /// Dislikes the current song (or takes the dislike back): it moves on to the next song, and
    /// the song is not queued or suggested again.
    pub fn toggle_dislike_current(&mut self) {
        let Some(track) = self.state.current_track().cloned() else { return };
        self.toggle_dislike(&track);
    }

    pub fn toggle_dislike(&mut self, track: &Track) {
        if track.is_local() {
            self.notify("Songs from your music folder can't be disliked. Remove them from the Local page instead.");
            return;
        }
        if self.library.toggle_dislike(track) {
            if self.state.current_track == Some(track.id) {
                self.skip(true);
            }
            self.state.remove_from_queue(track.id);
            self.notify("Disliked. It won't be queued or suggested again.");
        } else {
            self.notify("Dislike removed.");
        }
        self.save_library();
    }

    pub fn current_is_liked(&self) -> bool {
        self.state.current_track().is_some_and(|track| self.library.is_liked(track))
    }

    // ---- Playback ---------------------------------------------------------------------

    fn ensure_player(&mut self) -> Result<&mut MpvPlayer, MpvError> {
        if self.mpv.is_none() {
            let mut player = MpvPlayer::start()?;
            let _ = player.set_volume(f64::from(self.settings.volume));
            if self.muted {
                let _ = player.set_mute(true);
            }
            self.mpv = Some(player);
        }
        Ok(self.mpv.as_mut().expect("player was just started"))
    }

    /// What yt-dlp should use when the direct lookup is blocked: no sign-in unless a browser is
    /// set by hand in settings.json.
    fn ytdlp_browser(&self) -> String {
        self.settings
            .ytdlp_browser
            .clone()
            .filter(|name| ytdlp::is_supported_browser(name))
            .unwrap_or_else(|| ytdlp::NO_SIGN_IN.to_owned())
    }

    /// Plays `tracks` as the queue, starting with the one at `index`.
    pub fn play_from(&mut self, mut tracks: Vec<Track>, index: usize) {
        if index >= tracks.len() {
            return;
        }
        tracks.rotate_left(index);
        let first = tracks[0].clone();
        self.state.set_queue(tracks);
        self.play_remote(&first);
    }

    /// Resolves a track's stream on a worker thread; `poll` then hands it to mpv.
    pub fn play_remote(&mut self, track: &Track) {
        if track.is_local() {
            self.play_local(track);
            return;
        }
        let Some(video_id) = track.video_id.clone().filter(|id| ytmusic::youtube_music_url(id).is_some()) else {
            self.notify("Invalid video ID.");
            return;
        };
        self.played_session.insert(track.id);
        if let Some((stream, issued)) = self.cached_stream(track.id) {
            crate::debug_log!("[timing] {video_id}: stream was looked up in advance");
            self.stream_rx = None;
            self.pending_track = None;
            self.start_stream(track, &stream);
            self.stream_issued = Some(issued);
            return;
        }
        // A look-up for this very song may already be running (ahead or for the queue): join it
        // instead of starting another.
        let running = if self.ahead_rx.as_ref().is_some_and(|(id, _)| *id == track.id) {
            self.ahead_rx.take().map(|(_, rx)| rx)
        } else if self.prefetch_rx.as_ref().is_some_and(|(id, _)| *id == track.id) {
            self.prefetch_rx.take().map(|(_, rx)| rx)
        } else if self.hover_rx.as_ref().is_some_and(|(id, _)| *id == track.id) {
            self.hover_rx.take().map(|(_, rx)| rx)
        } else {
            None
        };
        let rx = match running {
            Some(rx) => rx,
            None => {
                let browser = self.ytdlp_browser();
                let (tx, rx) = mpsc::channel();
                thread::spawn(move || {
                    let _ = tx.send(ytdlp::resolve(&video_id, Some(browser.as_str())));
                });
                rx
            }
        };
        // Replacing the receiver drops any older request; its result is simply ignored.
        self.stream_rx = Some(rx);
        self.pending_track = Some(track.clone());
        self.message = Some(format!("Loading {}…", track.title));
    }

    /// Plays a song from the music folder straight from its file: no look-up, so it starts at once.
    fn play_local(&mut self, track: &Track) {
        let path = track.local_file().and_then(|file| self.local.song(file)).and_then(|song| song.path_in(&self.local_dir));
        let Some(path) = path.filter(|path| path.is_file()) else {
            self.notify(format!("\"{}\" is no longer in the music folder.", track.title));
            return;
        };
        self.played_session.insert(track.id);
        self.stream_rx = None;
        self.pending_track = None;
        let result = self.ensure_player().and_then(|player| player.load_file(&path));
        self.finish_start(track, result);
    }

    fn start_stream(&mut self, track: &Track, stream: &Stream) {
        let result = self.ensure_player().and_then(|player| player.load_stream(stream));
        self.finish_start(track, result);
    }

    /// What follows handing a song to mpv: on success it becomes the current song.
    fn finish_start<E: std::fmt::Display>(&mut self, track: &Track, result: Result<(), E>) {
        crate::debug_log!("[timing] handed {} to mpv: {}", track.title, if result.is_ok() { "ok" } else { "failed" });
        match result {
            Ok(()) => {
                if !self.state.tracks.iter().any(|existing| existing.id == track.id) {
                    self.state.tracks.push(track.clone());
                }
                self.state.play_track(track.id);
                self.library.record_play(track);
                self.save_library();
                self.stream_issued = Some(Instant::now());
                self.queued_next = None;
                self.prefetch_rx = None;
                self.prefetch_tried = None;
                self.refresh_rx = None;
                self.resume_at = None;
                if self.state.adjacent_remote(true).is_none() {
                    self.start_related(track);
                }
                self.position = None;
                self.duration = None;
                self.played_something = false;
                self.loading_since = Some(Instant::now());
                self.message = Some(format!("Loading {}…", track.title));
            }
            Err(error) => {
                self.message = None;
                self.notify(error.to_string());
            }
        }
    }

    /// Fetches songs similar to `track` and queues them after it.
    fn start_related(&mut self, track: &Track) {
        // Shuffle gets its songs from random searches, not from what is related to this one.
        if self.state.shuffle {
            return;
        }
        let Some(video_id) = track.video_id.clone().filter(|_| !track.is_local()) else { return };
        if self.related_for == Some(track.id) {
            return;
        }
        self.related_for = Some(track.id);
        self.spawn_related(video_id);
    }

    fn spawn_related(&mut self, video_id: String) {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(ytmusic::related_tracks(&video_id));
        });
        self.related_rx = Some(rx);
    }

    fn spawn_random(&mut self) {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(ytmusic::random_tracks());
        });
        self.related_rx = Some(rx);
    }

    /// With shuffle on, keeps the queue topped up with random songs from all over: when few are
    /// waiting, it fetches a fresh batch and mixes it in.
    fn top_up_shuffle(&mut self) {
        if !self.state.shuffle || self.related_rx.is_some() || self.state.current_track.is_none() {
            return;
        }
        if self.state.up_next(12).len() >= 6 {
            return;
        }
        if self.shuffle_fetched_at.is_some_and(|at| at.elapsed() < Duration::from_secs(6)) {
            return;
        }
        self.shuffle_fetched_at = Some(Instant::now());
        self.spawn_random();
    }

    /// Starts the first playable song of the queue; false when there is none.
    fn play_first_remote(&mut self) -> bool {
        let first = self
            .state
            .queue
            .iter()
            .find_map(|id| self.state.tracks.iter().find(|track| track.id == *id && track.video_id.is_some()))
            .cloned();
        match first {
            Some(track) => {
                self.play_remote(&track);
                true
            }
            None => false,
        }
    }

    pub fn skip(&mut self, forward: bool) {
        let Some(id) = self.state.adjacent_remote(forward) else { return };
        // The next track is usually looked up and queued in mpv already: switch to it at once.
        if forward && self.state.playback == PlaybackStatus::Playing && self.queued_next.is_some_and(|(queued, _)| queued == id) {
            let jumped = self.mpv.as_mut().is_some_and(|player| player.advance_to_queued().is_ok());
            crate::debug_log!("[timing] Next: jumped to the queued song: {jumped}");
            if jumped {
                self.finish_advance(id);
                return;
            }
        }
        if let Some(track) = self.state.tracks.iter().find(|track| track.id == id).cloned() {
            self.play_remote(&track);
        }
    }

    pub fn toggle_pause(&mut self) {
        // With shuffle on and nothing picked yet, the play button starts a random song.
        if self.state.shuffle && self.state.current_track.is_none() {
            self.shuffle_play();
            return;
        }
        let Some(player) = &mut self.mpv else {
            self.notify("Pick a song to start playback.");
            return;
        };
        match player.toggle_pause() {
            Ok(paused) => {
                self.state.playback = if paused { PlaybackStatus::Paused } else { PlaybackStatus::Playing };
                self.message = Some(if paused { "Paused" } else { "Playing" }.to_owned());
            }
            Err(error) => self.notify(error.to_string()),
        }
    }

    /// Sets the sleep timer: minutes to wait, -1 for after the current song, 0 for off.
    pub fn set_sleep_timer(&mut self, minutes: i32) {
        self.sleep_deadline = None;
        self.sleep_after_song = false;
        match minutes {
            minutes if minutes > 0 => {
                self.sleep_deadline = Some(Instant::now() + Duration::from_secs(minutes as u64 * 60));
                self.notify(format!("Sleep timer: playback pauses in {minutes} min"));
            }
            -1 => {
                self.sleep_after_song = true;
                // A song already lined up to follow gaplessly must not start.
                if let Some(player) = self.mpv.as_mut() {
                    player.clear_queued();
                }
                self.queued_next = None;
                self.prefetch_tried = None;
                self.notify("Sleep timer: playback stops after this song");
            }
            _ => self.notify("Sleep timer off"),
        }
    }

    /// What the player bar shows next to the timer button; empty when no timer is set.
    pub fn sleep_label(&self) -> String {
        if self.sleep_after_song {
            return "Song end".to_owned();
        }
        match self.sleep_deadline {
            Some(deadline) => {
                let minutes = deadline.saturating_duration_since(Instant::now()).as_secs().div_ceil(60);
                format!("{minutes} min")
            }
            None => String::new(),
        }
    }

    pub fn seek_to(&mut self, seconds: f64) {
        let Some(player) = self.mpv.as_mut() else { return };
        match player.seek_to(seconds) {
            Ok(()) => self.position = Some(seconds),
            Err(error) => self.notify(error.to_string()),
        }
    }

    /// Likes or unlikes the current song.
    pub fn toggle_like_current(&mut self) {
        let Some(track) = self.state.current_track().cloned() else { return };
        let liked = self.library.toggle_like(&track);
        self.save_library();
        self.notify(if liked { "Added to Liked songs." } else { "Removed from Liked songs." });
    }

    // ---- Library ------------------------------------------------------------------------

    pub fn playlist_tracks(&self) -> Vec<Track> {
        self.library
            .playlists
            .get(self.selected_playlist)
            .map(|playlist| playlist.tracks.iter().map(SavedTrack::to_track).collect())
            .unwrap_or_default()
    }

    pub fn select_playlist(&mut self, index: usize) {
        if index < self.library.playlists.len() {
            self.selected_playlist = index;
        }
    }

    pub fn create_playlist(&mut self, name: &str) -> bool {
        match self.library.create(name) {
            Some(index) => {
                self.selected_playlist = index;
                self.save_library();
                true
            }
            None => {
                self.notify("Enter a playlist name that isn't already used.");
                false
            }
        }
    }

    /// Deletes the shown playlist (never "Liked songs").
    pub fn delete_selected_playlist(&mut self) {
        if self.library.delete(self.selected_playlist) {
            self.selected_playlist = 0;
            self.save_library();
        }
    }

    pub fn remove_from_selected(&mut self, index: usize) {
        let Some(saved) = self.library.playlists.get(self.selected_playlist).and_then(|playlist| playlist.tracks.get(index)) else { return };
        let video_id = saved.video_id.clone();
        self.library.remove(self.selected_playlist, &video_id);
        self.save_library();
    }

    /// Plays the shown playlist from its first song.
    pub fn play_selected_playlist(&mut self) {
        let tracks = self.playlist_tracks();
        if tracks.is_empty() {
            self.notify("That playlist is empty.");
        } else {
            self.play_from(tracks, 0);
        }
    }

    pub fn is_liked(&self, track: &Track) -> bool {
        self.library.is_liked(track)
    }

    /// Likes or unlikes any song (the heart on a search result).
    pub fn toggle_like(&mut self, track: &Track) {
        let liked = self.library.toggle_like(track);
        self.save_library();
        self.notify(if liked { "Added to Liked songs." } else { "Removed from Liked songs." });
    }

    pub fn start_import(&mut self, url: &str) {
        if self.import_rx.is_some() {
            return;
        }
        let url = url.trim().to_owned();
        if !import::is_supported_playlist_url(&url) {
            self.notify("Paste a public playlist link (it must contain list=).");
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.import_rx = Some(rx);
        self.notify("Importing playlist…");
        thread::spawn(move || {
            let _ = tx.send(import::import_playlist(&url));
        });
    }

    fn poll_import(&mut self) {
        let Some(rx) = &self.import_rx else { return };
        let outcome = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("Import stopped unexpectedly.".to_owned()),
        };
        self.import_rx = None;
        match outcome {
            Ok((name, tracks)) => {
                let (index, added) = self.library.import(&name, &tracks);
                self.selected_playlist = index;
                self.save_library();
                let saved_name = self.library.playlists[index].name.clone();
                self.notify(format!("Imported {added} tracks into \"{saved_name}\"."));
            }
            Err(error) => self.notify(error),
        }
    }

    // ---- Local music ------------------------------------------------------------------

    /// The songs the Local page shows now, as tracks.
    pub fn local_tracks(&self) -> Vec<Track> {
        self.local.view(self.local_tab, self.local_group).into_iter().map(|song| song.to_track()).collect()
    }

    /// The albums or artists listed on tabs 1 and 2, with their song counts.
    pub fn local_groups(&self) -> Vec<(String, usize)> {
        match self.local_tab {
            1 => self.local.groups(false),
            2 => self.local.groups(true),
            3 => self.local.categories.iter().map(|category| (category.name.clone(), category.files.len())).collect(),
            _ => Vec::new(),
        }
    }

    /// Which categories hold the song the dialogs are about.
    pub fn local_target_flags(&self) -> Vec<bool> {
        match &self.local_target {
            Some(file) => self.local.categories_of(file),
            None => vec![false; self.local.categories.len()],
        }
    }

    /// Chooses the song (a row of the page's list) that the next dialog action is about.
    pub fn set_local_target(&mut self, index: usize) {
        let file = self.local.view(self.local_tab, self.local_group).get(index).map(|song| song.file.clone());
        self.local_target = file;
    }

    pub fn edit_local(&mut self, title: &str, artist: &str) {
        if let Some(file) = self.local_target.clone() {
            self.local.edit(&file, title, artist);
            self.save_local();
        }
    }

    pub fn toggle_local_category(&mut self, category: usize) {
        if let Some(file) = self.local_target.clone() {
            self.local.toggle_in_category(category, &file);
            self.save_local();
        }
    }

    /// Takes the song out of the library; with `delete_file` the file is deleted from disk too.
    pub fn remove_local(&mut self, delete_file: bool) {
        let Some(file) = self.local_target.take() else { return };
        let dir = self.local_dir.clone();
        match self.local.remove_song(&file, delete_file.then_some(dir.as_path())) {
            Ok(()) => {
                self.save_local();
                self.notify(if delete_file { "Song deleted." } else { "Removed from your library." });
            }
            Err(error) => self.notify(format!("Could not delete the file: {error}")),
        }
    }

    /// Takes the song out of the category now shown, keeping it in the library.
    pub fn remove_from_shown_category(&mut self) {
        if let (Some(file), 3, Some(category)) = (self.local_target.clone(), self.local_tab, self.local_group) {
            self.local.remove_from_category(category, &file);
            self.save_local();
        }
    }

    pub fn create_local_category(&mut self, name: &str) {
        match self.local.create_category(name) {
            Some(index) => {
                self.local_tab = 3;
                self.local_group = Some(index);
                self.save_local();
            }
            None => self.notify("Type a name that is not used yet."),
        }
    }

    pub fn rename_local_category(&mut self, name: &str) {
        let Some(index) = self.local_group.filter(|_| self.local_tab == 3) else { return };
        if self.local.rename_category(index, name) {
            self.save_local();
        } else {
            self.notify("Type a name that is not used yet.");
        }
    }

    pub fn delete_local_category(&mut self) {
        let Some(index) = self.local_group.filter(|_| self.local_tab == 3) else { return };
        if self.local.delete_category(index) {
            self.local_group = None;
            self.save_local();
        }
    }

    pub fn set_local_view(&mut self, tab: u8, group: Option<usize>) {
        self.local_tab = tab.min(3);
        self.local_group = group;
    }

    pub fn play_local_list(&mut self, index: usize) {
        let tracks = self.local_tracks();
        self.play_from(tracks, index);
    }

    pub fn local_importing(&self) -> bool {
        self.local_rx.is_some()
    }

    /// Moves the chosen audio files (or the audio files in the chosen folders) into the music
    /// folder, on a worker thread because moving between disks can take a while.
    pub fn start_local_import(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        if self.local_rx.is_some() {
            self.notify("An import is already running.");
            return;
        }
        let mut library = self.local.clone();
        let dir = self.local_dir.clone();
        let (tx, rx) = mpsc::channel();
        self.local_rx = Some(rx);
        self.notify("Importing music…");
        thread::spawn(move || {
            let report = library.import(&dir, &paths);
            let _ = tx.send((library, report));
        });
    }

    fn poll_local_import(&mut self) {
        let Some(rx) = &self.local_rx else { return };
        let (library, report) = match rx.try_recv() {
            Ok(done) => done,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                self.local_rx = None;
                self.notify("Import stopped unexpectedly.");
                return;
            }
        };
        self.local_rx = None;
        self.local = library;
        self.save_local();
        let mut text = match report.added {
            0 => "No new songs were found.".to_owned(),
            1 => "Imported 1 song.".to_owned(),
            count => format!("Imported {count} songs."),
        };
        if !report.failed.is_empty() {
            text.push_str(&format!(" {} could not be moved.", report.failed.len()));
            crate::debug_log!("[local] not moved: {:?}", report.failed);
        }
        self.notify(text);
    }

    /// Looks once, in the background, for covers in songs imported before covers were read.
    fn poll_covers(&mut self) {
        if let Some(rx) = &self.cover_rx {
            match rx.try_recv() {
                Ok(found) => {
                    self.cover_rx = None;
                    for (file, cover) in found {
                        if let Some(song) = self.local.songs.iter_mut().find(|song| song.file == file) {
                            song.cover = Some(cover);
                        }
                    }
                    self.local.covers_scanned = true;
                    self.save_local();
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => self.cover_rx = None,
            }
            return;
        }
        if self.cover_scan_started || self.local.covers_scanned {
            return;
        }
        let Some(covers) = self.local.covers_dir.clone() else { return };
        self.cover_scan_started = true;
        let files: Vec<String> = self.local.songs.iter().filter(|song| song.cover.is_none()).map(|song| song.file.clone()).collect();
        if files.is_empty() {
            self.local.covers_scanned = true;
            self.save_local();
            return;
        }
        let dir = self.local_dir.clone();
        let (tx, rx) = mpsc::channel();
        self.cover_rx = Some(rx);
        thread::spawn(move || {
            let _ = tx.send(local::scan_covers(&dir, &covers, &files));
        });
    }

    fn save_local(&mut self) {
        if let Some(path) = &self.local_path {
            if let Err(error) = self.local.save_to(path) {
                self.notify(format!("Could not save the local library: {error}"));
            }
        }
    }

    // ---- Settings ---------------------------------------------------------------------

    /// Changes a setting and saves the settings file.
    pub fn update_settings(&mut self, change: impl FnOnce(&mut Settings)) {
        change(&mut self.settings);
        if let Some(path) = &self.settings_path {
            if let Err(error) = self.settings.save_to(path) {
                self.notices.push(format!("Could not save settings: {error}"));
            }
        }
    }

    // ---- Search -----------------------------------------------------------------------

    /// Plays the search results as the queue, starting at `index`.
    pub fn play_result(&mut self, index: usize) {
        let results = self.state.remote_results.clone();
        self.play_from(results, index);
    }

    pub fn remove_search(&mut self, index: usize) {
        if index < self.library.searches.len() {
            self.library.searches.remove(index);
            self.save_library();
        }
    }

    pub fn clear_searches(&mut self) {
        self.library.searches.clear();
        self.save_library();
    }

    pub fn start_search(&mut self, query: &str) {
        let query = query.trim().to_owned();
        if query.is_empty() || self.searching {
            return;
        }
        self.state.search_query = query.clone();
        self.library.add_search(&query);
        self.save_library();
        let (tx, rx) = mpsc::channel();
        self.search_rx = Some(rx);
        self.searching = true;
        self.state.search_message = Some("Searching…".to_owned());
        thread::spawn(move || {
            let _ = tx.send(ytmusic::search_tracks(&query));
        });
    }

    // ---- Today's pick -------------------------------------------------------------------

    fn read_clock(&mut self) {
        self.hour = local_hour();
        self.today = local_date();
        self.clock_read = Some(Instant::now());
    }

    /// Looks for today's pick when there is none for today yet (and not just after a failure).
    pub fn ensure_pick(&mut self) {
        if self.clock_read.map_or(true, |read| read.elapsed() > Duration::from_secs(60)) {
            self.read_clock();
        }
        let day = self.today;
        let current = self.pick.as_ref().is_some_and(|pick| pick.day == day);
        let retry_later = self.pick_failed.is_some_and(|failed| failed.elapsed() < PICK_RETRY);
        if current || retry_later || self.pick_rx.is_some() {
            return;
        }
        let liked: Vec<SavedTrack> = self.library.playlists.first().map(|playlist| playlist.tracks.clone()).unwrap_or_default();
        let (query, why) = pick_plan(&self.library.history, &liked, day, self.hour);
        // Skip what was just heard, so the pick is something new.
        let mut skip: HashSet<String> = self.library.history.iter().take(10).map(|saved| saved.video_id.clone()).collect();
        skip.extend(self.library.disliked.iter().map(|saved| saved.video_id.clone()));
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(fetch_pick(&query, why, day, &skip));
        });
        self.pick_rx = Some(rx);
    }

    // ---- Timer work ---------------------------------------------------------------------

    /// Collects finished worker results (stream, related songs, search, pick). Cheap; call often.
    pub fn poll(&mut self) {
        self.poll_local_import();
        self.poll_covers();
        self.poll_stream();
        self.poll_related();
        self.top_up_shuffle();
        self.poll_search();
        self.poll_pick();
        self.poll_import();
        self.poll_prefetch();
        self.poll_ahead();
        self.poll_hover();
        self.poll_lyrics();
        self.update_stream_refresh();
        self.poll_media();
        self.poll_tray();
    }

    /// Looks up lyrics whenever the current song changes, and collects them when they arrive.
    fn poll_lyrics(&mut self) {
        let current = self.state.current_track().map(|track| track.id);
        if current != self.lyrics_for {
            self.lyrics_for = current;
            self.lyrics = None;
            self.lyrics_rx = None;
            self.lyrics_loading = false;
            if let Some(track) = self.state.current_track().filter(|track| track.video_id.is_some()).cloned() {
                let (tx, rx) = mpsc::channel();
                thread::spawn(move || {
                    let seconds = track.duration.as_secs_f64();
                    let _ = tx.send(lyrics_net::fetch(&track.title, &track.artist, track.album.as_deref(), seconds));
                });
                self.lyrics_rx = Some(rx);
                self.lyrics_loading = true;
            }
        }
        let Some(rx) = &self.lyrics_rx else { return };
        match rx.try_recv() {
            Ok(result) => {
                self.lyrics = result.ok().flatten();
                self.lyrics_rx = None;
                self.lyrics_loading = false;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.lyrics_rx = None;
                self.lyrics_loading = false;
            }
        }
    }

    fn poll_stream(&mut self) {
        let Some(rx) = &self.stream_rx else { return };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("Could not look up the stream.".to_owned()),
        };
        self.stream_rx = None;
        let Some(track) = self.pending_track.take() else { return };
        match result {
            Ok(stream) => {
                self.stream_cache.insert(track.id, (stream.clone(), Instant::now()));
                self.start_stream(&track, &stream);
            }
            Err(message) => {
                self.message = None;
                self.notify(message);
            }
        }
    }

    fn poll_related(&mut self) {
        let Some(rx) = &self.related_rx else { return };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Ok(Vec::new()),
        };
        self.related_rx = None;
        // Songs the user disliked are never queued.
        let result = result.map(|tracks| tracks.into_iter().filter(|track| !self.library.is_disliked(track)).collect::<Vec<_>>());
        if self.random_start_pending {
            self.random_start_pending = false;
            match result {
                Ok(tracks) if !tracks.is_empty() => {
                    let rest = tracks[1..].to_vec();
                    self.play_from(tracks, 0);
                    self.state.append_to_queue(rest);
                }
                _ => self.notify("Could not find random songs right now. Check the connection and try again."),
            }
            return;
        }
        // A failed lookup is not worth interrupting playback for; the queue just stays as it is.
        if let Ok(tracks) = result {
            if self.state.shuffle {
                let fresh: Vec<Track> = tracks.into_iter().filter(|track| !self.played_session.contains(&track.id)).collect();
                self.state.insert_shuffled(fresh);
            } else {
                self.state.append_to_queue(tracks);
            }
        }
    }

    fn poll_search(&mut self) {
        let Some(rx) = &self.search_rx else { return };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("Search worker stopped unexpectedly.".to_owned()),
        };
        self.search_rx = None;
        self.searching = false;
        match result {
            Ok(tracks) => {
                let count = tracks.len();
                self.state.add_search_results(tracks);
                self.state.search_message = Some(if count == 0 { "No tracks found." } else { "Search complete." }.to_owned());
            }
            Err(error) => {
                self.state.remote_results.clear();
                self.state.search_message = Some(error);
            }
        }
    }

    fn poll_pick(&mut self) {
        let Some(rx) = &self.pick_rx else { return };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("The search stopped unexpectedly.".to_owned()),
        };
        self.pick_rx = None;
        match result {
            Ok(pick) => {
                self.pick = Some(pick);
                self.pick_failed = None;
            }
            Err(_) => self.pick_failed = Some(Instant::now()),
        }
    }

    /// Reads mpv's progress, notices the end of a track and moves on to the next one.
    pub fn tick(&mut self) {
        if self.sleep_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            self.sleep_deadline = None;
            if self.state.playback == PlaybackStatus::Playing {
                if let Some(player) = self.mpv.as_mut() {
                    // Toggling pauses a playing song; if it was already paused, toggle back.
                    if let Ok(false) = player.toggle_pause() {
                        let _ = player.toggle_pause();
                    }
                }
                self.state.playback = PlaybackStatus::Paused;
                self.notify("Sleep timer: paused");
            }
        }
        if self.state.playback != PlaybackStatus::Playing {
            self.last_poll = Instant::now();
            return;
        }
        if self.last_poll.elapsed() < POLL_INTERVAL {
            return;
        }
        let elapsed = self.last_poll.elapsed();
        let Some(player) = self.mpv.as_mut() else { return };
        self.last_poll = Instant::now();
        let position = player.position();
        let duration = player.duration();
        let idle = player.is_idle();

        self.position = position;
        self.duration = duration;
        if position.is_some_and(|value| value > 0.0) {
            self.record_listening(elapsed);
            if !self.played_something {
                self.message = None;
            }
            // Announce each track once, including one that followed gaplessly or was refreshed.
            let current = self.state.current_track().map(|track| track.id);
            if current != self.announced {
                self.announced = current;
                if self.settings.notifications && self.window_hidden {
                    if let Some(track) = self.state.current_track() {
                        notifications::show_track(track);
                    }
                }
            }
            // A refreshed stream starts from the beginning: go back to where it was.
            if position.is_some_and(|value| value < 3.0) {
                if let Some(at) = self.resume_at.take() {
                    if let Some(player) = self.mpv.as_mut() {
                        let _ = player.seek_to(at);
                    }
                }
            }
            if let Some(since) = self.loading_since {
                crate::debug_log!("[timing] mpv opened the stream and started playing after {:.1}s", since.elapsed().as_secs_f32());
            }
            self.played_something = true;
            self.direct_retry = None;
            self.loading_since = None;
        }
        self.handle_gapless(position, duration);
        self.warm_ahead();
        if !idle {
            return;
        }
        if self.played_something {
            self.played_something = false;
            if self.sleep_after_song {
                self.sleep_after_song = false;
                self.state.playback = PlaybackStatus::Stopped;
                self.position = None;
                self.duration = None;
                self.notify("Sleep timer: stopped");
            } else if self.settings.repeat == 2 && self.state.current_track().is_some_and(|track| track.video_id.is_some()) {
                if let Some(track) = self.state.current_track().cloned() {
                    self.play_remote(&track);
                }
            } else if self.state.adjacent_remote(true).is_some() {
                self.skip(true);
            } else if self.settings.repeat == 1 && self.play_first_remote() {
                // Back to the start of the queue.
            } else {
                self.state.playback = PlaybackStatus::Stopped;
                self.position = None;
                self.duration = None;
            }
        } else if self.loading_since.is_some_and(|since| since.elapsed() > Duration::from_secs(2)) {
            self.loading_since = None;
            self.state.playback = PlaybackStatus::Stopped;
            self.retry_or_give_up();
        }
    }

    /// A fresh stream address is sometimes refused (403). Try once more through yt-dlp, which
    /// handles that, before giving up.
    fn retry_or_give_up(&mut self) {
        crate::debug_log!(
            "[timing] playback did not start; mpv said: {}",
            self.mpv.as_ref().and_then(|player| player.last_problem()).unwrap_or_else(|| "nothing (it never reported an error)".to_owned())
        );
        if crate::debug_enabled() {
            if let Some(player) = self.mpv.as_ref() {
                for line in player.recent_log(24) {
                    eprintln!("[mpv] {line}");
                }
            }
        }
        let current = self.state.current_track.and_then(|id| self.state.tracks.iter().find(|track| track.id == id).cloned());
        if let Some(track) = current {
            let video_id = track.video_id.clone().filter(|id| ytmusic::youtube_music_url(id).is_some());
            // A fresh address is sometimes refused (403) on the first try: ask for a new one the
            // same way before giving up on the direct route.
            if self.direct_retry != Some(track.id) && video_id.is_some() {
                self.direct_retry = Some(track.id);
                self.stream_cache.remove(&track.id);
                if let Some(rx) = self.resolve_in_background(&track) {
                    crate::debug_log!("[timing] the stream was refused; looking up a new address");
                    self.stream_rx = Some(rx);
                    self.pending_track = Some(track.clone());
                    self.message = Some(format!("Retrying {}…", track.title));
                    return;
                }
            }
            if let (Some(video_id), true) = (video_id, self.direct_failed != Some(track.id)) {
                self.direct_failed = Some(track.id);
                self.stream_cache.remove(&track.id);
                let browser = self.ytdlp_browser();
                let (tx, rx) = mpsc::channel();
                thread::spawn(move || {
                    let _ = tx.send(ytdlp::resolve_after_direct_failure(&video_id, &browser));
                });
                self.stream_rx = Some(rx);
                self.pending_track = Some(track.clone());
                self.message = Some(format!("Retrying {} another way…", track.title));
                return;
            }
        }
        let reason = self.mpv.as_ref().and_then(|player| player.last_problem());
        self.message = None;
        self.notify(match reason {
            Some(reason) => format!("Could not play this track. {reason}"),
            None => "Could not play this track, even through yt-dlp. Update yt-dlp (sudo pacman -Syu) and check that deno or node is installed.".to_owned(),
        });
    }

    fn record_listening(&mut self, elapsed: Duration) {
        self.listen_carry += elapsed.as_secs_f32().min(2.0);
        if self.listen_carry >= 30.0 {
            let seconds = self.listen_carry as u32;
            self.listen_carry -= seconds as f32;
            self.library.add_listening(unix_day(), seconds);
            self.save_library();
        }
    }
}


// ---- Gapless playback, stream refresh, desktop integration, colour ----------------------------

impl Engine {
    /// Resolves `track`'s stream on a worker thread, for prefetching or refreshing.
    fn resolve_in_background(&self, track: &Track) -> Option<Receiver<Result<Stream, String>>> {
        let video_id = track.video_id.clone().filter(|id| ytmusic::youtube_music_url(id).is_some())?;
        let browser = self.ytdlp_browser();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(ytdlp::resolve(&video_id, Some(browser.as_str())));
        });
        Some(rx)
    }

    /// Keeps playback gapless: shortly before a track ends, looks up the next one and queues
    /// it in mpv, and notices when mpv has moved on to it by itself.
    fn handle_gapless(&mut self, position: Option<f64>, duration: Option<f64>) {
        if self.stream_issued.is_none() || self.sleep_after_song || self.settings.repeat == 2 {
            return;
        }
        let next = self.state.adjacent_remote(true);
        if let Some((queued, _)) = self.queued_next {
            if self.mpv.as_mut().and_then(|player| player.playlist_pos()) == Some(1) {
                self.finish_advance(queued);
            } else if next != Some(queued) {
                // The queue changed under the prefetched entry: drop it and look again.
                if let Some(player) = self.mpv.as_mut() {
                    player.clear_queued();
                }
                self.queued_next = None;
                self.prefetch_tried = None;
            }
            return;
        }
        if self.prefetch_rx.is_some() || !prefetch::should_prefetch(position, duration) {
            return;
        }
        let Some(next_id) = next else { return };
        if self.prefetch_tried == Some(next_id) {
            return;
        }
        let Some(track) = self.state.tracks.iter().find(|track| track.id == next_id).cloned() else { return };
        // Already being looked up ahead of time: wait for that one instead of asking twice.
        if self.ahead_rx.as_ref().is_some_and(|(id, _)| *id == next_id) {
            return;
        }
        self.prefetch_tried = Some(next_id);
        if let Some((stream, issued)) = self.cached_stream(next_id) {
            if let Some(player) = self.mpv.as_mut() {
                if player.queue_stream(&stream).is_ok() {
                    self.queued_next = Some((next_id, issued));
                }
            }
            return;
        }
        self.prefetch_rx = self.resolve_in_background(&track).map(|rx| (next_id, rx));
    }

    /// A stream looked up earlier that is still good, with when it was issued.
    fn cached_stream(&self, id: TrackId) -> Option<(Stream, Instant)> {
        self.stream_cache.get(&id).filter(|(_, issued)| issued.elapsed() < CACHE_MAX_AGE).cloned()
    }

    /// While a song plays, looks up the streams of the next few songs one at a time, so Next
    /// (even pressed several times in a row) and replays start at once.
    fn warm_ahead(&mut self) {
        if self.ahead_rx.is_some() || self.prefetch_rx.is_some() {
            return;
        }
        self.stream_cache.retain(|_, (_, issued)| issued.elapsed() < CACHE_MAX_AGE);
        let target = self.state.up_next(LOOK_AHEAD).into_iter().find(|track| {
            !self.stream_cache.contains_key(&track.id)
                && !self.ahead_failed.contains(&track.id)
                && self.hover_rx.as_ref().is_none_or(|(id, _)| *id != track.id)
        });
        let Some(track) = target else { return };
        self.ahead_rx = self.resolve_in_background(&track).map(|rx| (track.id, rx));
        if self.ahead_rx.is_none() {
            self.ahead_failed.insert(track.id);
        }
    }

    /// The pointer rests on `track`: after a short pause its stream is looked up, so pressing it
    /// starts the song at once. Moving on to another song replaces the wish.
    pub fn warm_track(&mut self, track: Track) {
        if self.cached_stream(track.id).is_some() || self.ahead_failed.contains(&track.id) {
            return;
        }
        self.hover_wanted = Some((track, Instant::now()));
    }

    fn poll_hover(&mut self) {
        if let Some((track, since)) = &self.hover_wanted {
            if since.elapsed() >= Duration::from_millis(400) {
                let track = track.clone();
                self.hover_wanted = None;
                let already = self.hover_rx.as_ref().is_some_and(|(id, _)| *id == track.id)
                    || self.ahead_rx.as_ref().is_some_and(|(id, _)| *id == track.id)
                    || self.prefetch_rx.as_ref().is_some_and(|(id, _)| *id == track.id);
                self.hover_lookups.retain(|at| at.elapsed() < Duration::from_secs(60));
                let allowed = self.hover_lookups.len() < HOVER_LOOKUPS_PER_MINUTE;
                if !already && allowed && self.cached_stream(track.id).is_none() {
                    if let Some(rx) = self.resolve_in_background(&track) {
                        self.hover_lookups.push(Instant::now());
                        crate::debug_log!("[timing] looking up {} ahead of the press", track.title);
                        self.hover_rx = Some((track.id, rx));
                    }
                }
            }
        }
        let Some((id, rx)) = &self.hover_rx else { return };
        let id = *id;
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(String::new()),
        };
        self.hover_rx = None;
        if let Ok(stream) = result {
            self.stream_cache.insert(id, (stream, Instant::now()));
        }
    }

    fn poll_ahead(&mut self) {
        let Some((id, rx)) = &self.ahead_rx else { return };
        let id = *id;
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(String::new()),
        };
        self.ahead_rx = None;
        match result {
            Ok(stream) => {
                self.stream_cache.insert(id, (stream, Instant::now()));
            }
            Err(_) => {
                self.ahead_failed.insert(id);
            }
        }
    }

    fn poll_prefetch(&mut self) {
        let Some((id, rx)) = &self.prefetch_rx else { return };
        let id = *id;
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(String::new()),
        };
        self.prefetch_rx = None;
        // A failed lookup just means the normal path (resolve at the end of the track) is used.
        let Ok(stream) = result else { return };
        self.stream_cache.insert(id, (stream.clone(), Instant::now()));
        if self.state.adjacent_remote(true) != Some(id) {
            return;
        }
        if let Some(player) = self.mpv.as_mut() {
            if player.queue_stream(&stream).is_ok() {
                self.queued_next = Some((id, Instant::now()));
            }
        }
    }

    /// mpv has started the queued track by itself: make it the current one.
    fn finish_advance(&mut self, id: TrackId) {
        let issued = self.queued_next.take().map(|(_, issued)| issued);
        if let Some(player) = self.mpv.as_mut() {
            player.drop_finished_entry();
        }
        let Some(track) = self.state.tracks.iter().find(|track| track.id == id).cloned() else { return };
        self.state.play_track(id);
        self.played_session.insert(id);
        self.library.record_play(&track);
        self.save_library();
        self.stream_issued = issued.or(Some(Instant::now()));
        self.prefetch_tried = None;
        self.position = None;
        self.duration = None;
        if self.state.adjacent_remote(true).is_none() {
            self.start_related(&track);
        }
    }

    /// Looks the current stream up again when its address is about to expire, then resumes from
    /// the same position (also while paused, so resuming later still works).
    fn update_stream_refresh(&mut self) {
        if let Some((id, rx)) = &self.refresh_rx {
            let id = *id;
            let result = match rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Err(String::new())),
            };
            if let Some(result) = result {
                self.refresh_rx = None;
                if let (Ok(stream), true) = (result, self.state.current_track().map(|track| track.id) == Some(id)) {
                    if let Some(player) = self.mpv.as_mut() {
                        let at = player.position();
                        if player.load_stream(&stream).is_ok() {
                            self.resume_at = at.filter(|value| *value > 1.0);
                            self.stream_issued = Some(Instant::now());
                            self.queued_next = None;
                            self.prefetch_rx = None;
                            self.prefetch_tried = None;
                            self.played_something = false;
                            self.loading_since = Some(Instant::now());
                        }
                    }
                }
            }
        }
        let Some(issued) = self.stream_issued else { return };
        let active = matches!(self.state.playback, PlaybackStatus::Playing | PlaybackStatus::Paused);
        if !active || self.refresh_rx.is_some() || !prefetch::stream_is_stale(issued.elapsed()) {
            return;
        }
        if self.refresh_backoff.is_some_and(|at| at.elapsed() < Duration::from_secs(60)) {
            return;
        }
        let Some(track) = self.state.current_track().cloned() else { return };
        self.refresh_backoff = Some(Instant::now());
        self.refresh_rx = self.resolve_in_background(&track).map(|rx| (track.id, rx));
    }

    // ---- Media keys and desktop widgets (MPRIS) ---------------------------------------------

    fn poll_media(&mut self) {
        while let Ok(event) = self.media_rx.try_recv() {
            match event {
                MediaControlEvent::Play => {
                    if self.state.playback == PlaybackStatus::Paused {
                        self.toggle_pause();
                    }
                }
                MediaControlEvent::Pause | MediaControlEvent::Stop => {
                    if self.state.playback == PlaybackStatus::Playing {
                        self.toggle_pause();
                    }
                }
                MediaControlEvent::Toggle => self.toggle_pause(),
                MediaControlEvent::Next => self.skip(true),
                MediaControlEvent::Previous => self.skip(false),
                MediaControlEvent::SetPosition(MediaPosition(position)) => self.seek_to(position.as_secs_f64()),
                _ => {}
            }
        }
        // Tell the desktop about the current track and state, only when they change.
        let key = (self.state.current_track, self.state.playback);
        if self.media_synced != Some(key) {
            self.media_synced = Some(key);
            if let Some(media) = self.media.as_mut() {
                media.update(self.state.current_track(), self.state.playback, self.position);
            }
        }
    }

    // ---- Tray ----------------------------------------------------------------------------

    /// Starts or stops the tray icon to match the setting. If the desktop has no tray, says so
    /// and turns the setting off again.
    pub fn apply_tray(&mut self) {
        if self.settings.tray {
            if self.tray.is_some() {
                return;
            }
            let tx = self.tray_tx.clone();
            match TrayHandle::spawn(tx, || {}) {
                Ok(handle) => {
                    handle.set_dark_panel(self.system_dark);
                    self.tray = Some(handle);
                    self.tray_synced = None;
                }
                Err(message) => {
                    self.notify(message);
                    self.update_settings(|settings| settings.tray = false);
                }
            }
        } else if let Some(handle) = self.tray.take() {
            handle.shutdown();
        }
    }

    /// True while a tray icon is running, so closing the window should only hide it.
    pub fn tray_active(&self) -> bool {
        self.tray.is_some()
    }

    fn poll_tray(&mut self) {
        while let Ok(command) = self.tray_rx.try_recv() {
            match command {
                TrayCommand::Show => self.actions.push(Action::ShowWindow),
                TrayCommand::PlayPause => self.toggle_pause(),
                TrayCommand::Next => self.skip(true),
                TrayCommand::Previous => self.skip(false),
                TrayCommand::Quit => self.actions.push(Action::Quit),
            }
        }
        // Keep the tray's play/pause label and tooltip in step with playback.
        let key = (self.state.current_track, self.state.playback);
        if self.tray_synced != Some(key) {
            if let Some(tray) = self.tray.as_ref() {
                self.tray_synced = Some(key);
                let name = self.state.current_track().map(|track| format!("{} - {}", track.title, track.artist)).unwrap_or_default();
                tray.update(self.state.playback == PlaybackStatus::Playing, &name);
            }
        }
    }

    /// Requests from the engine to the window since the last call.
    pub fn take_actions(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.actions)
    }

    // ---- Dynamic colour --------------------------------------------------------------------

    /// Follows the current song's artwork: fetches its dominant hue when the song changes, then
    /// eases the colours towards the matching scheme. `dt` is the time since the last call, in
    /// seconds. Returns the dark colour scheme to draw with when it changed.
    /// Tells the engine whether the desktop prefers a dark look, so the tray icon stays visible.
    pub fn set_system_dark(&mut self, dark: bool) {
        if self.system_dark != dark {
            self.system_dark = dark;
            if let Some(tray) = &self.tray {
                tray.set_dark_panel(dark);
            }
        }
    }

    /// Switches between the light and dark colour scheme.
    pub fn set_dark(&mut self, dark: bool) {
        if self.dark != dark {
            self.dark = dark;
            self.scheme_changed = true;
        }
    }

    pub fn update_colors(&mut self, dt: f32) -> Option<ColorScheme> {
        let wanted = if self.settings.dynamic_color {
            self.state.current_track().and_then(|track| track.thumbnail_url.clone())
        } else {
            None
        };
        if wanted != self.art_url {
            self.art_url = wanted.clone();
            self.art_rx = None;
            match wanted {
                Some(url) => {
                    let (tx, rx) = mpsc::channel();
                    thread::spawn(move || {
                        let hue = dynamic_color::hue_from_url(&url);
                        match hue {
                            Some(hue) => crate::debug_log!("[colour] artwork hue {:.0} degrees ({url})", hue.to_degrees().rem_euclid(360.0)),
                            None => crate::debug_log!("[colour] no hue from the artwork (greyscale, download failed or host not allowed): {url}"),
                        }
                        let _ = tx.send((url, hue));
                    });
                    self.art_rx = Some(rx);
                }
                None => self.scheme.retarget(None),
            }
        }
        if let Some(Ok((url, hue))) = self.art_rx.as_ref().map(|rx| rx.try_recv()) {
            self.art_rx = None;
            // Ignore a late answer for a song that is no longer playing.
            if self.art_url.as_deref() == Some(url.as_str()) {
                self.scheme.retarget(hue);
            }
        }
        let changed = self.scheme.step(dt) || self.scheme_changed;
        self.scheme_changed = false;
        let dark = self.dark;
        changed.then(|| {
            let (light_scheme, dark_scheme) = self.scheme.current();
            if dark { dark_scheme } else { light_scheme }
        })
    }

    /// Stops the tray icon and playback. Call once when the app quits.
    pub fn shutdown(&mut self) {
        if let Some(handle) = self.tray.take() {
            handle.shutdown();
        }
        self.mpv = None;
    }

    /// Forces the next `update_colors` to return the scheme (used once at start-up).
    pub fn request_colors(&mut self) {
        self.scheme_changed = true;
    }
}

// ---- Today's pick: choosing and fetching ---------------------------------------------------

/// What to search for today's pick, and the reason shown to the user: one of the three artists
/// heard most (history and likes), rotating by day; with no listening yet, a query for the hour.
pub fn pick_plan(history: &[SavedTrack], liked: &[SavedTrack], day: u32, hour: u32) -> (String, String) {
    let mut counts: Vec<(String, u32)> = Vec::new();
    for saved in history.iter().chain(liked.iter()) {
        let artist = saved.artist.split(',').next().unwrap_or("").trim();
        if artist.is_empty() {
            continue;
        }
        match counts.iter_mut().find(|(name, _)| name == artist) {
            Some((_, count)) => *count += 1,
            None => counts.push((artist.to_owned(), 1)),
        }
    }
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    counts.truncate(3);
    if !counts.is_empty() {
        let artist = counts[day as usize % counts.len()].0.clone();
        let why = format!("Because you listen to {artist}");
        return (format!("{artist} songs"), why);
    }
    match hour {
        5..=11 => ("morning acoustic songs".to_owned(), "For your morning".to_owned()),
        12..=17 => ("feel good pop hits".to_owned(), "For your afternoon".to_owned()),
        18..=22 => ("chill evening songs".to_owned(), "For your evening".to_owned()),
        _ => ("late night lofi songs".to_owned(), "For tonight".to_owned()),
    }
}

/// Searches for the pick and similar songs. Blocks on the network: call from a worker thread.
pub fn fetch_pick(query: &str, why: String, day: u32, skip: &HashSet<String>) -> Result<DailyPick, String> {
    let found: Vec<Track> = ytmusic::search_tracks(query)?.into_iter().filter(|track| track.video_id.is_some()).collect();
    let fresh: Vec<&Track> = found.iter().filter(|track| track.video_id.as_ref().is_some_and(|id| !skip.contains(id))).collect();
    let candidates: Vec<&Track> = if fresh.is_empty() { found.iter().collect() } else { fresh };
    if candidates.is_empty() {
        return Err("No songs were found for today's pick.".to_owned());
    }
    let track = candidates[day as usize % candidates.len().min(5)].clone();
    let mut more = ytmusic::related_tracks(track.video_id.as_deref().unwrap_or_default()).unwrap_or_default();
    more.extend(found.iter().cloned());
    let mut seen = HashSet::new();
    seen.insert(track.id);
    more.retain(|other| other.video_id.is_some() && seen.insert(other.id));
    more.truncate(15);
    Ok(DailyPick { day, why, track, more })
}

// ---- Clock -------------------------------------------------------------------------------

pub fn greeting(hour: u32) -> &'static str {
    match hour {
        5..=11 => "Good morning",
        12..=17 => "Good afternoon",
        _ => "Good evening",
    }
}

fn date_command(format: &str) -> Option<u32> {
    Command::new("date")
        .arg(format)
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|text| text.trim().parse::<u32>().ok())
}

/// The local hour (0-23); falls back to the UTC hour when `date` is not available.
fn local_hour() -> u32 {
    date_command("+%H").filter(|hour| *hour < 24).unwrap_or_else(|| {
        SystemTime::now().duration_since(UNIX_EPOCH).map(|since| ((since.as_secs() / 3600) % 24) as u32).unwrap_or(12)
    })
}

/// Today's local date as yyyymmdd (falls back to the UTC day count).
fn local_date() -> u32 {
    date_command("+%Y%m%d").filter(|date| *date > 19_000_101).unwrap_or_else(|| unix_day().max(1))
}

fn unix_day() -> u32 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|since| (since.as_secs() / 86_400) as u32).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(artist: &str) -> SavedTrack {
        SavedTrack {
            video_id: "abc123_XYZ0".to_owned(),
            title: "Song".to_owned(),
            artist: artist.to_owned(),
            album: None,
            duration_secs: 180,
            thumbnail_url: None,
        }
    }

    #[test]
    fn pick_follows_the_most_played_artists() {
        let history = vec![saved("A"), saved("A"), saved("B"), saved("A, C")];
        let (query, why) = pick_plan(&history, &[], 0, 9);
        assert_eq!(query, "A songs");
        assert_eq!(why, "Because you listen to A");
    }

    #[test]
    fn pick_without_history_follows_the_hour() {
        assert_eq!(pick_plan(&[], &[], 5, 8).1, "For your morning");
        assert_eq!(pick_plan(&[], &[], 5, 2).1, "For tonight");
    }

    #[test]
    fn greeting_follows_the_hour() {
        assert_eq!(greeting(8), "Good morning");
        assert_eq!(greeting(14), "Good afternoon");
        assert_eq!(greeting(21), "Good evening");
    }
}
