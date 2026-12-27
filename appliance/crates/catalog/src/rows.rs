use std::cmp::Reverse;
use std::collections::BTreeMap;

use chrono::{Datelike, NaiveDate};
use serde::Serialize;

use crate::item::{DateSource, Item, Kind};
use crate::systems::{SYSTEMS, system_by_id};

/// The rows on the home screen, in display order. Games never appear as single titles here:
/// the two group rows hold one tile per game system and per release year; a group opens as the
/// row `games:<system>` or `games:year:<year>`.
pub const FIXED_ROW_IDS: &[&str] = &[
    CONTINUE,
    "everything",
    "tvshows",
    "movies",
    "channels",
    GROUPS_BY_SYSTEM,
    GROUPS_BY_YEAR,
];

/// The home row of titles under way, the last played first.
pub const CONTINUE: &str = "continue";
/// The home row of system group tiles.
pub const GROUPS_BY_SYSTEM: &str = "gamegroups-system";
/// The home row of release-year group tiles.
pub const GROUPS_BY_YEAR: &str = "gamegroups-year";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RowInfo {
    pub id: String,
    pub label: String,
    pub count: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum SortBy {
    /// Newest `date` first (shows and channels: their newest aired episode).
    Date,
    /// Oldest `date` first (games: the order they came out).
    OldestDate,
    /// Last played first (Continue Watching).
    LastPlayed,
    /// A stable shuffle of the items not yet watched.
    Shuffled,
}

struct RowDef {
    id: String,
    label: String,
    sort: SortBy,
}

fn matches(row_id: &str, item: &Item) -> bool {
    match row_id {
        CONTINUE => item.up_next.is_some(),
        // A mix of what is still to watch: single games are not part of it.
        "everything" => matches!(item.kind, Kind::Movie | Kind::Show | Kind::Channel) && !item.viewed,
        "movies" => item.kind == Kind::Movie && !item.viewed,
        "tvshows" => item.kind == Kind::Show,
        "channels" => item.kind == Kind::Channel,
        // Hidden rows served for tools (artwork sync, tests): every title, and every playable game.
        "library" => item.kind != Kind::Group && (item.kind != Kind::Game || playable_game(item)),
        "games" => playable_game(item),
        other => match other.strip_prefix("games:") {
            Some(rest) => match rest.strip_prefix("year:") {
                Some(year) => playable_game(item) && year_of(item).is_some_and(|y| y.to_string() == year),
                None => playable_game(item) && item.system.as_deref() == Some(rest),
            },
            None => false,
        },
    }
}

fn year_of(item: &Item) -> Option<i32> {
    item.date.map(|d| d.year())
}

/// A game counts only if its system has a libretro core today. Games of a system
/// without one are scanned and stored but hidden from every row until a core
/// is added — otherwise the UI offers games that cannot be launched.
fn playable_game(item: &Item) -> bool {
    item.kind == Kind::Game
        && item
            .system
            .as_deref()
            .and_then(system_by_id)
            .is_some_and(|s| s.playable)
}

fn label_of(id: &str) -> &'static str {
    match id {
        CONTINUE => "Continue watching",
        "everything" => "Everything",
        "movies" => "Movies",
        "tvshows" => "TV shows",
        "channels" => "YouTube channels",
        GROUPS_BY_SYSTEM => "Games by system",
        GROUPS_BY_YEAR => "Games by year",
        _ => "",
    }
}

/// The fixed rows. (Rows `games`, `games:<system>` and `games:year:<year>` are built on request.)
fn definitions() -> Vec<RowDef> {
    FIXED_ROW_IDS
        .iter()
        .map(|id| RowDef {
            id: (*id).to_string(),
            label: label_of(id).to_string(),
            sort: match *id {
                CONTINUE => SortBy::LastPlayed,
                "everything" | "movies" => SortBy::Shuffled,
                _ => SortBy::Date,
            },
        })
        .collect()
}

/// Newest first by `date`; undated last; ties by title.
pub fn sort_newest(items: &mut [Item]) {
    items.sort_by_cached_key(|i| (i.date.is_none(), Reverse(i.date), i.title.to_lowercase()));
}

/// Oldest first by `date` (games: the order they came out); undated last; ties by title.
pub fn sort_oldest(items: &mut [Item]) {
    items.sort_by_cached_key(|i| (i.date.is_none(), i.date, i.title.to_lowercase()));
}

/// Last played first; ties by title.
fn sort_last_played(items: &mut [Item]) {
    items.sort_by_cached_key(|i| (Reverse(i.up_next.as_ref().map(|n| n.last_played)), i.title.to_lowercase()));
}

