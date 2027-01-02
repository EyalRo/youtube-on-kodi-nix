//! Spike: poster rows from mediad, drawn by Slint straight to DRM/KMS, driven by the remote.
//!
//! Choosing an item hands the display to `play`. Two ways, selected by `UI_HANDOFF`:
//! `exit` (default) saves the focus, writes the item id to `$UI_STATE/launch` and exits 10 so a
//! supervisor (`session.sh`) runs `play` and restarts the UI; `inproc` hides the window and runs
//! `play` from this process, to find out if Slint lets go of DRM master on `hide()`.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::Value;
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};

// Bluetooth controller setup (logic is unit-tested without D-Bus).
mod bt;
mod bluez;
mod gamepad;
// Generated posters for the game group tiles.
mod groups;
// When the screen dims.
mod idle;
// The words of the details view.
mod info;
// Whether the library (mediad, and so the NAS) can be used yet.
mod library;
// Posters decoded off the UI thread.
mod pictures;
// The tick when the focus moves.
mod sound;
// How long the screens take to appear, for the logs.
mod timing;

slint::include_modules!();

/// Debug logging that exists only in debug b            (sink.button)(slot);lds (`RUSTFLAGS="--cfg appliance_debug"`).
const DEBUG_BUILD: bool = applog::DEBUG_BUILD;

const MAX_TILES: usize = 40;
/// Exit status that asks the supervisor to run `play` (id in `$UI_STATE/launch`).
const EXIT_LAUNCH: i32 = 10;

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

/// The numeric parts of a dotted version ("0.2.10" -> [0, 2, 10]); a leading "v" is ignored.
fn version_parts(v: &str) -> Vec<u64> {
    v.trim().trim_start_matches('v').split('.').map_while(|p| p.parse().ok()).collect()
}

/// The version the update checker left in `path`, if it is newer than `installed`; "" otherwise
/// (no file, unreadable, or not an upgrade).
fn available_upgrade(path: &str, installed: &str) -> String {
    let Ok(text) = std::fs::read_to_string(path) else { return String::new() };
    let offered = text.trim();
    if !offered.is_empty() && version_parts(offered) > version_parts(installed) {
        offered.trim_start_matches('v').to_string()
    } else {
        String::new()
    }
}

/// Read the update checker's and the installer's files into the UI: the newer version on offer,
/// the version installed but waiting for a restart, and how the install is going.
fn refresh_update_state(ui: &App, available_file: &str) {
    let installed = env!("CARGO_PKG_VERSION");
    ui.set_available(available_upgrade(available_file, installed).into());
    let dir = Path::new(available_file).parent().unwrap_or(Path::new("."));
    // `pending` holds the version the last install built; it counts only until that version runs.
    ui.set_pending(available_upgrade(&dir.join("pending").to_string_lossy(), installed).into());
    let state = std::fs::read_to_string(dir.join("upgrade-status")).unwrap_or_default();
    ui.set_upgrade_state(install_state(&state, &ui.get_available()).into());
}

/// What the settings page says about the last install ("running", "failed" or ""), from the text of
/// `upgrade-status`: a word, then the version it was for. A failure matters only while that version
/// is still on offer; once it runs (installed another way) or a newer one is out, it is old news.
fn install_state(status: &str, available: &str) -> &'static str {
    let mut words = status.split_whitespace();
    match (words.next(), words.next()) {
        (Some("running"), _) => "running",
        (Some("failed"), version) if !available.is_empty() && version.is_none_or(|v| v.trim_start_matches('v') == available) => "failed",
        _ => "",
    }
}

/// A bare HTTP/1.0 request (mediad is on localhost and closes the connection after its reply), with a
/// JSON body unless `body` is null. Returns the status, content type and body.
fn request(addr: &str, method: &str, path: &str, body: &Value, wait: Duration) -> Result<(u16, String, Vec<u8>), String> {
    let mut s = TcpStream::connect(addr).map_err(|e| format!("cannot reach mediad at {addr}: {e}"))?;
    s.set_read_timeout(Some(wait)).ok();
    let payload = if body.is_null() { String::new() } else { body.to_string() };
    let about = if method == "GET" { String::new() } else { format!("Content-Type: application/json\r\nContent-Length: {}\r\n", payload.len()) };
    write!(s, "{method} {path} HTTP/1.0\r\nHost: {addr}\r\n{about}\r\n{payload}").map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).map_err(|e| e.to_string())?;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("malformed reply")?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or("malformed status line")?;
    let ctype = head
        .lines()
        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-type:").map(|v| v.trim().to_string()))
        .unwrap_or_default();
    Ok((status, ctype, raw[split + 4..].to_vec()))
}

/// What mediad has at hand: it answers at once.
const AT_HAND: Duration = Duration::from_secs(10);
/// What mediad has to ask other sites for: a few requests, each of which may take a while.
const ASKS_OUT: Duration = Duration::from_secs(100);

fn get(addr: &str, path: &str) -> Result<(u16, String, Vec<u8>), String> {
    request(addr, "GET", path, &Value::Null, AT_HAND)
}

/// A request that mediad passes on to other sites; not for the UI thread.
fn ask_out(addr: &str, method: &str, path: &str, body: &Value) -> Result<Value, String> {
    let (status, _, body) = request(addr, method, path, body, ASKS_OUT)?;
    if status != 200 {
        return Err(format!("{path}: HTTP {status}"));
    }
    serde_json::from_slice(&body).map_err(|e| format!("{path}: {e}"))
}

fn get_json(addr: &str, path: &str) -> Result<Value, String> {
    let (status, _, body) = get(addr, path)?;
    if status != 200 {
        return Err(format!("{path}: HTTP {status}"));
    }
    serde_json::from_slice(&body).map_err(|e| format!("{path}: {e}"))
}

/// Fetch an image from mediad (`path`) into the cache under `key`; returns its file.
fn fetch_image(addr: &str, path: &str, key: &str, cache: &Path) -> Option<PathBuf> {
    let (status, ctype, body) = match get(addr, path) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(%path, error = %e, "cannot fetch an image");
            return None;
        }
    };
    if status != 200 {
        tracing::warn!(%path, status, "image not available");
        return None;
    }
    // The bytes decide, not the header or the name: a channel avatar is a PNG called poster.jpg.
    let ext = if body.starts_with(b"\x89PNG") {
        "png"
    } else if body.starts_with(b"RIFF") {
        "webp"
    } else if ctype == "image/png" {
        "png"
    } else {
        "jpg"
    };
    let file = cache.join(format!("{key}.{ext}"));
    // Written aside first: a picture cut short by a power-off must not pass for a cached one.
    let part = file.with_extension("part");
    if let Err(e) = std::fs::write(&part, body).and_then(|()| std::fs::rename(&part, &file)) {
        tracing::warn!(file = %file.display(), error = %e, "cannot cache an image");
        return None;
    }
    Some(file)
}

/// One season tab and its episodes, as mediad lists them.
struct Season {
    label: String,
    episodes: Vec<Value>,
}

/// A show or channel page's data.
struct Detail {
    id: String,
    /// A TV show, not a channel.
    show: bool,
    title: String,
    seasons: Vec<Season>,
}

/// Group `/items/{id}` episodes into seasons in the order mediad gives them: a show ascending,
/// a channel newest first (its "seasons" are upload years).
fn load_detail(addr: &str, id: &str) -> Result<Detail, String> {
    #[cfg(appliance_debug)]
    let started = std::time::Instant::now();
    let v = get_json(addr, &format!("/items/{id}"))?;
    applog::debug!(%id, ms = started.elapsed().as_millis() as u64, "loaded a page");
    let channel = v["item"]["kind"].as_str() == Some("channel");
    let mut seasons: Vec<(i64, Vec<Value>)> = Vec::new();
    for ep in v["episodes"].as_array().ok_or("no episodes")? {
        let s = ep["season"].as_i64().unwrap_or(0);
        match seasons.iter_mut().find(|(n, _)| *n == s) {
            Some((_, list)) => list.push(ep.clone()),
            None => seasons.push((s, vec![ep.clone()])),
        }
    }
    Ok(Detail {
        id: id.to_string(),
        show: v["item"]["kind"].as_str() == Some("show"),
        title: v["item"]["title"].as_str().unwrap_or_default().to_string(),
        seasons: seasons
            .into_iter()
            .map(|(n, episodes)| Season {
                label: match (channel, n) {
                    (true, 0) => "Undated".into(),
                    (true, y) => y.to_string(),
                    (false, 0) => "Specials".into(),
                    (false, n) => format!("Season {n}"),
                },
                episodes,
            })
            .collect(),
    })
}

/// The tiles of one season, still without thumbnails, and the ids of those that have one, nearest to
/// episode `ep` first.
fn season_tiles(season: &Season, channel_view: bool, ep: usize) -> (Vec<EpisodeData>, Vec<String>) {
    let mut with_art = Vec::new();
    let tiles = season
        .episodes
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let id = e["id"].as_str().unwrap_or_default();
            if e["has_art"].as_bool().unwrap_or(false) {
                with_art.push((i, id.to_string()));
            }
            let aired = e["aired"].as_str().unwrap_or_default();
            let number = e["episode"].as_i64().unwrap_or(0);
            let subtitle = if channel_view || number == 0 || number >= 100 {
                aired.to_string()
            } else if aired.is_empty() {
                format!("E{number}")
            } else {
                format!("E{number} · {aired}")
            };
            let (pos, dur) = (e["position"].as_f64().unwrap_or(0.0), e["duration"].as_f64().unwrap_or(0.0));
            EpisodeData {
                id: id.into(),
                title: e["title"].as_str().unwrap_or_default().into(),
                subtitle: subtitle.into(),
                has_art: false,
                art: Default::default(),
                watched: e["watched"].as_bool().unwrap_or(false),
                progress: if dur > 0.0 { (pos / dur).clamp(0.0, 1.0) as f32 } else { 0.0 },
            }
        })
        .collect();
    with_art.sort_by_key(|(i, _)| i.abs_diff(ep));
    (tiles, with_art.into_iter().map(|(_, id)| id).collect())
}

/// Show one season of the page with the focus at episode `ep`. `wait` is what the viewer is waiting
/// for, since `since`, and `data` the part of it already spent on mediad's listing. The thumbnails
/// follow in the background, the ones nearest the focus first: a channel can have hundreds.
fn set_season(ui: &App, addr: &str, detail: &Detail, idx: usize, ep: usize, cache: &Path, wait: timing::Wait, since: Instant, data: Duration) {
    let Some(season) = detail.seasons.get(idx) else { return };
    // A channel's tabs are years (numeric labels); a show's say "Season".
    let channel_view = !season.label.starts_with("Season") && season.label != "Specials";
    let load = timing::Load { why: detail.id.clone(), source: "mediad", rows: 1, cards: season.episodes.len(), data, ..Default::default() };
    let (tiles, with_art) = season_tiles(season, channel_view, ep);
    ui.set_episodes(ModelRc::new(VecModel::from(tiles)));
    shown_next_frame(ui, wait, since, load.clone());
    let _ = std::fs::create_dir_all(cache);
    let (ready_ui, end_ui) = (ui.as_weak(), ui.as_weak());
    let (addr, into, begun) = (addr.to_string(), cache.to_path_buf(), Instant::now());
    let load = timing::Load { cards: with_art.len(), ..load };
    pictures::decode_later(
        pictures::For::Page,
        cache.to_path_buf(),
        with_art,
        move |id| fetch_image(&addr, &format!("/episodes/{id}/art"), id, &into),
        move |id, pixels| {
            let _ = ready_ui.upgrade_in_event_loop(move |ui| show_thumbnail(&ui, &id, pixels));
        },
        move |t| {
            let load = timing::Load { art: begun.elapsed(), art_from_disk: t.from_disk, art_fetched: t.fetched, art_missing: t.missing, ..load };
            let _ = end_ui.upgrade_in_event_loop(move |ui| shown_next_frame(&ui, timing::Wait::Pictures, since, load));
        },
    );
}

