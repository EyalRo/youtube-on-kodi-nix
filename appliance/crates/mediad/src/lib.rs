//! HTTP API over the store. Nothing here draws or plays; the UI and the player
//! are separate processes that talk to this one.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use scanner::ReleaseDb;
use artsync::details::{self, Net};
use serde::Deserialize;
use serde_json::{Value, json};
use store::{Store, StoreError};

pub mod sysstats;

#[derive(Clone)]
pub struct AppState {
    store: Arc<Mutex<Store>>,
    media_root: Arc<PathBuf>,
    release_db: Arc<ReleaseDb>,
    /// Where artsync stores fetched posters (`<item id>.jpg|png|webp`).
    art_cache: Option<Arc<PathBuf>>,
    tmdb_key: Option<Arc<String>>,
    /// Where this server listens, for the episode thumbnail job it starts.
    bind: Arc<String>,
}

impl AppState {
    pub fn new(store: Store, media_root: PathBuf, release_db: ReleaseDb) -> Self {
        Self {
            store: Arc::new(Mutex::new(store)),
            media_root: Arc::new(media_root),
            release_db: Arc::new(release_db),
            art_cache: None,
            tmdb_key: None,
            bind: Arc::new(String::new()),
        }
    }

    pub fn with_tmdb_key(mut self, key: Option<String>) -> Self {
        self.tmdb_key = key.map(Arc::new);
        self
    }

    pub fn with_bind(mut self, bind: &str) -> Self {
        self.bind = Arc::new(bind.to_string());
        self
    }

    pub fn with_art_cache(mut self, dir: PathBuf) -> Self {
        self.art_cache = Some(Arc::new(dir));
        self
    }

    /// Scan the media root and replace the catalog. Blocking: call from `spawn_blocking`.
    pub fn rescan(&self) -> Result<store::ScanStats, StoreError> {
        // artsync keeps libretro's release-year files in the art cache; read them afresh so a
        // download takes effect on the next scan, with the configured directory winning.
        let mut dates = ReleaseDb::empty();
        if let Some(dir) = &self.art_cache {
            dates.extend(&ReleaseDb::load_dir(&dir.join("releasedb")));
        }
        dates.extend(&self.release_db);
        let mut scan = scanner::scan_all(&self.media_root, &dates);
        if let Some(dir) = &self.art_cache {
            use_art_cache(&mut scan, dir);
        }
        for w in &scan.warnings {
            tracing::warn!(warning = %w, "scan warning");
        }
        let counts = library_counts(&scan);
        let stats = self
            .store
            .lock()
            .expect("store lock poisoned")
            .apply_scan(&scan)?;
        tracing::info!(
            added = stats.added,
            removed = stats.removed,
            entries = stats.entries,
            episodes = stats.episodes,
            "rescan complete"
        );
        tracing::info!(
            movies = counts.movies,
            movies_with_art = counts.movies_with_art,
            shows = counts.shows,
            shows_with_art = counts.shows_with_art,
            show_episodes = counts.show_episodes,
            youtube_channels = counts.channels,
            youtube_channels_with_art = counts.channels_with_art,
            youtube_videos = counts.youtube_videos,
            games = counts.games,
            games_with_art = counts.games_with_art,
            "library detected"
        );
        Ok(stats)
    }
}

/// Entries with no artwork next to their media get the cached poster, if artsync fetched one. The
/// poster of a match the viewer chose goes before both.
fn use_art_cache(scan: &mut scanner::Scan, dir: &std::path::Path) {
    for e in &mut scan.entries {
        if let Some(p) = details::match_poster(dir, &e.id) {
            e.art = Some(p);
        }
    }
    for e in scan.entries.iter_mut().filter(|e| e.art.is_none()) {
        e.art = ["jpg", "png", "webp"]
            .iter()
            .map(|x| dir.join(format!("{}.{x}", e.id)))
            .find(|p| p.is_file());
    }
    for e in scan.episodes.iter_mut().filter(|e| e.art.is_none()) {
        e.art = ["jpg", "png", "webp"]
            .iter()
            .map(|x| dir.join(format!("{}.{x}", e.id)))
            .find(|p| p.is_file());
    }
}

/// What a scan found, per kind, and how much of it has artwork: logged after every rescan so a
/// library that "scanned fine" but shows nothing (or only placeholders) is visible at a glance.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LibraryCounts {
    pub movies: usize,
    pub movies_with_art: usize,
    pub shows: usize,
    pub shows_with_art: usize,
    pub show_episodes: usize,
    pub channels: usize,
    pub channels_with_art: usize,
    pub youtube_videos: usize,
    pub games: usize,
    pub games_with_art: usize,
}

