//! The appliance's one source of truth: catalog entries, episodes and watch state.
//!
//! Watch state is keyed by the id of a movie, game or episode and is deliberately
//! **not** removed when a rescan stops seeing the file: an unmounted NFS share must
//! never wipe history.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use catalog::{DateSource, Item, Kind, UpNext, system_by_id};
use chrono::NaiveDate;
use rusqlite::{Connection, OptionalExtension, params};
use scanner::Scan;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS entries (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    title TEXT NOT NULL,
    sort_date TEXT,
    date_source TEXT NOT NULL,
    path TEXT NOT NULL,
    system TEXT,
    art TEXT
);
CREATE TABLE IF NOT EXISTS episodes (
    id TEXT PRIMARY KEY,
    item_id TEXT NOT NULL,
    season INTEGER NOT NULL,
    episode INTEGER NOT NULL,
    title TEXT NOT NULL,
    aired TEXT,
    date_source TEXT NOT NULL,
    path TEXT NOT NULL,
    art TEXT
);
CREATE INDEX IF NOT EXISTS episodes_item ON episodes(item_id);
CREATE TABLE IF NOT EXISTS play_state (
    id TEXT PRIMARY KEY,
    position REAL NOT NULL DEFAULT 0,
    duration REAL NOT NULL DEFAULT 0,
    watched INTEGER NOT NULL DEFAULT 0,
    last_played INTEGER
);
";