/// Give a thumbnail that has just been decoded to its episode, if that is still on the page. It goes
/// away with the page: kept like the posters, every page ever opened would stay in memory.
fn show_thumbnail(ui: &App, id: &str, pixels: pictures::Pixels) {
    let episodes = ui.get_episodes();
    let found = episodes.iter().enumerate().find(|(_, e)| e.id == id);
    if let Some((i, mut e)) = found {
        e.art = pixels.into_image();
        e.has_art = true;
        episodes.set_row_data(i, e);
    }
}

/// Open the page for a show or channel at the given season and episode.
fn open_detail(ui: &App, addr: &str, id: &str, season: usize, ep: usize, cache: &Path) -> Option<Detail> {
    let since = Instant::now();
    let detail = match load_detail(addr, id) {
        Ok(d) if !d.seasons.is_empty() => d,
        Ok(_) => {
            tracing::warn!(%id, "the page has no seasons; staying on the home screen");
            return None;
        }
        Err(e) => {
            tracing::error!(%id, error = %e, "cannot open the page");
            return None;
        }
    };
    let data = since.elapsed();
    let season = season.min(detail.seasons.len() - 1);
    ui.set_detail_title(detail.title.as_str().into());
    ui.set_detail_id(id.into());
    ui.set_seasons(ModelRc::new(VecModel::from(
        detail.seasons.iter().map(|s| SharedString::from(s.label.as_str())).collect::<Vec<_>>(),
    )));
    ui.set_sel_season(season as i32);
    set_season(ui, addr, &detail, season, ep, cache, timing::Wait::Page, since, data);
    let eps = ui.get_episodes().row_count();
    applog::debug!(%id, season, ep, episodes = eps, "page contents set");
    ui.set_sel_ep(ep.min(eps.saturating_sub(1)) as i32);
    ui.set_detail_focus(1.min(eps as i32));
    ui.set_detail(true);
    tracing::info!(%id, seasons = detail.seasons.len(), "page opened");
    Some(detail)
}

/// Where `launch` reloads the rows from once a playback ends (set at start-up).
static RELOAD: std::sync::OnceLock<(String, PathBuf)> = std::sync::OnceLock::new();

/// Hand the display to `play` for `id`: exit for the supervisor (default) or run it in-process.
fn launch(ui: &App, id: &str, inproc: bool, play: &str) {
    tracing::info!(%id, inproc, "handing the display to play");
    let dir = state_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::error!(dir = %dir.display(), error = %e, "cannot create the state directory");
    }
    if inproc {
        // Spike (cage): UI_HANDOFF=child keeps the window mapped; the compositor puts the player
        // in front, so the display is never released.
        let child = env_or("UI_HANDOFF", "exit") == "child";
        if !child {
            let _ = ui.hide();
        }
        PLAYING.store(true, std::sync::atomic::Ordering::SeqCst);
        sound::release();
        let status = Command::new(play).arg(id).status();
        PLAYING.store(false, std::sync::atomic::Ordering::SeqCst);
        sound::resume();
        IDLE.with_borrow_mut(|i| i.back(Instant::now()));
        match &status {
            Ok(s) if s.success() => tracing::info!(?status, "play returned"),
            _ => tracing::error!(?status, %id, "play failed"),
        }
        if !child {
            let _ = ui.show();
        }
        ui.set_loading(false);
        // What was just watched leaves the Everything and Movies rows, and Continue Watching moves on.
        // The player may have gone through several episodes, so the page's marks change too.
        if let Some((mediad, cache)) = RELOAD.get() {
            refresh_page_marks(ui, mediad);
            reload_home(ui, mediad, cache, "playback");
            // The details view it was started from says how far that got.
            if ui.get_info_open() {
                match get_json(mediad, &format!("/items/{}/details", ui.get_info_id())) {
                    Ok(v) => show_info(ui, &v, false),
                    Err(e) => tracing::warn!(error = %e, "cannot refresh the details"),
                }
            }
        }
    } else {
        // Without this file the supervisor will not run `play`, so the press would do nothing.
        if let Err(e) = std::fs::write(dir.join("launch"), id) {
            tracing::error!(file = %dir.join("launch").display(), %id, error = %e, "cannot write the launch request; nothing will play");
        }
        let _ = slint::quit_event_loop();
        LAUNCH.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Show the loader, give it a moment to reach the screen, then hand the display over: the UI exits
/// right after and its last frame stays up until the splash is painted.
fn begin_launch(ui: &App, id: &str, inproc: bool, play: &str) {
    ui.set_loading(true);
    let (weak, id, play) = (ui.as_weak(), id.to_string(), play.to_string());
    slint::Timer::single_shot(Duration::from_millis(250), move || {
        if let Some(ui) = weak.upgrade() {
            launch(&ui, &id, inproc, &play);
        }
    });
}

/// A JSON document from mediad. Live fetches are also saved under `cache`, so the next start can
/// paint from disk (`live = false`) before mediad has answered.
fn rows_json(addr: &str, path: &str, cache: &Path, live: bool) -> Result<Value, String> {
    let key = path.split('?').next().unwrap_or(path);
    let file = cache.join("json").join(format!("{}.json", key.trim_matches('/').replace('/', "_")));
    if !live {
        let text = std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        return serde_json::from_str(&text).map_err(|e| format!("{}: {e}", file.display()));
    }
    let v = get_json(addr, path)?;
    let _ = std::fs::create_dir_all(cache.join("json"));
    if let Err(e) = std::fs::write(&file, v.to_string()) {
        tracing::warn!(file = %file.display(), error = %e, "cannot cache a listing");
    }
    Ok(v)
}

/// Where the shuffled rows (Everything, Movies) get their order: one number per boot, kept in the
/// state directory so the order survives the UI restarting around a playback, and passed to mediad
/// so every fetch of a row agrees. Titles that leave a row (watched) do not move the others.
fn row_seed() -> u64 {
    static SEED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *SEED.get_or_init(|| {
        let file = state_dir().join("seed");
        if let Some(n) = std::fs::read_to_string(&file).ok().and_then(|t| t.trim().parse().ok()) {
            return n;
        }
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64);
        let _ = std::fs::create_dir_all(state_dir());
        let _ = std::fs::write(&file, n.to_string());
        n
    })
}

/// mediad's path for one row, with the shuffle seed.
fn row_path(id: &str) -> String {
    format!("/rows/{id}?seed={}", row_seed())
}

/// Home rows with how they were loaded, for the load time records.
struct Rows {
    rows: Vec<RowData>,
    since: Instant,
    load: timing::Load,
    /// Posters to decode once the rows are up (see `pictures`), and where they come from.
    later: Vec<String>,
    addr: String,
    cache: PathBuf,
}

/// Tell the timing records that new content is set; the next frame that is drawn shows it.
fn shown_next_frame(ui: &App, wait: timing::Wait, since: Instant, load: timing::Load) {
    timing::loaded(wait, since, load);
    ui.set_frame_mark(ui.get_frame_mark() + 1);
}

/// The home rows. `live = false` builds them from the cache alone (no network, no downloads).
/// `why` says what asked for them, for the load time records.
fn load_rows(addr: &str, cache: &Path, live: bool, why: &str) -> Result<Rows, String> {
    let since = Instant::now();
    let mut load = timing::Load { why: why.into(), source: if live { "mediad" } else { "cache" }, ..Default::default() };
    let _ = std::fs::create_dir_all(cache);
    let listing = rows_json(addr, "/rows", cache, live)?;
    load.data += since.elapsed();
    let mut out: Vec<(String, SharedString, Vec<TileData>)> = Vec::new();
    // Posters not decoded yet, and whether their tile is on the screen at first.
    let mut wanted: Vec<(String, bool)> = Vec::new();
    for info in listing["rows"].as_array().ok_or("no rows")? {
        if info["count"].as_u64().unwrap_or(0) == 0 {
            continue;
        }
        let id = info["id"].as_str().unwrap_or_default();
        let asked = Instant::now();
        let row = rows_json(addr, &row_path(id), cache, live)?;
        load.data += asked.elapsed();
        let items = row["items"].as_array().map(|a| a.as_slice()).unwrap_or_default();
        let mut tiles: Vec<TileData> = items
            .iter()
            .take(MAX_TILES)
            .enumerate()
            .map(|(col, it)| {
                let tid = it["id"].as_str().unwrap_or_default();
                let art = if it["kind"] == "group" {
                    Some(group_art(tid))
                } else if it["art"].is_string() {
                    let art = pictures::decoded(tid);
                    if art.is_none() {
                        wanted.push((tid.into(), pictures::at_first(out.len(), col)));
                    }
                    art
                } else {
                    None
                };
                tile_data(it, id, art)
            })
            .collect();
        // A row shows at most MAX_TILES; its last tile opens the whole row as a list.
        if items.len() > MAX_TILES {
            tiles.push(TileData {
                id: id.into(),
                kind: "all".into(),
                title: "Show all".into(),
                subtitle: format!("{} items", items.len()).into(),
                has_art: false,
                art: Default::default(),
                ..Default::default()
            });
        }
        load.cards += tiles.len();
        out.push((id.into(), info["label"].as_str().unwrap_or(id).into(), tiles));
    }
    load.rows = out.len();
    // Each poster once: titles are in several rows. Those on the screen at first go first.
    wanted.sort_by_key(|(_, first)| !first);
    let mut known = std::collections::HashSet::new();
    wanted.retain(|(id, _)| known.insert(id.clone()));
    let first: Vec<String> = wanted.iter().filter(|(_, first)| *first).map(|(id, _)| id.clone()).collect();
    let decoding = Instant::now();
    load.art_from_disk = pictures::decode_now(cache, &first);
    load.art = decoding.elapsed();
    for tile in out.iter_mut().flat_map(|(_, _, tiles)| tiles).filter(|t| !t.has_art) {
        if let Some(art) = pictures::decoded(&tile.id) {
            tile.art = art;
            tile.has_art = true;
        }
    }
    let later = wanted.into_iter().map(|(id, _)| id).filter(|id| pictures::decoded(id).is_none()).collect();
    let rows = out
        .into_iter()
        .map(|(id, label, tiles)| RowData { id: id.into(), label, col: 0, tiles: ModelRc::new(VecModel::from(tiles)) })
        .collect();
    Ok(Rows { rows, since, load, later, addr: addr.into(), cache: cache.into() })
}

