//! TMDb-powered metadata enrichment for movies.
//!
//! Requests currently use the system `curl` executable, which must be installed. Requests are bounded by
//! timeouts and output size, and every failure is non-fatal: the scan records
//! a metadata failure and continues. Nothing contacts TMDb unless an API key
//! was configured at startup.

use crate::{
    AppState,
    auth::Auth,
    error::{Error, Result},
};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::Path as FsPath, time::Duration};
use tokio::{io::AsyncReadExt, process::Command, sync::Mutex};

const CURL: &str = "curl";
const MAX_OUTPUT: u64 = 1024 * 1024;
const CURL_TIMEOUT_SECS: u64 = 12;
/// Keeps a full library scan comfortably below TMDb's published request limits.
const ENRICHMENT_DELAY: Duration = Duration::from_millis(250);

/// Server-side TMDb settings, supplied by CLI flags or environment variables.
#[derive(Clone, Debug)]
pub struct TmdbConfig {
    pub api_key: Option<String>,
    pub language: String,
    pub api_base: String,
    pub image_base: String,
}
impl Default for TmdbConfig {
    fn default() -> Self {
        Self {
            api_key: None,
            language: "en-US".into(),
            api_base: "https://api.themoviedb.org/3".into(),
            image_base: "https://image.tmdb.org/t/p/w500".into(),
        }
    }
}
impl TmdbConfig {
    pub fn enabled(&self) -> bool {
        self.api_key
            .as_deref()
            .is_some_and(|key| !key.trim().is_empty())
    }
}

/// One TMDb search result, normalised for `crate::scanner`.
#[derive(Clone, Debug)]
pub struct SearchHit {
    pub id: i64,
    pub title: String,
    pub release_date: Option<String>,
    pub overview: Option<String>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub rating: Option<f64>,
    pub genre_ids: Vec<i64>,
}
impl SearchHit {
    fn release_year(&self) -> Option<i64> {
        self.release_date
            .as_deref()
            .and_then(|date| date.get(..4))
            .and_then(|year| year.parse().ok())
    }
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct MetadataMatch {
    tmdb_id: i64,
    title: String,
    year: Option<i64>,
    overview: Option<String>,
    community_rating: Option<f64>,
    poster_url: Option<String>,
}

fn public_match(state: &AppState, hit: &SearchHit) -> MetadataMatch {
    MetadataMatch {
        tmdb_id: hit.id,
        title: hit.title.clone(),
        year: hit.release_year(),
        overview: hit.overview.clone(),
        community_rating: hit.rating,
        poster_url: hit
            .poster_path
            .as_ref()
            .map(|path| format!("{}{path}", state.tmdb.image_base)),
    }
}

/// Query TMDb for a movie. `Ok(vec![])` means "no match"; `Err` means the
/// request itself failed (network, non-2xx, malformed body) so callers can
/// tell the difference.
pub async fn search(state: &AppState, query: &str, year: Option<i64>) -> Result<Vec<SearchHit>> {
    let Some(key) = state.provider_key("tmdb") else {
        return Err(Error::internal("TMDb is not configured"));
    };
    let search_url = format!("{}/search/movie", state.tmdb.api_base);
    let mut url = format!(
        "{search_url}?api_key={}&language={}&include_adult=false&query={}",
        percent_encode(&key),
        percent_encode(&state.tmdb.language),
        percent_encode(query),
    );
    if let Some(year) = year {
        url.push_str(&format!("&primary_release_year={year}"));
    }
    let Some(body) = curl_text(&url).await else {
        return Err(Error(
            StatusCode::BAD_GATEWAY,
            "TMDb search request failed".into(),
        ));
    };
    parse_search(&body).ok_or_else(|| {
        Error(
            StatusCode::BAD_GATEWAY,
            "TMDb search response was malformed".into(),
        )
    })
}

async fn movie_by_id(state: &AppState, id: i64) -> Result<SearchHit> {
    let key = state
        .provider_key("tmdb")
        .ok_or_else(|| Error::internal("TMDb is not configured"))?;
    let url = format!(
        "{}/movie/{id}?api_key={}&language={}",
        state.tmdb.api_base,
        percent_encode(&key),
        percent_encode(&state.tmdb.language)
    );
    let body = curl_text(&url)
        .await
        .ok_or_else(|| Error(StatusCode::BAD_GATEWAY, "TMDb movie request failed".into()))?;
    let data: Value = serde_json::from_str(&body).map_err(|_| {
        Error(
            StatusCode::BAD_GATEWAY,
            "TMDb movie response was malformed".into(),
        )
    })?;
    Ok(SearchHit {
        id: data["id"]
            .as_i64()
            .ok_or_else(|| Error::bad("The selected TMDb movie was not found"))?,
        title: non_empty(&data["title"])
            .ok_or_else(|| Error::bad("The selected TMDb movie has no title"))?,
        release_date: non_empty(&data["release_date"]),
        overview: non_empty(&data["overview"]),
        poster_path: non_empty(&data["poster_path"]),
        backdrop_path: non_empty(&data["backdrop_path"]),
        rating: data["vote_average"]
            .as_f64()
            .filter(|rating| rating.is_finite() && *rating > 0.0),
        genre_ids: data["genres"]
            .as_array()
            .map(|genres| {
                genres
                    .iter()
                    .filter_map(|genre| genre["id"].as_i64())
                    .collect()
            })
            .unwrap_or_default(),
    })
}

/// Genre id→name map, cached per (process, language) so a scan makes a single
/// genre request no matter how large the library is. Failures degrade to an
/// empty map because genres are decorative, never structural.
pub async fn genre_map(state: &AppState) -> GenreMap {
    let language = state.tmdb.language.clone();
    if let Some((cached_language, genres)) = GENRE_CACHE.lock().await.as_ref()
        && *cached_language == language
    {
        return genres.clone();
    }
    let Some(key) = state.provider_key("tmdb") else {
        return vec![];
    };
    let genre_url = format!("{}/genre/movie/list", state.tmdb.api_base);
    let url = format!(
        "{genre_url}?api_key={}&language={}",
        percent_encode(&key),
        percent_encode(&language),
    );
    let Some(body) = curl_text(&url).await else {
        tracing::warn!("TMDb genre list request failed; genres will be empty");
        return vec![];
    };
    let Some(genres) = parse_genres(&body) else {
        tracing::warn!("TMDb genre list response was malformed; genres will be empty");
        return vec![];
    };
    *GENRE_CACHE.lock().await = Some((language, genres.clone()));
    genres
}

/// Genre id→name pairs.
type GenreMap = Vec<(i64, String)>;

static GENRE_CACHE: Mutex<Option<(String, GenreMap)>> = Mutex::const_new(None);

/// Download a TMDb poster into the server data directory (never into media
/// folders). Returns true only when the file exists afterwards; failures are
/// non-fatal because the image endpoint falls back to sidecar artwork.
pub async fn download_poster(state: &AppState, poster_path: &str, destination: &FsPath) -> bool {
    if !poster_path.starts_with('/') || poster_path.contains("..") {
        return false;
    }
    if let Some(parent) = destination.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return false;
    }
    let url = format!("{}{poster_path}", state.tmdb.image_base);
    let temporary = destination.with_extension(format!("{}.tmp", crate::auth::id()));
    let Ok(mut child) = Command::new(CURL)
        .args([
            "-sSfL",
            "--max-time",
            "30",
            "--max-filesize",
            "5242880",
            "-o",
        ])
        .arg(&temporary)
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        return false;
    };
    let ok = matches!(child.wait().await, Ok(status) if status.success());
    if ok && replace_download(&temporary, destination).await {
        return true;
    }
    tokio::fs::remove_file(&temporary).await.ok();
    false
}

