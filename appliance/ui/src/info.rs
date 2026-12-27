//! The details view of a movie or show, and "Fix match": the words they show, from mediad's replies.

use serde_json::Value;

/// The texts of the details view.
#[derive(Debug, Default, PartialEq)]
pub struct Info {
    /// "1979 · 1 h 57 min · horror, science fiction"
    pub meta: String,
    /// "★ 8.1/10 TMDB"
    pub rating: String,
    pub summary: String,
    pub cast: String,
    /// What the title was matched to and where the texts come from, so a wrong match shows.
    pub credit: String,
}

pub fn length(minutes: i64) -> String {
    match (minutes / 60, minutes % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
}

fn texts(list: &Value) -> Vec<&str> {
    list.as_array().into_iter().flatten().filter_map(Value::as_str).collect()
}

fn source_name(source: &str) -> &str {
    match source {
        "tmdb" => "TMDB",
        "tvmaze" => "TVmaze",
        "wikipedia" => "Wikipedia",
        other => other,
    }
}

/// `details` as mediad gives them; null when nothing is known.
pub fn info(details: &Value) -> Info {
    if details.is_null() {
        return Info::default();
    }
    let year = details["year"].as_i64().map(|y| y.to_string());
    let genres = texts(&details["genres"]).join(", ");
    let meta: Vec<String> = [year.clone(), details["minutes"].as_i64().map(length), Some(genres)]
        .into_iter()
        .flatten()
        .filter(|t| !t.is_empty())
        .collect();
    let cast: Vec<String> = details["cast"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let name = p["name"].as_str().filter(|n| !n.is_empty())?;
            Some(match p["role"].as_str().filter(|r| !r.is_empty()) {
                Some(role) => format!("{name} ({role})"),
                None => name.to_string(),
            })
        })
        .collect();
    let title = details["title"].as_str().unwrap_or_default();
    let source = source_name(details["source"].as_str().unwrap_or_default());
    Info {
        meta: meta.join(" · "),
        rating: details["rating"]["score"]
            .as_str()
            .map(|s| format!("★ {s} {}", details["rating"]["by"].as_str().unwrap_or_default()).trim_end().to_string())
            .unwrap_or_default(),
        summary: details["summary"].as_str().unwrap_or_default().to_string(),
        cast: cast.join(", "),
        credit: format!("Matched to {title}{} on {source}", year.map(|y| format!(" ({y})")).unwrap_or_default()),
    }
}

/// The first button: what choosing it plays.
pub fn play_label(item: &Value) -> String {
    let next = &item["up_next"];
    let label = next["label"].as_str().unwrap_or_default();
    let verb = if next["progress"].as_f64().unwrap_or(0.0) > 0.0 { "Resume" } else { "Play" };
    // "35 min left" explains the button; "S1 E2" says what it plays.
    if label.ends_with("left") { format!("{verb} · {label}") } else { format!("{verb} {label}").trim_end().to_string() }
}

/// One search result: its title with the year, and the line under it.
pub fn result(m: &Value) -> (String, String) {
    let title = m["title"].as_str().unwrap_or_default();
    let title = match m["year"].as_i64() {
        Some(y) => format!("{title} ({y})"),
        None => title.to_string(),
    };
    (title, m["about"].as_str().unwrap_or_default().to_string())
}

/// For a query in an address.
pub fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn details_become_lines_of_text() {
        let d = json!({ "source": "wikipedia", "title": "Alien", "year": 1979, "summary": "In space.", "genres": ["horror", "science fiction"],
            "minutes": 117, "rating": { "score": "8.9/10", "by": "Rotten Tomatoes" },
            "cast": [{ "name": "Sigourney Weaver", "role": "Ripley" }, { "name": "Tom Skerritt", "role": "" }] });
        let i = info(&d);
        assert_eq!(i.meta, "1979 · 1 h 57 min · horror, science fiction");
        assert_eq!(i.rating, "★ 8.9/10 Rotten Tomatoes");
        assert_eq!(i.cast, "Sigourney Weaver (Ripley), Tom Skerritt");
        assert_eq!(i.credit, "Matched to Alien (1979) on Wikipedia");
        // Whatever the source did not have is left out.
        let i = info(&json!({ "source": "tvmaze", "title": "X", "year": null, "genres": [], "minutes": null, "rating": null, "cast": [], "summary": "" }));
        assert_eq!((i.meta.as_str(), i.rating.as_str(), i.credit.as_str()), ("", "", "Matched to X on TVmaze"));
        assert_eq!(info(&Value::Null), Info::default());
    }

    #[test]
    fn the_play_button_says_what_it_does() {
        let up = |label: &str, progress: f64| json!({ "up_next": { "label": label, "progress": progress } });
        assert_eq!(play_label(&json!({ "up_next": null })), "Play");
        assert_eq!(play_label(&up("S1 E2", 0.0)), "Play S1 E2");
        assert_eq!(play_label(&up("S1 E2", 0.4)), "Resume S1 E2");
        assert_eq!(play_label(&up("35 min left", 0.4)), "Resume · 35 min left");
    }

    #[test]
    fn queries_are_encoded() {
        assert_eq!(percent_encode("a&b ס"), "a%26b%20%D7%A1");
        assert_eq!(length(120), "2 h");
    }
}
