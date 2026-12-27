//! What a movie or show is about: summary, cast, rating, and which entry of the source it was
//! matched to, so a wrong match can be corrected ("Fix match" on the TV).
//!
//! With a TMDB key everything comes from TMDB. Without one shows come from TVmaze, and movies from
//! Wikipedia, with their cast and rating from Wikidata. A title's details are kept in the art cache
//! as `<item id>.info.json`; a match the viewer chose is `pinned` there and never replaced by an
//! automatic one, and its poster (`<item id>.match.<ext>`) goes before any other.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Item, age_under, fetch, fetch_polite, percent_encode, picture_ext, same_title, split_year, tmdb_get};

/// How many names of a cast are kept.
const CAST: usize = 10;
/// How many results a search offers.
const OFFERED: usize = 10;
const PICTURES: [&str; 3] = ["jpg", "png", "webp"];

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Person {
    pub name: String,
    /// The character; empty when the source does not say.
    pub role: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Rating {
    /// As the source writes it: "8.1/10", "93%".
    pub score: String,
    pub by: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Details {
    /// "tmdb", "tvmaze" or "wikipedia", and the entry's id there.
    pub source: String,
    pub source_id: String,
    pub title: String,
    pub year: Option<i32>,
    pub summary: String,
    pub genres: Vec<String>,
    pub minutes: Option<i64>,
    pub rating: Option<Rating>,
    pub cast: Vec<Person>,
    pub poster: Option<String>,
    /// The viewer chose this match.
    #[serde(default)]
    pub pinned: bool,
}

/// One search result to choose from.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Candidate {
    pub source: String,
    pub source_id: String,
    pub title: String,
    pub year: Option<i32>,
    /// A line that tells it from the others.
    pub about: String,
}

/// How to reach the sources.
#[derive(Clone, Copy)]
pub struct Net<'a> {
    pub tmdb_key: Option<&'a str>,
    /// Keep to every source's pace and wait out a refusal. Off while someone waits at the TV.
    pub patient: bool,
}

impl Net<'_> {
    fn json(&self, url: &str) -> Result<Value, String> {
        serde_json::from_slice(&self.bytes(url)?).map_err(|e| e.to_string())
    }

    fn bytes(&self, url: &str) -> Result<Vec<u8>, String> {
        if self.patient { fetch_polite(url, None) } else { fetch(url, None) }
    }
}

// ---- reading the sources --------------------------------------------------------------------

fn text(v: &Value) -> String {
    v.as_str().unwrap_or_default().trim().to_string()
}

/// The year a date ("1979-05-25") starts with.
fn year_of(date: &Value) -> Option<i32> {
    date.as_str()?.get(..4)?.parse().ok()
}

/// The first year (1880 to 2099) that stands by itself in a text.
fn year_in(s: &str) -> Option<i32> {
    s.split(|c: char| !c.is_ascii_digit())
        .filter(|w| w.len() == 4)
        .filter_map(|w| w.parse().ok())
        .find(|y| (1880..2100).contains(y))
}

/// The first sentence or so, for a line in a list.
fn short(s: &str, max: usize) -> String {
    let one_line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= max {
        return one_line;
    }
    let cut: String = one_line.chars().take(max).collect();
    format!("{}…", cut.rsplit_once(' ').map_or(cut.as_str(), |(head, _)| head))
}