pub fn library_counts(scan: &scanner::Scan) -> LibraryCounts {
    use catalog::Kind;
    let mut c = LibraryCounts::default();
    let mut channel_ids = std::collections::HashSet::new();
    for e in &scan.entries {
        let art = usize::from(e.art.is_some());
        match e.kind {
            Kind::Movie => { c.movies += 1; c.movies_with_art += art; }
            Kind::Show => { c.shows += 1; c.shows_with_art += art; }
            Kind::Channel => { c.channels += 1; c.channels_with_art += art; channel_ids.insert(e.id.as_str()); }
            Kind::Game => { c.games += 1; c.games_with_art += art; }
            Kind::Group => {}
        }
    }
    for ep in &scan.episodes {
        if channel_ids.contains(ep.item_id.as_str()) {
            c.youtube_videos += 1;
        } else {
            c.show_episodes += 1;
        }
    }
    c
}

struct ApiError(StatusCode, String);

impl From<StoreError> for ApiError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::NotFound(_) => ApiError(StatusCode::NOT_FOUND, e.to_string()),
            StoreError::EmptyScan { .. } => ApiError(StatusCode::CONFLICT, e.to_string()),
            StoreError::Db(_) => {
                tracing::error!(error = %e, "database error");
                ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

type ApiResult<T> = Result<T, ApiError>;

fn not_found(what: &str) -> ApiError {
    ApiError(StatusCode::NOT_FOUND, format!("no such {what}"))
}

/// One log line per request: 5xx is an error, 4xx a warning (a missing item or art is often
/// expected, but a play that 404s is not), everything else debug.
async fn log_requests(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let (method, path) = (req.method().clone(), req.uri().path().to_string());
    let started = std::time::Instant::now();
    let resp = next.run(req).await;
    let status = resp.status();
    let ms = started.elapsed().as_millis() as u64;
    if status.is_server_error() {
        tracing::error!(%method, %path, status = status.as_u16(), ms, "request failed");
    } else if status.is_client_error() {
        tracing::warn!(%method, %path, status = status.as_u16(), ms, "request rejected");
    } else {
        applog::debug!(%method, %path, status = status.as_u16(), ms, "request");
    }
    resp
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/rows", get(rows))
        .route("/rows/{id}", get(row))
        .route("/items/{id}", get(item))
        .route("/items/{id}/play", get(play))
        .route("/items/{id}/next", get(next))
        .route("/items/{id}/progress", post(progress))
        .route("/items/{id}/played", post(played))
        .route("/items/{id}/watched", get(watched_status).post(watched))
        .route("/items/{id}/art", get(art))
        .route("/items/{id}/details", get(item_details).post(find_details))
        .route("/items/{id}/matches", get(matches))
        .route("/items/{id}/match", post(choose_match))
        .route("/episodes/{id}/art", get(episode_art))
        .route("/rescan", post(rescan))
        .layer(axum::middleware::from_fn(log_requests))
        .with_state(state)
}

async fn health(State(s): State<AppState>) -> ApiResult<Json<Value>> {
    let entries = s.store.lock().expect("store lock poisoned").count()?;
    Ok(Json(json!({ "status": "ok", "entries": entries })))
}

async fn rows(State(s): State<AppState>) -> ApiResult<Json<Value>> {
    let items = s.store.lock().expect("store lock poisoned").items()?;
    Ok(Json(json!({ "rows": catalog::list_rows(&items) })))
}

/// `?seed=N` fixes the order of the shuffled rows (Everything, Movies) so a client can keep one
/// order while it runs; without it every request is a new shuffle.
#[derive(Deserialize)]
struct RowQuery {
    seed: Option<u64>,
}

fn fresh_seed() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
}

async fn row(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<RowQuery>,
) -> ApiResult<Json<Value>> {
    let items = s.store.lock().expect("store lock poisoned").items()?;
    let items = catalog::build_row(&id, &items, q.seed.unwrap_or_else(fresh_seed)).ok_or_else(|| not_found("row"))?;
    Ok(Json(json!({ "id": id, "items": items })))
}

async fn item(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let store = s.store.lock().expect("store lock poisoned");
    let item = store.item(&id)?.ok_or_else(|| not_found("item"))?;
    let episodes: Vec<Value> = store
        .episodes_of(&id)?
        .into_iter()
        .map(|e| {
            json!({
                "id": e.id, "season": e.season, "episode": e.episode, "title": e.title,
                "aired": e.aired, "watched": e.watched, "position": e.position, "duration": e.duration, "has_art": e.art.is_some(),
            })
        })
        .collect();
    Ok(Json(json!({ "item": item, "episodes": episodes })))
}

async fn play(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let p = s
        .store
        .lock()
        .expect("store lock poisoned")
        .play_info(&id)?
        .ok_or_else(|| not_found("item"))?;
    tracing::info!(id = %p.id, asked_for = %id, kind = p.kind, resume = p.resume_position, "play requested");
    applog::debug!(path = %p.path.display(), title = %p.title, "play resolved");
    Ok(Json(play_json(&p)))
}