/// The poster of a game group tile (`games:nes`, `games:year:1983`).
fn group_art(id: &str) -> Image {
    let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(groups::WIDTH, groups::HEIGHT);
    buf.make_mut_bytes().copy_from_slice(&groups::art(id));
    Image::from_rgba8(buf)
}

/// The home row of titles under way: choosing one plays on instead of opening its page.
const CONTINUE_ROW: &str = "continue";

fn tile_data(it: &Value, row_id: &str, art: Option<Image>) -> TileData {
    let up_next = if row_id == CONTINUE_ROW { &it["up_next"] } else { &Value::Null };
    TileData {
        id: it["id"].as_str().unwrap_or_default().into(),
        kind: it["kind"].as_str().unwrap_or_default().into(),
        title: it["title"].as_str().unwrap_or_default().into(),
        subtitle: it["label2"].as_str().unwrap_or_default().into(),
        has_art: art.is_some(),
        art: art.unwrap_or_default(),
        viewed: it["viewed"].as_bool().unwrap_or(false),
        play_id: up_next["id"].as_str().unwrap_or_default().into(),
        progress: up_next["progress"].as_f64().unwrap_or(0.0) as f32,
    }
}

/// Where the focus goes when the rows change under it: the same row, wherever it is now (Continue
/// Watching comes and goes above the others), and the same title in it, or else the same place.
/// `old` and `new` are the rows as (id, title ids).
fn follow_focus(old: &[(String, Vec<String>)], new: &[(String, Vec<String>)], row: i32, col: i32) -> (i32, i32) {
    let Some((id, titles)) = usize::try_from(row).ok().and_then(|r| old.get(r)) else { return (row, col) };
    let Some(to) = new.iter().position(|(n, _)| n == id) else {
        return (row.min(new.len() as i32 - 1).max(0), 0);
    };
    let title = titles.get(col as usize);
    let same = new[to].1.iter().position(|t| Some(t) == title);
    (to as i32, same.map_or(col.min(new[to].1.len() as i32 - 1).max(0), |c| c as i32))
}

fn row_ids<'a>(rows: impl Iterator<Item = &'a RowData>) -> Vec<(String, Vec<String>)> {
    rows.map(|r| (r.id.to_string(), r.tiles.iter().map(|t| t.id.to_string()).collect())).collect()
}

/// Swap in freshly loaded rows, keeping each row's remembered column (matched by row id) and the
/// focus on the title it is on.
fn set_rows_keep_cols(ui: &App, mut loaded: Rows) {
    let old = ui.get_rows();
    for r in loaded.rows.iter_mut() {
        let prev = (0..old.row_count()).filter_map(|i| old.row_data(i)).find(|o| o.id == r.id);
        if let Some(o) = prev {
            r.col = o.col.min(r.tiles.row_count() as i32 - 1).max(0);
        }
    }
    let shown: Vec<RowData> = old.iter().collect();
    let (row, col) = follow_focus(&row_ids(shown.iter()), &row_ids(loaded.rows.iter()), ui.get_sel_row(), ui.get_sel_col());
    set_rows(ui, loaded);
    ui.set_sel_row(row);
    ui.set_sel_col(col);
}

/// Put loaded rows on the home screen, time them, and start on the posters they still miss.
fn set_rows(ui: &App, loaded: Rows) {
    let Rows { rows, since, load, later, addr, cache } = loaded;
    ui.set_rows(ModelRc::new(VecModel::from(rows)));
    let (rows, live) = (load.rows, load.source == "mediad");
    let (why, source, cards) = (load.why.clone(), load.source, later.len());
    shown_next_frame(ui, timing::Wait::Cards, since, load);
    let (ready_ui, end_ui) = (ui.as_weak(), ui.as_weak());
    let begun = Instant::now();
    let into = cache.clone();
    pictures::decode_later(
        pictures::For::Home,
        cache,
        later,
        // Rows from the cache alone download nothing; the live ones that follow do.
        move |id| live.then(|| fetch_image(&addr, &format!("/items/{id}/art"), id, &into)).flatten(),
        move |id, pixels| {
            let _ = ready_ui.upgrade_in_event_loop(move |ui| show_picture(&ui, &id, pixels));
        },
        move |t| {
            let load = timing::Load {
                why, source, rows, cards,
                art: begun.elapsed(),
                art_from_disk: t.from_disk,
                art_fetched: t.fetched,
                art_missing: t.missing,
                ..Default::default()
            };
            let _ = end_ui.upgrade_in_event_loop(move |ui| shown_next_frame(&ui, timing::Wait::Pictures, since, load));
        },
    );
}

/// Give a poster that has just been decoded to every home tile that waits for it.
fn show_picture(ui: &App, id: &str, pixels: pictures::Pixels) {
    let art = pictures::keep(id, pixels);
    for row in ui.get_rows().iter() {
        for (i, mut tile) in row.tiles.iter().enumerate() {
            if tile.id == id && !tile.has_art {
                tile.art = art.clone();
                tile.has_art = true;
                row.tiles.set_row_data(i, tile);
            }
        }
    }
}

/// The raw row listing, to tell whether the library changed without fetching every row.
fn listing_sig(addr: &str) -> Option<String> {
    let (status, _, body) = get(addr, "/rows").ok()?;
    (status == 200).then(|| String::from_utf8_lossy(&body).into_owned())
}

/// Whether mediad's row listing (see `listing_sig`) has any titles.
fn has_titles(listing: &str) -> bool {
    serde_json::from_str::<Value>(listing)
        .is_ok_and(|v| v["rows"].as_array().is_some_and(|r| r.iter().any(|r| r["count"].as_u64().unwrap_or(0) > 0)))
}

/// Whether titles can be opened and played; if not, says why in the top bar.
fn library_ready(ui: &App) -> bool {
    let ready = ui.get_library_state() == library::State::Ready as i32;
    if !ready {
        tracing::info!("a title was chosen before the library was ready");
        ui.invoke_say("Your library is not ready yet. Try again in a moment.".into());
    }
    ready
}

fn state_dir() -> PathBuf {
    PathBuf::from(env_or("UI_STATE", "/tmp/appliance-ui"))
}

/// The tile the focus is on: on the home screen or in a full list.
fn focused_tile(ui: &App) -> Option<TileData> {
    if ui.get_all_open() {
        return ui.get_all_items().row_data(ui.get_sel_all() as usize);
    }
    ui.get_rows().row_data(usize::try_from(ui.get_sel_row()).ok()?)?.tiles.row_data(ui.get_sel_col() as usize)
}

/// The movie or show whose details the menu can open here: the focused tile, or the open show page.
fn info_target(ui: &App) -> Option<String> {
    if ui.get_detail() && !ui.get_all_open() {
        let page = PAGE.with(std::rc::Rc::clone);
        let show = page.borrow().as_ref().filter(|d| d.show).map(|d| d.id.clone());
        return show;
    }
    focused_tile(ui).filter(|t| matches!(t.kind.as_str(), "movie" | "show")).map(|t| t.id.to_string())
}

/// What the menu button should act on, given the current focus. Returns
/// `(id, season, label)` where `season = Some(n)` means the whole season `n` of
/// a show/channel, and `None` means the single movie/game/episode, or the whole
/// show/channel. `None` overall means nothing is menuable here.
fn menu_target(ui: &App) -> Option<(String, Option<i32>, String)> {
    if ui.get_settings_open() || ui.get_info_open() || ui.get_loading() {
        return None;
    }
    // A show or channel page: an episode (detail-focus 1), a season tab (0), or
    // the top bar (-1). The bar has nothing to mark.
    if ui.get_detail() {
        match ui.get_detail_focus() {
            1 => {
                let ep = ui.get_episodes().row_data(ui.get_sel_ep() as usize)?;
                Some((ep.id.to_string(), None, ep.title.to_string()))
            }
            0 => {
                let season_label = ui
                    .get_seasons()
                    .row_data(ui.get_sel_season() as usize)?
                    .to_string();
                // "Season N" -> N; a channel year or "Specials"/"Undated" -> None.
                let n = season_label
                    .strip_prefix("Season ")
                    .and_then(|s| s.trim().parse::<i32>().ok());
                let id = ui.get_detail_id().to_string();
                Some((id, n, season_label))
            }
            _ => None,
        }
    } else {
        // Home screen: the focused tile. Shows/channels are the whole show;
        // movies/games are themselves.
        let tile = focused_tile(ui)?;
        if matches!(tile.kind.as_str(), "all" | "group") {
            return None;
        }
        // On Continue Watching a mark is for what plays next, not for the whole show.
        if !tile.play_id.is_empty() && tile.play_id != tile.id {
            return Some((tile.play_id.to_string(), None, format!("{} · {}", tile.title, tile.subtitle)));
        }
        Some((tile.id.to_string(), None, tile.title.to_string()))
    }
}

/// A POST with a JSON body; returns Ok on 2xx.
fn post_json(addr: &str, path: &str, body: &serde_json::Value) -> Result<(), String> {
    match request(addr, "POST", path, body, AT_HAND)? {
        (200..300, ..) => Ok(()),
        (status, ..) => Err(format!("{path}: HTTP {status}")),
    }
}

/// Fill the details view from mediad's reply (`item` and `details`). `looking` while more may come.
fn show_info(ui: &App, reply: &Value, looking: bool) {
    let (item, details) = (&reply["item"], &reply["details"]);
    let i = info::info(details);
    let known = !details.is_null();
    ui.set_info_title(item["title"].as_str().unwrap_or_default().into());
    ui.set_info_note(
        if known && i.summary.is_empty() {
            "There is no summary of this title."
        } else if known {
            ""
        } else if looking {
            "Looking for details…"
        } else {
            "No details found. Fix match lets you search for this title yourself."
        }
        .into(),
    );
    ui.set_info_meta(i.meta.into());
    ui.set_info_rating(i.rating.into());
    ui.set_info_summary(i.summary.into());
    ui.set_info_cast(i.cast.into());
    ui.set_info_credit(i.credit.into());
    let mut actions = vec![SharedString::from(info::play_label(item))];
    if item["kind"] == "show" {
        actions.push(EPISODES.into());
    }
    actions.push(FIX_MATCH.into());
    ui.set_info_actions(ModelRc::new(VecModel::from(actions)));
}

const EPISODES: &str = "Episodes";
const FIX_MATCH: &str = "Fix match";

/// Put the poster of the title on its details view, from memory, the disk or mediad.
fn show_info_art(ui: &App, mediad: &str, cache: &Path, id: &str) {
    if let Some(art) = pictures::decoded(id) {
        ui.set_info_art(art);
        ui.set_info_has_art(true);
        return;
    }
    ui.set_info_has_art(false);
    let (weak, addr, cache, id) = (ui.as_weak(), mediad.to_string(), cache.to_path_buf(), id.to_string());
    std::thread::spawn(move || {
        let file = pictures::on_disk(&cache, &id).or_else(|| fetch_image(&addr, &format!("/items/{id}/art"), &id, &cache));
        let Some(pixels) = file.and_then(|f| pictures::decode(&f).ok()) else { return };
        let _ = weak.upgrade_in_event_loop(move |ui| {
            show_picture(&ui, &id, pixels);
            if ui.get_info_id() == id && let Some(art) = pictures::decoded(&id) {
                ui.set_info_art(art);
                ui.set_info_has_art(true);
            }
        });
    });
}