/// TVmaze writes its summaries in HTML.
fn strip_html(s: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in s.replace("</p>", " ").replace("<br", " <br").chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    for (code, c) in [("&nbsp;", " "), ("&quot;", "\""), ("&#39;", "'"), ("&#039;", "'"), ("&lt;", "<"), ("&gt;", ">"), ("&amp;", "&")] {
        out = out.replace(code, c);
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn names(list: &Value) -> Vec<String> {
    list.as_array().into_iter().flatten().map(|g| text(&g["name"])).filter(|n| !n.is_empty()).collect()
}

fn tmdb_candidates(body: &Value) -> Vec<Candidate> {
    let results = body["results"].as_array().into_iter().flatten();
    results
        .filter_map(|r| {
            Some(Candidate {
                source: "tmdb".into(),
                source_id: r["id"].as_i64()?.to_string(),
                title: r["title"].as_str().or(r["name"].as_str())?.to_string(),
                year: year_of(&r["release_date"]).or(year_of(&r["first_air_date"])),
                about: short(&text(&r["overview"]), 160),
            })
        })
        .take(OFFERED)
        .collect()
}

fn tmdb_details(v: &Value) -> Details {
    let votes = v["vote_count"].as_i64().unwrap_or(0);
    Details {
        source: "tmdb".into(),
        source_id: v["id"].as_i64().unwrap_or_default().to_string(),
        title: v["title"].as_str().or(v["name"].as_str()).unwrap_or_default().to_string(),
        year: year_of(&v["release_date"]).or(year_of(&v["first_air_date"])),
        summary: text(&v["overview"]),
        genres: names(&v["genres"]),
        minutes: v["runtime"].as_i64().or(v["episode_run_time"][0].as_i64()).filter(|m| *m > 0),
        rating: v["vote_average"]
            .as_f64()
            .filter(|_| votes > 0)
            .map(|r| Rating { score: format!("{r:.1}/10"), by: "TMDB".into() }),
        cast: v["credits"]["cast"]
            .as_array()
            .into_iter()
            .flatten()
            .take(CAST)
            .map(|p| Person { name: text(&p["name"]), role: text(&p["character"]) })
            .collect(),
        poster: v["poster_path"].as_str().map(|p| format!("https://image.tmdb.org/t/p/w500{p}")),
        pinned: false,
    }
}

fn tvmaze_candidates(body: &Value) -> Vec<Candidate> {
    let shows = body.as_array().into_iter().flatten().map(|r| &r["show"]);
    shows
        .filter_map(|s| {
            let place = s["network"]["name"].as_str().or(s["webChannel"]["name"].as_str());
            let summary = strip_html(s["summary"].as_str().unwrap_or_default());
            Some(Candidate {
                source: "tvmaze".into(),
                source_id: s["id"].as_i64()?.to_string(),
                title: s["name"].as_str()?.to_string(),
                year: year_of(&s["premiered"]),
                about: short(&[place.unwrap_or_default(), &summary].map(str::trim).into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join(" · "), 160),
            })
        })
        .take(OFFERED)
        .collect()
}

fn tvmaze_details(v: &Value) -> Details {
    Details {
        source: "tvmaze".into(),
        source_id: v["id"].as_i64().unwrap_or_default().to_string(),
        title: text(&v["name"]),
        year: year_of(&v["premiered"]),
        summary: strip_html(v["summary"].as_str().unwrap_or_default()),
        genres: v["genres"].as_array().into_iter().flatten().map(text).collect(),
        minutes: v["averageRuntime"].as_i64().or(v["runtime"].as_i64()),
        rating: v["rating"]["average"].as_f64().map(|r| Rating { score: format!("{r:.1}/10"), by: "TVmaze".into() }),
        cast: v["_embedded"]["cast"]
            .as_array()
            .into_iter()
            .flatten()
            .take(CAST)
            .map(|c| Person { name: text(&c["person"]["name"]), role: text(&c["character"]["name"]) })
            .collect(),
        poster: v["image"]["original"].as_str().map(str::to_string),
        pinned: false,
    }
}

/// A Wikipedia title without its "(1979 film)".
fn plain_title(title: &str) -> &str {
    title.split(" (").next().unwrap_or(title)
}

/// Articles about films. When none says it is about one, all of them: better a long list than
/// nothing to choose from.
fn wikipedia_candidates(body: &Value) -> Vec<Candidate> {
    let mut pages: Vec<&Value> = body["query"]["pages"].as_object().into_iter().flat_map(|m| m.values()).collect();
    pages.sort_by_key(|p| p["index"].as_i64().unwrap_or(i64::MAX));
    let all: Vec<(bool, Candidate)> = pages
        .into_iter()
        .filter_map(|p| {
            let title = p["title"].as_str()?;
            let about = text(&p["description"]);
            let film = format!("{title} {about}").to_lowercase();
            let film = ["film", "movie"].iter().any(|w| film.contains(w)) && !film.contains("filmography");
            let candidate = Candidate {
                source: "wikipedia".into(),
                source_id: p["pageid"].as_i64()?.to_string(),
                title: plain_title(title).to_string(),
                year: year_in(&about).or(year_in(title)),
                about: if about.is_empty() { title.to_string() } else { about },
            };
            Some((film, candidate))
        })
        .collect();
    let any = all.iter().any(|(film, _)| *film);
    all.into_iter().filter(|(film, _)| *film || !any).map(|(_, c)| c).take(OFFERED).collect()
}

/// The statements of a Wikidata property that still hold.
fn claims<'a>(entity: &'a Value, property: &str) -> impl Iterator<Item = &'a Value> {
    entity["claims"][property].as_array().into_iter().flatten().filter(|c| c["rank"] != "deprecated")
}

