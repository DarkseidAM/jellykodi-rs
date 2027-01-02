//! Shared test fixtures: a hand-rolled mock Jellyfin HTTP server and item
//! builders used by the in-crate unit tests and the `tests/` integration
//! suites (the latter opt in via the `test-util` feature).
//!
//! The mock records every request path and can fail or delay matching
//! requests, which is what the widget refresh tests use to force
//! deterministic interleavings.

use crate::config::Config;
use crate::jellyfin::JellyfinClient;
use crate::state::{AppState, Tuning};
use serde_json::json;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub struct MockJellyfin {
    pub base: String,
    paths: Arc<Mutex<Vec<String>>>,
    fail_flag: Option<Arc<AtomicBool>>,
}

impl MockJellyfin {
    pub fn paths(&self) -> Vec<String> {
        self.paths.lock().unwrap().clone()
    }

    pub fn saw(&self, needle: &str) -> bool {
        self.paths().iter().any(|p| p.contains(needle))
    }

    pub fn set_failing(&self, failing: bool) {
        if let Some(flag) = &self.fail_flag {
            flag.store(failing, Ordering::SeqCst);
        }
    }

    pub fn boxset_crawl_seen(&self) -> bool {
        self.paths()
            .iter()
            .any(|p| p.contains("IncludeItemTypes=BoxSet") && p.contains("Limit=200"))
    }
}

pub fn spawn_mock() -> MockJellyfin {
    spawn_mock_internal(None, None, None, false)
}

/// `fail` makes matching requests return 503.
pub fn spawn_mock_failing(fail: Option<&str>) -> MockJellyfin {
    spawn_mock_internal(fail, None, None, false)
}

/// A mock where matching requests fail with 401 while `set_failing(true)` is set.
pub fn spawn_mock_toggle(fail: &str) -> MockJellyfin {
    spawn_mock_internal(None, None, Some(fail), false)
}

/// `delay` sleeps before responding to matching requests.
pub fn spawn_mock_with(fail: Option<&str>, delay: Option<(&str, u64)>) -> MockJellyfin {
    spawn_mock_internal(fail, delay, None, false)
}

/// `/Movies/Recommendations` returns an empty category list.
pub fn spawn_mock_empty_recommendations() -> MockJellyfin {
    spawn_mock_internal(None, None, None, true)
}

fn spawn_mock_internal(
    fail: Option<&str>,
    delay: Option<(&str, u64)>,
    toggle_needle: Option<&str>,
    empty_recommendations: bool,
) -> MockJellyfin {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let paths = Arc::new(Mutex::new(Vec::new()));
    let server_paths = Arc::clone(&paths);
    let fail = fail.map(str::to_string);
    let delay = delay.map(|(needle, ms)| (needle.to_string(), ms));
    let toggle_needle = toggle_needle.map(str::to_string);
    let fail_flag = toggle_needle.as_ref().map(|_| Arc::new(AtomicBool::new(false)));
    let server_flag = fail_flag.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { break };
            let paths = Arc::clone(&server_paths);
            let fail = fail.clone();
            let delay = delay.clone();
            let toggle_needle = toggle_needle.clone();
            let flag = server_flag.clone();
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 2048];
                loop {
                    match socket.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                let req = String::from_utf8_lossy(&buf);
                let line = req.lines().next().unwrap_or("").to_string();
                if let Some(path) = line.split_whitespace().nth(1) {
                    paths.lock().unwrap().push(path.to_string());
                }
                if let Some((needle, ms)) = &delay
                    && line.contains(needle)
                {
                    std::thread::sleep(std::time::Duration::from_millis(*ms));
                }
                let toggle_failed = toggle_needle
                    .as_deref()
                    .is_some_and(|needle| line.contains(needle))
                    && flag
                        .as_ref()
                        .is_some_and(|f| f.load(Ordering::SeqCst));
                let failed = fail.as_deref().is_some_and(|needle| line.contains(needle));
                let (status, body) = if toggle_failed {
                    (
                        "401 Unauthorized",
                        "{\"error\":\"mock toggle failure\"}".to_string(),
                    )
                } else if failed {
                    (
                        "503 Service Unavailable",
                        "{\"error\":\"mock failure\"}".to_string(),
                    )
                } else if empty_recommendations && line.contains("/Movies/Recommendations") {
                    ("200 OK", "[]".to_string())
                } else {
                    ("200 OK", mock_response(&line))
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes());
            });
        }
    });
    MockJellyfin {
        base: format!("http://{addr}"),
        paths,
        fail_flag,
    }
}

