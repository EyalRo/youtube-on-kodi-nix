use std::path::PathBuf;

use chrono::NaiveDate;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Movie,
    /// A TV show.
    Show,
    /// A YouTube channel: a show whose episodes are downloaded videos.
    Channel,
    Game,
    /// A home-screen tile that stands for a set of games (a system or a release year); never stored.
    Group,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Movie => "movie",
            Kind::Show => "show",
            Kind::Channel => "channel",
            Kind::Game => "game",
            Kind::Group => "group",
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        Some(match s {
            "movie" => Kind::Movie,
            "show" => Kind::Show,
            "channel" => Kind::Channel,
            "game" => Kind::Game,
            _ => return None,
        })
    }
}

/// Where a date came from, so a row's order can always be explained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DateSource {
    /// `<premiered>`, `<aired>` or `<releasedate>` in an NFO file.
    Nfo,
    /// `upload_date` in a yt-dlp `.info.json`.
    InfoJson,
    /// Only the year was known (folder name).
    Year,
    /// A TOSEC-named game file: the `(1986)` date tag.
    Filename,
    /// A game sidecar file (`Game.json`).
    Sidecar,
    /// A release database (libretro-database `.dat`).
    Database,
    /// File modification time: when it arrived, not when it aired.
    Mtime,
    None,
}

impl DateSource {
    pub fn as_str(self) -> &'static str {
        match self {
            DateSource::Nfo => "nfo",
            DateSource::InfoJson => "info_json",
            DateSource::Year => "year",
            DateSource::Filename => "filename",
            DateSource::Sidecar => "sidecar",
            DateSource::Database => "database",
            DateSource::Mtime => "mtime",
            DateSource::None => "none",
        }
    }

    pub fn parse(s: &str) -> DateSource {
        match s {
            "nfo" => DateSource::Nfo,
            "info_json" => DateSource::InfoJson,
            "year" => DateSource::Year,
            "filename" => DateSource::Filename,
            "sidecar" => DateSource::Sidecar,
            "database" => DateSource::Database,
            "mtime" => DateSource::Mtime,
            _ => DateSource::None,
        }
    }
}

/// What a scan finds for one movie, show, channel or game.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaEntry {
    pub id: String,
    pub kind: Kind,
    pub title: String,
    pub date: Option<NaiveDate>,
    pub date_source: DateSource,
    /// The file to play (movie, game) or the folder (show, channel).
    pub path: PathBuf,
    pub system: Option<String>,
    pub art: Option<PathBuf>,
}

/// One episode of a show or channel.
#[derive(Debug, Clone, PartialEq)]
pub struct Episode {
    pub id: String,
    pub item_id: String,
    pub season: i32,
    pub episode: i32,
    pub title: String,
    pub aired: Option<NaiveDate>,
    pub date_source: DateSource,
    pub path: PathBuf,
    /// A thumbnail next to the video (or fetched into the art cache).
    pub art: Option<PathBuf>,
}

/// What to carry on with in a title that was started: a half-watched movie or episode, or the
/// episode after the last one watched.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UpNext {
    /// The movie or episode to play.
    pub id: String,
    /// Display line: "S2 E4" or "35 min left".
    pub label: String,
    /// How far into it playback got, 0 to 1; 0 for an episode not started yet.
    pub progress: f64,
    /// When the title was last played (Unix seconds): the order of the Continue Watching row.
    pub last_played: i64,
}

/// An entry as the row engine sees it, with watch state folded in.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Item {
    pub id: String,
    pub kind: Kind,
    pub title: String,
    /// The one sort date: release date, or newest aired episode.
    pub date: Option<NaiveDate>,
    pub date_source: DateSource,
    /// Display line under the title: "Movie", "TV show", "YouTube" or the game system.
    pub label2: String,
    pub system: Option<String>,
    pub art: Option<String>,
    /// Episodes watched (shows and channels).
    pub watched: u32,
    /// Everything it holds has been watched: a movie or game by its own flag, a show or
    /// channel once all of its episodes are.
    pub viewed: bool,
    /// Newest aired episode that is still unwatched.
    pub unwatched_date: Option<NaiveDate>,
    /// Set while the title is under way (movies, shows, channels).
    pub up_next: Option<UpNext>,
}