fn item_id(snak: &Value) -> Option<String> {
    snak["datavalue"]["value"]["id"].as_str().map(str::to_string)
}

/// The Wikidata items named in a film's entry, whose labels `wikidata_details` needs: genres (P136),
/// cast (P161) with their characters (P453), and who scored it (P447 of P444).
fn wikidata_items(entity: &Value) -> Vec<String> {
    let mut ids: Vec<String> = claims(entity, "P136").take(4).filter_map(|c| item_id(&c["mainsnak"])).collect();
    ids.extend(claims(entity, "P444").take(12).filter_map(|c| item_id(&c["qualifiers"]["P447"][0])));
    for c in claims(entity, "P161").take(CAST) {
        ids.extend(item_id(&c["mainsnak"]));
        ids.extend(item_id(&c["qualifiers"]["P453"][0]));
    }
    let mut seen = std::collections::HashSet::new();
    ids.retain(|id| seen.insert(id.clone()));
    ids.truncate(50); // the most one request takes
    ids
}

/// Add what Wikidata knows about a film: genres, length, cast and a score.
fn wikidata_details(entity: &Value, labels: &Value, out: &mut Details) {
    let label = |id: Option<String>| -> Option<String> {
        let l = &labels["entities"][&id?]["labels"];
        l["en"]["value"].as_str().or(l["mul"]["value"].as_str()).map(str::to_string)
    };
    out.genres = claims(entity, "P136")
        .take(4)
        .filter_map(|c| label(item_id(&c["mainsnak"])))
        .map(|g| g.trim_end_matches(" film").to_string())
        .collect();
    out.cast = claims(entity, "P161")
        .take(CAST)
        .filter_map(|c| {
            let role = label(item_id(&c["qualifiers"]["P453"][0]));
            Some(Person { name: label(item_id(&c["mainsnak"]))?, role: role.unwrap_or_default() })
        })
        .collect();
    out.minutes = claims(entity, "P2047").find_map(|c| {
        let v = &c["mainsnak"]["datavalue"]["value"];
        let n: f64 = v["amount"].as_str()?.parse().ok()?;
        // Minutes, unless the unit is the second.
        let minutes = if v["unit"].as_str().is_some_and(|u| u.ends_with("/Q11574")) { n / 60.0 } else { n };
        (minutes >= 1.0).then_some(minutes.round() as i64)
    });
    if out.year.is_none() {
        out.year = claims(entity, "P577").find_map(|c| c["mainsnak"]["datavalue"]["value"]["time"].as_str()?.get(1..5)?.parse().ok());
    }
    // An average out of ten says most; then the share of good reviews; then whatever there is.
    out.rating = claims(entity, "P444")
        .filter_map(|c| {
            let score = text(&c["mainsnak"]["datavalue"]["value"]);
            let by = label(item_id(&c["qualifiers"]["P447"][0]))?;
            let rank = if score.ends_with("/10") { 0 } else if score.ends_with('%') { 1 } else { 2 };
            (!score.is_empty()).then_some((rank, Rating { score, by }))
        })
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, r)| r);
}

// ---- asking them ----------------------------------------------------------------------------

/// A release name ("Alien.1979.1080p.BluRay") cut down to the title and the year in it; a tidy
/// folder name ("Alien (1979)") likewise.
pub fn clean_title(name: &str) -> (String, Option<i32>) {
    let (title, year) = split_year(name);
    if let Some(y) = year {
        return (title, y.parse().ok());
    }
    let spaced = if title.contains(' ') { title.clone() } else { title.replace(['.', '_'], " ") };
    let mut kept: Vec<&str> = Vec::new();
    for word in spaced.split_whitespace() {
        let bare = word.trim_matches(|c: char| "()[]".contains(c)).to_lowercase();
        let junk = ["2160p", "1080p", "720p", "480p", "4k", "bluray", "web-dl", "webrip", "hdtv", "dvdrip", "x264", "x265", "h264", "hevc", "remux"];
        // The year ends the title, unless the title starts with it ("2001 A Space Odyssey").
        if !kept.is_empty() && (junk.contains(&bare.as_str()) || (bare.len() == 4 && year_in(&bare).is_some() && spaced != title)) {
            return (kept.join(" "), year_in(&bare));
        }
        kept.push(word);
    }
    (kept.join(" "), None)
}