pub fn mock_response(line: &str) -> String {
    let decoded = line.replace("%2C", ",");
    let line = decoded.as_str();
    if line.contains("/System/Info/Public") {
        return json!({"Id": "mock-server", "ServerName": "Mock Server"}).to_string();
    }
    if line.contains("/Users/u1/Views") {
        return json!({"Items": [
            {"Id": "lib-movies", "Name": "Movies", "CollectionType": "movies"},
            {"Id": "lib-tv", "Name": "TV Shows", "CollectionType": "tvshows"},
            {"Id": "lib-boxsets", "Name": "Collections", "CollectionType": "boxsets"},
            {"Id": "lib-boxsets-2", "Name": "Collections 2", "CollectionType": "boxsets"},
            {"Id": "lib-music", "Name": "Music", "CollectionType": "music"}
        ]})
        .to_string();
    }
    if line.contains("/Movies/Recommendations") {
        return json!([
            {"BaselineItemName": "baseline-a", "Items": [
                movie_item("rec-1"), movie_item("rec-2"), movie_item("rec-1")
            ]},
            {"BaselineItemName": "baseline-b", "Items": [
                {"Id": "rec-series", "Name": "rec-series", "Type": "Series"},
                movie_item("rec-2"), movie_item("rec-3")
            ]}
        ])
        .to_string();
    }
    if line.contains("/Persons") {
        return json!({"Items": [{"Id": "person1", "Name": "Actor", "Type": "Person"}]})
            .to_string();
    }
    if line.contains("/Shows/NextUp") {
        return json!({"Items": [next_episode()]}).to_string();
    }
    if line.contains("/UserItems/Resume") {
        if line.contains("IncludeItemTypes=Movie") {
            return json!({"Items": [movie_item("resume-movie")]}).to_string();
        }
        return json!({"Items": [progress_episode()]}).to_string();
    }
    if line.contains("/Items/Latest") {
        return json!([movie_item("latest-movie")]).to_string();
    }
    if line.contains("/Users/u1/Items") {
        if line.contains("IncludeItemTypes=BoxSet") && line.contains("Limit=200") {
            if line.contains("StartIndex=0") {
                let items: Vec<_> = (0..200)
                    .map(|i| {
                        json!({"Id": format!("box{i}"), "Name": format!("Box {i}"), "Type": "BoxSet"})
                    })
                    .collect();
                return json!({"Items": items}).to_string();
            }
            return json!({"Items": []}).to_string();
        }
        if line.contains("Filters=IsFavorite") {
            if line.contains("IncludeItemTypes=Movie,Series,BoxSet") {
                return json!({"Items": [
                    movie_item("fav-movie"),
                    {"Id": "fav-show", "Name": "fav-show", "Type": "Series"},
                    {"Id": "fav-box", "Name": "fav-box", "Type": "BoxSet"}
                ]})
                .to_string();
            }
            if line.contains("IncludeItemTypes=Movie,Series") {
                return json!({"Items": [
                    movie_item("fav-movie"),
                    {"Id": "fav-show", "Name": "fav-show", "Type": "Series"}
                ]})
                .to_string();
            }
            if line.contains("IncludeItemTypes=Series") {
                return json!({"Items": [{"Id": "fav-show", "Name": "fav-show", "Type": "Series"}]})
                    .to_string();
            }
            if line.contains("IncludeItemTypes=BoxSet") {
                return json!({"Items": [{"Id": "fav-box", "Name": "fav-box", "Type": "BoxSet"}]})
                    .to_string();
            }
            return json!({"Items": [movie_item("fav-movie")]}).to_string();
        }
        if line.contains("ParentId=lib-movies") {
            let start = query_u32(line, "StartIndex", 0) as usize;
            let limit = query_u32(line, "Limit", 100) as usize;
            let items: Vec<_> = (0..3)
                .map(|i| {
                    json!({
                        "Id": format!("lib-movie-{i}"),
                        "Name": format!("Library Movie {i}"),
                        "Type": "Movie",
                        "RunTimeTicks": 10_000_000_000i64,
                        "UserData": {"PlaybackPositionTicks": 0, "Played": false}
                    })
                })
                .skip(start)
                .take(limit)
                .collect();
            return json!({"Items": items, "StartIndex": start, "TotalRecordCount": 3}).to_string();
        }
        if line.contains("ParentId=lib-tv") {
            return json!({"Items": [{"Id": "lib-show-0", "Name": "Library Show 0", "Type": "Series"}]})
                .to_string();
        }
        if line.contains("ParentId=lib-boxsets-2") {
            let start = query_u32(line, "StartIndex", 0) as usize;
            let limit = query_u32(line, "Limit", 100) as usize;
            let items: Vec<_> = (0..2)
                .map(|i| {
                    json!({
                        "Id": format!("other-box-{i}"),
                        "Name": format!("Other Box {i}"),
                        "SortName": format!("Other Box {i}"),
                        "Type": "BoxSet"
                    })
                })
                .skip(start)
                .take(limit)
                .collect();
            return json!({"Items": items, "StartIndex": start, "TotalRecordCount": 2}).to_string();
        }
        if line.contains("ParentId=lib-boxsets") {
            let start = query_u32(line, "StartIndex", 0) as usize;
            let limit = query_u32(line, "Limit", 100) as usize;
            let items: Vec<_> = (0..3)
                .map(|i| {
                    json!({
                        "Id": format!("lib-box-{i}"),
                        "Name": format!("Library Box {i}"),
                        "SortName": format!("Library Box {i}"),
                        "Type": "BoxSet"
                    })
                })
                .skip(start)
                .take(limit)
                .collect();
            return json!({"Items": items, "StartIndex": start, "TotalRecordCount": 3}).to_string();
        }
        if line.contains("IncludeItemTypes=BoxSet") {
            let start = query_u32(line, "StartIndex", 0) as usize;
            let limit = query_u32(line, "Limit", 100) as usize;
            let items: Vec<_> = (0..3)
                .map(|i| {
                    json!({
                        "Id": format!("coll-{i}"),
                        "Name": format!("Collection {i}"),
                        "SortName": format!("Collection {i}"),
                        "Type": "BoxSet"
                    })
                })
                .skip(start)
                .take(limit)
                .collect();
            return json!({"Items": items, "StartIndex": start, "TotalRecordCount": 3}).to_string();
        }
        if line.contains("IncludeItemTypes=Series") {
            return json!({"Items": [{"Id": "series-fav", "Name": "Show", "Type": "Series"}]})
                .to_string();
        }
        return json!({"Items": [movie_item("list-movie")]}).to_string();
    }
    "{}".to_string()
}