/// Open the details view of a movie or show. What mediad does not know yet it looks up meanwhile.
fn open_info(ui: &App, mediad: &str, cache: &Path, id: &str) {
    let path = format!("/items/{id}/details");
    let reply = match get_json(mediad, &path) {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(%id, error = %e, "cannot open the details");
            ui.invoke_say("The details could not be opened".into());
            return;
        }
    };
    let known = !reply["details"].is_null();
    ui.set_info_id(id.into());
    show_info(ui, &reply, !known);
    show_info_art(ui, mediad, cache, id);
    ui.set_info_sel(0);
    ui.set_match_open(false);
    ui.set_kb_open(false);
    ui.set_info_open(true);
    tracing::info!(%id, known, "details opened");
    if known {
        return;
    }
    let (weak, addr, id) = (ui.as_weak(), mediad.to_string(), id.to_string());
    std::thread::spawn(move || {
        let found = ask_out(&addr, "POST", &path, &serde_json::json!({}));
        let _ = weak.upgrade_in_event_loop(move |ui| {
            // Another title may be open by now, or a match chosen.
            if ui.get_info_id() != id || ui.get_info_note().is_empty() {
                return;
            }
            match found {
                Ok(v) => {
                    tracing::info!(%id, found = !v["details"].is_null(), "details looked up");
                    show_info(&ui, &v, false);
                }
                Err(e) => {
                    tracing::warn!(%id, error = %e, "cannot look the details up");
                    ui.set_info_note("The details could not be looked up. Is the internet connection working?".into());
                }
            }
        });
    });
}

/// Counts searches of "Fix match", so that only the newest one's result is shown.
static SEARCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Search for titles the open item could be: by its own title, or by the words the viewer typed.
fn search_matches(ui: &App, mediad: &str, found: &std::sync::Arc<std::sync::Mutex<Vec<Value>>>, words: Option<&str>) {
    use std::sync::atomic::Ordering;
    let run = SEARCH.fetch_add(1, Ordering::SeqCst) + 1;
    let id = ui.get_info_id().to_string();
    let query = words.map(|w| format!("?q={}", info::percent_encode(w))).unwrap_or_default();
    ui.set_match_query(words.unwrap_or_default().into());
    ui.set_match_items(Default::default());
    ui.set_match_note("Searching…".into());
    ui.set_match_busy(true);
    ui.set_match_sel(0);
    let (weak, addr, found) = (ui.as_weak(), mediad.to_string(), found.clone());
    std::thread::spawn(move || {
        let reply = ask_out(&addr, "GET", &format!("/items/{id}/matches{query}"), &Value::Null);
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if SEARCH.load(Ordering::SeqCst) != run {
                return;
            }
            ui.set_match_busy(false);
            let v = match reply {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(%id, error = %e, "cannot search for matches");
                    ui.set_match_note("The search did not work. Is the internet connection working?".into());
                    return;
                }
            };
            let matches = v["matches"].as_array().cloned().unwrap_or_default();
            tracing::info!(%id, found = matches.len(), "matches found");
            ui.set_match_query(v["query"].as_str().unwrap_or_default().into());
            ui.set_match_note(if matches.is_empty() { "Nothing found. Try other words." } else { "" }.into());
            let rows: Vec<MatchData> = matches
                .iter()
                .map(info::result)
                .map(|(title, about)| MatchData { title: title.into(), about: about.into() })
                .collect();
            ui.set_match_sel(if rows.is_empty() { 0 } else { 1 });
            ui.set_match_items(ModelRc::new(VecModel::from(rows)));
            *found.lock().unwrap() = matches;
        });
    });
}

/// Tell mediad which title the open item is, then show its new details and pictures everywhere.
fn choose_match(ui: &App, mediad: &str, cache: &Path, choice: &Value) {
    let id = ui.get_info_id().to_string();
    let body = serde_json::json!({ "source": choice["source"], "source_id": choice["source_id"] });
    tracing::info!(%id, source = %choice["source"], source_id = %choice["source_id"], "match chosen");
    ui.set_match_note("Fetching the details…".into());
    ui.set_match_busy(true);
    let (weak, addr, cache) = (ui.as_weak(), mediad.to_string(), cache.to_path_buf());
    std::thread::spawn(move || {
        let reply = ask_out(&addr, "POST", &format!("/items/{id}/match"), &body);
        // The episode thumbnails are those of the new match too, so the cached ones go.
        let episodes: Vec<String> = match &reply {
            Ok(_) => get_json(&addr, &format!("/items/{id}"))
                .ok()
                .and_then(|v| Some(v["episodes"].as_array()?.iter().filter_map(|e| Some(e["id"].as_str()?.to_string())).collect()))
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        let _ = weak.upgrade_in_event_loop(move |ui| {
            ui.set_match_busy(false);
            let v = match reply {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(%id, error = %e, "cannot change the match");
                    if ui.get_info_id() != id {
                        return;
                    }
                    ui.set_match_note("The match could not be changed. Select Search again to try once more.".into());
                    ui.set_match_sel(0);
                    return;
                }
            };
            pictures::forget(&cache, &id);
            for e in &episodes {
                pictures::forget(&cache.join("episodes"), e);
            }
            tracing::info!(%id, "match changed");
            reload_home(&ui, &addr, &cache, "match changed");
            if ui.get_info_id() == id {
                ui.set_match_open(false);
                show_info(&ui, &v, false);
                show_info_art(&ui, &addr, &cache, &id);
            }
        });
    });
}

thread_local! {
    /// The page being shown, kept so season tabs can switch without another round trip.
    static PAGE: std::rc::Rc<std::cell::RefCell<Option<Detail>>> = Default::default();
    /// Watch state changed on a page: the home rows behind it are out of date.
    static HOME_STALE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Bring the ✓ and progress marks of the open show or channel page up to date. Only those changed:
/// swap in fresh data and patch the visible tiles in place, keeping their already-decoded artwork (no
/// image fetches or decodes). Returns whether a page is open.
fn refresh_page_marks(ui: &App, mediad: &str) -> bool {
    let page = PAGE.with(std::rc::Rc::clone);
    let Some(id) = page.borrow().as_ref().map(|d| d.id.clone()) else { return false };
    match load_detail(mediad, &id) {
        Ok(fresh) => {
            let model = ui.get_episodes();
            let by_id: std::collections::HashMap<&str, &Value> = fresh
                .seasons
                .iter()
                .flat_map(|s| s.episodes.iter())
                .filter_map(|e| Some((e["id"].as_str()?, e)))
                .collect();
            for i in 0..model.row_count() {
                let Some(mut row) = model.row_data(i) else { continue };
                let Some(e) = by_id.get(row.id.as_str()) else { continue };
                let (pos, dur) = (e["position"].as_f64().unwrap_or(0.0), e["duration"].as_f64().unwrap_or(0.0));
                row.watched = e["watched"].as_bool().unwrap_or(false);
                row.progress = if dur > 0.0 { (pos / dur).clamp(0.0, 1.0) as f32 } else { 0.0 };
                model.set_row_data(i, row);
            }
            *page.borrow_mut() = Some(fresh);
        }
        Err(e) => tracing::warn!(%id, error = %e, "cannot refresh the page's marks"),
    }
    true
}

/// Reload the home rows after something that changed them.
fn reload_home(ui: &App, mediad: &str, cache: &Path, why: &str) {
    match load_rows(mediad, cache, true, why) {
        Ok(rows) => {
            HOME_STALE.set(false);
            set_rows_keep_cols(ui, rows);
        }
        Err(e) => tracing::warn!(error = %e, why, "cannot reload the rows"),
    }
}

/// After a watched toggle: the marks of the open page (the home rows follow once it is left), or the
/// home rows.
fn refresh_after_toggle(ui: &App, mediad: &str, cache: &Path) {
    if refresh_page_marks(ui, mediad) {
        HOME_STALE.set(true);
    } else {
        reload_home(ui, mediad, cache, "watched mark");
    }
    // A full list keeps its order and its titles; only the mark of the focused one changed.
    if ui.get_all_open()
        && let Some(mut tile) = focused_tile(ui)
        && let Ok(v) = get_json(mediad, &format!("/items/{}/watched", tile.id))
    {
        tile.viewed = v["watched"].as_bool().unwrap_or(false);
        ui.get_all_items().set_row_data(ui.get_sel_all() as usize, tile);
    }
}

/// Open one row as a plain list (no artwork, so a big library opens at once).
fn show_all(ui: &App, mediad: &str, cache: &Path, row_id: &str, label: SharedString) {
    let since = Instant::now();
    match rows_json(mediad, &row_path(row_id), cache, true) {
        Ok(v) => {
            let data = since.elapsed();
            let mut items: Vec<TileData> = v["items"]
                .as_array()
                .map(|a| a.as_slice())
                .unwrap_or_default()
                .iter()
                .map(|it| tile_data(it, row_id, None))
                .collect();
            // The full list is for finding a title, so it is alphabetical whatever the row's order.
            items.sort_by_cached_key(|t| t.title.to_lowercase());
            tracing::info!(row = row_id, items = items.len(), "show all opened");
            let load = timing::Load { why: row_id.into(), source: "mediad", rows: 1, cards: items.len(), data, ..Default::default() };
            ui.set_all_title(label);
            ui.set_all_items(ModelRc::new(VecModel::from(items)));
            ui.set_sel_all(0);
            ui.set_all_open(true);
            shown_next_frame(ui, timing::Wait::FullList, since, load);
        }
        Err(e) => tracing::warn!(error = %e, "cannot load the full row"),
    }
}

fn restore_focus() -> (i32, i32) {
    std::fs::read_to_string(state_dir().join("focus"))
        .ok()
        .and_then(|t| {
            let mut n = t.split_whitespace().filter_map(|x| x.parse().ok());
            Some((n.next()?, n.next()?))
        })
        .unwrap_or((0, 0))
}


/// A power event goes to the journal (tracing), the system console and VictoriaLogs.
///
/// The VictoriaLogs push is synchronous (`applog::sync_ship`): a power event must land before
/// the box powers off. A missing log server never holds up the action (short timeouts, no retry).
fn power_event(event: &str, action: &str, detail: &str) {
    tracing::info!(event, action, detail, "power");
    let line = format!("appliance-ui: power {event}: {action} {detail}\n");
    if let Ok(mut c) = std::fs::OpenOptions::new().append(true).open("/dev/console") {
        let _ = c.write_all(line.as_bytes());
    }
    applog::sync_ship(
        "appliance-ui",
        &format!("power {event}: {action} {detail}").trim_end(),
        &[
            ("event", serde_json::Value::from(event)),
            ("action", serde_json::Value::from(action)),
            ("detail", serde_json::Value::from(detail)),
        ],
    );
}

/// How long `systemctl reboot` may take to answer; it only hands the request to logind.
const POWER_ANSWER: Duration = Duration::from_secs(15);
/// How long an accepted reboot or shutdown may leave the UI running.
const POWER_DOWN: Duration = Duration::from_secs(45);

/// Run `cmd action` (`systemctl reboot`), for at most `limit`: a command that hangs is killed and
/// counts as failed. Returns what happened, for the power event.
fn ask_power(cmd: &str, action: &str, limit: Duration) -> Result<String, String> {
    // No terminal on stdin: systemctl would otherwise wait there for a password nobody can type.
    let mut child = Command::new(cmd)
        .arg(action)
        .stdin(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot run {cmd}: {e}"))?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(s)) if s.success() => return Ok(format!("{cmd} exited {s}")),
            Ok(Some(s)) => return Err(format!("{cmd} exited {s}")),
            Ok(None) if started.elapsed() < limit => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{cmd} gave no answer within {} s", limit.as_secs_f32()));
            }
            Err(e) => return Err(format!("cannot wait for {cmd}: {e}")),
        }
    }
}

