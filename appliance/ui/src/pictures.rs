//! Posters for the home rows and thumbnails for the pages, decoded off the UI thread.
//!
//! Decoding every poster takes a couple of seconds, which used to come before the first frame. Now
//! only the posters of the tiles that are on the screen at first are decoded before it, on a few
//! threads; the rest follow in the background and appear as they are ready. A poster never changes
//! under its id, so once decoded it is kept, and reloading the rows decodes nothing again.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use slint::{Image, Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer};

/// Tiles of a row, and rows, that are on the screen before anything scrolls.
const FIRST_TILES: usize = 9;
const FIRST_ROWS: usize = 3;
/// Decoding threads: one core of the NUC's four stays free for the UI and mediad.
const THREADS: usize = 3;

/// Whether the tile is on the screen when the home screen opens.
pub fn at_first(row: usize, col: usize) -> bool {
    row < FIRST_ROWS && col < FIRST_TILES
}

/// A decoded picture that can cross threads (`slint::Image` cannot).
#[derive(Clone)]
pub enum Pixels {
    Rgb(SharedPixelBuffer<Rgb8Pixel>),
    Rgba(SharedPixelBuffer<Rgba8Pixel>),
}

impl Pixels {
    pub fn into_image(self) -> Image {
        match self {
            Pixels::Rgb(b) => Image::from_rgb8(b),
            Pixels::Rgba(b) => Image::from_rgba8(b),
        }
    }
}

/// Decode a picture file; its bytes decide the format, not its name.
pub fn decode(file: &Path) -> Result<Pixels, String> {
    let picture = image::ImageReader::open(file)
        .and_then(|r| r.with_guessed_format())
        .map_err(|e| e.to_string())?
        .decode()
        .map_err(|e| e.to_string())?;
    Ok(if picture.color().has_alpha() {
        let p = picture.into_rgba8();
        Pixels::Rgba(SharedPixelBuffer::clone_from_slice(p.as_raw(), p.width(), p.height()))
    } else {
        let p = picture.into_rgb8();
        Pixels::Rgb(SharedPixelBuffer::clone_from_slice(p.as_raw(), p.width(), p.height()))
    })
}

/// The cached file of a poster, whatever its format.
pub fn on_disk(cache: &Path, id: &str) -> Option<PathBuf> {
    ["jpg", "png", "webp"].iter().map(|ext| cache.join(format!("{id}.{ext}"))).find(|f| f.exists())
}

thread_local! {
    /// Posters decoded so far. Only the UI thread sets pictures.
    static DECODED: RefCell<HashMap<String, Image>> = RefCell::new(HashMap::new());
}

pub fn decoded(id: &str) -> Option<Image> {
    DECODED.with_borrow(|d| d.get(id).cloned())
}

/// Keep a decoded poster; returns it ready to show.
pub fn keep(id: &str, pixels: Pixels) -> Image {
    let image = pixels.into_image();
    DECODED.with_borrow_mut(|d| d.insert(id.to_string(), image.clone()));
    image
}

/// Drop a picture from memory and disk: the title has another one now.
pub fn forget(cache: &Path, id: &str) {
    DECODED.with_borrow_mut(|d| d.remove(id));
    while let Some(file) = on_disk(cache, id) {
        if let Err(e) = std::fs::remove_file(&file) {
            tracing::warn!(file = %file.display(), error = %e, "cannot remove an old picture");
            return;
        }
    }
}

/// Run `job` for every item on a few threads and wait for them all.
fn in_parallel<T: Sync>(items: &[T], job: impl Fn(&T) + Sync) {
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..THREADS.min(items.len()) {
            s.spawn(|| {
                while let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
                    job(item);
                }
            });
        }
    });
}

/// Decode the posters of `ids` that are on disk and keep them; returns how many.
pub fn decode_now(cache: &Path, ids: &[String]) -> usize {
    let done = Mutex::new(Vec::new());
    in_parallel(ids, |id| {
        let Some(file) = on_disk(cache, id) else { return };
        match decode(&file) {
            Ok(p) => done.lock().unwrap().push((id.clone(), p)),
            Err(e) => tracing::warn!(file = %file.display(), error = %e, "cannot decode an image"),
        }
    });
    let done = done.into_inner().unwrap();
    let n = done.len();
    for (id, p) in done {
        keep(&id, p);
    }
    n
}

/// What a background run did with one poster.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Tally {
    pub from_disk: usize,
    pub fetched: usize,
    pub missing: usize,
}

/// What a background run is for. A newer run of a kind stops the older one, as it covers what that
/// had left; a page and the home rows do not stop each other.
#[derive(Clone, Copy)]
pub enum For {
    Home,
    Page,
}