fn query_u32(line: &str, key: &str, default: u32) -> u32 {
    line.split_whitespace()
        .nth(1)
        .and_then(|path| path.split_once('?').map(|(_, q)| q))
        .and_then(|query| {
            query.split('&').find_map(|pair| {
                let (k, v) = pair.split_once('=')?;
                (k == key).then(|| v.parse().ok()).flatten()
            })
        })
        .unwrap_or(default)
}

pub fn movie_item(id: &str) -> serde_json::Value {
    json!({"Id": id, "Name": id, "Type": "Movie", "RunTimeTicks": 10_000_000_000i64,
           "UserData": {"PlaybackPositionTicks": 0, "Played": false}})
}

pub fn progress_episode() -> serde_json::Value {
    json!({"Id": "ep-progress", "Name": "Progress", "Type": "Episode",
           "SeriesId": "series-progress", "SeriesName": "Progress Show",
           "ParentIndexNumber": 1, "IndexNumber": 2,
           "RunTimeTicks": 20_000_000_000i64,
           "UserData": {"PlaybackPositionTicks": 1_000_000_000, "Played": false,
                        "LastPlayedDate": "2026-12-12T10:00:00Z"}})
}

pub fn next_episode() -> serde_json::Value {
    json!({"Id": "ep-next", "Name": "Next", "Type": "Episode",
           "SeriesId": "series-next", "SeriesName": "Next Show",
           "ParentIndexNumber": 2, "IndexNumber": 1,
           "RunTimeTicks": 20_000_000_000i64,
           "UserData": {"PlaybackPositionTicks": 0, "Played": false,
                        "LastPlayedDate": "2026-12-12T11:00:00Z"}})
}

pub fn client_and_state(mock: &MockJellyfin) -> (JellyfinClient, Arc<AppState>) {
    let cfg = Config {
        server_url: mock.base.clone(),
        user_id: "u1".into(),
        access_token: "tok".into(),
        ..Config::default()
    };
    // `AppState::new()` is `#[cfg(test)]`-only; integration tests compile the
    // lib without it, so build the state through the production constructor.
    (
        JellyfinClient::new(&cfg).unwrap(),
        AppState::with_tuning(Tuning::default()),
    )
}