fn mix(mut x: u64) -> u64 {
    // splitmix64 finaliser
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Order by a hash of (seed, id): the same seed gives the same order, and an item that
/// leaves (or arrives) does not move any other item relative to the rest.
fn sort_shuffled(items: &mut [Item], seed: u64) {
    items.sort_by_cached_key(|i| {
        let h = i.id.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
        (mix(seed ^ h), i.id.clone())
    });
}

fn group(id: String, title: String, count: usize, system: Option<String>, date: Option<NaiveDate>) -> Item {
    Item {
        id,
        kind: Kind::Group,
        title,
        date,
        date_source: DateSource::None,
        label2: if count == 1 { "1 game".to_string() } else { format!("{count} games") },
        system,
        art: None,
        watched: 0,
        viewed: false,
        unwatched_date: None,
        up_next: None,
    }
}

/// One tile per game system that has playable games, by display name.
fn system_groups(items: &[Item]) -> Vec<Item> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for i in items.iter().filter(|i| playable_game(i)) {
        if let Some(s) = i.system.as_deref() {
            *counts.entry(s).or_default() += 1;
        }
    }
    let mut out: Vec<Item> = counts
        .into_iter()
        .map(|(sid, n)| {
            let name = system_by_id(sid).map_or(sid, |s| s.name);
            group(format!("games:{sid}"), name.to_string(), n, Some(sid.to_string()), None)
        })
        .collect();
    out.sort_by_cached_key(|g| g.title.to_lowercase());
    out
}

/// One tile per release year that has playable games, oldest first.
fn year_groups(items: &[Item]) -> Vec<Item> {
    let mut counts: BTreeMap<i32, usize> = BTreeMap::new();
    for y in items.iter().filter(|i| playable_game(i)).filter_map(year_of) {
        *counts.entry(y).or_default() += 1;
    }
    counts
        .into_iter()
        .map(|(y, n)| group(format!("games:year:{y}"), y.to_string(), n, None, NaiveDate::from_ymd_opt(y, 1, 1)))
        .collect()
}

fn count_of(row_id: &str, items: &[Item]) -> usize {
    match row_id {
        GROUPS_BY_SYSTEM => system_groups(items).len(),
        GROUPS_BY_YEAR => year_groups(items).len(),
        _ => items.iter().filter(|i| matches(row_id, i)).count(),
    }
}

/// Rows with at least one item (Everything always), in display order.
pub fn list_rows(items: &[Item]) -> Vec<RowInfo> {
    definitions()
        .into_iter()
        .filter_map(|def| {
            let count = count_of(&def.id, items);
            (count > 0 || def.id == "everything").then_some(RowInfo {
                id: def.id,
                label: def.label,
                count,
            })
        })
        .collect()
}