/// Titles that match `query`, best first. `kind` is "movie" or "show".
pub fn search(net: Net, kind: &str, query: &str, year: Option<i32>) -> Result<Vec<Candidate>, String> {
    let q = percent_encode(query);
    if let Some(key) = net.tmdb_key {
        let what = if kind == "movie" { "movie" } else { "tv" };
        let mut found = Vec::new();
        if let (Some(y), "movie") = (year, what) {
            found = tmdb_candidates(&tmdb_get(key, &format!("search/movie?query={q}&year={y}"))?);
        }
        if found.is_empty() {
            found = tmdb_candidates(&tmdb_get(key, &format!("search/{what}?query={q}"))?);
        }
        return Ok(found);
    }
    if kind != "movie" {
        return Ok(tvmaze_candidates(&net.json(&format!("https://api.tvmaze.com/search/shows?q={q}"))?));
    }
    let words = percent_encode(&year.map_or(format!("{query} film"), |y| format!("{query} {y} film")));
    Ok(wikipedia_candidates(&net.json(&format!(
        "https://en.wikipedia.org/w/api.php?action=query&format=json&generator=search&gsrlimit={OFFERED}&gsrsearch={words}&prop=description"
    ))?))
}

/// Everything about one entry of a source.
pub fn fetch_details(net: Net, kind: &str, source: &str, source_id: &str) -> Result<Details, String> {
    if source_id.is_empty() || !source_id.bytes().all(|b| b.is_ascii_digit()) {
        return Err("not an id".into());
    }
    match (source, net.tmdb_key) {
        ("tmdb", Some(key)) => {
            let what = if kind == "movie" { "movie" } else { "tv" };
            Ok(tmdb_details(&tmdb_get(key, &format!("{what}/{source_id}?append_to_response=credits"))?))
        }
        ("tvmaze", _) => Ok(tvmaze_details(&net.json(&format!("https://api.tvmaze.com/shows/{source_id}?embed=cast"))?)),
        ("wikipedia", _) => wikipedia_details(net, source_id),
        _ => Err(format!("cannot ask {source}")),
    }
}

fn wikipedia_details(net: Net, page_id: &str) -> Result<Details, String> {
    let body = net.json(&format!(
        "https://en.wikipedia.org/w/api.php?action=query&format=json&pageids={page_id}&prop=description%7Cextracts%7Cpageimages%7Cpageprops&exintro=1&explaintext=1&piprop=thumbnail&pithumbsize=500&pilicense=any&ppprop=wikibase_item"
    ))?;
    let page = &body["query"]["pages"][page_id];
    let title = page["title"].as_str().ok_or("no such article")?;
    let mut out = Details {
        source: "wikipedia".into(),
        source_id: page_id.into(),
        title: plain_title(title).to_string(),
        year: year_in(&text(&page["description"])).or(year_in(title)),
        summary: text(&page["extract"]),
        poster: page["thumbnail"]["source"].as_str().map(str::to_string),
        ..Default::default()
    };
    // The article alone is worth showing: without Wikidata only the cast and rating are missing.
    if let Some(entity) = page["pageprops"]["wikibase_item"].as_str()
        && let Err(e) = add_wikidata(net, entity, &mut out)
    {
        tracing::warn!(title = %out.title, error = %e, "no cast or rating: Wikidata did not answer");
    }
    Ok(out)
}

fn add_wikidata(net: Net, id: &str, out: &mut Details) -> Result<(), String> {
    const API: &str = "https://www.wikidata.org/w/api.php?action=wbgetentities&format=json";
    let id = percent_encode(id);
    let body = net.json(&format!("{API}&props=claims&ids={id}"))?;
    let entity = &body["entities"][&id];
    let ids = wikidata_items(entity).iter().map(|i| percent_encode(i)).collect::<Vec<_>>().join("%7C");
    let labels = if ids.is_empty() { Value::Null } else { net.json(&format!("{API}&props=labels&languages=en%7Cmul&ids={ids}"))? };
    wikidata_details(entity, &labels, out);
    Ok(())
}