async fn replace_download(temporary: &FsPath, destination: &FsPath) -> bool {
    if tokio::fs::rename(temporary, destination).await.is_ok() {
        return true;
    }
    if !destination.exists() {
        return false;
    }
    let backup = destination.with_extension(format!("{}.bak", crate::auth::id()));
    if tokio::fs::rename(destination, &backup).await.is_err() {
        return false;
    }
    if tokio::fs::rename(temporary, destination).await.is_ok() {
        tokio::fs::remove_file(backup).await.ok();
        return true;
    }
    // Preserve the previous poster when publishing the new download fails.
    let _ = tokio::fs::rename(backup, destination).await;
    false
}

/// Fetch the TMDb backdrop path for a movie/series details record.
/// `path` is "<movie|tv>/<tmdb id>". Returns None when TMDb is not
/// configured, the request fails, or the record has no backdrop.
pub async fn backdrop_path(state: &AppState, path: &str) -> Option<String> {
    let key = state.provider_key("tmdb")?;
    let url = format!(
        "{}/{}?api_key={}&language={}",
        state.tmdb.api_base,
        path,
        percent_encode(&key),
        percent_encode(&state.tmdb.language),
    );
    let body = curl_text(&url).await?;
    let data: Value = serde_json::from_str(&body).ok()?;
    non_empty(&data["backdrop_path"]).or_else(|| non_empty(&data["still_path"]))
}

/// Fetch a portrait image path from a TMDb details record. Episode records do
/// not expose `poster_path`, so their landscape still is the useful final
/// fallback when a remote Jellyfin server has no primary image.
pub async fn poster_path(state: &AppState, path: &str) -> Option<String> {
    let key = state.provider_key("tmdb")?;
    let url = format!(
        "{}/{}?api_key={}&language={}",
        state.tmdb.api_base,
        path,
        percent_encode(&key),
        percent_encode(&state.tmdb.language),
    );
    let body = curl_text(&url).await?;
    let data: Value = serde_json::from_str(&body).ok()?;
    non_empty(&data["poster_path"]).or_else(|| non_empty(&data["still_path"]))
}

/// Download a TMDb backdrop at landscape-friendly resolution. Mirrors
/// `download_poster` but swaps the configured poster size for `w780`.
pub async fn download_backdrop(
    state: &AppState,
    backdrop_path: &str,
    destination: &FsPath,
) -> bool {
    if !backdrop_path.starts_with('/') || backdrop_path.contains("..") {
        return false;
    }
    if let Some(parent) = destination.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return false;
    }
    let configured = &state.tmdb.image_base;
    let base = match configured.rfind('/') {
        Some(index) => &configured[..=index],
        None => configured.as_str(),
    };
    let url = format!("{base}w780{backdrop_path}");
    let temporary = destination.with_extension(format!("{}.tmp", crate::auth::id()));
    let Ok(mut child) = Command::new(CURL)
        .args([
            "-sSfL",
            "--max-time",
            "30",
            "--max-filesize",
            "5242880",
            "-o",
        ])
        .arg(&temporary)
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        return false;
    };
    let ok = matches!(child.wait().await, Ok(status) if status.success());
    if ok && replace_download(&temporary, destination).await {
        return true;
    }
    tokio::fs::remove_file(&temporary).await.ok();
    false
}

/// Fetch a URL with the system curl binary. Mirrors `scanner::probe`:
/// bounded runtime, bounded output, non-zero exits and oversized bodies are
/// all treated as failures.
async fn curl_text(url: &str) -> Option<String> {
    curl_text_bounded(url, MAX_OUTPUT).await
}

