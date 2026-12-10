use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TrackId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Home,
    Search,
    Library,
    Settings,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub id: TrackId,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub duration: Duration,
    /// Present for remote YouTube Music search results; demo/local tracks have none.
    pub video_id: Option<String>,
    /// Album art or video thumbnail, only ever a https URL on YouTube's own image hosts.
    pub thumbnail_url: Option<String>,
}

impl From<twe_innertube::models::TrackInfo> for Track {
    fn from(info: twe_innertube::models::TrackInfo) -> Self {
        Self {
            id: TrackId(twe_innertube::ids::stable_id(&info.video_id)),
            title: info.title,
            artist: info.artist,
            album: info.album,
            duration: Duration::from_secs(info.duration_secs),
            video_id: Some(info.video_id),
            thumbnail_url: info.thumbnail_url,
        }
    }
}

/// Local songs carry `local:<file name>` where YouTube songs carry their video ID, so the queue,
/// Up next and skipping treat both the same; only playback and saving tell them apart.
pub const LOCAL_PREFIX: &str = "local:";

impl Track {
    /// True for a song from the local music folder.
    pub fn is_local(&self) -> bool {
        self.video_id
            .as_deref()
            .is_some_and(|id| id.starts_with(LOCAL_PREFIX))
    }

    /// The file name inside the music folder, for a local song.
    pub fn local_file(&self) -> Option<&str> {
        self.video_id
            .as_deref()
            .and_then(|id| id.strip_prefix(LOCAL_PREFIX))
    }

    pub fn new(id: u64, title: &str, artist: &str, album: Option<&str>, seconds: u64) -> Self {
        Self {
            id: TrackId(id),
            title: title.to_owned(),
            artist: artist.to_owned(),
            album: album.map(str::to_owned),
            duration: Duration::from_secs(seconds),
            video_id: None,
            thumbnail_url: None,
        }
    }

    pub fn duration_label(&self) -> String {
        let total_seconds = self.duration.as_secs();
        format!("{}:{:02}", total_seconds / 60, total_seconds % 60)
    }
}