/// Put a Bluetooth snapshot on the Controllers page. Runs on the UI thread.
fn apply_bt(ui: &App, paths: &std::sync::Mutex<Vec<String>>, snap: &bt::Snapshot) {
    let rows: Vec<BtDevice> = snap
        .views
        .iter()
        .map(|v| BtDevice {
            name: v.name.clone().into(),
            status: match v.state {
                bt::State::Connected => "Connected",
                bt::State::Paired => "Paired",
                bt::State::Available => "Available",
            }
            .into(),
            kind: match v.kind {
                bt::Kind::Other => 0,
                bt::Kind::Controller(None) => 1,
                bt::Kind::Controller(Some(bt::Model::M30)) => 2,
                bt::Kind::Controller(Some(bt::Model::Lite2)) => 3,
            },
            state: match v.state {
                bt::State::Available => 0,
                bt::State::Paired => 1,
                bt::State::Connected => 2,
            },
        })
        .collect();
    let n = rows.len() as i32;
    *paths.lock().unwrap() = snap.views.iter().map(|v| v.path.clone()).collect();
    ui.set_bt_devices(ModelRc::new(VecModel::from(rows)));
    ui.set_bt_available(snap.available);
    ui.set_bt_scanning(snap.scanning);
    ui.set_bt_busy(false);
    ui.set_bt_message(snap.message.as_str().into());
    if ui.get_bt_sel() > n {
        ui.set_bt_sel(n);
    }
}

/// The Bluetooth worker: owns the BlueZ session, serves the Controllers page's commands, and while
/// the page is open refreshes it about once a second. BlueZ calls (pairing takes seconds) must not
/// block the UI thread, so they all happen here and the results come back as snapshots.
fn bt_worker(ui: slint::Weak<App>, paths: std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> std::sync::mpsc::Sender<bt::Command> {
    use std::sync::mpsc::RecvTimeoutError;
    let (tx, rx) = std::sync::mpsc::channel::<bt::Command>();
    let spawned = std::thread::Builder::new().name("bluetooth".into()).spawn(move || {
        let mut session: Option<bt::Session<bluez::Bluez>> = None;
        let mut open = false;
        let mut last: Option<(String, bool, String)> = None;
        loop {
            let cmd = match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(c) => c,
                Err(RecvTimeoutError::Timeout) if open => bt::Command::Poll,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return,
            };
            match cmd {
                bt::Command::Open => open = true,
                bt::Command::Close => open = false,
                _ => {}
            }
            if session.is_none() {
                match bluez::Bluez::connect() {
                    Ok(b) => session = Some(bt::Session::new(b)),
                    Err(e) => {
                        tracing::warn!(error = %e, "cannot reach the system D-Bus for Bluetooth");
                        let snap = bt::Snapshot { message: format!("Bluetooth is not available ({e})"), ..Default::default() };
                        let paths = paths.clone();
                        let _ = ui.upgrade_in_event_loop(move |ui| apply_bt(&ui, &paths, &snap));
                        continue;
                    }
                }
            }
            if let Some(s) = session.as_mut() {
                let snap = s.handle(cmd);
                let summary = (
                    snap.views.iter().map(|v| format!("{} [{:?}]", v.name, v.state)).collect::<Vec<_>>().join(", "),
                    snap.scanning,
                    snap.message.clone(),
                );
                if last.as_ref() != Some(&summary) {
                    tracing::info!(devices = %summary.0, scanning = summary.1, message = %summary.2, "controllers updated");
                    last = Some(summary);
                }
                let paths = paths.clone();
                let _ = ui.upgrade_in_event_loop(move |ui| apply_bt(&ui, &paths, &snap));
            }
        }
    });
    if let Err(e) = spawned {
        tracing::error!(error = %e, "cannot start the Bluetooth worker");
    }
    tx
}

/// True while a player runs as a child of the UI: the UI is behind it and must not react to the
/// buttons pressed for the game (they would also queue up and fire when the player exits).
static PLAYING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn playing() -> bool {
    PLAYING.load(std::sync::atomic::Ordering::SeqCst)
}

/// The range of one absolute axis, from the kernel (EVIOCGABS); a typical byte range if unknown.
fn abs_range(fd: i32, code: u16) -> (i32, i32) {
    let mut info = [0i32; 6]; // struct input_absinfo: value, minimum, maximum, fuzz, flat, resolution
    // EVIOCGABS(abs) = _IOR('E', 0x40 + abs, struct input_absinfo), 24 bytes.
    let req: libc::c_ulong = 0x8018_4540 + code as libc::c_ulong;
    // SAFETY: `info` is the 24-byte struct the request writes, and `fd` is an open evdev file.
    let r = unsafe { libc::ioctl(fd, req, info.as_mut_ptr()) };
    if r == 0 && info[2] > info[1] { (info[1], info[2]) } else { (0, 255) }
}

thread_local! {
    /// The presses on the menus; only the UI thread has them.
    static IDLE: std::cell::RefCell<idle::Idle> = std::cell::RefCell::new(idle::Idle::new(Instant::now()));
}

/// Count a press; whether it only brings a dimmed screen back. `light` shows the screen as it is.
fn only_wakes(light: impl Fn(bool)) -> bool {
    let wakes = IDLE.with_borrow_mut(|i| i.pressed(Instant::now()));
    if wakes {
        tracing::info!("a press brought the screen back");
        light(false);
    }
    wakes
}

/// Dim the screen once nobody has pressed anything for a while. Keep the timer for as long as the
/// screen is there.
fn dim_when_idle(light: impl Fn(bool) + 'static) -> slint::Timer {
    let timer = slint::Timer::default();
    let mut was = false;
    timer.start(slint::TimerMode::Repeated, Duration::from_secs(1), move || {
        let dimmed = IDLE.with_borrow_mut(|i| i.look(Instant::now()));
        if dimmed && !was {
            tracing::info!("screen dimmed");
            light(true);
        }
        was = dimmed;
    });
    timer
}

/// Make the UI see a navigation key from a game controller.
fn press_nav<T: slint::ComponentHandle + 'static>(ui: &slint::Weak<T>, nav: gamepad::Nav) {
    use slint::platform::{Key, WindowEvent};
    // Back is Backspace (go back a level), not Escape, which quits the UI on the home screen.
    let key: SharedString = match nav {
        gamepad::Nav::Up => Key::UpArrow.into(),
        gamepad::Nav::Down => Key::DownArrow.into(),
        gamepad::Nav::Left => Key::LeftArrow.into(),
        gamepad::Nav::Right => Key::RightArrow.into(),
        gamepad::Nav::Select => Key::Return.into(),
        gamepad::Nav::Back => Key::Backspace.into(),
    };
    let _ = ui.upgrade_in_event_loop(move |ui| {
        let w = ui.window();
        w.dispatch_event(WindowEvent::KeyPressed { text: key.clone() });
        w.dispatch_event(WindowEvent::KeyReleased { text: key });
    });
}

/// Where the input watchers send what they read: a game controller's navigation, a remote's Back,
/// Home and menu buttons (slot 0, 1, 2), and a controller's other buttons, which do nothing but
/// wake a dimmed screen. The UI and the game menu each supply their own.
#[derive(Clone)]
struct Sink {
    nav: std::sync::Arc<dyn Fn(gamepad::Nav) + Send + Sync>,
    button: std::sync::Arc<dyn Fn(usize) + Send + Sync>,
    other: std::sync::Arc<dyn Fn() + Send + Sync>,
}

/// Read one input device for as long as it exists. A game controller drives the UI like arrow keys;
/// anything else is a remote, whose Back, Home and menu keys the key mapping delivers as an empty key
/// (text "\0"), the same for every button it does not know, so we read the kernel's events as the
/// player does. Codes: KEY_BACK 158, KEY_HOMEPAGE 172.
fn watch_device(path: PathBuf, sink: Sink, watched: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<PathBuf>>>) {
    use std::os::fd::AsRawFd;
    use std::sync::Mutex;
    const KEY_BACK: u16 = 158;
    const KEY_HOMEPAGE: u16 = 172;
    const BTN_LEFT: u16 = 272;
    // Menu-type keys remotes send: KEY_MENU 139, KEY_SETUP 141, KEY_COMPOSE 127, KEY_OPTION 357,
    // KEY_INFO 358, KEY_CONTEXT_MENU 438.
    const MENU_KEYS: [u16; 6] = [139, 141, 127, 357, 358, 438];
    // The remote shows up as several devices; one press must act once.
    static LAST: Mutex<[Option<std::time::Instant>; 3]> = Mutex::new([None, None, None]);
    let mut dev = match std::fs::File::open(&path) {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(device = %path.display(), error = %e, "cannot open an input device");
            watched.lock().unwrap().remove(&path);
            return;
        }
    };
    let node = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
    let caps = std::fs::read_to_string(format!("/sys/class/input/{node}/device/capabilities/key")).unwrap_or_default();
    let name = std::fs::read_to_string(format!("/sys/class/input/{node}/device/name")).unwrap_or_default();
    let mut pad = gamepad::is_gamepad(&caps).then(|| {
        let fd = dev.as_raw_fd();
        let (x, y) = (abs_range(fd, 0), abs_range(fd, 1));
        gamepad::Pad::new(gamepad::Axis::new(x.0, x.1), gamepad::Axis::new(y.0, y.1))
    });
    tracing::info!(device = %path.display(), name = %name.trim(), gamepad = pad.is_some(), "watching an input device");
    std::thread::spawn(move || {
        let mut ev = [0u8; 24];
        while dev.read_exact(&mut ev).is_ok() {
            let (kind, code, value) = (
                u16::from_le_bytes([ev[16], ev[17]]),
                u16::from_le_bytes([ev[18], ev[19]]),
                i32::from_le_bytes([ev[20], ev[21], ev[22], ev[23]]),
            );
            if playing() {
                continue;
            }
            if let Some(pad) = pad.as_mut() {
                if let Some(nav) = pad.event(kind, code, value) {
                    applog::debug!(?nav, "game controller navigation");
                    (sink.nav)(nav);
                } else if kind == 1 && value == 1 {
                    (sink.other)();
                }
                continue;
            }
            if kind != 1 || value != 1 {
                continue; // button presses only
            }
            applog::debug!(code, "input device button press");
            // Some remotes (an air-mouse mode the user can toggle by accident) send OK as a mouse
            // left-click (BTN_LEFT 272) instead of Enter; treat it as Select so OK still works.
            if code == BTN_LEFT {
                (sink.nav)(gamepad::Nav::Select);
                continue;
            }
            let slot = match code {
                KEY_BACK => 0,
                KEY_HOMEPAGE => 1,
                c if MENU_KEYS.contains(&c) => 2,
                _ => {
                    if !(code < 100 || [103, 105, 106, 108].contains(&code)) {
                        applog::debug!(code, "unmapped remote key");
                    }
                    continue;
                }
            };
            {
                let mut last = LAST.lock().unwrap();
                if last[slot].is_some_and(|t| t.elapsed() < Duration::from_millis(250)) {
                    continue;
                }
                last[slot] = Some(std::time::Instant::now());
            }
            tracing::info!(button = match slot { 0 => "back", 1 => "home", _ => "menu" }, "remote button");
            (sink.button)(slot);
        }
        tracing::info!(device = %path.display(), "input device closed");
        // Let the rescan watch this node again if a device comes back under the same name.
        watched.lock().unwrap().remove(&path);
    });
}