/// Number of the newest background run of each kind.
static RUNS: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// Get the pictures of `ids` on background threads, in order: from disk, or else through `fetch`,
/// which downloads one into the cache and returns its file. `ready` gets each picture and `end` the
/// tally, both on the background threads; a run overtaken by a newer one never reaches `end`.
pub fn decode_later(
    what: For,
    cache: PathBuf,
    ids: Vec<String>,
    fetch: impl Fn(&str) -> Option<PathBuf> + Send + Sync + 'static,
    ready: impl Fn(String, Pixels) + Send + Sync + 'static,
    end: impl FnOnce(Tally) + Send + 'static,
) {
    let newest = &RUNS[what as usize];
    let run = newest.fetch_add(1, Ordering::SeqCst) + 1;
    if ids.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        let tally = Mutex::new(Tally::default());
        in_parallel(&ids, |id| {
            if newest.load(Ordering::SeqCst) != run {
                return;
            }
            let from_disk = on_disk(&cache, id).and_then(|f| decode(&f).ok());
            let was_on_disk = from_disk.is_some();
            let pixels = from_disk.or_else(|| {
                let file = fetch(id)?;
                decode(&file).map_err(|e| tracing::warn!(file = %file.display(), error = %e, "cannot decode an image")).ok()
            });
            let mut t = tally.lock().unwrap();
            match (&pixels, was_on_disk) {
                (None, _) => t.missing += 1,
                (_, true) => t.from_disk += 1,
                (_, false) => t.fetched += 1,
            }
            drop(t);
            if let Some(p) = pixels {
                ready(id.clone(), p);
            }
        });
        if newest.load(Ordering::SeqCst) == run {
            end(tally.into_inner().unwrap());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    fn cache(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ui-pictures-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn png(file: &Path) {
        image::RgbImage::from_pixel(4, 6, image::Rgb([200, 10, 10])).save_with_format(file, image::ImageFormat::Png).unwrap();
    }

    // One test: runs overtake each other through the shared RUNS counters, so they must not overlap.
    #[test]
    fn posters_are_decoded_kept_and_fetched_when_missing() {
        let dir = cache("all");
        // A PNG named .jpg, as channel avatars are.
        png(&dir.join("a.jpg"));
        std::fs::write(dir.join("broken.jpg"), b"not a picture").unwrap();

        assert_eq!(decode_now(&dir, &["a".into(), "broken".into(), "absent".into()]), 1);
        assert_eq!(decoded("a").unwrap().size().height, 6);
        assert!(decoded("broken").is_none() && decoded("absent").is_none());

        let (tx, rx) = channel();
        let (end_tx, end_rx) = channel();
        let to = dir.clone();
        decode_later(
            For::Home,
            dir.clone(),
            vec!["a".into(), "b".into(), "gone".into()],
            move |id| (id == "b").then(|| { let f = to.join("b.png"); png(&f); f }),
            move |id, _| tx.send(id).unwrap(),
            move |t| end_tx.send(t).unwrap(),
        );
        assert_eq!(end_rx.recv_timeout(Duration::from_secs(10)).unwrap(), Tally { from_disk: 1, fetched: 1, missing: 1 });
        let mut got: Vec<_> = rx.iter().collect();
        got.sort();
        assert_eq!(got, ["a", "b"]);

        // A newer run (even one with nothing to do) stops the older one before its end.
        let (end_tx, end_rx) = channel();
        let (started_tx, started_rx) = channel();
        let (go_tx, go_rx) = channel::<()>();
        let go_rx = Mutex::new(go_rx);
        decode_later(
            For::Home,
            dir.clone(),
            vec!["slow".into()],
            move |_| { started_tx.send(()).unwrap(); let _ = go_rx.lock().unwrap().recv(); None },
            |_, _| {},
            move |t| { let _ = end_tx.send(t); },
        );
        started_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        decode_later(For::Home, dir.clone(), Vec::new(), |_| None, |_, _| {}, |_| {});
        go_tx.send(()).unwrap();
        assert!(end_rx.recv_timeout(Duration::from_secs(10)).is_err());

        // A page's run leaves the home rows' run alone.
        let (end_tx, end_rx) = channel();
        let (started_tx, started_rx) = channel();
        let (go_tx, go_rx) = channel::<()>();
        let go_rx = Mutex::new(go_rx);
        decode_later(
            For::Home,
            dir.clone(),
            vec!["slow".into()],
            move |_| { started_tx.send(()).unwrap(); let _ = go_rx.lock().unwrap().recv(); None },
            |_, _| {},
            move |t| { let _ = end_tx.send(t); },
        );
        started_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        decode_later(For::Page, dir.clone(), Vec::new(), |_| None, |_, _| {}, |_| {});
        go_tx.send(()).unwrap();
        assert_eq!(end_rx.recv_timeout(Duration::from_secs(10)).unwrap().missing, 1);
        // A title that got another picture forgets the old one, in memory and on disk.
        forget(&dir, "a");
        assert!(decoded("a").is_none() && on_disk(&dir, "a").is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn only_the_tiles_on_the_screen_come_first() {
        assert!(at_first(0, 0) && at_first(2, 8));
        assert!(!at_first(3, 0) && !at_first(0, 9));
    }
}