fn play_json(p: &store::PlayInfo) -> Value {
    json!({
        "id": p.id, "kind": p.kind, "title": p.title, "path": p.path,
        "resume_position": p.resume_position, "system": p.system,
    })
}

/// What plays after an episode, for the player: `next` as `/items/{id}/play` gives it, and its
/// `label` ("S1 E3"). `next` is null after the last episode and for anything but a show's episode.
async fn next(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let next = s.store.lock().expect("store lock poisoned").episode_after(&id)?;
    Ok(Json(match next {
        Some((p, label)) => json!({ "next": play_json(&p), "label": label }),
        None => json!({ "next": null }),
    }))
}

#[derive(Deserialize)]
struct Progress {
    position: f64,
    duration: f64,
}

async fn progress(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Json(p): Json<Progress>,
) -> ApiResult<StatusCode> {
    s.store
        .lock()
        .expect("store lock poisoned")
        .save_progress(&id, p.position, p.duration)?;
    applog::debug!(id = %id, position = p.position, duration = p.duration, "progress saved");
    Ok(StatusCode::NO_CONTENT)
}

async fn played(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<StatusCode> {
    s.store
        .lock()
        .expect("store lock poisoned")
        .mark_played(&id)?;
    tracing::info!(id = %id, "marked played");
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct WatchedParams {
    /// Set watched (default) or unwatched.
    #[serde(default = "default_true")]
    watched: bool,
    /// If set, apply to one season of a show/channel (`id`), not the whole thing.
    season: Option<i32>,
}

fn default_true() -> bool {
    true
}

/// Set a movie, episode, whole show/channel, or one season of it watched or
/// unwatched. `watched=true` marks it watched; `watched=false` unwatches it.
async fn watched(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Query(p): Query<WatchedParams>,
) -> ApiResult<StatusCode> {
    let n = s
        .store
        .lock()
        .expect("store lock poisoned")
        .set_watched(&id, p.season, p.watched)?;
    tracing::info!(id = %id, season = ?p.season, watched = p.watched, n, "watched state set");
    Ok(StatusCode::NO_CONTENT)
}

/// The current watched state of a target, so the UI can label the menu entry
/// "Mark watched" vs "Mark unwatched".
async fn watched_status(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Query(p): Query<WatchedParams>,
) -> ApiResult<Json<Value>> {
    let w = s
        .store
        .lock()
        .expect("store lock poisoned")
        .is_watched(&id, p.season)?;
    Ok(Json(json!({ "id": id, "season": p.season, "watched": w })))
}

/// A movie or show with the folder its details are kept in; other kinds have none.
fn with_details(s: &AppState, id: &str) -> ApiResult<(catalog::Item, Arc<PathBuf>)> {
    let item = s.store.lock().expect("store lock poisoned").item(id)?.ok_or_else(|| not_found("item"))?;
    if !details::wanted(item.kind.as_str()) {
        return Err(not_found("details for this kind of item"));
    }
    Ok((item, s.art_cache.clone().ok_or_else(|| not_found("details: there is no cache folder"))?))
}

/// Run a job that asks other sites, off the server's threads. Their trouble is a 502.
async fn ask<T: Send + 'static>(job: impl FnOnce() -> Result<T, String> + Send + 'static) -> ApiResult<T> {
    match tokio::task::spawn_blocking(job).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(ApiError(StatusCode::BAD_GATEWAY, e)),
        Err(e) => Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    }
}

/// For someone waiting at the TV: one try, no pacing.
fn at_once(key: &Option<Arc<String>>) -> Net<'_> {
    Net { tmdb_key: key.as_deref().map(String::as_str), patient: false }
}

/// What a movie or show is about, as far as it is known here: `details` is null until it was looked
/// up. Asks nobody, so it answers at once.
async fn item_details(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let (item, cache) = with_details(&s, &id)?;
    Ok(Json(json!({ "details": details::load(&cache, &id), "item": item })))
}

/// Look the details up now if they are not known yet (artsync does so in the background, some hours
/// apart). A title that was not found lately is not asked for again.
async fn find_details(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let (item, cache) = with_details(&s, &id)?;
    let mut found = details::load(&cache, &id);
    if found.is_none() && !details::recently_missed(&cache, &id) {
        let (wanted, key) = (artsync::Item::from_json(&json!(item)), s.tmdb_key.clone());
        found = ask(move || details::find(at_once(&key), &cache, &wanted)).await?;
        tracing::info!(id = %id, found = found.is_some(), "details looked up on request");
    }
    Ok(Json(json!({ "details": found, "item": item })))
}