async fn curl_text_bounded(url: &str, limit: u64) -> Option<String> {
    let mut child = Command::new(CURL)
        .args([
            "-sSfL",
            "--retry",
            "2",
            "--retry-all-errors",
            "--retry-delay",
            "1",
            "--max-time",
            &CURL_TIMEOUT_SECS.to_string(),
        ])
        .arg(url)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let bytes = tokio::time::timeout(
        Duration::from_secs((CURL_TIMEOUT_SECS + 2) * 3),
        async move {
            let mut bytes = Vec::new();
            stdout
                .take(limit + 1)
                .read_to_end(&mut bytes)
                .await
                .ok()?;
            if bytes.len() as u64 > limit {
                tracing::warn!(limit, "TMDb response exceeded size limit");
                return None;
            }
            if !child.wait().await.ok()?.success() {
                return None;
            }
            Some(bytes)
        },
    )
    .await
    .ok()??;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Pick the most plausible TMDb match for a scanned file name. Exact title
/// matches and release-year agreement dominate the score.
fn best_match(hits: &[SearchHit], title: &str, year: Option<i64>) -> Option<SearchHit> {
    let lower_title = title.to_ascii_lowercase();
    let normalized = normalize_title(title);
    hits.iter()
        .filter(|hit| normalize_title(&hit.title) == normalized)
        .max_by_key(|hit| {
            let mut score = 0i64;
            if hit.title.eq_ignore_ascii_case(title) {
                score += 1000;
            } else if hit.title.to_ascii_lowercase().contains(&lower_title) {
                score += 250;
            }
            if year.is_some() && hit.release_year() == year {
                score += 500;
            }
            score
                + (hit.rating.unwrap_or(0.0) * 10.0).round() as i64
                + i64::from(hit.poster_path.is_some()) * 5
                + i64::from(hit.overview.is_some()) * 5
        })
        .cloned()
}

fn normalize_title(value: &str) -> String {
    value.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

async fn match_alternate_title(
    state: &AppState,
    hits: &[SearchHit],
    title: &str,
    year: Option<i64>,
    endpoint: (&str, &str),
) -> Result<Option<SearchHit>> {
    let (kind, results_key) = endpoint;
    let key = state.provider_key("tmdb").ok_or_else(|| Error::bad("TMDb is not configured"))?;
    let normalized = normalize_title(title);
    let mut matched = None;
    for hit in hits.iter().filter(|hit| year.is_none() || hit.release_year() == year).take(4) {
        let url = format!("{}/{kind}/{}/alternative_titles?api_key={}", state.tmdb.api_base, hit.id, percent_encode(&key));
        let body = curl_text(&url).await.ok_or_else(|| {
            Error(StatusCode::BAD_GATEWAY, "TMDb alternate title request failed".into())
        })?;
        let response: Value = serde_json::from_str(&body).map_err(|_| {
            Error(StatusCode::BAD_GATEWAY, "Malformed TMDb alternate titles".into())
        })?;
        if response[results_key].as_array().into_iter().flatten().any(|alias| {
            alias["title"].as_str().is_some_and(|value| normalize_title(value) == normalized)
        }) {
            if matched.is_some() {
                return Ok(None);
            }
            matched = Some(hit.clone());
        }
    }
    Ok(matched)
}

/// Split names such as "The Matrix (1999)" or "Coco 2017" into a search
/// title and an optional release-year hint.
fn split_title_year(raw: &str) -> (String, Option<i64>) {
    let name = raw.trim();
    if let (Some(open), Some(close)) = (name.rfind('('), name.rfind(')'))
        && open < close
        && let Ok(year) = name[open + 1..close].trim().parse::<i64>()
        && (1870..=2100).contains(&year)
    {
        let title = name[..open].trim();
        if !title.is_empty() {
            return (title.to_owned(), Some(year));
        }
    }
    let tokens = name.split_whitespace().collect::<Vec<_>>();
    for (index, token) in tokens.iter().enumerate().skip(1) {
        if token.len() == 4
            && let Ok(year) = token.parse::<i64>()
            && (1870..=2100).contains(&year)
        {
            return (tokens[..index].join(" "), Some(year));
        }
    }
    (name.to_owned(), None)
}

/// Normalise a scanned file stem into a human search phrase.
fn clean_title(raw: &str) -> String {
    raw.chars()
        .map(|character| {
            if character.is_alphanumeric() {
                character
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_release_token(token: &str) -> bool {
    let token = token
        .trim_matches(|character: char| !character.is_ascii_alphanumeric() && character != '-')
        .to_ascii_lowercase();
    let compact = token.replace('-', "");
    let resolution = compact
        .strip_suffix(['p', 'i'])
        .is_some_and(|number| matches!(number.parse::<u32>(), Ok(480..=4320)));
    resolution
        || matches!(
            compact.as_str(),
            "4k" | "8k"
                | "uhd"
                | "hdr"
                | "hdr10"
                | "hdr10plus"
                | "dv"
                | "dolbyvision"
                | "x264"
                | "x265"
                | "h264"
                | "h265"
                | "hevc"
                | "av1"
                | "xvid"
                | "divx"
                | "8bit"
                | "10bit"
                | "12bit"
                | "bluray"
                | "brrip"
                | "bdrip"
                | "webrip"
                | "webdl"
                | "hdtv"
                | "dvdrip"
                | "remux"
                | "proper"
                | "repack"
                | "extended"
        )
        || [
            "aac", "ac3", "eac3", "ddp", "dts", "truehd", "atmos", "flac", "mp3",
        ]
        .iter()
        .any(|codec| compact.starts_with(codec))
}

fn strip_release_suffix(raw: &str) -> String {
    let mut title = Vec::new();
    for token in raw.split_whitespace() {
        if !title.is_empty() && (token.starts_with('[') || is_release_token(token)) {
            break;
        }
        title.push(token);
    }
    title
        .join(" ")
        .trim_matches(|character: char| character.is_whitespace() || "-–—[({".contains(character))
        .to_owned()
}

/// Convert a media release name into the title and optional year sent to TMDb.
fn media_title(raw: &str) -> (String, Option<i64>) {
    let cleaned = clean_title(raw);
    let (title, year) = split_title_year(&cleaned);
    let stripped = strip_release_suffix(&title);
    (if stripped.is_empty() { title } else { stripped }, year)
}

/// Parsed TV episode file name: show title plus season/episode numbers.
#[derive(Clone, Debug, PartialEq)]
pub struct EpisodeRef {
    pub show: String,
    pub season: u32,
    pub episode: u32,
}

/// Extract "Show Name", season and episode from stems such as
/// "Breaking Bad S02E05", "Show - 1x03", or "Show S1E4 (2010) 720p".
pub(crate) fn parse_episode(raw: &str) -> Option<EpisodeRef> {
    let name = clean_title(raw);
    let chars: Vec<char> = name.chars().collect();
    let upper: Vec<char> = chars.iter().map(|c| c.to_ascii_uppercase()).collect();

    // A marker must start at a word boundary so show titles like
    // "Better Call Saul S03E01" don't trip on letters inside words.
    fn boundary(chars: &[char], index: usize) -> bool {
        index == 0 || !chars[index - 1].is_ascii_alphanumeric()
    }

    // Accept compact markers and separators normalized to spaces by clean_title.
    for index in 0..upper.len() {
        if upper[index] != 'S' || !boundary(&chars, index) {
            continue;
        }
        let mut cursor = index + 1;
        let season_start = cursor;
        while cursor < upper.len() && upper[cursor].is_ascii_digit() {
            cursor += 1;
        }
        let season_len = cursor - season_start;
        while cursor < upper.len() && upper[cursor].is_whitespace() {
            cursor += 1;
        }
        if season_len == 0 || season_len > 3 || cursor >= upper.len() || upper[cursor] != 'E' {
            continue;
        }
        cursor += 1;
        let episode_start = cursor;
        while cursor < upper.len() && upper[cursor].is_ascii_digit() {
            cursor += 1;
        }
        let episode_len = cursor - episode_start;
        if episode_len == 0 || episode_len > 3 {
            continue;
        }
        if cursor < chars.len() && chars[cursor].is_ascii_alphanumeric() {
            continue;
        }
        let show: String = chars[..index]
            .iter()
            .collect::<String>()
            .trim()
            .trim_end_matches(['-', '–'])
            .trim()
            .to_owned();
        if show.is_empty() {
            continue;
        }
        let season: String = upper[season_start..season_start + season_len]
            .iter()
            .collect();
        let episode: String = upper[episode_start..episode_start + episode_len]
            .iter()
            .collect();
        return Some(EpisodeRef {
            show,
            season: season.parse().ok()?,
            episode: episode.parse().ok()?,
        });
    }

    // "1x02" form: 1-2 digits + X + 1-3 digits + boundary. Digits may sit
    // directly before the X (they are the season), but letters may not, so
    // words like "mix" never match.
    for index in 0..upper.len() {
        if upper[index] != 'X' || (index > 0 && chars[index - 1].is_ascii_alphabetic()) {
            continue;
        }
        let season_end = index;
        let season_start = if season_end >= 2 && upper[season_end - 2].is_ascii_digit() {
            season_end - 2
        } else if season_end >= 1 && upper[season_end - 1].is_ascii_digit() {
            season_end - 1
        } else {
            continue;
        };
        let after = index + 1;
        let episode_start = after;
        let mut episode_end = episode_start;
        while episode_end < upper.len() && upper[episode_end].is_ascii_digit() {
            episode_end += 1;
        }
        let episode_len = episode_end - episode_start;
        if episode_len == 0 || episode_len > 3 {
            continue;
        }
        if episode_end < chars.len() && chars[episode_end].is_ascii_alphanumeric() {
            continue;
        }
        let show: String = chars[..season_start]
            .iter()
            .collect::<String>()
            .trim()
            .trim_end_matches(['-', '–'])
            .trim()
            .to_owned();
        if show.is_empty() {
            continue;
        }
        let season: String = upper[season_start..season_end].iter().collect();
        let episode: String = upper[episode_start..episode_end].iter().collect();
        return Some(EpisodeRef {
            show,
            season: season.parse().ok()?,
            episode: episode.parse().ok()?,
        });
    }
    None
}

/// Fetch TMDb data for one movie item and persist it (release year, overview,
/// genres, rating, TMDb id) plus its poster under the data directory. Missing
/// matches are `Ok(())` — only request failures become errors, which the scan
/// counts as metadata failures.
pub async fn enrich_movie(state: &AppState, item_id: &str, raw_name: &str) -> Result<()> {
    if !state.provider_configured("tmdb") {
        return Ok(());
    }
    tokio::time::sleep(ENRICHMENT_DELAY).await;
    match_and_apply(state, item_id, raw_name, None)
        .await
        .map(|_| ())
}

/// Query TMDb's TV show search endpoint. Reuses `SearchHit`/`parse_search`,
/// which normalise the TV field names (`name`, `first_air_date`).
pub async fn search_tv(state: &AppState, query: &str) -> Result<Vec<SearchHit>> {
    let Some(key) = state.provider_key("tmdb") else {
        return Err(Error::internal("TMDb is not configured"));
    };
    let search_url = format!("{}/search/tv", state.tmdb.api_base);
    let url = format!(
        "{search_url}?api_key={}&language={}&include_adult=false&query={}",
        percent_encode(&key),
        percent_encode(&state.tmdb.language),
        percent_encode(query),
    );
    let Some(body) = curl_text(&url).await else {
        return Err(Error(
            StatusCode::BAD_GATEWAY,
            "TMDb TV search request failed".into(),
        ));
    };
    parse_search(&body).ok_or_else(|| {
        Error(
            StatusCode::BAD_GATEWAY,
            "TMDb TV search response was malformed".into(),
        )
    })
}

async fn tv_details(state: &AppState, path: &str) -> Result<Value> {
    let key = state
        .provider_key("tmdb")
        .ok_or_else(|| Error::bad("TMDb is not configured"))?;
    let url = format!(
        "{}/tv/{}?api_key={}&language={}",
        state.tmdb.api_base,
        path,
        percent_encode(&key),
        percent_encode(&state.tmdb.language)
    );
    let limit = if path.split('/').count() == 3 && path.contains("/season/") {
        8 * MAX_OUTPUT
    } else {
        MAX_OUTPUT
    };
    let body = curl_text_bounded(&url, limit).await.ok_or_else(|| {
        Error(
            StatusCode::BAD_GATEWAY,
            "TMDb details request failed".into(),
        )
    })?;
    let data: Value = serde_json::from_str(&body)
        .map_err(|_| Error(StatusCode::BAD_GATEWAY, "Malformed TMDb details".into()))?;
    if data["id"].as_i64().is_none() {
        return Err(Error(
            StatusCode::BAD_GATEWAY,
            "Missing TMDb identifier".into(),
        ));
    }
    Ok(data)
}

async fn store_tv(state: &AppState, item: &str, data: Value) -> Result<bool> {
    let poster = non_empty(&data["poster_path"]).or_else(|| non_empty(&data["still_path"]));
    let backdrop = non_empty(&data["backdrop_path"]);
    let item_id = item.to_owned();
    let changed = state.db.call(move |c| {
        let genres = data["genres"].as_array().map(|a|a.iter().filter_map(|v|v["name"].as_str()).collect::<Vec<_>>());
        let year = data["first_air_date"].as_str().or_else(||data["air_date"].as_str()).and_then(|v|v.get(..4)).and_then(|v|v.parse::<i64>().ok());
        Ok(c.execute("UPDATE items SET tmdb_id=?2,name=COALESCE(?3,name),overview=?4,year=?5,rating=?6,genres=COALESCE(?7,genres) WHERE id=?1",
            params![item_id,data["id"].as_i64().map(|v|v.to_string()),non_empty(&data["name"]),non_empty(&data["overview"]),year,data["vote_average"].as_f64(),genres.map(|g|serde_json::to_string(&g).unwrap())])?)
    }).await?;
    if changed > 0 {
        let artwork = state.data_dir.join("artwork");
        let poster_destination = artwork.join(format!("{item}.jpg"));
        let backdrop_destination = artwork.join(format!("{item}-backdrop.jpg"));
        let (poster_ok, backdrop_ok) = tokio::join!(
            async {
                match poster.as_deref() {
                    Some(path) => download_poster(state, path, &poster_destination).await,
                    None => true,
                }
            },
            async {
                match backdrop.as_deref() {
                    Some(path) => download_backdrop(state, path, &backdrop_destination).await,
                    None => true,
                }
            }
        );
        if !poster_ok {
            tracing::warn!(item = %item, "TMDb poster download failed");
        }
        if !backdrop_ok {
            tracing::warn!(item = %item, "TMDb backdrop download failed");
        }
    }
    Ok(changed > 0)
}
async fn provider_id(state: &AppState, item: &str) -> Result<Option<String>> {
    let item = item.to_owned();
    state
        .db
        .call(move |c| {
            Ok(
                c.query_row("SELECT tmdb_id FROM items WHERE id=?1", [item], |r| {
                    r.get(0)
                })?,
            )
        })
        .await
}
pub(crate) async fn aired_season_counts(state: &AppState, name: &str) -> Result<Vec<(u32, u32)>> {
    if !state.provider_configured("tmdb") {
        return Ok(Vec::new());
    }
    let Some(hit) = match_series(state, name).await? else {
        return Ok(Vec::new());
    };
    let details = tv_details(state, &hit.id.to_string()).await?;
    let mut order: Vec<_> = details["seasons"].as_array().into_iter().flatten()
        .filter_map(|season| {
            let number = u32::try_from(season["season_number"].as_u64()?).ok()?;
            let count = u32::try_from(season["episode_count"].as_u64()?).ok()?;
            (number > 0).then_some((number, count))
        })
        .collect();
    order.sort_unstable();
    if order.iter().enumerate().any(|(index, (season, _))| *season as usize != index + 1) {
        return Ok(Vec::new());
    }
    Ok(order)
}

async fn match_series(state: &AppState, name: &str) -> Result<Option<SearchHit>> {
    let (title, year) = media_title(name);
    match_series_title(state, &title, year).await
}

async fn match_series_title(state: &AppState, title: &str, year: Option<i64>) -> Result<Option<SearchHit>> {
    let mut hits = search_tv(state, title).await?;
    if let Some(year) = year {
        hits.retain(|hit| hit.release_year() == Some(year));
    }
    if let Some(hit) = best_match(&hits, title, year) {
        return Ok(Some(hit));
    }
    if let Some((base, suffix)) = title.rsplit_once(' ')
        && matches!(suffix.to_ascii_lowercase().as_str(), "uk" | "us")
        && year.is_some()
    {
        let mut hits = search_tv(state, base).await?;
        hits.retain(|hit| hit.release_year() == year);
        if let Some(hit) = best_match(&hits, base, year) {
            return Ok(Some(hit));
        }
    }
    match_alternate_title(state, &hits, title, year, ("tv", "results")).await
}

pub async fn enrich_series(state: &AppState, item: &str) -> Result<bool> {
    enrich_series_with_hint(state, item, None).await
}

async fn enrich_series_with_hint(state: &AppState, item: &str, episode_name: Option<&str>) -> Result<bool> {
    let name = state
        .db
        .call({
            let item = item.to_owned();
            move |c| {
                Ok(
                    c.query_row("SELECT name FROM items WHERE id=?1", [item], |r| {
                        r.get::<_, String>(0)
                    })?,
                )
            }
        })
        .await?;
    let provider = if let Some(provider) = provider_id(state, item).await? {
        provider
    } else {
        let (title, year) = media_title(&name);
        let mut hit = match_series_title(state, &title, year).await?;
        if hit.is_none()
            && let Some(reference) = episode_name.and_then(parse_episode)
        {
            let (fallback, fallback_year) = media_title(&reference.show);
            if normalize_title(&fallback) != normalize_title(&title) {
                hit = match_series_title(state, &fallback, year.or(fallback_year)).await?;
            }
        }
        let Some(hit) = hit else {
            return Ok(false);
        };
        hit.id.to_string()
    };
    store_tv(state, item, tv_details(state, &provider).await?).await
}
pub async fn enrich_season(state: &AppState, item: &str) -> Result<bool> {
    enrich_season_with_hint(state, item, None).await
}

async fn enrich_season_with_hint(state: &AppState, item: &str, episode_name: Option<&str>) -> Result<bool> {
    let (series, number) = state
        .db
        .call({
            let item = item.to_owned();
            move |c| {
                Ok(c.query_row(
                    "SELECT parent_id,index_number FROM items WHERE id=?1",
                    [item],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<u32>>(1)?)),
                )?)
            }
        })
        .await?;
    if provider_id(state, &series).await?.is_none()
        && !enrich_series_with_hint(state, &series, episode_name)
            .await
            .map_err(|Error(status, message)| Error(status, format!("Series {series}: {message}")))?
    {
        return Ok(false);
    }
    let Some(number) = number else {
        return Ok(false);
    };
    let provider = provider_id(state, &series)
        .await?
        .ok_or_else(Error::missing)?;
    store_tv(
        state,
        item,
        tv_details(state, &format!("{provider}/season/{number}")).await?,
    )
    .await
}
async fn enrich_tv_parents(state: &AppState, season: &str, episode_name: Option<&str>) -> Result<bool> {
    let season_key = season.to_owned();
    let (series, path, year, provider) = state.db.call(move |c| {
        Ok(c.query_row(
            "SELECT p.id,p.path,p.year,p.tmdb_id FROM items s JOIN items p ON p.id=s.parent_id WHERE s.id=?1",
            [season_key],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, Option<String>>(3)?)),
        )?)
    }).await?;
    let mut corrected = false;
    // Synthetic series paths preserve the original folder name after enrichment
    // replaces the display title with TMDb's canonical name.
    if let Some((_, encoded)) = path.strip_prefix("series://").and_then(|p| p.rsplit_once('/'))
        && let Ok(bytes) = hex::decode(encoded)
        && let Ok(source) = String::from_utf8(bytes)
        && let Some(expected) = media_title(&source).1
        && year.is_some_and(|actual| actual != expected)
        && let Some(hit) = match_series(state, &source).await?
        && Some(hit.id.to_string()) != provider
    {
        let details = tv_details(state, &hit.id.to_string()).await?;
        if store_tv(state, &series, details).await? {
            state.db.call(move |c| {
                c.execute(
                    "UPDATE items SET tmdb_id=NULL,overview=NULL,rating=NULL,genres='[]',year=NULL
                     WHERE parent_id=?1 OR parent_id IN (SELECT id FROM items WHERE parent_id=?1)",
                    [series],
                )?;
                Ok(())
            }).await?;
            corrected = true;
        }
    }
    if provider_id(state, season).await?.is_none() {
        if let Err(error) = enrich_season_with_hint(state, season, episode_name).await {
            if !corrected {
                return Err(error);
            }
            tracing::warn!(season_id = %season, %error, "TMDb season lookup failed after correcting series");
        }
    }
    Ok(corrected)
}
pub async fn enrich_episode(state: &AppState, item: &str, raw_name: &str) -> Result<bool> {
    fetch_episode_metadata(state, item, Some(raw_name), &mut EpisodeCatalog::default()).await
}

#[derive(Default)]
pub(crate) struct EpisodeCatalog {
    episodes: std::collections::HashMap<String, Vec<Value>>,
    failed_parents: std::collections::HashSet<String>,
}

fn episode_part_key(title: &str) -> (String, Option<u32>) {
    static PART: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)(?:[\s._-]+(?:part|pt)[\s._-]*([0-9]+)|\s*\(([0-9]+)\))$").unwrap()
    });
    let title = title.trim();
    if let Some(captures) = PART.captures(title) {
        let part = captures.get(1).or_else(|| captures.get(2))
            .and_then(|part| part.as_str().parse().ok());
        return (normalize_title(&title[..captures.get(0).unwrap().start()]), part);
    }
    (normalize_title(title), None)
}