/// The candidate that is surely this title: the same name, and a year at most one off (release dates
/// differ by country) when both are known. Of several, the closest year, then the source's order.
pub fn pick<'a>(candidates: &'a [Candidate], title: &str, year: Option<i32>) -> Option<&'a Candidate> {
    let off = |c: &Candidate| match (c.year, year) {
        (Some(a), Some(b)) => (a - b).abs(),
        (None, Some(_)) => 1,
        _ => 0,
    };
    candidates.iter().filter(|c| same_title(&c.title, title) && off(c) <= 1).min_by_key(|c| off(c))
}

/// Look an item up by its title and year. None when no source has a title that is surely it.
pub fn automatic(net: Net, item: &Item) -> Result<Option<Details>, String> {
    let (title, in_name) = clean_title(&item.title);
    let year = item.year.as_deref().and_then(|y| y.parse().ok()).or(in_name);
    let candidates = search(net, &item.kind, &title, year)?;
    pick(&candidates, &title, year).map(|c| fetch_details(net, &item.kind, &c.source, &c.source_id)).transpose()
}

// ---- the cache ------------------------------------------------------------------------------

/// Whether an item can have details at all.
pub fn wanted(kind: &str) -> bool {
    matches!(kind, "movie" | "show")
}

fn file(cache: &Path, id: &str) -> PathBuf {
    cache.join(format!("{id}.info.json"))
}

pub fn load(cache: &Path, id: &str) -> Option<Details> {
    let raw = std::fs::read(file(cache, id)).ok()?;
    serde_json::from_slice(&raw).map_err(|e| tracing::warn!(id, error = %e, "unreadable details; ignored")).ok()
}

/// The viewer chose what this item is.
pub fn is_pinned(cache: &Path, id: &str) -> bool {
    load(cache, id).is_some_and(|d| d.pinned)
}

fn miss(cache: &Path, id: &str) -> PathBuf {
    cache.join(format!("{id}.info-miss"))
}

/// Whether the item was looked for lately without finding it.
pub fn recently_missed(cache: &Path, id: &str) -> bool {
    age_under(&miss(cache, id), crate::RETRY_MISSES_AFTER)
}

/// Write aside first: a power cut must not leave half a file.
fn write(to: &Path, bytes: &[u8]) -> Result<(), String> {
    let part = to.with_extension("part");
    std::fs::write(&part, bytes).and_then(|()| std::fs::rename(&part, to)).map_err(|e| format!("{}: {e}", to.display()))
}

fn save(cache: &Path, id: &str, details: &Details) -> Result<(), String> {
    write(&file(cache, id), &serde_json::to_vec_pretty(details).map_err(|e| e.to_string())?)
}

/// Look up an item that has no details yet and keep the result, a miss included.
pub fn find(net: Net, cache: &Path, item: &Item) -> Result<Option<Details>, String> {
    let found = automatic(net, item)?;
    // Someone may have fixed the match while we were asking.
    if let Some(d) = load(cache, &item.id).filter(|d| d.pinned) {
        return Ok(Some(d));
    }
    match &found {
        Some(d) => save(cache, &item.id, d)?,
        None => write(&miss(cache, &item.id), b"")?,
    }
    Ok(found)
}

/// The poster of a match the viewer chose.
pub fn match_poster(cache: &Path, id: &str) -> Option<PathBuf> {
    PICTURES.iter().map(|x| cache.join(format!("{id}.match.{x}"))).find(|p| p.is_file())
}