/// A position counts as 'watched' at this fraction of the duration.
const WATCHED_FRACTION: f64 = 0.9;
/// Resume only past the first 30 seconds and before the last 30.
const RESUME_MARGIN: f64 = 30.0;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),
    #[error(
        "the scan found nothing but the library has {existing} entries; refusing to wipe it (is /media mounted?)"
    )]
    EmptyScan { existing: usize },
    #[error("no such item or episode: {0}")]
    NotFound(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanStats {
    pub added: usize,
    pub removed: usize,
    pub entries: usize,
    pub episodes: usize,
}

/// One episode with its watch state, for a show or channel page.
#[derive(Debug, Clone, PartialEq)]
pub struct EpisodeView {
    pub id: String,
    pub season: i32,
    pub episode: i32,
    pub title: String,
    pub aired: Option<NaiveDate>,
    pub date_source: DateSource,
    pub watched: bool,
    pub position: f64,
    pub duration: f64,
    pub art: Option<String>,
}

/// What the player needs to start something.
#[derive(Debug, Clone, PartialEq)]
pub struct PlayInfo {
    /// The id of the movie, game or episode that will play.
    pub id: String,
    pub kind: &'static str,
    pub title: String,
    pub path: PathBuf,
    pub resume_position: f64,
    pub system: Option<String>,
}

pub struct Store {
    conn: Connection,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn date(s: Option<String>) -> Option<NaiveDate> {
    s.and_then(|s| NaiveDate::parse_from_str(&s, "%Y-%m-%d").ok())
}

fn resume_of(position: f64, duration: f64, watched: bool) -> f64 {
    let enough =
        position >= RESUME_MARGIN && (duration <= 0.0 || position <= duration - RESUME_MARGIN);
    if watched || !enough { 0.0 } else { position }
}

/// "S2 E4", as the UI names an episode of a show.
pub fn episode_label(season: i32, episode: i32) -> String {
    if season == 0 { format!("Special {episode}") } else { format!("S{season} E{episode}") }
}

/// "1 h 5 min left"; empty when the length is not known.
fn left_label(position: f64, duration: f64) -> String {
    let min = ((duration - position) / 60.0).ceil().max(1.0) as i64;
    match (duration > 0.0, min / 60, min % 60) {
        (false, ..) => String::new(),
        (_, 0, m) => format!("{m} min left"),
        (_, h, 0) => format!("{h} h left"),
        (_, h, m) => format!("{h} h {m} min left"),
    }
}

fn fraction(position: f64, duration: f64) -> f64 {
    if duration > 0.0 { (position / duration).clamp(0.0, 1.0) } else { 0.0 }
}

/// An episode of a show that has been played, for `carry_on`.
struct Played {
    id: String,
    season: i32,
    episode: i32,
    watched: bool,
    position: f64,
    duration: f64,
    last_played: Option<i64>,
}

impl Played {
    fn in_progress(&self) -> bool {
        resume_of(self.position, self.duration, self.watched) > 0.0
    }
}

/// Which episode to carry on with, from a show's episodes in order: the one played last if it is
/// half watched, else the first unwatched one after it. A channel has no such order, so only a half
/// watched video counts. None when nothing was played, or nothing is left after it.
/// The second value is when the show was last played.
fn carry_on(episodes: &[Played], channel: bool) -> Option<(&Played, i64)> {
    let (at, last, when) = episodes
        .iter()
        .enumerate()
        // One that was only opened (or marked unwatched since) says nothing about where the viewer is.
        .filter(|(_, e)| e.in_progress() || (e.watched && !channel))
        .filter_map(|(i, e)| Some((i, e, e.last_played?)))
        .max_by_key(|(i, _, when)| (*when, *i))?;
    if last.in_progress() {
        return Some((last, when));
    }
    episodes[at + 1..].iter().find(|e| !e.watched && follows(last, e)).map(|e| (e, when))
}

/// Whether `next` comes after `e` in the show. A second file of the same episode does not, and the
/// specials (season 0) are not followed by the first season.
fn follows(e: &Played, next: &Played) -> bool {
    (next.season, next.episode) > (e.season, e.episode) && (e.season > 0 || next.season == 0)
}

impl Store {
    pub fn open(path: &Path) -> Result<Store, StoreError> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Store, StoreError> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Store, StoreError> {
        // `episodes` is rebuilt by every scan, so an older layout (no `art` column) is just dropped.
        let old = conn
            .prepare("PRAGMA table_info(episodes)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<Result<Vec<_>, _>>()?;
        if !old.is_empty() && !old.iter().any(|c| c == "art") {
            conn.execute_batch("DROP TABLE episodes")?;
        }
        conn.execute_batch(SCHEMA)?;
        Ok(Store { conn })
    }

    /// Replace the catalog with a scan's result. Watch state is untouched.
    pub fn apply_scan(&mut self, scan: &Scan) -> Result<ScanStats, StoreError> {
        let tx = self.conn.transaction()?;
        let before: HashSet<String> = {
            let mut stmt = tx.prepare("SELECT id FROM entries")?;
            stmt.query_map([], |r| r.get::<_, String>(0))?
                .collect::<Result<_, _>>()?
        };
        if scan.entries.is_empty() && !before.is_empty() {
            return Err(StoreError::EmptyScan {
                existing: before.len(),
            });
        }
        let now_ids: HashSet<&str> = scan.entries.iter().map(|e| e.id.as_str()).collect();
        let mut removed = 0;
        for id in before.iter().filter(|id| !now_ids.contains(id.as_str())) {
            tx.execute("DELETE FROM entries WHERE id = ?1", params![id])?;
            removed += 1;
        }
        let mut added = 0;
        for e in &scan.entries {
            if !before.contains(&e.id) {
                added += 1;
            }
            tx.execute(
                "INSERT INTO entries (id, kind, title, sort_date, date_source, path, system, art)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(id) DO UPDATE SET kind=?2, title=?3, sort_date=?4, date_source=?5, path=?6, system=?7, art=?8",
                params![
                    e.id,
                    e.kind.as_str(),
                    e.title,
                    e.date.map(|d| d.to_string()),
                    e.date_source.as_str(),
                    e.path.to_string_lossy(),
                    e.system,
                    e.art.as_ref().map(|a| a.to_string_lossy().into_owned()),
                ],
            )?;
        }
        tx.execute("DELETE FROM episodes", [])?;
        for ep in &scan.episodes {
            tx.execute(
                "INSERT INTO episodes (id, item_id, season, episode, title, aired, date_source, path, art)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    ep.id,
                    ep.item_id,
                    ep.season,
                    ep.episode,
                    ep.title,
                    ep.aired.map(|d| d.to_string()),
                    ep.date_source.as_str(),
                    ep.path.to_string_lossy(),
                    ep.art.as_ref().map(|a| a.to_string_lossy().into_owned()),
                ],
            )?;
        }
        tx.commit()?;
        Ok(ScanStats {
            added,
            removed,
            entries: scan.entries.len(),
            episodes: scan.episodes.len(),
        })
    }

    /// The episodes of a show or channel in show order, or (None) of every one that has been played.
    fn played_episodes(&self, item_id: Option<&str>) -> Result<HashMap<String, Vec<Played>>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT e.item_id, e.id, e.season, e.episode, COALESCE(ps.watched, 0),
                    COALESCE(ps.position, 0), COALESCE(ps.duration, 0), ps.last_played
             FROM episodes e LEFT JOIN play_state ps ON ps.id = e.id
             WHERE CASE WHEN ?1 IS NULL
                 THEN e.item_id IN (SELECT p.item_id FROM episodes p JOIN play_state s ON s.id = p.id WHERE s.last_played IS NOT NULL)
                 ELSE e.item_id = ?1 END
             ORDER BY e.item_id, e.season, e.episode, e.id",
        )?;
        let rows = stmt.query_map(params![item_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                Played {
                    id: r.get(1)?,
                    season: r.get(2)?,
                    episode: r.get(3)?,
                    watched: r.get::<_, i64>(4)? != 0,
                    position: r.get(5)?,
                    duration: r.get(6)?,
                    last_played: r.get(7)?,
                },
            ))
        })?;
        let mut out: HashMap<String, Vec<Played>> = HashMap::new();
        for row in rows {
            let (item, episode) = row?;
            out.entry(item).or_default().push(episode);
        }
        Ok(out)
    }

    /// Every entry as the row engine sees it, with watch state folded in.
    pub fn items(&self) -> Result<Vec<Item>, StoreError> {
        // Per show/channel: episodes watched, and the newest still-unwatched air date.
        let mut agg: HashMap<String, (u32, u32, Option<NaiveDate>)> = HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT e.item_id,
                        COALESCE(SUM(ps.watched), 0),
                        COUNT(*),
                        MAX(CASE WHEN COALESCE(ps.watched, 0) = 0 THEN e.aired END)
                 FROM episodes e LEFT JOIN play_state ps ON ps.id = e.id
                 GROUP BY e.item_id",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, u32>(1)?,
                    r.get::<_, u32>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })?;
            for row in rows {
                let (id, watched, total, unwatched) = row?;
                agg.insert(id, (watched, total, date(unwatched)));
            }
        }
        // Movies and games carry their own flag.
        let mut own: std::collections::HashSet<String> = std::collections::HashSet::new();
        {
            let mut stmt = self.conn.prepare("SELECT id FROM play_state WHERE watched = 1")?;
            for id in stmt.query_map([], |r| r.get::<_, String>(0))? {
                own.insert(id?);
            }
        }
        // Half-watched movies.
        let mut movies: HashMap<String, (f64, f64, i64)> = HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT id, position, duration, last_played FROM play_state
                 WHERE watched = 0 AND position > 0 AND last_played IS NOT NULL",
            )?;
            for row in stmt.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))? {
                let (id, state) = row?;
                movies.insert(id, state);
            }
        }
        let started = self.played_episodes(None)?;
        let mut stmt = self
            .conn
            .prepare("SELECT id, kind, title, sort_date, date_source, system, art FROM entries")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
            ))
        })?;
        let mut items = Vec::new();
        for row in rows {
            let (id, kind, title, sort_date, source, system, art) = row?;
            let Some(kind) = Kind::parse(&kind) else {
                continue;
            };
            let (watched, total, unwatched_date) = agg.get(&id).copied().unwrap_or((0, 0, None));
            let viewed = match kind {
                Kind::Show | Kind::Channel => total > 0 && watched >= total,
                Kind::Movie | Kind::Game => own.contains(&id),
                Kind::Group => false,
            };
            let label2 = match kind {
                Kind::Movie => "Movie".to_string(),
                Kind::Show => "TV show".to_string(),
                Kind::Channel => "YouTube".to_string(),
                Kind::Game => system
                    .as_deref()
                    .and_then(system_by_id)
                    .map_or_else(|| "Game".to_string(), |s| s.name.to_string()),
                Kind::Group => String::new(),
            };
            let up_next = match kind {
                Kind::Movie => movies
                    .get(&id)
                    .filter(|(position, duration, _)| resume_of(*position, *duration, false) > 0.0)
                    .map(|&(position, duration, last_played)| UpNext {
                        id: id.clone(),
                        label: left_label(position, duration),
                        progress: fraction(position, duration),
                        last_played,
                    }),
                Kind::Show | Kind::Channel => {
                    let channel = kind == Kind::Channel;
                    started.get(&id).and_then(|e| carry_on(e, channel)).map(|(e, last_played)| UpNext {
                        id: e.id.clone(),
                        label: if channel { left_label(e.position, e.duration) } else { episode_label(e.season, e.episode) },
                        progress: if e.in_progress() { fraction(e.position, e.duration) } else { 0.0 },
                        last_played,
                    })
                }
                Kind::Game | Kind::Group => None,
            };
            items.push(Item {
                id,
                kind,
                title,
                date: date(sort_date),
                date_source: DateSource::parse(&source),
                label2,
                system,
                art,
                watched,
                viewed,
                unwatched_date,
                up_next,
            });
        }
        Ok(items)
    }

    pub fn item(&self, id: &str) -> Result<Option<Item>, StoreError> {
        Ok(self.items()?.into_iter().find(|i| i.id == id))
    }

    /// The thumbnail file of an episode, if it has one.
    pub fn episode_art(&self, id: &str) -> Result<Option<String>, StoreError> {
        Ok(self
            .conn
            .query_row("SELECT art FROM episodes WHERE id = ?1", params![id], |r| r.get::<_, Option<String>>(0))
            .optional()?
            .flatten())
    }

    /// Point an entry at another poster (or none), as the next scan will find it.
    pub fn set_art(&mut self, id: &str, art: Option<&Path>) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE entries SET art = ?2 WHERE id = ?1",
            params![id, art.map(|a| a.to_string_lossy().into_owned())],
        )?;
        Ok(())
    }

    /// The thumbnail of an episode is gone.
    pub fn clear_episode_art(&mut self, id: &str) -> Result<(), StoreError> {
        self.conn.execute("UPDATE episodes SET art = NULL WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Episodes of a show (season, episode order) or channel (newest first), with watch state.
    pub fn episodes_of(&self, item_id: &str) -> Result<Vec<EpisodeView>, StoreError> {
        let channel = self
            .conn
            .query_row(
                "SELECT kind FROM entries WHERE id = ?1",
                params![item_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .is_some_and(|k| k == "channel");
        let order = if channel {
            "e.aired IS NULL, e.aired DESC, e.episode DESC"
        } else {
            "e.season, e.episode"
        };
        let mut stmt = self.conn.prepare(&format!(
            "SELECT e.id, e.season, e.episode, e.title, e.aired, e.date_source,
                    COALESCE(ps.watched, 0), COALESCE(ps.position, 0), COALESCE(ps.duration, 0), e.art
             FROM episodes e LEFT JOIN play_state ps ON ps.id = e.id
             WHERE e.item_id = ?1 ORDER BY {order}"
        ))?;
        let rows = stmt.query_map(params![item_id], |r| {
            Ok(EpisodeView {
                id: r.get(0)?,
                season: r.get(1)?,
                episode: r.get(2)?,
                title: r.get(3)?,
                aired: date(r.get(4)?),
                date_source: DateSource::parse(&r.get::<_, String>(5)?),
                watched: r.get::<_, i64>(6)? != 0,
                position: r.get(7)?,
                duration: r.get(8)?,
                art: r.get(9)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    fn state(&self, id: &str) -> Result<(f64, f64, bool), StoreError> {
        Ok(self
            .conn
            .query_row(
                "SELECT position, duration, watched FROM play_state WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0)),
            )
            .optional()?
            .unwrap_or((0.0, 0.0, false)))
    }

    /// What to play for an id: a movie, game or episode directly; for a show or
    /// channel, the episode to continue with.
    pub fn play_info(&self, id: &str) -> Result<Option<PlayInfo>, StoreError> {
        let entry = self
            .conn
            .query_row(
                "SELECT kind, title, path, system FROM entries WHERE id = ?1",
                params![id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()?;
        if let Some((kind, title, path, system)) = entry {
            return match Kind::parse(&kind) {
                Some(Kind::Movie) | Some(Kind::Game) => {
                    let (pos, dur, watched) = self.state(id)?;
                    let k = if kind == "game" { "game" } else { "movie" };
                    Ok(Some(PlayInfo {
                        id: id.to_string(),
                        kind: k,
                        title,
                        path: PathBuf::from(path),
                        resume_position: resume_of(pos, dur, watched),
                        system,
                    }))
                }
                Some(Kind::Show) | Some(Kind::Channel) => self.next_episode(id),
                Some(Kind::Group) | None => Ok(None),
            };
        }
        let ep = self
            .conn
            .query_row(
                "SELECT title, path FROM episodes WHERE id = ?1",
                params![id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        Ok(ep.map(|(title, path)| {
            let (pos, dur, watched) = self.state(id).unwrap_or((0.0, 0.0, false));
            PlayInfo {
                id: id.to_string(),
                kind: "episode",
                title,
                path: PathBuf::from(path),
                resume_position: resume_of(pos, dur, watched),
                system: None,
            }
        }))
    }

    /// The episode to carry on with (see `carry_on`); otherwise the first unwatched in
    /// `episodes_of` order (a show: the earliest; a channel: the newest); otherwise the first,
    /// to replay.
    fn next_episode(&self, item_id: &str) -> Result<Option<PlayInfo>, StoreError> {
        let channel = self.is_entry(item_id)? == Some(Kind::Channel);
        let episodes = self.episodes_of(item_id)?;
        let played = self.played_episodes(Some(item_id))?.remove(item_id).unwrap_or_default();
        let under_way = carry_on(&played, channel).map(|(e, _)| e.id.as_str());
        let pick = under_way.or_else(|| {
            let first = episodes.iter().find(|e| !e.watched).or(episodes.first());
            first.map(|e| e.id.as_str())
        });
        applog::debug!(
            show = %item_id,
            episodes = episodes.len(),
            under_way = ?under_way,
            picked = ?pick,
            "picked the episode to play"
        );
        match pick {
            Some(id) => self.play_info(id),
            None => {
                tracing::warn!(show = %item_id, "nothing to play: the show has no episodes");
                Ok(None)
            }
        }
    }

    /// The episode that comes after this one in its show, and its label ("S1 E3"), whether or not it was
    /// watched before. None after the last one, and for anything that is not an episode of a show (a
    /// channel's videos do not follow each other).
    pub fn episode_after(&self, id: &str) -> Result<Option<(PlayInfo, String)>, StoreError> {
        let show: Option<String> = self
            .conn
            .query_row(
                "SELECT e.item_id FROM episodes e JOIN entries i ON i.id = e.item_id WHERE e.id = ?1 AND i.kind = 'show'",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(show) = show else { return Ok(None) };
        let episodes = self.played_episodes(Some(&show))?.remove(&show).unwrap_or_default();
        let Some(at) = episodes.iter().position(|e| e.id == id) else { return Ok(None) };
        let Some(next) = episodes[at + 1..].iter().find(|e| follows(&episodes[at], e)) else { return Ok(None) };
        Ok(self.play_info(&next.id)?.map(|p| (p, episode_label(next.season, next.episode))))
    }

    /// Record how far playback got. At 90% the item counts as watched and resume resets.
    pub fn save_progress(
        &mut self,
        id: &str,
        position: f64,
        duration: f64,
    ) -> Result<(), StoreError> {
        let known: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM entries WHERE id = ?1 AND kind IN ('movie','game')) OR EXISTS(SELECT 1 FROM episodes WHERE id = ?1)",
            params![id],
            |r| r.get(0),
        )?;
        if !known {
            return Err(StoreError::NotFound(id.to_string()));
        }
        let watched = duration > 0.0 && position / duration >= WATCHED_FRACTION;
        let position = if watched { 0.0 } else { position.max(0.0) };
        self.conn.execute(
            "INSERT INTO play_state (id, position, duration, watched, last_played) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET position=?2, duration=?3, watched=MAX(watched, ?4), last_played=?5",
            params![id, position, duration, watched as i64, now()],
        )?;
        Ok(())
    }

    /// Note that a game (or anything without a position) was started.
    pub fn mark_played(&mut self, id: &str) -> Result<(), StoreError> {
        self.save_progress(id, 0.0, 0.0)
    }

    /// The playable ids a watch target covers. `season` = Some(n) means the whole
    /// season `n` of a show/channel (its id); None means `id` is a movie, game or
    /// episode (a single id) or a whole show/channel (all its episodes). A show or
    /// channel with no episodes is an empty set.
    fn target_ids(&self, id: &str, season: Option<i32>) -> Result<Vec<String>, StoreError> {
        if let Some(n) = season {
            return self.episode_ids(id, Some(n));
        }
        match self.is_entry(id)? {
            Some(Kind::Show) | Some(Kind::Channel) => self.episode_ids(id, None),
            Some(Kind::Movie) | Some(Kind::Game) => Ok(vec![id.to_string()]),
            Some(Kind::Group) | None => {
                if self.is_episode(id)? {
                    Ok(vec![id.to_string()])
                } else {
                    Err(StoreError::NotFound(id.to_string()))
                }
            }
        }
    }

    /// The ids of every episode of a show/channel, or of one season of it if
    /// `season` is Some.
    pub fn episode_ids(&self, item_id: &str, season: Option<i32>) -> Result<Vec<String>, StoreError> {
        let mut stmt = self.conn.prepare(
            if season.is_some() {
                "SELECT id FROM episodes WHERE item_id = ?1 AND season = ?2"
            } else {
                "SELECT id FROM episodes WHERE item_id = ?1"
            },
        )?;
        let rows: Vec<String> = if let Some(n) = season {
            stmt.query_map(params![item_id, n], |r| r.get(0))?
                .collect::<Result<_, _>>()?
        } else {
            stmt.query_map(params![item_id], |r| r.get(0))?
                .collect::<Result<_, _>>()?
        };
        Ok(rows)
    }

    fn is_entry(&self, id: &str) -> Result<Option<Kind>, StoreError> {
        Ok(self
            .conn
            .query_row("SELECT kind FROM entries WHERE id = ?1", params![id], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
            .and_then(|k| Kind::parse(&k)))
    }

    fn is_episode(&self, id: &str) -> Result<bool, StoreError> {
        Ok(self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM episodes WHERE id = ?1)",
                params![id],
                |r| r.get::<_, i64>(0),
            )? != 0)
    }

    /// True only if every playable id a target covers is marked watched (a movie,
    /// episode or game is watched by its own flag; a show/channel/season by all its
    /// episodes). Empty targets are not watched.
    pub fn is_watched(&self, id: &str, season: Option<i32>) -> Result<bool, StoreError> {
        let ids = self.target_ids(id, season)?;
        for i in &ids {
            let w: i64 = self
                .conn
                .query_row(
                    "SELECT COALESCE(watched, 0) FROM play_state WHERE id = ?1",
                    params![i],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0);
            if w == 0 {
                return Ok(false);
            }
        }
        Ok(!ids.is_empty())
    }

    /// Mark a movie, game or episode (or, via a season, all of one season of a show/
    /// channel, or all episodes of a whole show/channel) watched or unwatched.
    /// Unwatched also clears the resume position. Returns how many ids changed.
    pub fn set_watched(&mut self, id: &str, season: Option<i32>, watched: bool) -> Result<usize, StoreError> {
        let ids = self.target_ids(id, season)?;
        let mut n = 0;
        for i in &ids {
            n += self.conn.execute(
                "INSERT INTO play_state (id, position, duration, watched) VALUES (?1, 0, 0, ?2)
                 ON CONFLICT(id) DO UPDATE SET position=0, watched=?2",
                params![i, watched as i64],
            )?;
        }
        Ok(n)
    }

    /// The id of the movie, game or episode stored at this exact path.
    pub fn id_by_path(&self, path: &str) -> Result<Option<String>, StoreError> {
        Ok(self
            .conn
            .query_row(
                "SELECT id FROM entries WHERE path = ?1 AND kind IN ('movie','game')
                 UNION ALL SELECT id FROM episodes WHERE path = ?1 LIMIT 1",
                params![path],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Bring in watch state from elsewhere. Never overwrites state that already exists.
    /// Returns whether anything was written.
    pub fn import_state(
        &mut self,
        id: &str,
        position: f64,
        duration: f64,
        watched: bool,
        last_played: Option<i64>,
    ) -> Result<bool, StoreError> {
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO play_state (id, position, duration, watched, last_played) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, if watched { 0.0 } else { position.max(0.0) }, duration.max(0.0), watched as i64, last_played],
        )?;
        Ok(n > 0)
    }

    pub fn count(&self) -> Result<usize, StoreError> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM entries", [], |r| r.get::<_, i64>(0))?
            as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use catalog::Episode;
    use catalog::MediaEntry;

    fn d(s: &str) -> Option<NaiveDate> {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
    }

    fn entry(id: &str, kind: Kind, title: &str, date: Option<&str>) -> MediaEntry {
        MediaEntry {
            id: id.into(),
            kind,
            title: title.into(),
            date: date.and_then(d),
            date_source: DateSource::Nfo,
            path: PathBuf::from(format!("/media/{id}")),
            system: None,
            art: None,
        }
    }

    fn ep(id: &str, item: &str, season: i32, episode: i32, aired: &str) -> Episode {
        Episode {
            id: id.into(),
            item_id: item.into(),
            season,
            episode,
            title: id.into(),
            aired: d(aired),
            date_source: DateSource::Nfo,
            path: PathBuf::from(format!("/media/{id}.mkv")),
            art: None,
        }
    }

    fn scan() -> Scan {
        Scan {
            entries: vec![
                entry("m-1", Kind::Movie, "Alien", Some("1979-05-25")),
                entry("s-1", Kind::Show, "Show", Some("2024-03-02")),
                entry("c-1", Kind::Channel, "Chan", Some("2024-05-01")),
            ],
            episodes: vec![
                ep("e-1", "s-1", 1, 1, "2024-01-01"),
                ep("e-2", "s-1", 1, 2, "2024-02-01"),
                ep("e-3", "s-1", 1, 3, "2024-03-02"),
                ep("e-c1", "c-1", 2024, 101, "2024-04-01"),
                ep("e-c2", "c-1", 2024, 201, "2024-05-01"),
            ],
            warnings: vec![],
        }
    }

    fn store() -> Store {
        let mut s = Store::open_in_memory().unwrap();
        s.apply_scan(&scan()).unwrap();
        s
    }

    #[test]
    fn apply_scan_counts_and_items() {
        let mut s = Store::open_in_memory().unwrap();
        let stats = s.apply_scan(&scan()).unwrap();
        assert_eq!(
            stats,
            ScanStats {
                added: 3,
                removed: 0,
                entries: 3,
                episodes: 5
            }
        );
        assert_eq!(s.count().unwrap(), 3);
        let show = s.item("s-1").unwrap().unwrap();
        assert_eq!(show.label2, "TV show");
        assert_eq!(show.unwatched_date, d("2024-03-02"));
        assert_eq!(s.item("m-1").unwrap().unwrap().label2, "Movie");
    }

    #[test]
    fn empty_scan_is_refused_when_store_is_populated() {
        let mut s = store();
        let err = s
            .apply_scan(&Scan {
                entries: vec![],
                episodes: vec![],
                warnings: vec![],
            })
            .unwrap_err();
        assert!(matches!(err, StoreError::EmptyScan { existing: 3 }));
        assert_eq!(s.count().unwrap(), 3);
        // An empty scan into an empty store is fine.
        let mut fresh = Store::open_in_memory().unwrap();
        fresh
            .apply_scan(&Scan {
                entries: vec![],
                episodes: vec![],
                warnings: vec![],
            })
            .unwrap();
    }

    #[test]
    fn rescan_removes_vanished_entries_but_keeps_watch_state() {
        let mut s = store();
        s.save_progress("m-1", 100.0, 1000.0).unwrap();
        let mut next = scan();
        next.entries.retain(|e| e.id != "m-1");
        let stats = s.apply_scan(&next).unwrap();
        assert_eq!(stats.removed, 1);
        assert!(s.item("m-1").unwrap().is_none());
        // The file comes back: the resume point is still there.
        s.apply_scan(&scan()).unwrap();
        assert_eq!(s.play_info("m-1").unwrap().unwrap().resume_position, 100.0);
    }

    #[test]
    fn progress_thresholds() {
        let mut s = store();
        s.save_progress("m-1", 10.0, 1000.0).unwrap();
        assert_eq!(
            s.play_info("m-1").unwrap().unwrap().resume_position,
            0.0,
            "under 30s does not resume"
        );
        s.save_progress("m-1", 500.0, 1000.0).unwrap();
        assert_eq!(s.play_info("m-1").unwrap().unwrap().resume_position, 500.0);
        s.save_progress("m-1", 980.0, 1000.0).unwrap();
        assert_eq!(s.play_info("m-1").unwrap().unwrap().resume_position, 0.0);
        s.save_progress("m-1", 950.0, 1000.0).unwrap();
        assert_eq!(
            s.play_info("m-1").unwrap().unwrap().resume_position,
            0.0,
            "watched stays watched"
        );
    }

    #[test]
    fn unknown_ids() {
        let mut s = store();
        assert!(matches!(
            s.save_progress("nope", 1.0, 2.0),
            Err(StoreError::NotFound(_))
        ));
        assert!(
            matches!(
                s.save_progress("s-1", 1.0, 2.0),
                Err(StoreError::NotFound(_))
            ),
            "shows have no position"
        );
        assert!(s.play_info("nope").unwrap().is_none());
    }

    #[test]
    fn show_plays_earliest_unwatched_channel_plays_newest() {
        let mut s = store();
        assert_eq!(s.play_info("s-1").unwrap().unwrap().id, "e-1");
        assert_eq!(s.play_info("c-1").unwrap().unwrap().id, "e-c2");
        s.save_progress("e-1", 1000.0, 1000.0).unwrap();
        s.save_progress("e-c2", 1000.0, 1000.0).unwrap();
        assert_eq!(s.play_info("s-1").unwrap().unwrap().id, "e-2");
        assert_eq!(s.play_info("c-1").unwrap().unwrap().id, "e-c1");
    }

    #[test]
    fn episode_thumbnails_are_stored_and_served() {
        let mut s = Store::open_in_memory().unwrap();
        let mut sc = scan();
        sc.episodes[0].art = Some(PathBuf::from("/art/e.jpg"));
        let id = sc.episodes[0].id.clone();
        let item = sc.episodes[0].item_id.clone();
        s.apply_scan(&sc).unwrap();
        assert_eq!(s.episode_art(&id).unwrap().as_deref(), Some("/art/e.jpg"));
        assert!(s.episodes_of(&item).unwrap().iter().any(|e| e.id == id && e.art.is_some()));
        assert_eq!(s.episode_art("nope").unwrap(), None);
    }

    #[test]
    fn in_progress_episode_wins_and_resumes() {
        let mut s = store();
        s.save_progress("e-3", 600.0, 1200.0).unwrap();
        let p = s.play_info("s-1").unwrap().unwrap();
        assert_eq!(
            (p.id.as_str(), p.resume_position, p.kind),
            ("e-3", 600.0, "episode")
        );
    }

    /// (what plays, label, progress) of every title under way, the last played first.
    fn under_way(s: &Store) -> Vec<(String, String, f64)> {
        catalog::build_row(catalog::CONTINUE, &s.items().unwrap(), 1)
            .unwrap()
            .into_iter()
            .map(|i| i.up_next.unwrap())
            .map(|n| (n.id, n.label, n.progress))
            .collect()
    }

    /// `save_progress` at a given time.
    fn played_at(s: &mut Store, id: &str, position: f64, when: i64) {
        s.save_progress(id, position, 1200.0).unwrap();
        s.conn.execute("UPDATE play_state SET last_played = ?2 WHERE id = ?1", params![id, when]).unwrap();
    }

    #[test]
    fn continue_watching_holds_half_watched_titles_and_next_episodes() {
        let mut s = store();
        assert!(under_way(&s).is_empty(), "nothing was played yet");
        played_at(&mut s, "m-1", 300.0, 100);
        played_at(&mut s, "e-1", 1200.0, 200); // watched to the end: the next one is up
        played_at(&mut s, "e-c1", 600.0, 150);
        assert_eq!(
            under_way(&s),
            [
                ("e-2".to_string(), "S1 E2".to_string(), 0.0),
                ("e-c1".to_string(), "10 min left".to_string(), 0.5),
                ("m-1".to_string(), "15 min left".to_string(), 0.25),
            ]
        );
        // Half an episode in: that one, with its progress.
        played_at(&mut s, "e-2", 600.0, 300);
        assert_eq!(under_way(&s)[0], ("e-2".to_string(), "S1 E2".to_string(), 0.5));
        assert_eq!(s.play_info("s-1").unwrap().unwrap().id, "e-2");
    }

    #[test]
    fn continue_watching_drops_what_is_finished_or_barely_started() {
        let mut s = store();
        played_at(&mut s, "m-1", 10.0, 100);
        assert!(under_way(&s).is_empty(), "ten seconds in is not watching");
        played_at(&mut s, "m-1", 1200.0, 100);
        played_at(&mut s, "e-3", 1200.0, 200);
        played_at(&mut s, "e-c2", 1200.0, 300);
        // The movie is watched, nothing follows the last episode, and a channel has no next video.
        assert!(under_way(&s).is_empty(), "{:?}", under_way(&s));
        // Played again after that: marked unwatched, the show is not under way any more.
        played_at(&mut s, "e-1", 1200.0, 400);
        assert_eq!(under_way(&s).len(), 1);
        s.set_watched("s-1", None, false).unwrap();
        assert!(under_way(&s).is_empty());
    }

    #[test]
    fn the_next_episode_follows_the_last_one_played_not_the_first_gap() {
        let mut s = store();
        // Joined the show at episode 2: episode 1 is not what comes next.
        played_at(&mut s, "e-2", 1200.0, 100);
        assert_eq!(under_way(&s)[0].0, "e-3");
        assert_eq!(s.play_info("s-1").unwrap().unwrap().id, "e-3");
    }

    #[test]
    fn episodes_follow_each_other_across_seasons_but_not_out_of_the_show() {
        let mut s = Store::open_in_memory().unwrap();
        let mut sc = scan();
        sc.episodes.extend([
            ep("e-1b", "s-1", 1, 1, "2024-01-01"), // another file of episode 1
            ep("e-4", "s-1", 2, 1, "2024-04-01"),
            ep("e-0", "s-1", 0, 1, "2024-04-01"),
        ]);
        s.apply_scan(&sc).unwrap();
        let after = |s: &Store, id: &str| s.episode_after(id).unwrap().map(|(p, label)| (p.id, label));
        let is = |id: &str, label: &str| Some((id.to_string(), label.to_string()));
        assert_eq!(after(&s, "e-1"), is("e-2", "S1 E2"), "not the same episode again");
        assert_eq!(after(&s, "e-3"), is("e-4", "S2 E1"));
        assert_eq!(after(&s, "e-4"), None);
        assert_eq!(after(&s, "e-0"), None, "season 1 does not follow the specials");
        for other in ["e-c1", "m-1", "s-1", "nope"] {
            assert_eq!(after(&s, other), None, "{other}");
        }
        // One left half-way resumes there; one watched before plays again from the start.
        s.save_progress("e-2", 300.0, 1200.0).unwrap();
        assert_eq!(s.episode_after("e-1").unwrap().unwrap().0.resume_position, 300.0);
        s.save_progress("e-2", 1200.0, 1200.0).unwrap();
        assert_eq!(s.episode_after("e-1").unwrap().unwrap().0.resume_position, 0.0);
    }

    #[test]
    fn labels_say_what_is_left() {
        assert_eq!(left_label(0.0, 3900.0), "1 h 5 min left");
        assert_eq!(left_label(0.0, 7200.0), "2 h left");
        assert_eq!(left_label(50.0, 60.0), "1 min left");
        assert_eq!(left_label(50.0, 0.0), "");
        assert_eq!(episode_label(0, 3), "Special 3");
    }

    #[test]
    fn fully_watched_show_replays_from_the_start() {
        let mut s = store();
        for id in ["e-1", "e-2", "e-3"] {
            s.save_progress(id, 1000.0, 1000.0).unwrap();
        }
        assert_eq!(s.play_info("s-1").unwrap().unwrap().id, "e-1");
        let show = s.item("s-1").unwrap().unwrap();
        assert_eq!(show.watched, 3);
        assert_eq!(show.unwatched_date, None);
    }

    #[test]
    fn episodes_of_orders_by_kind() {
        let s = store();
        let show: Vec<_> = s
            .episodes_of("s-1")
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(show, ["e-1", "e-2", "e-3"]);
        let chan: Vec<_> = s
            .episodes_of("c-1")
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(chan, ["e-c2", "e-c1"]);
    }

    #[test]
    fn mark_played_on_a_game() {
        let mut s = Store::open_in_memory().unwrap();
        let mut g = entry("g-1", Kind::Game, "Sonic", Some("1991-06-23"));
        g.system = Some("genesis".into());
        s.apply_scan(&Scan {
            entries: vec![g],
            episodes: vec![],
            warnings: vec![],
        })
        .unwrap();
        s.mark_played("g-1").unwrap();
        let p = s.play_info("g-1").unwrap().unwrap();
        assert_eq!((p.kind, p.system.as_deref()), ("game", Some("genesis")));
        assert_eq!(s.item("g-1").unwrap().unwrap().label2, "Genesis");
    }

    #[test]
    fn set_watched_on_movie_episode_show_and_season() {
        let mut s = store();
        // A movie, watched.
        assert!(!s.is_watched("m-1", None).unwrap());
        assert_eq!(s.set_watched("m-1", None, true).unwrap(), 1);
        assert!(s.is_watched("m-1", None).unwrap());
        assert_eq!(s.item("m-1").unwrap().unwrap().label2, "Movie");
        // Unwatch clears the resume point.
        s.save_progress("m-1", 400.0, 1000.0).unwrap();
        assert_eq!(s.set_watched("m-1", None, false).unwrap(), 1);
        assert!(!s.is_watched("m-1", None).unwrap());
        assert_eq!(s.play_info("m-1").unwrap().unwrap().resume_position, 0.0);
        // A single episode.
        assert_eq!(s.set_watched("e-1", None, true).unwrap(), 1);
        assert!(s.is_watched("e-1", None).unwrap());
        assert_eq!(s.item("s-1").unwrap().unwrap().watched, 1);
        // A whole season (s-1 has all episodes in season 1).
        assert_eq!(s.set_watched("s-1", Some(1), true).unwrap(), 3);
        assert!(s.is_watched("s-1", Some(1)).unwrap());
        assert_eq!(s.item("s-1").unwrap().unwrap().watched, 3);
        assert_eq!(s.item("s-1").unwrap().unwrap().unwatched_date, None);
        // A whole show: watched only when every episode is.
        assert_eq!(s.set_watched("s-1", Some(1), false).unwrap(), 3);
        assert!(!s.is_watched("s-1", None).unwrap());
        assert_eq!(s.set_watched("s-1", None, true).unwrap(), 3);
        assert!(s.is_watched("s-1", None).unwrap());
        assert!(s.item("s-1").unwrap().unwrap().viewed, "a show with every episode watched is viewed");
        assert!(s.item("m-1").unwrap().unwrap().viewed == false);
        assert_eq!(s.item("s-1").unwrap().unwrap().watched, 3);
        // Unwatched all episodes of the show.
        assert_eq!(s.set_watched("s-1", None, false).unwrap(), 3);
        assert!(!s.is_watched("s-1", None).unwrap());
        assert_eq!(s.item("s-1").unwrap().unwrap().watched, 0);
        // An unknown target is NotFound.
        assert!(matches!(s.set_watched("nope", None, true), Err(StoreError::NotFound(_))));
        assert!(matches!(s.is_watched("nope", None), Err(StoreError::NotFound(_))));
    }

    #[test]
    fn import_state_fills_gaps_and_never_overwrites() {
        let mut s = store();
        assert_eq!(s.id_by_path("/media/m-1").unwrap().as_deref(), Some("m-1"));
        assert_eq!(
            s.id_by_path("/media/e-2.mkv").unwrap().as_deref(),
            Some("e-2")
        );
        assert_eq!(
            s.id_by_path("/media/s-1").unwrap(),
            None,
            "shows are not playable paths"
        );
        assert!(
            s.import_state("m-1", 400.0, 1000.0, false, Some(5))
                .unwrap()
        );
        assert_eq!(s.play_info("m-1").unwrap().unwrap().resume_position, 400.0);
        assert!(!s.import_state("m-1", 10.0, 1000.0, true, None).unwrap());
        assert_eq!(s.play_info("m-1").unwrap().unwrap().resume_position, 400.0);
        assert!(s.import_state("e-1", 0.0, 0.0, true, None).unwrap());
        assert_eq!(s.item("s-1").unwrap().unwrap().watched, 1);
    }

    #[test]
    fn persists_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        {
            let mut s = Store::open(&path).unwrap();
            s.apply_scan(&scan()).unwrap();
            s.save_progress("m-1", 200.0, 1000.0).unwrap();
        }
        let s = Store::open(&path).unwrap();
        assert_eq!(s.count().unwrap(), 3);
        assert_eq!(s.play_info("m-1").unwrap().unwrap().resume_position, 200.0);
    }
}