/// Watch every input device, including ones that appear later: a Bluetooth controller connects
/// after the UI has started, so the device list is rescanned every couple of seconds.
fn watch_remote(sink: Sink) {
    std::thread::spawn(move || {
        let watched = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::<PathBuf>::new()));
        loop {
            match std::fs::read_dir("/dev/input") {
                Ok(dir) => {
                    for path in dir.filter_map(Result::ok).map(|e| e.path()) {
                        let is_event = path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("event"));
                        if is_event && watched.lock().unwrap().insert(path.clone()) {
                            watch_device(path, sink.clone(), watched.clone());
                        }
                    }
                }
                Err(e) => tracing::warn!(error = %e, "cannot list /dev/input; the remote and controllers will not work"),
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    });
}

/// Exit status of `--game-menu` that tells the player to end the game (anything else resumes).
const EXIT_GAME: i32 = 3;

/// `appliance-ui --game-menu`: the menu the player puts in front of a running game (which it has
/// frozen) when Back, Home or Menu is pressed. Exits `EXIT_GAME` for "Exit game", 0 to resume.
fn game_menu() -> Result<(), slint::PlatformError> {
    static CODE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
    let ui = GameMenu::new()?;
    ui.on_resume(|| {
        let _ = slint::quit_event_loop();
    });
    ui.on_exit_game(|| {
        CODE.store(EXIT_GAME, std::sync::atomic::Ordering::SeqCst);
        let _ = slint::quit_event_loop();
    });
    if let Some(mut tick) = sound::tick_player(false) {
        ui.on_moved(move || tick());
    }
    let weak = ui.as_weak();
    ui.on_pressed(move || only_wakes(|d| weak.unwrap().set_dimmed(d)));
    let weak = ui.as_weak();
    let _dim = dim_when_idle(move |d| weak.unwrap().set_dimmed(d));
    let (nav_ui, button_ui, other_ui) = (ui.as_weak(), ui.as_weak(), ui.as_weak());
    watch_remote(Sink {
        nav: std::sync::Arc::new(move |nav| press_nav(&nav_ui, nav)),
        // Back, Home and menu again close the menu: the game resumes.
        button: std::sync::Arc::new(move |_| {
            let _ = button_ui.upgrade_in_event_loop(|ui| {
                if !ui.invoke_pressed() {
                    ui.invoke_resume();
                }
            });
        }),
        other: std::sync::Arc::new(move || {
            let _ = other_ui.upgrade_in_event_loop(|ui| {
                ui.invoke_pressed();
            });
        }),
    });
    ui.run()?;
    std::process::exit(CODE.load(std::sync::atomic::Ordering::SeqCst));
}

