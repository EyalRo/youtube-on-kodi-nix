//! Details and "Fix match", with a stand-in for `curl` that answers from a folder.
//! One test in a file of its own: it puts the stand-in on this process's PATH.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use mediad::{AppState, router};
use scanner::ReleaseDb;
use serde_json::{Value, json};
use store::Store;
use tower::ServiceExt;

/// `curl` as artsync calls it: the address comes on stdin. Answers with the file whose name is in it.
const CURL: &str = r#"#!/bin/sh
read -r line
for f in "$FAKE_WEB"/*; do
    case "$line" in *"$(basename "$f")"*) cat "$f"; exit 0;; esac
done
echo "curl: (22) 404 for $line" >&2
exit 22
"#;

fn write(root: &Path, rel: &str, body: impl AsRef<[u8]>) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

async fn call(app: &axum::Router, method: &str, uri: &str, body: Value) -> (StatusCode, Vec<u8>) {
    let req = Request::builder().method(method).uri(uri).header("content-type", "application/json");
    let resp = app.clone().oneshot(req.body(Body::from(body.to_string())).unwrap()).await.unwrap();
    (resp.status(), axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap().to_vec())
}

async fn ask(app: &axum::Router, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let (s, b) = call(app, method, uri, body).await;
    (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

#[tokio::test]
async fn details_are_looked_up_and_a_wrong_match_is_fixed() {
    let dir = tempfile::tempdir().unwrap();
    let (media, web, art) = (dir.path().join("media"), dir.path().join("web"), dir.path().join("art"));
    fs::create_dir_all(&art).unwrap();
    write(&media, "tv/Shogun/Shogun S01E01.mkv", "x");
    write(&media, "youtube/Chan/2024-01-01 - Video [abcdefgh].mkv", "x");
    // TVmaze lists the 1980 series first; the library has the new one.
    let show = |id: i64, year: &str| {
        json!({ "id": id, "name": "Shogun", "premiered": format!("{year}-02-27"), "summary": format!("<p>Made in {year}.</p>"),
            "rating": { "average": 8.5 }, "genres": ["Drama"], "image": { "original": format!("https://static.tvmaze.com/{id}-poster") },
            "_embedded": { "cast": [{ "person": { "name": "Someone" }, "character": { "name": "Blackthorne" } }] } })
    };
    write(&web, "q=Shogun", json!([{ "show": show(1, "1980") }, { "show": show(2, "2024") }]).to_string());
    write(&web, "q=nothing%20here", "[]");
    write(&web, "1?embed=cast", show(1, "1980").to_string());
    write(&web, "2?embed=cast", show(2, "2024").to_string());
    write(&web, "2-poster", b"\x89PNG new");
    let bin = dir.path().join("bin");
    write(&bin, "curl", CURL);
    fs::set_permissions(bin.join("curl"), fs::Permissions::from_mode(0o755)).unwrap();
    // SAFETY: the only test in this process, before anything else runs in it.
    unsafe {
        std::env::set_var("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()));
        std::env::set_var("FAKE_WEB", &web);
    }

    let state = AppState::new(Store::open_in_memory().unwrap(), media, ReleaseDb::empty()).with_art_cache(art.clone());
    state.rescan().unwrap();
    let app = router(state.clone());
    let none = Value::Null;
    let id = |row: &Value| row["items"][0]["id"].as_str().unwrap().to_string();
    let show_id = id(&ask(&app, "GET", "/rows/tvshows", none.clone()).await.1);
    let channel_id = id(&ask(&app, "GET", "/rows/channels", none.clone()).await.1);

    // Not looked up yet: says so at once. Then looked up on request, by title.
    let uri = format!("/items/{show_id}/details");
    let (s, v) = ask(&app, "GET", &uri, none.clone()).await;
    assert_eq!((s, &v["details"], v["item"]["title"].as_str()), (StatusCode::OK, &Value::Null, Some("Shogun")));
    let (s, v) = ask(&app, "POST", &uri, none.clone()).await;
    assert_eq!((s, v["details"]["summary"].as_str()), (StatusCode::OK, Some("Made in 1980.")));
    // The posters and thumbnails artsync fetched for that match.
    let ep = ask(&app, "GET", &format!("/items/{show_id}"), none.clone()).await.1["episodes"][0]["id"].as_str().unwrap().to_string();
    write(&art, &format!("{show_id}.jpg"), "old poster");
    write(&art, &format!("{ep}.jpg"), "old thumbnail");
    state.rescan().unwrap();
    assert_eq!(call(&app, "GET", &format!("/items/{show_id}/art"), none.clone()).await.1, b"old poster");

    // Both are offered, and choosing the other one replaces everything the first had brought.
    let (s, v) = ask(&app, "GET", &format!("/items/{show_id}/matches"), none.clone()).await;
    assert_eq!((s, v["query"].as_str(), v["matches"].as_array().unwrap().len()), (StatusCode::OK, Some("Shogun"), 2));
    assert_eq!(v["matches"][1]["year"], 2024);
    let (s, v) = ask(&app, "POST", &format!("/items/{show_id}/match"), json!({ "source": "tvmaze", "source_id": "2" })).await;
    assert_eq!((s, v["details"]["summary"].as_str()), (StatusCode::OK, Some("Made in 2024.")));
    assert_eq!(call(&app, "GET", &format!("/items/{show_id}/art"), none.clone()).await.1, b"\x89PNG new");
    let (_, v) = ask(&app, "GET", &format!("/items/{show_id}"), none.clone()).await;
    assert_eq!(v["episodes"][0]["has_art"], false, "the thumbnail was the other show's");
    // It stays that way after a scan, and no lookup replaces it.
    state.rescan().unwrap();
    assert_eq!(call(&app, "GET", &format!("/items/{show_id}/art"), none.clone()).await.1, b"\x89PNG new");
    let (_, v) = ask(&app, "POST", &uri, none.clone()).await;
    assert_eq!(v["details"]["source_id"], "2");

    // Typed words are searched as they are; a source in trouble is told apart from no results.
    let (s, v) = ask(&app, "GET", &format!("/items/{show_id}/matches?q=nothing%20here"), none.clone()).await;
    assert_eq!((s, &v["matches"]), (StatusCode::OK, &json!([])));
    assert_eq!(ask(&app, "GET", &format!("/items/{show_id}/matches?q=down"), none.clone()).await.0, StatusCode::BAD_GATEWAY);
    let bad = json!({ "source": "tvmaze", "source_id": "../2" });
    assert_eq!(ask(&app, "POST", &format!("/items/{show_id}/match"), bad).await.0, StatusCode::BAD_GATEWAY);
    assert_eq!(ask(&app, "GET", &uri, none.clone()).await.1["details"]["source_id"], "2", "a failed change changes nothing");

    // A channel has no details.
    assert_eq!(ask(&app, "GET", &format!("/items/{channel_id}/details"), none).await.0, StatusCode::NOT_FOUND);
}
