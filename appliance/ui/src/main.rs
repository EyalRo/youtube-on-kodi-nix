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

/// A bare HTTP/1.0 GET: mediad is on localhost and replies with a Content-Length.
fn get(addr: &str, path: &str) -> Result<(u16, String, Vec<u8>), String> {
    let mut s = TcpStream::connect(addr).map_err(|e| format!("cannot reach mediad at {addr}: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(10))).ok();
    write!(s, "GET {path} HTTP/1.0\r\nHost: {addr}\r\n\r\n").map_err(|e| e.to_string())?;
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

fn get_json(addr: &str, path: &str) -> Result<Value, String> {
    let (status, _, body) = get(addr, path)?;
    if status != 200 {
        return Err(format!("{path}: HTTP {status}"));
    }
    serde_json::from_slice(&body).map_err(|e| format!("{path}: {e}"))
}

/// Fetch an item's artwork into the cache and decode it.
fn load_art(addr: &str, id: &str, cache: &Path, live: bool, load: &mut timing::Load) -> Option<Image> {
    let started = Instant::now();
    let (art, fetched) = find_art(addr, id, cache, live);
    count_art(load, started, art.is_some(), fetched);
    art
}

/// Add one picture to what a load did.
fn count_art(load: &mut timing::Load, started: Instant, found: bool, fetched: bool) {
    load.art += started.elapsed();
    match (found, fetched) {
        (false, _) => load.art_missing += 1,
        (true, true) => load.art_fetched += 1,
        (true, false) => load.art_from_disk += 1,
    }
}

/// The picture, and whether it had to be fetched.
fn find_art(addr: &str, id: &str, cache: &Path, live: bool) -> (Option<Image>, bool) {
    // A poster already on disk is used as it is: decoding it is cheap, fetching it is not.
    for ext in ["jpg", "png", "webp"] {
        let file = cache.join(format!("{id}.{ext}"));
        if file.exists() {
            if let Ok(img) = Image::load_from_path(&file) {
                return (Some(img), false);
            }
        }
    }
    if !live {
        return (None, false);
    }
    (load_image(addr, &format!("/items/{id}/art"), id, cache), true)
}

/// Fetch an image from mediad (`path`) into the cache under `key` and decode it.
fn load_image(addr: &str, path: &str, key: &str, cache: &Path) -> Option<Image> {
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
    if let Err(e) = std::fs::write(&file, body) {
        tracing::warn!(file = %file.display(), error = %e, "cannot cache an image");
        return None;
    }
    Image::load_from_path(&file)
        .map_err(|e| tracing::warn!(file = %file.display(), error = ?e, "cannot decode an image"))
        .ok()
}

/// One season tab and its episodes, as mediad lists them.
struct Season {
    label: String,
    episodes: Vec<Value>,
}

/// A show or channel page's data.
struct Detail {
    id: String,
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

/// The tiles of one season; thumbnails are fetched now, for just these episodes.
fn season_tiles(addr: &str, season: &Season, channel_view: bool, cache: &Path, load: &mut timing::Load) -> Vec<EpisodeData> {
    let _ = std::fs::create_dir_all(cache);
    season
        .episodes
        .iter()
        .map(|e| {
            let id = e["id"].as_str().unwrap_or_default();
            let art = e["has_art"]
                .as_bool()
                .unwrap_or(false)
                .then(|| {
                    let started = Instant::now();
                    let art = load_image(addr, &format!("/episodes/{id}/art"), id, cache);
                    count_art(load, started, art.is_some(), true);
                    art
                })
                .flatten();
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
                has_art: art.is_some(),
                art: art.unwrap_or_default(),
                watched: e["watched"].as_bool().unwrap_or(false),
                progress: if dur > 0.0 { (pos / dur).clamp(0.0, 1.0) as f32 } else { 0.0 },
            }
        })
        .collect()
}

/// Show one season of the page. `wait` is what the viewer is waiting for, since `since`, and `data` the
/// part of it already spent on mediad's listing.
fn set_season(ui: &App, addr: &str, detail: &Detail, idx: usize, cache: &Path, wait: timing::Wait, since: Instant, data: Duration) {
    let Some(season) = detail.seasons.get(idx) else { return };
    // A channel's tabs are years (numeric labels); a show's say "Season".
    let channel_view = !season.label.starts_with("Season") && season.label != "Specials";
    let mut load = timing::Load { why: detail.id.clone(), source: "mediad", rows: 1, cards: season.episodes.len(), data, ..Default::default() };
    ui.set_episodes(ModelRc::new(VecModel::from(season_tiles(addr, season, channel_view, cache, &mut load))));
    shown_next_frame(ui, wait, since, load);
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
    set_season(ui, addr, &detail, season, cache, timing::Wait::Page, since, data);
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
        let status = Command::new(play).arg(id).status();
        PLAYING.store(false, std::sync::atomic::Ordering::SeqCst);
        match &status {
            Ok(s) if s.success() => tracing::info!(?status, "play returned"),
            _ => tracing::error!(?status, %id, "play failed"),
        }
        if !child {
            let _ = ui.show();
        }
        ui.set_loading(false);
        // What was just watched leaves the Everything and Movies rows.
        if let Some((mediad, cache)) = RELOAD.get() {
            match load_rows(mediad, cache, true, "playback", pictures(ui)) {
                Ok(rows) => set_rows_keep_cols(ui, rows),
                Err(e) => tracing::warn!(error = %e, "cannot reload rows after playback"),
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
}

/// Tell the timing records that new content is set; the next frame that is drawn shows it.
fn shown_next_frame(ui: &App, wait: timing::Wait, since: Instant, load: timing::Load) {
    timing::loaded(wait, since, load);
    ui.set_frame_mark(ui.get_frame_mark() + 1);
}

/// The home rows. `live = false` builds them from the cache alone (no network, no downloads).
/// `why` says what asked for them, for the load time records. Pictures in `have` are not loaded
/// again, so swapping in fresh rows does not freeze a screen that is in use.
fn load_rows(addr: &str, cache: &Path, live: bool, why: &str, mut have: Pictures) -> Result<Rows, String> {
    let since = Instant::now();
    let mut load = timing::Load { why: why.into(), source: if live { "mediad" } else { "cache" }, ..Default::default() };
    let _ = std::fs::create_dir_all(cache);
    let listing = rows_json(addr, "/rows", cache, live)?;
    load.data += since.elapsed();
    let mut out = Vec::new();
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
            .map(|it| {
                let tid = it["id"].as_str().unwrap_or_default();
                let group = it["kind"] == "group";
                let art = match have.get(tid) {
                    _ if !group && !it["art"].is_string() => None,
                    Some(shown) => {
                        load.art_reused += 1;
                        Some(shown.clone())
                    }
                    None if group => Some(group_art(tid)),
                    None => load_art(addr, tid, cache, live, &mut load),
                };
                if let Some(art) = &art {
                    have.insert(tid.to_string(), art.clone());
                }
                tile_data(it, art)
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
                viewed: false,
            });
        }
        load.cards += tiles.len();
        out.push(RowData {
            id: id.into(),
            label: info["label"].as_str().unwrap_or(id).into(),
            col: 0,
            tiles: ModelRc::new(VecModel::from(tiles)),
        });
    }
    load.rows = out.len();
    Ok(Rows { rows: out, since, load })
}

/// The poster of a game group tile (`games:nes`, `games:year:1983`).
fn group_art(id: &str) -> Image {
    let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(groups::WIDTH, groups::HEIGHT);
    buf.make_mut_bytes().copy_from_slice(&groups::art(id));
    Image::from_rgba8(buf)
}

fn tile_data(it: &Value, art: Option<Image>) -> TileData {
    TileData {
        id: it["id"].as_str().unwrap_or_default().into(),
        kind: it["kind"].as_str().unwrap_or_default().into(),
        title: it["title"].as_str().unwrap_or_default().into(),
        subtitle: it["label2"].as_str().unwrap_or_default().into(),
        has_art: art.is_some(),
        art: art.unwrap_or_default(),
        viewed: it["viewed"].as_bool().unwrap_or(false),
    }
}

/// Decoded pictures by item id.
type Pictures = std::collections::HashMap<String, Image>;

/// The pictures on the home screen.
fn pictures(ui: &App) -> Pictures {
    let rows = ui.get_rows();
    let tiles = rows.iter().flat_map(|r| r.tiles.iter().collect::<Vec<_>>());
    tiles.filter(|t| t.has_art).map(|t| (t.id.to_string(), t.art)).collect()
}

/// Where the focus goes in a reloaded row: it stays on the same title, or at the same place when
/// that title is gone. The start of a row stays the start, whatever is there now.
fn same_title(old: &[SharedString], new: &[SharedString], col: i32) -> i32 {
    if col <= 0 {
        return 0;
    }
    let found = old.get(col as usize).and_then(|id| new.iter().position(|n| n == id));
    found.map_or(col.min(new.len() as i32 - 1).max(0), |i| i as i32)
}

/// Swap in freshly loaded rows. The remote may be in use, so the focus stays where the viewer put it:
/// on the same row (matched by row id) and title.
fn set_rows_keep_cols(ui: &App, mut loaded: Rows) {
    let ids = |r: &RowData| r.tiles.iter().map(|t| t.id).collect::<Vec<_>>();
    let old: Vec<RowData> = ui.get_rows().iter().collect();
    let sel_row = ui.get_sel_row();
    let focused = usize::try_from(sel_row).ok().and_then(|i| old.get(i)).map(|r| r.id.clone());
    for r in loaded.rows.iter_mut() {
        if let Some(o) = old.iter().find(|o| o.id == r.id) {
            // The row in focus has its column in sel-col; `col` is where the other rows were left.
            let col = if focused.as_ref() == Some(&r.id) { ui.get_sel_col() } else { o.col };
            r.col = same_title(&ids(o), &ids(r), col);
        }
    }
    let same_row = loaded.rows.iter().position(|r| Some(&r.id) == focused.as_ref());
    let row = same_row.map_or(sel_row.min(loaded.rows.len() as i32 - 1), |i| i as i32);
    let col = usize::try_from(row).ok().map(|i| loaded.rows[i].col);
    set_rows(ui, loaded);
    ui.set_sel_row(row);
    if let Some(col) = col {
        ui.set_sel_col(col);
    }
}

/// Put loaded rows on the home screen and time them.
fn set_rows(ui: &App, loaded: Rows) {
    ui.set_rows(ModelRc::new(VecModel::from(loaded.rows)));
    shown_next_frame(ui, timing::Wait::Cards, loaded.since, loaded.load);
}

/// The raw row listing, to tell whether the library changed without fetching every row.
fn listing_sig(addr: &str) -> Option<String> {
    let (status, _, body) = get(addr, "/rows").ok()?;
    (status == 200).then(|| String::from_utf8_lossy(&body).into_owned())
}

/// Whether mediad answers. It starts once the NAS is mounted, which can be long after the screen shows
/// the last run's cards; choosing one before that says so instead of doing nothing.
fn library_ready(ui: &App, addr: &str) -> bool {
    match get(addr, "/health") {
        Ok(_) => true,
        Err(e) => {
            tracing::warn!(error = %e, "chosen before the library is ready");
            ui.invoke_say("The library isn't ready yet".into());
            false
        }
    }
}

fn state_dir() -> PathBuf {
    PathBuf::from(env_or("UI_STATE", "/tmp/appliance-ui"))
}

/// What the menu button should act on, given the current focus. Returns
/// `(id, season, label)` where `season = Some(n)` means the whole season `n` of
/// a show/channel, and `None` means the single movie/game/episode, or the whole
/// show/channel. `None` overall means nothing is menuable here.
fn menu_target(ui: &App) -> Option<(String, Option<i32>, String)> {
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
        let rows = ui.get_rows();
        let tile = rows
            .row_data(ui.get_sel_row() as usize)?
            .tiles
            .row_data(ui.get_sel_col() as usize)?;
        if ui.get_all_open() || matches!(tile.kind.as_str(), "all" | "group") {
            return None;
        }
        Some((tile.id.to_string(), None, tile.title.to_string()))
    }
}

/// A bare HTTP/1.0 POST with a JSON body; returns Ok on 2xx.
fn post_json(addr: &str, path: &str, body: &serde_json::Value) -> Result<(), String> {
    let mut s = TcpStream::connect(addr).map_err(|e| format!("cannot reach mediad at {addr}: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(10))).ok();
    let payload = body.to_string();
    write!(
        s,
        "POST {path} HTTP/1.0\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
        payload.len()
    )
    .map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).map_err(|e| e.to_string())?;
    let head = String::from_utf8_lossy(&raw)
        .split("\r\n\r\n")
        .next()
        .unwrap_or_default()
        .to_string();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or("malformed status line")?;
    if status >= 200 && status < 300 {
        Ok(())
    } else {
        Err(format!("{path}: HTTP {status}"))
    }
}

/// After a watched toggle, reload the rows (home) or reopen the page (detail) so
/// the ✓/progress marks reflect the change.
fn refresh_after_toggle(
    ui: &App,
    mediad: &str,
    page: &std::cell::RefCell<Option<Detail>>,
    cache_dir: &Path,
    cache: &Path,
    inproc: &bool,
    play: &str,
) {
    let _ = (inproc, play, cache_dir);
    let id = page.borrow().as_ref().map(|d| d.id.clone());
    if let Some(id) = id {
        // Only the watched/progress marks changed: swap in fresh data and patch the visible
        // tiles in place, keeping their already-decoded artwork (no image fetches or decodes).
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
            Err(e) => tracing::warn!(%id, error = %e, "cannot refresh the page after watched toggle"),
        }
    } else {
        match load_rows(mediad, cache, true, "watched mark", pictures(ui)) {
            Ok(rows) => set_rows_keep_cols(ui, rows),
            Err(e) => tracing::warn!(error = %e, "cannot reload rows after watched toggle"),
        }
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
                .map(|it| tile_data(it, None))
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

const TICK_RATE: u32 = 44_100;

/// A 30 ms decaying 1.8 kHz blip as 16-bit mono samples, so there is no sound asset to ship.
fn tick_samples() -> Vec<i16> {
    let n = TICK_RATE as usize * 30 / 1000;
    (0..n)
        .map(|i| {
            let t = i as f32 / TICK_RATE as f32;
            let s = (t * 1800.0 * std::f32::consts::TAU).sin() * (-t * 150.0).exp() * 0.2;
            (s * i16::MAX as f32) as i16
        })
        .collect()
}

fn open_tick_pcm(device: &str) -> Result<alsa::PCM, alsa::Error> {
    use alsa::pcm::{Access, Format, HwParams};
    let pcm = alsa::PCM::new(device, alsa::Direction::Playback, false)?;
    {
        let hw = HwParams::any(&pcm)?;
        hw.set_channels(1)?;
        hw.set_rate(TICK_RATE, alsa::ValueOr::Nearest)?;
        hw.set_format(Format::s16())?;
        hw.set_access(Access::RWInterleaved)?;
        pcm.hw_params(&hw)?;
    }
    Ok(pcm)
}

/// Plays the tick straight to ALSA (`UI_TICK_DEVICE`, default "default") from a thread that owns
/// the PCM. A tick that arrives while the previous one is still playing is dropped, so holding a
/// direction cannot pile them up. `UI_TICK=off` silences it.
fn tick_player() -> Option<impl FnMut()> {
    if env_or("UI_TICK", "on") == "off" {
        return None;
    }
    let device = env_or("UI_TICK_DEVICE", "default");
    let samples = tick_samples();
    let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
    std::thread::spawn(move || {
        let mut pcm: Option<alsa::PCM> = None;
        let mut warned = false;
        for () in rx {
            if playing() {
                continue;
            }
            if pcm.is_none() {
                match open_tick_pcm(&device) {
                    Ok(p) => pcm = Some(p),
                    Err(e) => {
                        if !std::mem::replace(&mut warned, true) {
                            tracing::warn!(%device, error = %e, "cannot open the sound device for the tick");
                        }
                        continue;
                    }
                }
            }
            let Some(p) = pcm.as_ref() else { continue };
            let played = p.io_i16().and_then(|io| io.writei(&samples)).and_then(|_| p.drain());
            if let Err(e) = played {
                let _ = p.try_recover(e, true);
            }
            // Closed after every tick: "default" is the TV's HDMI device itself, which only one
            // client can open, so holding it would lock the player out of its audio.
            pcm = None;
        }
    });
    Some(move || {
        let _ = tx.try_send(());
    })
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

/// Where the input watchers send what they read: a game controller's navigation, and a remote's
/// Back, Home and menu buttons (slot 0, 1, 2). The UI and the game menu each supply their own.
#[derive(Clone)]
struct Sink {
    nav: std::sync::Arc<dyn Fn(gamepad::Nav) + Send + Sync>,
    button: std::sync::Arc<dyn Fn(usize) + Send + Sync>,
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
    if let Some(mut tick) = tick_player() {
        ui.on_moved(move || tick());
    }
    let (nav_ui, button_ui) = (ui.as_weak(), ui.as_weak());
    watch_remote(Sink {
        nav: std::sync::Arc::new(move |nav| press_nav(&nav_ui, nav)),
        // Back, Home and menu again close the menu: the game resumes.
        button: std::sync::Arc::new(move |_| {
            let _ = button_ui.upgrade_in_event_loop(|ui| ui.invoke_resume());
        }),
    });
    ui.run()?;
    std::process::exit(CODE.load(std::sync::atomic::Ordering::SeqCst));
}

/// How often to ask for the rows until mediad has answered once, and after that.
const FIRST_ANSWER_POLL: Duration = Duration::from_millis(300);
const LIBRARY_POLL: Duration = Duration::from_secs(10);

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
    // This starts without waiting for mediad, which waits for the NAS. The rows of the last run are on
    // disk: paint those at once (no network, no downloads), then replace them with the live ones as
    // soon as mediad answers. With nothing saved, an empty screen until then.
    let cached = load_rows(&mediad, &cache, false, "start", Pictures::new()).ok().filter(|r| !r.rows.is_empty());
    let from_cache = cached.is_some();
    let rows = cached.unwrap_or_else(|| {
        load_rows(&mediad, &cache, true, "start", Pictures::new()).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "no rows yet: nothing saved and mediad does not answer");
            Rows { rows: Vec::new(), since: Instant::now(), load: timing::Load { why: "start".into(), source: "mediad", ..Default::default() } }
        })
    });
    tracing::info!(rows = rows.rows.len(), from_cache, "rows loaded");
    set_rows(&ui, rows);
    let (r, c) = restore_focus();
    ui.set_sel_row(r.max(0));
    ui.set_sel_col(c.max(0));

    // Ask mediad often until it first answers, so its rows replace the saved ones right away. Then it
    // scans in the background (new downloads arrive later), so keep checking, less often: when its row
    // listing changes, reload the rows.
    let seen = std::cell::RefCell::new(if from_cache { None } else { listing_sig(&mediad) });
    let asked = std::cell::Cell::new(Instant::now());
    let refresh = slint::Timer::default();
    {
        let (weak, mediad, cache) = (ui.as_weak(), mediad.clone(), cache.clone());
        refresh.start(slint::TimerMode::Repeated, FIRST_ANSWER_POLL, move || {
            let Some(ui) = weak.upgrade() else { return };
            let first = seen.borrow().is_none();
            if !first && asked.get().elapsed() < LIBRARY_POLL {
                return;
            }
            asked.set(Instant::now());
            let Some(sig) = listing_sig(&mediad) else { return };
            if seen.borrow().as_ref() == Some(&sig) {
                return;
            }
            match load_rows(&mediad, &cache, true, if first { "start" } else { "library changed" }, pictures(&ui)) {
                Ok(rows) => {
                    tracing::info!(rows = rows.rows.len(), "{}", if first { "rows refreshed from mediad" } else { "rows refreshed" });
                    set_rows_keep_cols(&ui, rows);
                    *seen.borrow_mut() = Some(sig);
                }
                Err(e) => tracing::warn!(error = %e, "cannot refresh rows"),
            }
        });
    }

    if let Some(mut tick) = tick_player() {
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
    // The page being shown, kept so season tabs can switch without another round trip.
    let page: std::rc::Rc<std::cell::RefCell<Option<Detail>>> = Default::default();
    let remember_page = |id: &str, season: i32, ep: i32| {
        let _ = std::fs::write(state_dir().join("detail"), format!("{id} {season} {ep}"));
    };

    {
        let (weak, page, mediad, cache_dir) = (ui.as_weak(), page.clone(), mediad.clone(), cache.join("episodes"));
        ui.on_season_changed(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(d) = page.borrow().as_ref() {
                set_season(&ui, &mediad, d, idx as usize, &cache_dir, timing::Wait::Season, Instant::now(), Duration::ZERO);
                ui.set_sel_ep(0);
            }
        });
    }
    {
        let (weak, page) = (ui.as_weak(), page.clone());
        ui.on_back(move || {
            let Some(ui) = weak.upgrade() else { return };
            applog::debug!("back to the home screen");
            let _ = std::fs::remove_file(state_dir().join("detail"));
            *page.borrow_mut() = None;
            ui.set_detail(false);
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
            tracing::info!(episode = %ep.id, title = %ep.title, "episode chosen");
            if let Some(d) = page.borrow().as_ref() {
                remember_page(&d.id, ui.get_sel_season(), i);
            }
            begin_launch(&ui, ep.id.as_str(), inproc, &play);
        });
    }
    {
        let (page, mediad_c, cache_dir, play, cache_c) = (page.clone(), mediad.clone(), cache.join("episodes"), play.clone(), cache.clone());
        // Open a show/channel page, or start the movie/game/video.
        let choose = std::rc::Rc::new(move |ui: &App, tile: &TileData| {
            if !library_ready(ui, &mediad_c) {
                return;
            }
            if tile.kind == "group" {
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
            if matches!(tile.kind.as_str(), "all" | "group") {
                if !library_ready(&ui, &mediad) {
                    return;
                }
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

    // The watched-toggle menu. Pressing menu on a highlighted tile or an episode
    // (or a season tab) opens a one-entry menu: "Mark watched"/"Mark unwatched",
    // decided by the target's current watched state. Shows and seasons are
    // groupings: a show is watched when all its episodes are.
    {
        let (weak, mediad, page, cache_dir, cache, inproc, play) = (
            ui.as_weak(),
            mediad.clone(),
            page.clone(),
            cache.join("episodes"),
            cache.clone(),
            inproc,
            play.clone(),
        );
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
                if !library_ready(&ui, &mediad) {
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
                ui.set_menu_action(if watched { "Mark unwatched".into() } else { "Mark watched".into() });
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
            move || {
                let Some(ui) = weak.upgrade() else { return };
                let Some((id, season, _)) = menu_target(&ui) else { return };
                let watching = ui.get_menu_action().as_str().starts_with("Mark watched");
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
                refresh_after_toggle(&ui, &mediad, &page, &cache_dir, &cache, &inproc, &play);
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
        let (nav_ui, button_ui) = (ui.as_weak(), ui.as_weak());
        watch_remote(Sink {
            nav: std::sync::Arc::new(move |nav| press_nav(&nav_ui, nav)),
            // Back, Home and the menu button of a remote (slot 0, 1, 2).
            button: std::sync::Arc::new(move |slot| {
                let _ = button_ui.upgrade_in_event_loop(move |ui| match slot {
                    0 => ui.invoke_go_back(),
                    1 => ui.invoke_go_home(),
                    _ => ui.invoke_menu(),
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
mod update_tests {
    use super::*;

    #[test]
    fn the_focus_stays_on_its_title_when_a_row_is_reloaded() {
        let ids = |s: &str| s.split_whitespace().map(SharedString::from).collect::<Vec<_>>();
        // A new episode came first in the row.
        assert_eq!(same_title(&ids("a b c"), &ids("new a b c"), 2), 3);
        // Nothing was moved yet: stay at the start, on the new title.
        assert_eq!(same_title(&ids("a b c"), &ids("new a b c"), 0), 0);
        // The title was watched and left the row.
        assert_eq!(same_title(&ids("a b c"), &ids("a c"), 1), 1);
        assert_eq!(same_title(&ids("a b c"), &ids("a b"), 2), 1);
        assert_eq!(same_title(&ids("a b c"), &[], 2), 0);
    }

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