fn main() -> Result<(), slint::PlatformError> {
    timing::start();
    applog::init_with_default(
        "appliance-ui",
        "UI_LOG",
        if DEBUG_BUILD { "info,appliance_ui=debug" } else { "info" },
    );
    tracing::info!(debug_build = DEBUG_BUILD, "appliance-ui starting");
    if std::env::args().nth(1).as_deref() == Some("--game-menu") {
        return game_menu();
    }
    let mediad = env_or("UI_MEDIAD", "127.0.0.1:8730");
    let cache = PathBuf::from(env_or("UI_CACHE", "/tmp/appliance-ui/art"));
    let inproc = matches!(env_or("UI_HANDOFF", "exit").as_str(), "inproc" | "child");
    let play = env_or("UI_PLAY", "play");
    // In child mode (cage) no supervisor loop clears the saved page and focus (session.sh does it in
    // exit mode), and the UI process lives across playbacks, so any start of it is a fresh start:
    // open on the home screen instead of a page saved before the last reboot.
    if env_or("UI_HANDOFF", "exit") == "child" {
        for f in ["focus", "detail"] {
            let _ = std::fs::remove_file(state_dir().join(f));
        }
    }

    let _ = RELOAD.set((mediad.clone(), cache.clone()));
    let ui = App::new()?;
    ui.set_version(env!("CARGO_PKG_VERSION").into());
    ui.on_frame_drawn(|_| {
        timing::drawn();
        slint::Color::default()
    });
    // The update checker writes the newest published version to this file; the settings button
    // wears a badge while it is newer than ours. Polled, so it appears without a restart.
    let update_file = env_or("UI_UPDATE_FILE", "/var/lib/appliance/available-version");
    ui.set_can_install(env_or("UI_CAN_INSTALL", "") == "1");
    refresh_update_state(&ui, &update_file);
    let update_poll = slint::Timer::default();
    {
        let (weak, file) = (ui.as_weak(), update_file.clone());
        update_poll.start(slint::TimerMode::Repeated, Duration::from_secs(3), move || {
            if let Some(ui) = weak.upgrade() {
                refresh_update_state(&ui, &file);
            }
        });
    }
    // "Check for updates": run the checker now (it fetches the newest version number), then re-read.
    {
        let (weak, file) = (ui.as_weak(), update_file.clone());
        ui.on_check_update(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_check_msg("Checking…".into());
            let (weak, file) = (weak.clone(), file.clone());
            std::thread::spawn(move || {
                let cmd = env_or("UI_SYNC_CMD", "systemctl");
                let unit = env_or("UI_CHECK_UNIT", "appliance-update-check.service");
                let ok = match Command::new(&cmd).args(["start", &unit]).status() {
                    Ok(s) if s.success() => true,
                    Ok(s) => {
                        tracing::error!(%unit, status = %s, "version check refused; is the polkit rule for the UI user in place?");
                        false
                    }
                    Err(e) => {
                        tracing::error!(%unit, error = %e, "cannot run {cmd} to check for updates");
                        false
                    }
                };
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    refresh_update_state(&ui, &file);
                    ui.set_check_msg(if ok { "".into() } else { "Could not check for updates".into() });
                });
            });
        });
    }
    // "Install": the build runs as root in its own unit; the poll above follows its status file.
    ui.on_install_update(|| {
        let cmd = env_or("UI_SYNC_CMD", "systemctl");
        let unit = env_or("UI_UPGRADE_UNIT", "appliance-upgrade.service");
        match Command::new(&cmd).args(["start", "--no-block", &unit]).status() {
            Ok(s) if s.success() => tracing::info!(%unit, "upgrade requested from the settings page"),
            Ok(s) => tracing::error!(%unit, status = %s, "upgrade request refused; is the polkit rule for the UI user in place?"),
            Err(e) => tracing::error!(%unit, error = %e, "cannot run {cmd} to start the upgrade"),
        }
    });
    // The library may come up after the UI (see `library`). The rows of the last run are on disk:
    // paint those at once (no network, no downloads), then replace them with the live ones. Without
    // them the first frame says that the library is loading.
    let rows = load_rows(&mediad, &cache, false, "start").unwrap_or_else(|e| {
        tracing::info!(error = %e, "no rows from the last run");
        Rows {
            rows: Vec::new(),
            since: Instant::now(),
            load: timing::Load { why: "start".into(), source: "cache", ..Default::default() },
            later: Vec::new(),
            addr: mediad.clone(),
            cache: cache.clone(),
        }
    });
    tracing::info!(rows = rows.rows.len(), from_cache = !rows.rows.is_empty(), "rows loaded");
    set_rows(&ui, rows);
    let came_back = state_dir().join("focus").exists();
    let (r, c) = restore_focus();
    ui.set_sel_row(r.max(0));
    ui.set_sel_col(c.max(0));

    // Watch mediad: often until it lists titles, then now and then, as it scans in the background and
    // new downloads arrive later. When its row listing changes, reload the rows.
    ui.set_library_state(library::State::Loading as i32);
    let watch = slint::Timer::default();
    {
        let (weak, mediad, cache) = (ui.as_weak(), mediad.clone(), cache.clone());
        let mut library = library::Library::new(Instant::now());
        let mut state = library::State::Loading;
        let mut shown: Option<String> = None;
        let mut next = Instant::now();
        watch.start(slint::TimerMode::Repeated, Duration::from_millis(250), move || {
            let Some(ui) = weak.upgrade() else { return };
            if Instant::now() < next {
                return;
            }
            let listing = listing_sig(&mediad);
            let mut now = library.seen(listing.as_deref().map(has_titles), Instant::now());
            // Rows from the last run stay up until mediad has some to replace them with.
            if now == library::State::Ready && listing != shown {
                let why = if shown.is_none() { "start" } else { "library changed" };
                match load_rows(&mediad, &cache, true, why) {
                    Ok(rows) => {
                        tracing::info!(rows = rows.rows.len(), why, "rows refreshed from mediad");
                        // Nobody has moved since the start: open on the first tile of the first
                        // row, also when that row was not there in the last run.
                        let untouched = shown.is_none() && !came_back && (ui.get_sel_row(), ui.get_sel_col()) == (0, 0);
                        set_rows_keep_cols(&ui, rows);
                        if untouched {
                            ui.set_sel_row(0);
                            ui.set_sel_col(0);
                        }
                        shown = listing;
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "cannot refresh rows");
                        if shown.is_none() {
                            now = library::State::Loading;
                        }
                    }
                }
            }
            if now != state {
                match now {
                    library::State::Unreachable => tracing::warn!("library: mediad does not answer; is the NAS mounted?"),
                    _ => tracing::info!(state = ?now, "library state changed"),
                }
                state = now;
            }
            ui.set_library_state(now as i32);
            next = Instant::now() + library::Library::next_look(now);
        });
    }

    let weak = ui.as_weak();
    ui.on_pressed(move || only_wakes(|d| weak.unwrap().set_dimmed(d)));
    let weak = ui.as_weak();
    let _dim = dim_when_idle(move |d| weak.unwrap().set_dimmed(d));
    if let Some(mut tick) = sound::tick_player(true) {
        ui.on_moved(move || tick());
    }
    ui.on_config(|| tracing::info!(version = env!("CARGO_PKG_VERSION"), "settings opened"));
    // Bluetooth controllers (Settings -> Controllers). Pairing hints come from 8BitDo's manuals.
    ui.set_bt_hint_m30(bt::hint(bt::Model::M30).into());
    ui.set_bt_hint_lite2(bt::hint(bt::Model::Lite2).into());
    ui.set_bt_again_m30(format!("To reconnect later: {}", bt::reconnect_hint(bt::Model::M30)).into());
    ui.set_bt_again_lite2(format!("To reconnect later: {}", bt::reconnect_hint(bt::Model::Lite2)).into());
    let bt_paths = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let bt_tx = bt_worker(ui.as_weak(), bt_paths.clone());
    {
        let tx = bt_tx.clone();
        ui.on_bt_open(move || {
            tracing::info!("controllers page opened");
            let _ = tx.send(bt::Command::Open);
        });
        let tx = bt_tx.clone();
        ui.on_bt_close(move || {
            tracing::info!("controllers page closed");
            let _ = tx.send(bt::Command::Close);
        });
        let tx = bt_tx.clone();
        ui.on_bt_scan(move || {
            let _ = tx.send(bt::Command::ToggleScan);
        });
        // The action callbacks get the index into the list on screen; the paths are in the same order.
        let pick = move |paths: &std::sync::Mutex<Vec<String>>, i: i32| paths.lock().unwrap().get(i as usize).cloned();
        let (tx, paths) = (bt_tx.clone(), bt_paths.clone());
        ui.on_bt_pair(move |i| {
            if let Some(p) = pick(&paths, i) {
                tracing::info!(path = %p, "pair requested");
                let _ = tx.send(bt::Command::Pair(p));
            }
        });
        let (tx, paths) = (bt_tx.clone(), bt_paths.clone());
        ui.on_bt_connect(move |i| {
            if let Some(p) = pick(&paths, i) {
                tracing::info!(path = %p, "connect requested");
                let _ = tx.send(bt::Command::Connect(p));
            }
        });
        let (tx, paths) = (bt_tx.clone(), bt_paths.clone());
        ui.on_bt_disconnect(move |i| {
            if let Some(p) = pick(&paths, i) {
                tracing::info!(path = %p, "disconnect requested");
                let _ = tx.send(bt::Command::Disconnect(p));
            }
        });
        let (tx, paths) = (bt_tx.clone(), bt_paths.clone());
        ui.on_bt_forget(move |i| {
            if let Some(p) = pick(&paths, i) {
                tracing::info!(path = %p, "forget requested");
                let _ = tx.send(bt::Command::Forget(p));
            }
        });
    }
    // "Check for new videos": downloading lives in MediaWatch now, so this asks mediad to rescan the
    // library right away instead of at its next timer run. The POST runs on its own thread so a slow
    // or absent mediad never freezes the UI.
    ui.on_sync({
        let mediad = mediad.clone();
        move || {
            let mediad = mediad.clone();
            std::thread::spawn(move || match post_json(&mediad, "/rescan", &serde_json::json!({})) {
                Ok(()) => tracing::info!("sync requested from the top bar (library rescan)"),
                Err(e) if e.contains("timed out") || e.contains("temporarily unavailable") => {
                    tracing::warn!(error = %e, "no reply within 10 s; the rescan may still be running")
                }
                Err(e) => tracing::error!(error = %e, "sync request failed: mediad did not accept the rescan"),
            });
        }
    });
    #[cfg(appliance_debug)]
    ui.on_key_debug(|text| {
        let codes: Vec<u32> = text.chars().map(u32::from).collect();
        applog::debug!(?codes, "remote button reached the UI");
    });
    // Logging a power event writes to the console and waits for the log server, and `systemctl reboot`
    // waits for an answer: none of it may run on the UI thread, or the screen freezes instead of
    // showing the "Rebooting…" spinner. And the action never waits for its own log record.
    ui.on_arm(|action| {
        let action = action.to_string();
        std::thread::spawn(move || power_event("armed", &action, "press select again within 3 s to confirm"));
    });
    ui.on_disarm(|action, why| {
        let (action, why) = (action.to_string(), why.to_string());
        std::thread::spawn(move || power_event("cancelled", &action, &why));
    });
    let weak = ui.as_weak();
    ui.on_power(move |action| {
        let action = action.to_string();
        let weak = weak.clone();
        std::thread::spawn(move || {
            {
                let action = action.clone();
                std::thread::spawn(move || power_event("requested", &action, "confirmed on the remote"));
            }
            let cmd = env_or("UI_POWER_CMD", "systemctl");
            match ask_power(&cmd, &action, POWER_ANSWER) {
                Ok(detail) => {
                    power_event("accepted", &action, &detail);
                    // The shutdown ends this process within seconds; still being here means it is stuck.
                    std::thread::sleep(POWER_DOWN);
                    power_event("stalled", &action, &format!("still running {} s after it was accepted", POWER_DOWN.as_secs()));
                }
                Err(detail) => power_event("failed", &action, &detail),
            }
            // The box is not going down after all: give the screen back.
            let _ = weak.upgrade_in_event_loop(move |ui| {
                ui.set_loading(false);
                ui.set_loading_text("".into());
                ui.invoke_say(if action == "reboot" { "The restart did not work" } else { "The shutdown did not work" }.into());
            });
        });
    });

    ui.on_quit(|| {
        let _ = slint::quit_event_loop();
    });
    let page = PAGE.with(std::rc::Rc::clone);
    // What the last search of "Fix match" found, in the order on the screen.
    let found: std::sync::Arc<std::sync::Mutex<Vec<Value>>> = Default::default();
    let remember_page = |id: &str, season: i32, ep: i32| {
        let _ = std::fs::write(state_dir().join("detail"), format!("{id} {season} {ep}"));
    };

    {
        let (weak, page, mediad, cache_dir) = (ui.as_weak(), page.clone(), mediad.clone(), cache.join("episodes"));
        ui.on_season_changed(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(d) = page.borrow().as_ref() {
                set_season(&ui, &mediad, d, idx as usize, 0, &cache_dir, timing::Wait::Season, Instant::now(), Duration::ZERO);
                ui.set_sel_ep(0);
            }
        });
    }
    {
        let (weak, page, mediad, cache) = (ui.as_weak(), page.clone(), mediad.clone(), cache.clone());
        ui.on_back(move || {
            let Some(ui) = weak.upgrade() else { return };
            applog::debug!("back to the home screen");
            let _ = std::fs::remove_file(state_dir().join("detail"));
            *page.borrow_mut() = None;
            ui.set_detail(false);
            if HOME_STALE.get() {
                reload_home(&ui, &mediad, &cache, "watched mark");
            }
        });
    }
    {
        let (weak, page, play) = (ui.as_weak(), page.clone(), play.clone());
        ui.on_play_episode(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            let Some(ep) = ui.get_episodes().row_data(i as usize) else {
                tracing::warn!(index = i, "play pressed on an episode that is not in the list");
                return;
            };
            if !library_ready(&ui) {
                return;
            }
            tracing::info!(episode = %ep.id, title = %ep.title, "episode chosen");
            if let Some(d) = page.borrow().as_ref() {
                remember_page(&d.id, ui.get_sel_season(), i);
            }
            begin_launch(&ui, ep.id.as_str(), inproc, &play);
        });
    }
    {
        let (page, mediad_c, cache_dir, play, cache_c) = (page.clone(), mediad.clone(), cache.join("episodes"), play.clone(), cache.clone());
        // The buttons of the details view.
        {
            let (weak, page, mediad, cache_dir, play, found) =
                (ui.as_weak(), page.clone(), mediad.clone(), cache_dir.clone(), play.clone(), found.clone());
            ui.on_info_activate(move |i| {
                let Some(ui) = weak.upgrade() else { return };
                let id = ui.get_info_id();
                match ui.get_info_actions().row_data(i as usize).as_deref() {
                    None => {}
                    Some(FIX_MATCH) => {
                        tracing::info!(%id, "fix match opened");
                        ui.set_match_open(true);
                        search_matches(&ui, &mediad, &found, None);
                    }
                    Some(EPISODES) => {
                        let open = page.borrow().as_ref().is_some_and(|d| d.id == id.as_str()) && ui.get_detail();
                        if !open {
                            let opened = open_detail(&ui, &mediad, id.as_str(), 0, 0, &cache_dir);
                            if opened.is_some() {
                                let _ = std::fs::write(state_dir().join("detail"), format!("{id} 0 0"));
                            }
                            *page.borrow_mut() = opened;
                        }
                        ui.set_info_open(false);
                        ui.set_all_open(false);
                    }
                    Some(_) => begin_launch(&ui, id.as_str(), inproc, &play),
                }
            });
        }
        // Open a show/channel page, or start the movie/game/video.
        let choose = std::rc::Rc::new(move |ui: &App, tile: &TileData| {
            if !tile.play_id.is_empty() {
                begin_launch(ui, tile.play_id.as_str(), inproc, &play);
            } else if tile.kind == "group" {
                show_all(ui, &mediad_c, &cache_c, tile.id.as_str(), tile.title.clone());
            } else if matches!(tile.kind.as_str(), "show" | "channel") {
                let opened = open_detail(ui, &mediad_c, tile.id.as_str(), 0, 0, &cache_dir);
                if opened.is_some() {
                    let _ = std::fs::write(state_dir().join("detail"), format!("{} 0 0", tile.id));
                }
                *page.borrow_mut() = opened;
            } else {
                begin_launch(ui,tile.id.as_str(), inproc, &play);
            }
        });
        let (weak, choose_tile, mediad, cache) = (ui.as_weak(), choose.clone(), mediad.clone(), cache.clone());
        ui.on_activate(move |row, col| {
            let Some(ui) = weak.upgrade() else { return };
            let rows = ui.get_rows();
            let Some(tile) = rows.row_data(row as usize).and_then(|r| r.tiles.row_data(col as usize)) else {
                tracing::warn!(row, col, "activate on a tile that does not exist");
                return;
            };
            if !library_ready(&ui) {
                return;
            }
            if matches!(tile.kind.as_str(), "all" | "group") {
                // "Show all" lists the whole row; a game group lists its games.
                let label = if tile.kind == "group" {
                    tile.title.clone()
                } else {
                    rows.row_data(row as usize).map(|r| r.label).unwrap_or_default()
                };
                show_all(&ui, &mediad, &cache, tile.id.as_str(), label);
                return;
            }
            let _ = std::fs::create_dir_all(state_dir());
            let _ = std::fs::write(state_dir().join("focus"), format!("{row} {col}"));
            tracing::info!(row, col, id = %tile.id, kind = %tile.kind, title = %tile.title, "tile chosen");
            choose_tile(&ui, &tile);
        });
        let weak = ui.as_weak();
        ui.on_all_activate(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            let Some(tile) = ui.get_all_items().row_data(i as usize) else { return };
            if !library_ready(&ui) {
                return;
            }
            tracing::info!(id = %tile.id, kind = %tile.kind, title = %tile.title, "tile chosen from the full list");
            ui.set_all_open(false);
            choose(&ui, &tile);
        });
        // Home puts every row back at its first tile.
        let weak = ui.as_weak();
        ui.on_home_reset(move || {
            let Some(ui) = weak.upgrade() else { return };
            let rows = ui.get_rows();
            for i in 0..rows.row_count() {
                if let Some(mut r) = rows.row_data(i) {
                    r.col = 0;
                    rows.set_row_data(i, r);
                }
            }
        });
    }

    // "Fix match".
    ui.on_without_last(|s| {
        let mut s = s.to_string();
        s.pop();
        s.into()
    });
    {
        let (weak, mediad, found) = (ui.as_weak(), mediad.clone(), found.clone());
        ui.on_match_search(move |words| {
            if let Some(ui) = weak.upgrade() {
                search_matches(&ui, &mediad, &found, Some(words.trim()));
            }
        });
    }
    {
        let (weak, mediad, cache, found) = (ui.as_weak(), mediad.clone(), cache.clone(), found.clone());
        ui.on_match_choose(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            let choice = found.lock().unwrap().get(i as usize).cloned();
            if let Some(choice) = choice {
                choose_match(&ui, &mediad, &cache, &choice);
            }
        });
    }

    // The menu. Pressing menu on a highlighted tile or an episode (or a season tab) offers "Mark
    // watched"/"Mark unwatched", decided by the target's current watched state, and the details of
    // the movie or show. Shows and seasons are groupings: a show is watched when all its episodes are.
    const MARK_WATCHED: &str = "Mark watched";
    const MARK_UNWATCHED: &str = "Mark unwatched";
    const DETAILS: &str = "Details";
    {
        let (weak, mediad, cache) = (ui.as_weak(), mediad.clone(), cache.clone());
        ui.on_menu({
            let (weak, mediad) = (weak.clone(), mediad.clone());
            move || {
                let Some(ui) = weak.upgrade() else { return };
                // A target is (id, season, label). season = Some(n) means a season tab
                // of a show/channel; None means the whole thing (tile or episode).
                let target = menu_target(&ui);
                let Some((id, season, label)) = target else {
                    applog::debug!("menu pressed but nothing is menuable here");
                    return;
                };
                if !library_ready(&ui) {
                    return;
                }
                let season_q = season.map(|s| format!("&season={s}")).unwrap_or_default();
                let watched = get_json(&mediad, &format!("/items/{id}/watched{season_q}"))
                    .and_then(|v| v["watched"].as_bool().ok_or_else(|| "no watched field".to_string()))
                    .unwrap_or_else(|e| {
                        tracing::warn!(id, error = %e, "cannot read watched state; assuming unwatched");
                        false
                    });
                ui.set_menu_title(format!("{label}").into());
                let mut actions = vec![SharedString::from(if watched { MARK_UNWATCHED } else { MARK_WATCHED })];
                if info_target(&ui).is_some() {
                    actions.push(DETAILS.into());
                }
                ui.set_menu_actions(ModelRc::new(VecModel::from(actions)));
                ui.set_menu_sel(0);
                ui.set_menu_open(true);
                tracing::info!(id, season, watched, "menu opened");
            }
        });
        ui.on_menu_close({
            let weak = weak.clone();
            move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_menu_open(false);
                }
            }
        });
        ui.on_menu_activate({
            let (weak, mediad) = (weak.clone(), mediad.clone());
            move |i| {
                let Some(ui) = weak.upgrade() else { return };
                let Some(action) = ui.get_menu_actions().row_data(i as usize) else { return };
                if action == DETAILS {
                    ui.set_menu_open(false);
                    if let Some(id) = info_target(&ui) {
                        open_info(&ui, &mediad, &cache, &id);
                    }
                    return;
                }
                let Some((id, season, _)) = menu_target(&ui) else { return };
                let watching = action == MARK_WATCHED;
                let base = format!("/items/{id}/watched");
                let uri = match (season, watching) {
                    (Some(s), true) => format!("{base}?season={s}"),
                    (Some(s), false) => format!("{base}?season={s}&watched=false"),
                    (None, true) => base,
                    (None, false) => format!("{base}?watched=false"),
                };
                let res = post_json(&mediad, &uri, &serde_json::json!({}));
                match &res {
                    Ok(()) => tracing::info!(id, season, watching, "watched toggle applied"),
                    Err(e) => tracing::error!(id, season, watching, error = %e, "watched toggle failed"),
                }
                ui.set_menu_open(false);
                // Refresh whatever page is open so the ✓/progress marks move.
                refresh_after_toggle(&ui, &mediad, &cache);
            }
        });
    }

    // Coming back from playing an episode: reopen the page it was started from.
    if let Ok(text) = std::fs::read_to_string(state_dir().join("detail")) {
        let mut p = text.split_whitespace();
        if let (Some(id), Some(s), Some(e)) = (p.next(), p.next().and_then(|x| x.parse().ok()), p.next().and_then(|x| x.parse().ok())) {
            *page.borrow_mut() = open_detail(&ui, &mediad, id, s, e, &cache.join("episodes"));
        }
    }
    {
        let (nav_ui, button_ui, other_ui) = (ui.as_weak(), ui.as_weak(), ui.as_weak());
        watch_remote(Sink {
            nav: std::sync::Arc::new(move |nav| press_nav(&nav_ui, nav)),
            // Back, Home and the menu button of a remote (slot 0, 1, 2).
            button: std::sync::Arc::new(move |slot| {
                let _ = button_ui.upgrade_in_event_loop(move |ui| match slot {
                    _ if ui.invoke_pressed() => {}
                    0 => ui.invoke_go_back(),
                    1 => ui.invoke_go_home(),
                    _ => ui.invoke_menu(),
                });
            }),
            other: std::sync::Arc::new(move || {
                let _ = other_ui.upgrade_in_event_loop(|ui| {
                    ui.invoke_pressed();
                });
            }),
        });
    }
    ui.run()?;
    if LAUNCH.load(std::sync::atomic::Ordering::SeqCst) {
        std::process::exit(EXIT_LAUNCH);
    }
    Ok(())
}