/// Make an item the entry the viewer chose: fetch its details and poster, and forget the poster
/// that came from the earlier match.
pub fn pin(net: Net, cache: &Path, kind: &str, id: &str, source: &str, source_id: &str) -> Result<Details, String> {
    let details = Details { pinned: true, ..fetch_details(net, kind, source, source_id)? };
    let poster = details.poster.as_deref().and_then(|url| {
        net.bytes(url).map_err(|e| tracing::warn!(id, error = %e, "cannot fetch the poster of the match")).ok().filter(|b| !b.is_empty())
    });
    for ext in PICTURES {
        let _ = std::fs::remove_file(cache.join(format!("{id}.{ext}")));
        let _ = std::fs::remove_file(cache.join(format!("{id}.match.{ext}")));
    }
    if let Some(bytes) = poster {
        write(&cache.join(format!("{id}.match.{}", picture_ext(&bytes))), &bytes)?;
    }
    save(cache, id, &details)?;
    let _ = std::fs::remove_file(miss(cache, id));
    Ok(details)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn candidate(title: &str, year: Option<i32>) -> Candidate {
        Candidate { title: title.into(), year, source_id: format!("{title}{year:?}"), ..Default::default() }
    }

    #[test]
    fn release_names_are_cut_down_to_the_title() {
        for (name, title, year) in [
            ("Alien (1979)", "Alien", Some(1979)),
            ("Alien.1979.1080p.BluRay", "Alien", Some(1979)),
            ("The_Thing_1982_REMUX", "The Thing", Some(1982)),
            ("Some Movie 1080p x265", "Some Movie", None),
            ("2001.A.Space.Odyssey.1968.2160p", "2001 A Space Odyssey", Some(1968)),
            ("Blade Runner 2049", "Blade Runner 2049", None),
            ("Mr. Robot", "Mr. Robot", None),
            ("סרט בדיקה", "סרט בדיקה", None),
        ] {
            assert_eq!(clean_title(name), (title.to_string(), year), "{name}");
        }
    }

    #[test]
    fn only_a_sure_match_is_taken() {
        let c = [candidate("Alien: Romulus", Some(2024)), candidate("Alien", Some(2010)), candidate("Alien", Some(1979))];
        assert_eq!(pick(&c, "Alien", Some(1979)).unwrap().year, Some(1979));
        assert_eq!(pick(&c, "Alien", Some(1980)).unwrap().year, Some(1979), "a year off is a release date abroad");
        assert_eq!(pick(&c, "Alien", None).unwrap().year, Some(2010), "the source's order");
        assert_eq!(pick(&c, "Alien", Some(1995)), None);
        assert_eq!(pick(&c, "Aliens", None), None);
    }

    #[test]
    fn tvmaze_shows_are_read() {
        let show = json!({ "id": 1, "name": "Under the Dome", "premiered": "2013-06-24", "genres": ["Drama", "Thriller"],
            "averageRuntime": 60, "runtime": null, "rating": { "average": 6.6 }, "network": { "name": "CBS" },
            "summary": "<p><b>Under the Dome</b> is a town&#39;s story.</p><p>Tom &amp; Co.</p>",
            "image": { "medium": "https://t/m.jpg", "original": "https://t/o.jpg" },
            "_embedded": { "cast": [{ "person": { "name": "Mike Vogel" }, "character": { "name": "Barbie" } }] } });
        let d = tvmaze_details(&show);
        assert_eq!(d.summary, "Under the Dome is a town's story. Tom & Co.");
        assert_eq!((d.year, d.minutes, d.source_id.as_str()), (Some(2013), Some(60), "1"));
        assert_eq!(d.rating, Some(Rating { score: "6.6/10".into(), by: "TVmaze".into() }));
        assert_eq!(d.cast, [Person { name: "Mike Vogel".into(), role: "Barbie".into() }]);
        assert_eq!(d.poster.as_deref(), Some("https://t/o.jpg"));
        let c = tvmaze_candidates(&json!([{ "show": show }]));
        assert!(c[0].about.starts_with("CBS · Under the Dome is"), "{c:?}");
        // A bare entry is not a reason to fail.
        assert_eq!(tvmaze_details(&json!({ "id": 2, "name": "X", "rating": { "average": null } })).rating, None);
    }

    #[test]
    fn tmdb_titles_are_read() {
        let v = json!({ "id": 348, "title": "Alien", "release_date": "1979-05-25", "overview": "In space.", "runtime": 117,
            "genres": [{ "id": 27, "name": "Horror" }], "vote_average": 8.16, "vote_count": 9, "poster_path": "/p.jpg",
            "credits": { "cast": [{ "name": "Sigourney Weaver", "character": "Ripley", "order": 0 }] } });
        let d = tmdb_details(&v);
        assert_eq!((d.title.as_str(), d.year, d.minutes), ("Alien", Some(1979), Some(117)));
        assert_eq!(d.rating.unwrap().score, "8.2/10");
        assert_eq!(d.poster.as_deref(), Some("https://image.tmdb.org/t/p/w500/p.jpg"));
        let unrated = tmdb_details(&json!({ "id": 1, "name": "Show", "first_air_date": "", "vote_average": 0.0, "vote_count": 0, "episode_run_time": [] }));
        assert_eq!((unrated.rating, unrated.year, unrated.title.as_str()), (None, None, "Show"));
        let c = tmdb_candidates(&json!({ "results": [{ "id": 5, "name": "Show", "first_air_date": "2020-01-01", "overview": "" }] }));
        assert_eq!((c[0].title.as_str(), c[0].year), ("Show", Some(2020)));
    }

    #[test]
    fn wikipedia_offers_the_films() {
        let v = json!({ "query": { "pages": {
            "3": { "pageid": 3, "title": "Extraterrestrial life", "index": 3, "description": "Life not on Earth" },
            "2": { "pageid": 2, "title": "Alien (franchise)", "index": 2, "description": "Science fiction horror film franchise" },
            "1": { "pageid": 1, "title": "Alien (film)", "index": 1, "description": "1979 film by Ridley Scott" } } } });
        let c = wikipedia_candidates(&v);
        assert_eq!(c.iter().map(|c| c.source_id.as_str()).collect::<Vec<_>>(), ["1", "2"]);
        assert_eq!((c[0].title.as_str(), c[0].year), ("Alien", Some(1979)));
        assert_eq!(pick(&c, "Alien", Some(1979)).unwrap().source_id, "1");
        let none = wikipedia_candidates(&json!({ "query": { "pages": { "3": { "pageid": 3, "title": "Heat", "index": 1 } } } }));
        assert_eq!(none.len(), 1, "with no film among them, all are offered");
        assert!(wikipedia_candidates(&json!({ "batchcomplete": "" })).is_empty());
    }

    #[test]
    fn wikidata_adds_cast_length_and_rating() {
        let item = |id: &str| json!({ "datavalue": { "type": "wikibase-entityid", "value": { "id": id } } });
        let score = |s: &str, by: &str, rank: &str| json!({ "rank": rank, "mainsnak": { "datavalue": { "value": s } }, "qualifiers": { "P447": [item(by)] } });
        let entity = json!({ "claims": {
            "P136": [{ "rank": "normal", "mainsnak": item("Q1") }],
            "P161": [
                { "rank": "normal", "mainsnak": item("Q2"), "qualifiers": { "P453": [item("Q3")] } },
                { "rank": "normal", "mainsnak": item("Q4") },
                { "rank": "normal", "mainsnak": { "snaktype": "somevalue" } }],
            "P2047": [{ "rank": "normal", "mainsnak": { "datavalue": { "value": { "amount": "+117", "unit": "http://www.wikidata.org/entity/Q7727" } } } }],
            "P444": [score("93%", "Q5", "normal"), score("9.9/10", "Q5", "deprecated"), score("8.9/10", "Q5", "normal")] } });
        assert_eq!(wikidata_items(&entity), ["Q1", "Q5", "Q2", "Q3", "Q4"]);
        let label = |s: &str| json!({ "labels": { "en": { "value": s } } });
        let labels = json!({ "entities": { "Q1": label("horror film"), "Q2": label("Sigourney Weaver"), "Q3": label("Ellen Ripley"),
            "Q4": { "labels": { "mul": { "value": "Tom Skerritt" } } }, "Q5": label("Rotten Tomatoes") } });
        let mut d = Details::default();
        wikidata_details(&entity, &labels, &mut d);
        assert_eq!((d.genres, d.minutes), (vec!["horror".to_string()], Some(117)));
        assert_eq!(d.rating, Some(Rating { score: "8.9/10".into(), by: "Rotten Tomatoes".into() }));
        assert_eq!(
            d.cast,
            [Person { name: "Sigourney Weaver".into(), role: "Ellen Ripley".into() }, Person { name: "Tom Skerritt".into(), role: String::new() }]
        );
    }

    #[test]
    fn details_survive_a_round_trip_and_an_id_must_be_a_number() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path(), "m-1"), None);
        let d = Details { title: "Alien".into(), pinned: true, cast: vec![Person { name: "A".into(), role: "B".into() }], ..Default::default() };
        save(dir.path(), "m-1", &d).unwrap();
        assert_eq!(load(dir.path(), "m-1"), Some(d));
        assert!(is_pinned(dir.path(), "m-1") && !is_pinned(dir.path(), "m-2"));
        std::fs::write(file(dir.path(), "m-2"), b"{ not json").unwrap();
        assert_eq!(load(dir.path(), "m-2"), None);
        let net = Net { tmdb_key: None, patient: false };
        for id in ["", "1/../2", "1?x=1", "Q1"] {
            assert_eq!(fetch_details(net, "show", "tvmaze", id), Err("not an id".into()));
        }
    }
}