async fn cross_season_episode(
    state: &AppState,
    catalog: &mut EpisodeCatalog,
    provider: &str,
    series: &str,
    title: &str,
) -> Result<Option<Value>> {
    if !catalog.episodes.contains_key(provider) {
        let details = tv_details(state, provider).await?;
        let Some(seasons) = details["seasons"].as_array() else {
            return Ok(None);
        };
        let mut episodes = Vec::new();
        for season in seasons.iter().filter_map(|season| season["season_number"].as_u64()) {
            let mut data = match tv_details(state, &format!("{provider}/season/{season}")).await {
                Ok(data) => data,
                Err(error) => {
                    tracing::warn!(%provider, %season, %error, "Skipping unavailable TMDb season in episode search");
                    continue;
                }
            };
            if let Some(entries) = data["episodes"].as_array_mut() {
                for mut episode in entries.drain(..) {
                    if let Some(fields) = episode.as_object_mut() {
                        fields.retain(|key, _| matches!(key.as_str(),
                            "id" | "name" | "overview" | "air_date" | "vote_average" | "still_path"));
                    }
                    episodes.push(episode);
                }
            }
        }
        catalog.episodes.insert(provider.to_owned(), episodes);
    }
    let (title, part) = episode_part_key(title);
    let with_series = format!("{}{title}", normalize_title(series));
    let mut matches = catalog.episodes[provider].iter().filter(|episode| {
        episode["name"].as_str().is_some_and(|name| {
            let (candidate, candidate_part) = episode_part_key(name);
            (candidate == title || candidate == with_series) && candidate_part == part
        })
    });
    let first = matches.next();
    Ok(first.filter(|_| matches.next().is_none()).cloned())
}