/// The items of one row in display order; `seed` fixes the order of the shuffled rows
/// (Everything, Movies). Unknown rows are `None`; a supported game system without games is an
/// empty row, not an error.
pub fn build_row(row_id: &str, items: &[Item], seed: u64) -> Option<Vec<Item>> {
    match row_id {
        GROUPS_BY_SYSTEM => return Some(system_groups(items)),
        GROUPS_BY_YEAR => return Some(year_groups(items)),
        _ => {}
    }
    if let Some(def) = definitions().into_iter().find(|d| d.id == row_id) {
        let mut out: Vec<Item> = items.iter().filter(|i| matches(row_id, i)).cloned().collect();
        match def.sort {
            SortBy::Date => sort_newest(&mut out),
            SortBy::OldestDate => sort_oldest(&mut out),
            SortBy::Shuffled => sort_shuffled(&mut out, seed),
            SortBy::LastPlayed => {
                sort_last_played(&mut out);
                // Under the title goes what will play, not what kind of title it is.
                for i in &mut out {
                    if let Some(n) = &i.up_next {
                        i.label2 = n.label.clone();
                    }
                }
            }
        }
        return Some(out);
    }
    if row_id == "library" {
        let mut out: Vec<Item> = items.iter().filter(|i| matches(row_id, i)).cloned().collect();
        sort_newest(&mut out);
        return Some(out);
    }
    let rest = row_id.strip_prefix("games")?;
    let known = rest.is_empty()
        || rest.strip_prefix(":year:").is_some_and(|y| y.parse::<i32>().is_ok())
        || rest.strip_prefix(':').is_some_and(|sid| SYSTEMS.iter().any(|s| s.id == sid));
    if !known {
        return None;
    }
    let mut out: Vec<Item> = items.iter().filter(|i| matches(row_id, i)).cloned().collect();
    sort_oldest(&mut out);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item::UpNext;

    fn d(y: i32, m: u32, day: u32) -> Option<NaiveDate> {
        NaiveDate::from_ymd_opt(y, m, day)
    }

    fn item(kind: Kind, title: &str, date: Option<NaiveDate>) -> Item {
        Item {
            id: title.to_string(),
            kind,
            title: title.to_string(),
            date,
            date_source: DateSource::None,
            label2: String::new(),
            system: None,
            art: None,
            watched: 0,
            viewed: false,
            unwatched_date: None,
            up_next: None,
        }
    }

    fn game(title: &str, system: &str, date: Option<NaiveDate>) -> Item {
        Item {
            system: Some(system.to_string()),
            ..item(Kind::Game, title, date)
        }
    }

    fn viewed(mut i: Item) -> Item {
        i.viewed = true;
        i
    }

    fn catalog() -> Vec<Item> {
        vec![
            item(Kind::Movie, "Alien", d(1979, 5, 25)),
            item(Kind::Movie, "Heat", d(1995, 1, 1)),
            viewed(item(Kind::Movie, "Seen Movie", d(2001, 1, 1))),
            item(Kind::Show, "Breaking Bad", d(2013, 9, 29)),
            item(Kind::Show, "Old Show", d(1999, 1, 1)),
            item(Kind::Show, "Undated Show", None),
            viewed(item(Kind::Show, "Finished Show", d(2020, 1, 1))),
            item(Kind::Channel, "New Channel", d(2024, 6, 2)),
            item(Kind::Channel, "Older Channel", d(2023, 1, 1)),
            game("Zelda", "nes", d(1987, 1, 1)),
            game("Sonic", "genesis", d(1991, 6, 1)),
            game("Metroid", "nes", d(1987, 8, 6)),
            game("No Date", "nes", None),
        ]
    }

    fn titles(row: &str, items: &[Item], seed: u64) -> Vec<String> {
        build_row(row, items, seed)
            .unwrap()
            .into_iter()
            .map(|i| i.title)
            .collect()
    }

    fn ids(items: &[Item]) -> Vec<String> {
        list_rows(items).into_iter().map(|r| r.id).collect()
    }

    #[test]
    fn rows_are_everything_then_tv_shows_then_the_rest() {
        assert_eq!(
            ids(&catalog()),
            ["everything", "tvshows", "movies", "channels", "gamegroups-system", "gamegroups-year"]
        );
    }

    #[test]
    fn continue_watching_is_first_and_lists_the_last_played_first() {
        let under_way = |mut i: Item, last_played: i64, label: &str| {
            i.up_next = Some(UpNext { id: format!("play-{}", i.id), label: label.into(), progress: 0.5, last_played });
            i
        };
        let mut c = catalog();
        c[0] = under_way(c[0].clone(), 100, "35 min left");
        c[3] = under_way(c[3].clone(), 300, "S2 E4");
        c[7] = under_way(c[7].clone(), 200, "5 min left");
        assert_eq!(ids(&c)[..2], ["continue", "everything"]);
        let row = build_row(CONTINUE, &c, 1).unwrap();
        let shown: Vec<_> = row.iter().map(|i| (i.title.as_str(), i.label2.as_str())).collect();
        assert_eq!(shown, [("Breaking Bad", "S2 E4"), ("New Channel", "5 min left"), ("Alien", "35 min left")]);
        // Nothing under way: no row on the home screen.
        assert_eq!(build_row(CONTINUE, &catalog(), 1), Some(vec![]));
        assert!(!ids(&catalog()).contains(&CONTINUE.to_string()));
    }

    #[test]
    fn there_is_no_unwatched_episodes_row() {
        assert!(!ids(&catalog()).contains(&"unwatched".to_string()));
        assert!(build_row("unwatched", &catalog(), 1).is_none());
    }

    #[test]
    fn everything_and_movies_hold_only_unwatched_titles_and_no_games() {
        let c = catalog();
        let mut all = titles("everything", &c, 7);
        all.sort();
        assert_eq!(
            all,
            ["Alien", "Breaking Bad", "Heat", "New Channel", "Old Show", "Older Channel", "Undated Show"]
        );
        let mut movies = titles("movies", &c, 7);
        movies.sort();
        assert_eq!(movies, ["Alien", "Heat"]);
    }

    #[test]
    fn everything_and_movies_are_shuffled_by_seed() {
        let c: Vec<Item> = (0..40).map(|n| item(Kind::Movie, &format!("m{n:02}"), d(2000, 1, 1))).collect();
        let a = titles("movies", &c, 1);
        assert_eq!(a, titles("movies", &c, 1), "one seed, one order");
        assert_ne!(a, titles("movies", &c, 2), "another seed, another order");
        let mut sorted = a.clone();
        sorted.sort();
        assert_ne!(a, sorted, "not in title order");
        assert_ne!(titles("everything", &c, 1), titles("everything", &c, 3));
    }

    #[test]
    fn watching_a_title_does_not_reorder_the_others() {
        let mut c: Vec<Item> = (0..30).map(|n| item(Kind::Movie, &format!("m{n:02}"), None)).collect();
        let before = titles("movies", &c, 5);
        c[11].viewed = true;
        let after = titles("movies", &c, 5);
        let expected: Vec<String> = before.into_iter().filter(|t| t != "m11").collect();
        assert_eq!(after, expected);
    }

    #[test]
    fn tv_shows_and_channels_are_newest_episode_first_undated_last() {
        let c = catalog();
        assert_eq!(
            titles("tvshows", &c, 1),
            ["Finished Show", "Breaking Bad", "Old Show", "Undated Show"]
        );
        assert_eq!(titles("channels", &c, 1), ["New Channel", "Older Channel"]);
    }

    #[test]
    fn ties_break_by_title_case_insensitively() {
        let c = vec![
            item(Kind::Show, "beta", d(2000, 1, 1)),
            item(Kind::Show, "Alpha", d(2000, 1, 1)),
            item(Kind::Show, "gamma", None),
            item(Kind::Show, "Delta", None),
        ];
        assert_eq!(titles("tvshows", &c, 1), ["Alpha", "beta", "Delta", "gamma"]);
    }

    #[test]
    fn games_show_up_only_as_system_and_year_groups() {
        let c = catalog();
        let systems = build_row(GROUPS_BY_SYSTEM, &c, 1).unwrap();
        let labels: Vec<(&str, &str, &str)> = systems
            .iter()
            .map(|g| (g.id.as_str(), g.title.as_str(), g.label2.as_str()))
            .collect();
        assert_eq!(labels, [("games:genesis", "Genesis", "1 game"), ("games:nes", "NES", "3 games")]);
        assert!(systems.iter().all(|g| g.kind == Kind::Group));
        let years = build_row(GROUPS_BY_YEAR, &c, 1).unwrap();
        let labels: Vec<(&str, &str)> = years.iter().map(|g| (g.id.as_str(), g.label2.as_str())).collect();
        assert_eq!(
            labels,
            [("games:year:1987", "2 games"), ("games:year:1991", "1 game")],
            "oldest year first; undated games are in no year"
        );
        assert!(titles("everything", &c, 1).iter().all(|t| !["Zelda", "Sonic"].contains(&t.as_str())));
    }

    #[test]
    fn a_group_opens_as_its_games_oldest_first() {
        let c = catalog();
        assert_eq!(titles("games:nes", &c, 1), ["Zelda", "Metroid", "No Date"]);
        assert_eq!(titles("games:year:1987", &c, 1), ["Zelda", "Metroid"]);
        assert_eq!(titles("games", &c, 1).len(), 4);
    }

    #[test]
    fn the_hidden_library_row_lists_every_title_and_playable_game() {
        let c = catalog();
        assert_eq!(titles("library", &c, 1).len(), c.len());
        assert!(!ids(&c).contains(&"library".to_string()));
    }

    #[test]
    fn empty_rows_are_hidden_but_everything_stays() {
        let only_movies = vec![item(Kind::Movie, "Heat", d(1995, 1, 1))];
        assert_eq!(ids(&only_movies), ["everything", "movies"]);
        let none: Vec<Item> = vec![];
        assert_eq!(ids(&none), ["everything"]);
    }

    #[test]
    fn unknown_row_is_none_but_a_supported_empty_system_is_empty() {
        let c = catalog();
        assert!(build_row("nope", &c, 1).is_none());
        assert!(build_row("games:atari", &c, 1).is_none());
        assert!(build_row("games:year:abc", &c, 1).is_none());
        assert_eq!(build_row("games:snes", &c, 1), Some(vec![]));
        assert_eq!(build_row("games:year:1950", &c, 1), Some(vec![]));
    }

    #[test]
    fn counts_match_rows() {
        let rows = list_rows(&catalog());
        let count = |id: &str| rows.iter().find(|r| r.id == id).unwrap().count;
        assert_eq!(count("everything"), 7);
        assert_eq!(count("movies"), 2);
        assert_eq!(count("tvshows"), 4);
        assert_eq!(count(GROUPS_BY_SYSTEM), 2);
        assert_eq!(count(GROUPS_BY_YEAR), 2);
    }

    #[test]
    fn n64_games_are_playable_and_grouped() {
        let c = vec![
            game("GoldenEye", "n64", d(1997, 8, 25)),
            game("Aidyn", "n64", None),
            game("Zelda", "nes", d(1987, 1, 1)),
        ];
        let systems = build_row(GROUPS_BY_SYSTEM, &c, 1).unwrap();
        assert!(systems.iter().any(|g| g.id == "games:n64" && g.label2 == "2 games"));
        assert_eq!(build_row("games", &c, 1).unwrap().len(), 3);
    }
}