#[derive(Deserialize)]
struct MatchQuery {
    q: Option<String>,
}

/// Titles an item could be, for "Fix match": by its own title, or by `q`.
async fn matches(State(s): State<AppState>, Path(id): Path<String>, Query(q): Query<MatchQuery>) -> ApiResult<Json<Value>> {
    let (item, _) = with_details(&s, &id)?;
    let known = artsync::Item::from_json(&json!(item));
    let (title, year) = details::clean_title(&known.title);
    let typed = q.q.map(|q| q.trim().to_string()).filter(|q| !q.is_empty());
    // Words the viewer typed stand on their own; the year goes with the title it came with.
    let year = if typed.is_some() { None } else { known.year.and_then(|y| y.parse().ok()).or(year) };
    let query = typed.unwrap_or(title);
    let (key, asked) = (s.tmdb_key.clone(), query.clone());
    let found = ask(move || details::search(at_once(&key), item.kind.as_str(), &asked, year)).await?;
    tracing::info!(id = %id, found = found.len(), "matches searched");
    Ok(Json(json!({ "query": query, "matches": found })))
}

#[derive(Deserialize)]
struct Choice {
    source: String,
    source_id: String,
}

/// "Fix match": the item is this entry of this source. Its details and poster replace the ones that
/// were found by title, and stay.
async fn choose_match(State(s): State<AppState>, Path(id): Path<String>, Json(c): Json<Choice>) -> ApiResult<Json<Value>> {
    let (item, cache) = with_details(&s, &id)?;
    let (key, dir, kind, item_id) = (s.tmdb_key.clone(), cache.clone(), item.kind, id.clone());
    let d = ask(move || details::pin(at_once(&key), &dir, kind.as_str(), &item_id, &c.source, &c.source_id)).await?;
    tracing::info!(id = %id, title = %item.title, source = %d.source, source_id = %d.source_id, matched = %d.title, "match chosen");
    let mut store = s.store.lock().expect("store lock poisoned");
    // The old cached poster went with the old match; one next to the media stays if there is no other.
    let own = item.art.as_deref().map(std::path::Path::new).filter(|p| !p.starts_with(cache.as_path()));
    store.set_art(&id, details::match_poster(&cache, &id).as_deref().or(own))?;
    if item.kind == catalog::Kind::Show {
        let episodes: Vec<String> = store.episodes_of(&id)?.into_iter().map(|e| e.id).collect();
        for lost in artsync::forget_episodes(&cache, &id, &episodes) {
            store.clear_episode_art(&lost)?;
        }
        refetch_thumbnails(&s, artsync::Item::from_json(&json!(item)), &cache);
    }
    let item = store.item(&id)?;
    Ok(Json(json!({ "details": d, "item": item })))
}

/// Fetch the episode thumbnails of a show again, in the background: they are those of its new match.
fn refetch_thumbnails(s: &AppState, show: artsync::Item, cache: &std::path::Path) {
    let cfg = artsync::Config { mediad: s.bind.to_string(), cache: cache.to_path_buf(), tmdb_key: None, max_lookups: 0 };
    let s = s.clone();
    std::thread::spawn(move || {
        if artsync::run_episodes(&cfg, &[show]) > 0
            && let Err(e) = s.rescan()
        {
            tracing::warn!(error = %e, "cannot pick up the new thumbnails; the next scan will");
        }
    });
}

async fn art(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    let item = s
        .store
        .lock()
        .expect("store lock poisoned")
        .item(&id)?
        .ok_or_else(|| not_found("item"))?;
    serve_image(PathBuf::from(item.art.ok_or_else(|| not_found("artwork"))?)).await
}

async fn episode_art(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    let art = s.store.lock().expect("store lock poisoned").episode_art(&id)?;
    serve_image(PathBuf::from(art.ok_or_else(|| not_found("artwork"))?)).await
}

async fn serve_image(path: PathBuf) -> ApiResult<Response> {
    let bytes = tokio::fs::read(&path).await.map_err(|e| {
        tracing::warn!(path = %path.display(), error = %e, "artwork unreadable");
        not_found("artwork")
    })?;
    // By content, not file name: yt-dlp avatars are PNGs saved as poster.jpg.
    let mime = if bytes.starts_with(b"\x89PNG") {
        "image/png"
    } else if bytes.starts_with(b"RIFF") {
        "image/webp"
    } else {
        "image/jpeg"
    };
    Ok(([(header::CONTENT_TYPE, mime)], bytes).into_response())
}

async fn rescan(State(s): State<AppState>) -> ApiResult<Json<Value>> {
    let stats = tokio::task::spawn_blocking(move || s.rescan())
        .await
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))??;
    Ok(Json(json!({
        "added": stats.added, "removed": stats.removed, "entries": stats.entries, "episodes": stats.episodes,
    })))
}