static LAUNCH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
mod page_tests {
    use super::*;

    #[test]
    fn the_focus_stays_on_its_title_when_the_rows_change() {
        let rows = |r: &[(&str, &[&str])]| -> Vec<(String, Vec<String>)> {
            r.iter().map(|(id, t)| (id.to_string(), t.iter().map(|t| t.to_string()).collect())).collect()
        };
        let before = rows(&[("everything", &["a", "b", "c"]), ("movies", &["a", "b"])]);
        // Continue Watching appears on top: the same title, one row down.
        let after = rows(&[("continue", &["b"]), ("everything", &["a", "b", "c"]), ("movies", &["a", "b"])]);
        assert_eq!(follow_focus(&before, &after, 0, 1), (1, 1));
        assert_eq!(follow_focus(&before, &after, 1, 0), (2, 0));
        // The title was watched and left: the focus stays in place, inside the row.
        assert_eq!(follow_focus(&before, &rows(&[("everything", &["a", "b"])]), 0, 2), (0, 1));
        // The row itself is gone.
        assert_eq!(follow_focus(&after, &before, 0, 0), (0, 0));
        assert_eq!(follow_focus(&before, &rows(&[]), 1, 1), (0, 0));
        // On the top bar.
        assert_eq!(follow_focus(&before, &after, -1, 1), (-1, 1));
    }

    #[test]
    fn a_continue_tile_plays_on_and_the_same_title_elsewhere_opens() {
        let it = serde_json::json!({ "id": "s-1", "kind": "show", "title": "Show", "label2": "S1 E2",
            "up_next": { "id": "e-2", "label": "S1 E2", "progress": 0.25, "last_played": 1 } });
        let tile = tile_data(&it, "continue", None);
        assert_eq!((tile.play_id.as_str(), tile.progress), ("e-2", 0.25));
        let tile = tile_data(&it, "tvshows", None);
        assert_eq!((tile.play_id.as_str(), tile.progress), ("", 0.0));
    }

    #[test]
    fn thumbnails_nearest_the_focus_come_first() {
        let episodes = (0..6).map(|i| serde_json::json!({ "id": format!("e{i}"), "has_art": i != 2 })).collect();
        let season = Season { label: "2026".into(), episodes };
        let (tiles, with_art) = season_tiles(&season, true, 3);
        assert_eq!(tiles.len(), 6);
        // The page opens without them: nothing is fetched or decoded before it is shown.
        assert!(tiles.iter().all(|t| !t.has_art));
        assert_eq!(with_art, ["e3", "e4", "e1", "e5", "e0"]);
        assert_eq!(season_tiles(&season, true, 0).1, ["e0", "e1", "e3", "e4", "e5"]);
    }
}

#[cfg(test)]
mod update_tests {
    use super::*;

    #[test]
    fn versions_compare_numerically() {
        assert!(version_parts("0.2.10") > version_parts("0.2.4"));
        assert!(version_parts("v1.0.0") > version_parts("0.9.9"));
        assert_eq!(version_parts("0.2.4"), version_parts("v0.2.4"));
    }

    #[test]
    fn a_failed_install_is_shown_only_while_that_version_is_on_offer() {
        // Up to date: the version that failed to install runs now (installed another way).
        assert_eq!(install_state("failed\n", ""), "");
        assert_eq!(install_state("failed 0.7.1\n", ""), "");
        // Still on offer: say so. Status files from before 0.7.1 name no version.
        assert_eq!(install_state("failed 0.7.1\n", "0.7.1"), "failed");
        assert_eq!(install_state("failed v0.7.1\n", "0.7.1"), "failed");
        assert_eq!(install_state("failed\n", "0.7.1"), "failed");
        // A newer version than the one that failed has had no attempt yet.
        assert_eq!(install_state("failed 0.7.1\n", "0.7.2"), "");
        assert_eq!(install_state("running 0.7.1\n", "0.7.1"), "running");
        assert_eq!(install_state("done 0.7.1\n", "0.7.1"), "");
        assert_eq!(install_state("", "0.7.1"), "");
    }

    #[test]
    fn a_power_command_that_hangs_or_fails_gives_up() {
        let limit = Duration::from_millis(300);
        assert!(ask_power("true", "reboot", limit).is_ok());
        assert!(ask_power("false", "reboot", limit).unwrap_err().contains("exited"));
        assert!(ask_power("/no/such/command", "reboot", limit).unwrap_err().contains("cannot run"));
        let started = Instant::now();
        assert!(ask_power("sleep", "30", limit).unwrap_err().contains("no answer"));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn only_a_newer_version_is_offered() {
        let dir = std::env::temp_dir().join(format!("ui-update-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("available-version");
        let path = f.to_str().unwrap();
        assert_eq!(available_upgrade(path, "0.2.4"), "");
        std::fs::write(&f, "v0.3.0\n").unwrap();
        assert_eq!(available_upgrade(path, "0.2.4"), "0.3.0");
        std::fs::write(&f, "0.2.4\n").unwrap();
        assert_eq!(available_upgrade(path, "0.2.4"), "");
        std::fs::write(&f, "0.2.3").unwrap();
        assert_eq!(available_upgrade(path, "0.2.4"), "");
        std::fs::remove_dir_all(&dir).ok();
    }
}