fn numbered_episode_title(name: &str) -> Option<String> {
    static MARKER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b(?:s[0-9]{1,3}\s*e[0-9]{1,3}|[0-9]{1,3}x[0-9]{1,3})\b").unwrap()
    });
    let cleaned = clean_title(name);
    let marker = MARKER.find(&cleaned)?;
    let title = strip_release_suffix(cleaned[marker.end()..].trim());
    (!title.is_empty()).then_some(title)
}

fn episode_title_key(title: &str) -> String {
    static PART: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\s+(?:part|pt)\s*[0-9]+$").unwrap()
    });
    normalize_title(&PART.replace(&clean_title(title), ""))
}

async fn fetch_episode_metadata(state: &AppState, item: &str, episode_name: Option<&str>, catalog: &mut EpisodeCatalog) -> Result<bool> {
    let reference = state.db.call({let item=item.to_owned();move |c| Ok(c.query_row(
        "SELECT e.parent_id,e.index_number,e.parent_index_number,p.id,e.path,p.name FROM items e JOIN items s ON s.id=e.parent_id JOIN items p ON p.id=s.parent_id WHERE e.id=?1",[item],
        |r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<u32>>(1)?,r.get::<_,Option<u32>>(2)?,r.get::<_,String>(3)?,r.get::<_,String>(4)?,r.get::<_,String>(5)?))).optional()?)}).await?;
    let Some((season, Some(episode), number, series, path, series_name)) = reference else {
        return Ok(false);
    };
    let raw = FsPath::new(&path).file_stem().and_then(|stem| stem.to_str());
    let Some(number) = number.or_else(|| {
        let raw = raw?;
        parse_episode(raw).or_else(|| parse_episode(&format!("{series_name} {raw}")))
            .map(|reference| reference.season)
    }) else {
        return Ok(false);
    };
    if episode_name.is_some()
        && let Err(error) = enrich_tv_parents(state, &season, episode_name).await
    {
        if provider_id(state, &series).await?.is_none() {
            return Err(error);
        }
        tracing::warn!(season_id = %season, %error, "TMDb parent lookup failed during episode refresh");
    }
    let Some(provider) = provider_id(state, &series).await? else {
        return Ok(false);
    };
    let result = tv_details(
        state,
        &format!("{provider}/season/{number}/episode/{episode}"),
    )
    .await;
    if let Some(title) = raw.and_then(numbered_episode_title) {
        let fallback_season = if episode == 0 { 0 } else { number };
        let key = episode_title_key(&title);
        let with_series = format!("{}{key}", normalize_title(&series_name));
        let explicit_part = key != normalize_title(&title);
        if !key.is_empty() && (result.is_err() || explicit_part)
            && let Ok(details) = tv_details(state, &format!("{provider}/season/{fallback_season}")).await
        {
            let mut matches = details["episodes"].as_array().into_iter().flatten().filter(|candidate| {
                candidate["name"].as_str().is_some_and(|name| {
                    if episode_part_key(name).1.is_some() {
                        return episode_part_key(name) == episode_part_key(&title);
                    }
                    let candidate = episode_title_key(name);
                    candidate == key || candidate == with_series
                })
            });
            if let Some(candidate) = matches.next()
                && matches.next().is_none()
            {
                return store_tv(state, item, candidate.clone()).await;
            }
        }
        if result.is_err()
            && let Some(candidate) = cross_season_episode(state, catalog, &provider, &series_name, &title).await?
        {
            return store_tv(state, item, candidate).await;
        }
    }
    store_tv(state, item, result?).await
}

/// Metadata is optional during indexing. Count and log errors without
/// returning them to the scanner or retrying a failed season from the episode.
pub(crate) async fn enrich_scan_item(
    state: &AppState,
    id: &str,
    name: &str,
    kind: &str,
    season: Option<&str>,
    needs_metadata: bool,
    catalog: &mut EpisodeCatalog,
) -> u64 {
    if !state.provider_configured("tmdb") {
        return 0;
    }
    let mut failures = 0;
    let mut corrected = false;
    if let Some(season_id) = season
        && !catalog.failed_parents.contains(season_id)
    {
        match enrich_tv_parents(state, season_id, Some(name)).await {
            Ok(changed) => corrected = changed,
            Err(error) => {
                catalog.failed_parents.insert(season_id.to_owned());
                tracing::warn!(%season_id, episode = %name, status = %error.0, %error,
                    "TMDb series or season lookup failed");
                failures += 1;
            }
        }
    }
    if needs_metadata || corrected {
        let result = match kind {
            "Movie" => enrich_movie(state, id, name).await,
            "Episode" => fetch_episode_metadata(state, id, None, catalog).await.map(|_| ()),
            _ => Ok(()),
        };
        if let Err(error) = result {
            tracing::warn!(item_id = %id, title = %name, item_type = %kind,
                status = %error.0, %error, "TMDb metadata lookup failed");
            failures += 1;
        }
    }
    failures
}

/// Shared implementation for scan enrichment and the manual refresh endpoint.
/// `year_override` comes from an explicit admin request. `Ok(true)` means a
/// TMDb match was found and stored.
async fn match_and_apply(
    state: &AppState,
    item_id: &str,
    raw_name: &str,
    year_override: Option<i64>,
) -> Result<bool> {
    let (title, filename_year) = media_title(raw_name);
    let year = year_override.or(filename_year);
    // A clean title is the strongest signal. Adding a year to the first query
    // can hide valid results when a filename contains the wrong year.
    let mut hits = search(state, &title, None).await?;
    let mut matched = best_match(&hits, &title, year);
    if matched.is_none() && year.is_some() {
        let year_hits = search(state, &title, year).await?;
        matched = best_match(&year_hits, &title, year);
        for hit in year_hits {
            if !hits.iter().any(|candidate| candidate.id == hit.id) {
                hits.push(hit);
            }
        }
    }
    if matched.is_none() {
        matched = match_alternate_title(state, &hits, &title, year, ("movie", "titles")).await?;
    }
    let Some(hit) = matched else {
        tracing::info!(item = %item_id, title = %title, "No TMDb match found");
        return Ok(false);
    };
    apply_movie_hit(state, item_id, &hit, year_override.or(filename_year)).await
}

async fn apply_movie_hit(
    state: &AppState,
    item_id: &str,
    hit: &SearchHit,
    fallback_year: Option<i64>,
) -> Result<bool> {
    let genre_names = genre_map(state)
        .await
        .into_iter()
        .filter(|(genre_id, _)| hit.genre_ids.contains(genre_id))
        .map(|(_, name)| name)
        .collect::<Vec<_>>();
    let genres = serde_json::to_string(&genre_names).unwrap_or_else(|_| "[]".to_owned());
    let year = hit.release_year().or(fallback_year);
    let tmdb_id = hit.id.to_string();
    let overview = hit.overview.clone();
    let rating = hit.rating;
    let title = hit.title.clone();
    let stored = state
        .db
        .call({
            let item_id = item_id.to_owned();
            move |c| {
                Ok(c.execute(
                    "UPDATE items SET tmdb_id=?2, year=?3, overview=?4, genres=?5, rating=?6,name=?7
                     WHERE id=?1",
                    params![item_id, tmdb_id, year, overview, genres, rating, title],
                )?)
            }
        })
        .await?;
    if stored == 0 {
        // The item vanished mid-scan; there is nothing to enrich.
        return Ok(false);
    }
    let artwork = state.data_dir.join("artwork");
    let poster_destination = artwork.join(format!("{item_id}.jpg"));
    let backdrop_destination = artwork.join(format!("{item_id}-backdrop.jpg"));
    let (poster_ok, backdrop_ok) = tokio::join!(
        async {
            match hit.poster_path.as_deref() {
                Some(path) => download_poster(state, path, &poster_destination).await,
                None => true,
            }
        },
        async {
            match hit.backdrop_path.as_deref() {
                Some(path) => download_backdrop(state, path, &backdrop_destination).await,
                None => true,
            }
        }
    );
    if !poster_ok {
        tracing::warn!(item = %item_id, "TMDb poster download failed");
    }
    if !backdrop_ok {
        tracing::warn!(item = %item_id, "TMDb backdrop download failed");
    }
    tracing::info!(item = %item_id, tmdb = %hit.id, title = %hit.title, "TMDb metadata stored");
    Ok(true)
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub struct MatchRequest {
    pub name: Option<String>,
    pub year: Option<i64>,
}

async fn local_movie(state: &AppState, item_id: &str) -> Result<String> {
    state
        .db
        .call({
            let item_id = item_id.to_owned();
            move |c| {
                let path = c
                    .query_row(
                        "SELECT path FROM items WHERE id=?1 AND kind='Movie' AND remote_server_id IS NULL",
                        [item_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                path.ok_or_else(Error::missing)
            }
        })
        .await
}

pub async fn matches(
    auth: Auth,
    State(state): State<AppState>,
    Path(item_id): Path<String>,
    body: Option<Json<MatchRequest>>,
) -> Result<Json<Value>> {
    auth.admin()?;
    if !state.provider_configured("tmdb") {
        return Err(Error(
            StatusCode::SERVICE_UNAVAILABLE,
            "TMDb is not configured. Add its API key in Administration -> API keys.".into(),
        ));
    }
    let path = local_movie(&state, &item_id).await?;
    let input = body.map(|Json(value)| value).unwrap_or_default();
    let stem = FsPath::new(&path)
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or(&path);
    let (parsed_title, parsed_year) = media_title(stem);
    let query = input
        .name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(&parsed_title);
    let hits = search(&state, query, input.year.or(parsed_year)).await?;
    let matches = hits
        .iter()
        .take(20)
        .map(|hit| public_match(&state, hit))
        .collect::<Vec<_>>();
    Ok(Json(
        json!({ "Items": matches, "Query": query, "Year": input.year.or(parsed_year) }),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ApplyMatchRequest {
    pub tmdb_id: i64,
}

pub async fn apply_match(
    auth: Auth,
    State(state): State<AppState>,
    Path(item_id): Path<String>,
    Json(input): Json<ApplyMatchRequest>,
) -> Result<Json<Value>> {
    auth.admin()?;
    local_movie(&state, &item_id).await?;
    let hit = movie_by_id(&state, input.tmdb_id).await?;
    apply_movie_hit(&state, &item_id, &hit, None).await?;
    Ok(Json(json!({"Applied":true,"ItemId":item_id})))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
pub struct RefreshRequest {
    /// Optional replacement search phrase (e.g. the real title when the file
    /// name is unreadable).
    pub name: Option<String>,
    /// Optional release-year hint used to disambiguate the search.
    pub year: Option<i64>,
}

/// POST /Items/{id}/Metadata/Refresh — re-run the TMDb match for one movie on
/// demand. Admin-only. `{"Matched":false}` means TMDb had no plausible hit;
/// the caller should refetch the item to see any stored metadata.
pub async fn refresh(
    auth: Auth,
    State(state): State<AppState>,
    Path(item_id): Path<String>,
    body: Option<Json<RefreshRequest>>,
) -> Result<Json<Value>> {
    auth.admin()?;
    if !state.provider_configured("tmdb") {
        return Err(Error(
            StatusCode::SERVICE_UNAVAILABLE,
            "TMDb is not configured. Add its API key in Administration → API keys.".into(),
        ));
    }
    let input = body.map(|Json(input)| input).unwrap_or_default();
    let (name, kind): (String, String) = state
        .db
        .call({
            let item_id = item_id.clone();
            move |c| {
                c.query_row(
                    "SELECT CASE WHEN kind='Movie' THEN path ELSE name END,kind FROM items WHERE id=?1",
                    params![item_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?
                .ok_or_else(Error::missing)
            }
        })
        .await?;
    if !matches!(kind.as_str(), "Movie" | "Episode" | "Series" | "Season") {
        return Err(Error::bad(
            "This item does not support TMDb metadata refresh",
        ));
    }
    let name = if kind == "Movie" {
        FsPath::new(&name)
            .file_stem()
            .and_then(|v| v.to_str())
            .unwrap_or(&name)
            .to_owned()
    } else {
        name
    };
    let search_name = input.name.as_deref().unwrap_or(&name);
    let matched = if kind == "Episode" {
        enrich_episode(&state, &item_id, search_name).await?
    } else if kind == "Series" {
        enrich_series(&state, &item_id).await?
    } else if kind == "Season" {
        enrich_season(&state, &item_id).await?
    } else {
        match_and_apply(&state, &item_id, search_name, input.year).await?
    };
    Ok(Json(json!({ "Matched": matched, "ItemId": item_id })))
}

/// Minimal RFC 3986 unreserved-character encoder for query parameters.
fn percent_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = Vec::<u8>::with_capacity(input.len());
    for byte in input.as_bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(byte) {
            out.push(*byte);
        } else {
            out.push(b'%');
            out.push(HEX[(byte >> 4) as usize]);
            out.push(HEX[(byte & 0x0F) as usize]);
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn non_empty(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn parse_search(body: &str) -> Option<Vec<SearchHit>> {
    let data: Value = serde_json::from_str(body).ok()?;
    Some(
        data["results"]
            .as_array()?
            .iter()
            .filter_map(|result| {
                let id = result["id"].as_i64()?;
                // Movies use "title"/"release_date"; TV uses "name"/"first_air_date".
                let title = result["title"]
                    .as_str()
                    .or_else(|| result["name"].as_str())?;
                let release_date = result["release_date"]
                    .as_str()
                    .or_else(|| result["first_air_date"].as_str())
                    .map(str::to_owned)
                    .filter(|date| !date.is_empty());
                Some(SearchHit {
                    id,
                    title: title.to_owned(),
                    release_date,
                    overview: non_empty(&result["overview"]),
                    poster_path: non_empty(&result["poster_path"]),
                    backdrop_path: non_empty(&result["backdrop_path"]),
                    rating: result["vote_average"]
                        .as_f64()
                        .filter(|rating| rating.is_finite() && *rating > 0.0),
                    genre_ids: result["genre_ids"]
                        .as_array()
                        .map(|genres| {
                            genres
                                .iter()
                                .filter_map(|genre| genre.as_i64())
                                .collect::<Vec<i64>>()
                        })
                        .unwrap_or_default(),
                })
            })
            .collect(),
    )
}

fn parse_genres(body: &str) -> Option<GenreMap> {
    let data: Value = serde_json::from_str(body).ok()?;
    Some(
        data["genres"]
            .as_array()?
            .iter()
            .filter_map(|genre| {
                let id = genre["id"].as_i64()?;
                let name = genre["name"].as_str()?;
                Some((id, name.to_owned()))
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn downloaded_poster_replaces_an_existing_file() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("poster.jpg");
        let temporary = directory.path().join("poster.tmp");
        tokio::fs::write(&destination, b"old").await.unwrap();
        tokio::fs::write(&temporary, b"new").await.unwrap();

        assert!(replace_download(&temporary, &destination).await);
        assert_eq!(tokio::fs::read(&destination).await.unwrap(), b"new");
        assert!(!temporary.exists());
    }

    #[test]
    fn splits_titles_with_parenthesised_years() {
        assert_eq!(
            split_title_year("The Matrix (1999)"),
            ("The Matrix".to_owned(), Some(1999))
        );
        // A year inside parentheses wins even with technical noise after it.
        assert_eq!(
            split_title_year("Up (2009) 1080p"),
            ("Up".to_owned(), Some(2009))
        );
        assert_eq!(
            split_title_year("Coco 2017"),
            ("Coco".to_owned(), Some(2017))
        );
        assert_eq!(split_title_year("Alien"), ("Alien".to_owned(), None));
        assert_eq!(split_title_year("(1999)"), ("(1999)".to_owned(), None));
    }

    #[test]
    fn cleans_file_stems() {
        assert_eq!(
            clean_title("Big.Buck.Bunny.2008.1080p"),
            "Big Buck Bunny 2008 1080p"
        );
        assert_eq!(clean_title("my_movie-name"), "my movie name");
        assert_eq!(clean_title("   spaced   out  "), "spaced out");
        assert_eq!(clean_title("fight.club"), "fight club");
        assert_eq!(
            clean_title("Spider-Man: No Way Home"),
            "Spider Man No Way Home"
        );
    }

    #[test]
    fn parses_release_style_movie_names() {
        assert_eq!(
            media_title("Fight Club (1999) [2160p x265 10bit]"),
            ("Fight Club".to_owned(), Some(1999))
        );
        assert_eq!(
            media_title("Hugo 2011 2160p 4K BluRay x265 10bit AAC5 1-[YTS MX]"),
            ("Hugo".to_owned(), Some(2011))
        );
        assert_eq!(
            media_title("Arrival.2160p.UHD.BluRay.x265.10bit.DTS"),
            ("Arrival".to_owned(), None)
        );
        assert_eq!(
            media_title("Dune 2160p 2021 BluRay"),
            ("Dune".to_owned(), Some(2021))
        );
    }

    #[test]
    fn percent_encoding_preserves_query_safety() {
        assert_eq!(percent_encode("up (2009)"), "up%20%282009%29");
        assert_eq!(percent_encode("a&b=c/d?e"), "a%26b%3Dc%2Fd%3Fe");
        assert_eq!(percent_encode("Café"), "Caf%C3%A9");
        assert_eq!(percent_encode("safe-._~09"), "safe-._~09");
    }

    #[test]
    fn parses_search_payloads() {
        let body = r#"{"results":[
            {"id":27205,"title":"Inception","release_date":"2010-07-16",
             "overview":"Cobb steals secrets.","poster_path":"/9gk.jpg",
             "vote_average":8.4,"genre_ids":[28,878]},
            {"id":1,"title":"Broken","overview":"","vote_average":0}
        ]}"#;
        let hits = parse_search(body).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].id, 27205);
        assert_eq!(hits[0].release_year(), Some(2010));
        assert_eq!(hits[0].genre_ids, vec![28, 878]);
        assert_eq!(hits[0].rating, Some(8.4));
        assert!(hits[1].poster_path.is_none());
        assert!(hits[1].rating.is_none());
        assert!(parse_search("not json").is_none());
    }

    #[test]
    fn parses_genre_payloads() {
        let body = r#"{"genres":[{"id":28,"name":"Action"},{"id":878,"name":"Science Fiction"}]}"#;
        let genres = parse_genres(body).unwrap();
        assert_eq!(
            genres,
            vec![
                (28, "Action".to_owned()),
                (878, "Science Fiction".to_owned())
            ]
        );
        assert!(parse_genres("{}").is_none());
    }

    #[test]
    fn parses_tv_search_payloads() {
        let body = r#"{"results":[
            {"id":1396,"name":"Breaking Bad","first_air_date":"2008-01-20",
             "overview":"A teacher cooks.","poster_path":"/gg.jpg","vote_average":8.9,
             "genre_ids":[18]},
            {"id":60059,"name":"Better Call Saul","first_air_date":"2015-02-08",
             "overview":"Lawyer show.","poster_path":null,"vote_average":8.7}
        ]}"#;
        let hits = parse_search(body).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].title, "Breaking Bad");
        assert_eq!(hits[0].release_year(), Some(2008));
    }

    #[test]
    fn parses_common_episode_file_names() {
        assert_eq!(
            parse_episode("Breaking Bad S02E05 720p"),
            Some(EpisodeRef {
                show: "Breaking Bad".into(),
                season: 2,
                episode: 5
            })
        );
        assert_eq!(
            parse_episode("Show - 1x03 - Title"),
            Some(EpisodeRef {
                show: "Show".into(),
                season: 1,
                episode: 3
            })
        );
        assert_eq!(
            parse_episode("Better Call Saul S03E01"),
            Some(EpisodeRef {
                show: "Better Call Saul".into(),
                season: 3,
                episode: 1
            })
        );
        // Titles containing letters that merely look like markers must not
        // split mid-word, and no-marker names return None.
        assert_eq!(parse_episode("Scenes from a Marriage"), None);
        assert_eq!(parse_episode("Some movie without a marker"), None);
    }

    #[test]
    fn prefers_exact_title_and_year_matches() {
        let hits = vec![
            SearchHit {
                id: 1,
                title: "Up".into(),
                release_date: Some("1934-01-01".into()),
                overview: None,
                poster_path: None,
                backdrop_path: None,
                rating: Some(5.0),
                genre_ids: vec![],
            },
            SearchHit {
                id: 2,
                title: "Up".into(),
                release_date: Some("2009-05-29".into()),
                overview: Some("Carl".into()),
                poster_path: Some("/up.jpg".into()),
                backdrop_path: Some("/up-wide.jpg".into()),
                rating: Some(7.8),
                genre_ids: vec![],
            },
        ];
        assert_eq!(best_match(&hits, "Up", Some(2009)).unwrap().id, 2);
        assert_eq!(best_match(&hits, "up", None).unwrap().id, 2);
        assert!(best_match(&[], "Up", Some(2009)).is_none());
    }
}
