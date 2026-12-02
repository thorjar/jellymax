use crate::{
    AppState,
    auth::{Auth, id},
    error::{Error, Result},
};
use axum::{Json, extract::State, http::StatusCode};
use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::PathBuf,
    time::{Duration, UNIX_EPOCH},
};
use tokio::{process::Command, sync::mpsc};
use walkdir::WalkDir;

#[derive(Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ScanStatus {
    pub id: String,
    pub state: String,
    pub scanned: u64,
    pub removed: u64,
    pub probe_failures: u64,
    pub metadata_failures: u64,
    /// "TMDb" when a TMDb API key is configured, otherwise "Disabled".
    pub metadata_provider: String,
    pub errors: Vec<String>,
}
impl Default for ScanStatus {
    fn default() -> Self {
        Self {
            id: "library-scan".into(),
            state: "Idle".into(),
            scanned: 0,
            removed: 0,
            probe_failures: 0,
            metadata_failures: 0,
            metadata_provider: "Disabled".into(),
            errors: vec![],
        }
    }
}
pub async fn status(auth: Auth, State(state): State<AppState>) -> Result<Json<Vec<ScanStatus>>> {
    auth.admin()?;
    let mut status = state.scan_status.read().await.clone();
    status.metadata_provider = if state.provider_configured("tmdb") {
        "TMDb".into()
    } else {
        "Disabled".into()
    };
    Ok(Json(vec![status]))
}
pub async fn refresh(
    auth: Auth,
    State(state): State<AppState>,
) -> Result<(StatusCode, Json<Value>)> {
    auth.admin()?;
    let permit = state
        .scan_gate
        .clone()
        .try_acquire_owned()
        .map_err(|_| Error(StatusCode::CONFLICT, "A scan is already running".into()))?;
    *state.scan_status.write().await = ScanStatus {
        state: "Running".into(),
        ..Default::default()
    };
    tokio::spawn(async move {
        let _permit = permit;
        let result = scan(&state).await;
        let mut status = state.scan_status.write().await;
        match result {
            Ok(()) => {
                status.state = if status.errors.is_empty() {
                    "Completed"
                } else {
                    "Failed"
                }
                .into()
            }
            Err(error) => {
                status.state = "Failed".into();
                status.errors.push(error.to_string());
            }
        }
    });
    Ok((StatusCode::ACCEPTED, Json(json!({"Id":"library-scan"}))))
}
struct Candidate {
    path: String,
    name: String,
    container: String,
    size: i64,
    modified: i64,
}
pub(crate) fn media_extension(path: &std::path::Path, kind: &str) -> Option<String> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    let supported = if kind == "music" {
        [
            "mp3", "flac", "m4a", "aac", "ogg", "opus", "wav", "wma", "aiff",
        ]
        .contains(&extension.as_str())
    } else {
        [
            "mp4", "mkv", "avi", "mov", "webm", "m4v", "ts", "mpeg", "mpg", "wmv",
        ]
        .contains(&extension.as_str())
    };
    supported.then_some(extension)
}
async fn record_error(state: &AppState, message: String) {
    tracing::warn!(%message,"Library scan incomplete");
    let mut status = state.scan_status.write().await;
    if status.errors.len() < 20 {
        status.errors.push(message);
    }
}
async fn scan(state: &AppState) -> Result<()> {
    let libraries = state
        .db
        .call(|c| {
            let mut s =
                c.prepare("SELECT id,path,kind,root_identity FROM libraries WHERE remote_server_id IS NULL AND object_store_id IS NULL ORDER BY id")?;
            Ok(s.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?)
        })
        .await?;
    for (library, root, kind, expected_identity) in libraries {
        let scan_id = id();
        let (sender, mut receiver) = mpsc::channel::<std::result::Result<Candidate, String>>(64);
        let walk_root = root.clone();
        let walk_kind = kind.clone();
        let walk_identity = expected_identity.clone();
        let walker = tokio::task::spawn_blocking(move || {
            let root = PathBuf::from(&walk_root);
            // A disappeared or replaced root must not erase the existing catalog.
            if !root.is_dir()
                || root.canonicalize().ok().as_ref() != Some(&root)
                || root.metadata().ok().as_ref().and_then(root_identity) != walk_identity
            {
                let _ = sender.blocking_send(Err(format!(
                    "Library root unavailable or changed: {walk_root}"
                )));
                return;
            }
            for entry in WalkDir::new(&root).follow_links(false) {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) => {
                        if sender.blocking_send(Err(e.to_string())).is_err() {
                            break;
                        }
                        continue;
                    }
                };
                if !entry.file_type().is_file() {
                    continue;
                }
                let Some(container) = media_extension(entry.path(), &walk_kind) else {
                    continue;
                };
                let candidate = (|| {
                    let path = entry.path().canonicalize().map_err(|e| e.to_string())?;
                    if !path.starts_with(&root) {
                        return Err("File escaped library root".into());
                    }
                    let metadata = std::fs::metadata(&path).map_err(|e| e.to_string())?;
                    let modified = metadata
                        .modified()
                        .map_err(|e| e.to_string())?
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_nanos()
                        .min(i64::MAX as u128) as i64;
                    Ok(Candidate {
                        path: path.to_str().ok_or("Non-UTF-8 media path")?.into(),
                        name: path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("Untitled")
                            .replace(['.', '_'], " "),
                        container,
                        size: metadata.len().min(i64::MAX as u64) as i64,
                        modified,
                    })
                })();
                if sender.blocking_send(candidate).is_err() {
                    break;
                }
            }
        });
        let mut complete = true;
        let mut absolute_orders = HashMap::new();
        let mut episode_catalog = crate::tmdb::EpisodeCatalog::default();
        while let Some(candidate) = receiver.recv().await {
            let candidate = match candidate {
                Ok(c) => c,
                Err(e) => {
                    complete = false;
                    record_error(state, e).await;
                    continue;
                }
            };
            let path = candidate.path.clone();
            let previous = state
                .db
                .call(move |c| {
                    Ok(c.query_row(
                        "SELECT size,modified,runtime_ticks,media_streams,tmdb_id FROM items WHERE path=?1",
                        [path],
                        |r| {
                            Ok((
                                r.get::<_, i64>(0)?,
                                r.get::<_, i64>(1)?,
                                r.get::<_, Option<i64>>(2)?,
                                r.get::<_, String>(3)?,
                                r.get::<_, Option<String>>(4)?,
                            ))
                        },
                    )
                    .optional()?)
                })
                .await?;
            let (runtime, streams) = if let Some((size, modified, Some(runtime), streams, _)) =
                previous.as_ref()
                && size == &candidate.size
                && modified == &candidate.modified
            {
                (Some(*runtime), streams.clone())
            } else {
                match probe(&state.ffprobe, &candidate.path).await {
                    Some(result) => result,
                    None => {
                        state.scan_status.write().await.probe_failures += 1;
                        (None, "[]".into())
                    }
                }
            };
            let hierarchy = if kind == "tvshows" {
                ensure_hierarchy(state, &library, &root, &candidate.path, &scan_id, &mut absolute_orders).await?
            } else {
                None
            };
            let library = library.clone();
            let generation = scan_id.clone();
            let item_type = match kind.as_str() {
                "music" => "Audio",
                "tvshows" if hierarchy.is_some() => "Episode",
                "tvshows" => "Video",
                "movies" => "Movie",
                _ => "Video",
            };
            // Movies and TV episodes without TMDb data are enriched during the
            // scan when a key is configured. Items that already have data are
            // left untouched.
            let needs_metadata = state.provider_configured("tmdb")
            && match item_type {
                "Movie" => true,
                "Episode" => hierarchy.is_some(),
                _ => false,
            }
            && !matches!(previous, Some((_, _, _, _, Some(_))));

            let (parent, season, episode) = hierarchy
                .clone()
                .map(|h| (Some(h.0), h.1, h.2))
                .unwrap_or_default();
            let item_id = id();
            let insert_id = item_id.clone();
            let insert_path = candidate.path.clone();
            let insert_name = candidate.name.clone();
            let insert_container = candidate.container.clone();
            let item_id = state.db.call(move |c| {
                c.execute("INSERT INTO items(id,library_id,path,name,kind,container,size,modified,runtime_ticks,media_streams,scan_id,parent_id,parent_index_number,index_number)
                    VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)
                    ON CONFLICT(path) DO UPDATE SET name=CASE WHEN items.tmdb_id IS NULL THEN excluded.name ELSE items.name END,kind=excluded.kind,container=excluded.container,
                    size=excluded.size,modified=excluded.modified,runtime_ticks=excluded.runtime_ticks,
                    media_streams=excluded.media_streams,scan_id=excluded.scan_id,parent_id=excluded.parent_id,parent_index_number=excluded.parent_index_number,index_number=excluded.index_number",
                    params![insert_id,library,insert_path,insert_name,item_type,insert_container,candidate.size,candidate.modified,runtime,streams,generation,parent,season,episode])?;
                Ok(c.query_row("SELECT id FROM items WHERE path=?1", [&insert_path], |r| r.get::<_,String>(0))?)
            }).await?;
            state.scan_status.write().await.scanned += 1;
            let failures = crate::tmdb::enrich_scan_item(
                state, &item_id, &candidate.name, item_type,
                hierarchy.as_ref().map(|(season, _, _)| season.as_str()),
                needs_metadata,
                &mut episode_catalog,
            ).await;
            if failures > 0 {
                state.scan_status.write().await.metadata_failures += failures;
            }
        }
        walker.await.map_err(Error::internal)?;
        if complete {
            let current_identity = tokio::fs::metadata(&root)
                .await
                .ok()
                .as_ref()
                .and_then(root_identity);
            if current_identity != expected_identity
                || tokio::fs::canonicalize(&root).await.ok().as_deref()
                    != Some(std::path::Path::new(&root))
            {
                record_error(state, format!("Library root changed during scan: {root}")).await;
                continue;
            }
            let cleanup_library = library.clone();
            let removed = state
                .db
                .call(move |c| {
                    Ok(c.execute(
                        "DELETE FROM items WHERE library_id=?1 AND scan_id<>?2",
                        params![cleanup_library, scan_id],
                    )?)
                })
                .await?;
            let duplicates = reconcile_local_duplicates(state, &library).await?;
            state.scan_status.write().await.removed += (removed + duplicates) as u64;
        }
    }
    Ok(())
}

/// Collapse alternate local files which TMDb identifies as the same movie or
/// episode. Files without a TMDb match remain separate because a guessed title
/// is not strong enough evidence to delete a catalog record.
async fn reconcile_local_duplicates(state: &AppState, library: &str) -> Result<usize> {
    let library = library.to_owned();
    state
        .db
        .call(move |connection| {
            let groups = {
                let mut statement = connection.prepare(
                    "SELECT kind,tmdb_id,CASE WHEN kind='Episode' THEN parent_id END,
                            CASE WHEN kind='Episode' THEN index_number END FROM items
                     WHERE library_id=?1 AND remote_server_id IS NULL
                       AND kind IN ('Movie','Episode') AND tmdb_id IS NOT NULL
                     GROUP BY 1,2,3,4 HAVING COUNT(*)>1",
                )?;
                statement
                    .query_map([&library], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?,
                            row.get::<_, Option<String>>(2)?, row.get::<_, Option<i64>>(3)?))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?
            };
            let transaction = connection.transaction()?;
            let mut removed = 0;
            for (kind, provider, parent, episode) in groups {
                let candidates = {
                    let mut statement = transaction.prepare(
                        "SELECT id FROM items
                         WHERE library_id=?1 AND kind=?2 AND tmdb_id=?3
                           AND (?2!='Episode' OR (parent_id IS ?4 AND index_number IS ?5))
                           AND remote_server_id IS NULL
                         ORDER BY runtime_ticks IS NOT NULL DESC,size DESC,modified DESC,id",
                    )?;
                    statement
                    .query_map(params![library, kind, provider, parent, episode], |row| {
                            row.get::<_, String>(0)
                        })?
                        .collect::<std::result::Result<Vec<_>, _>>()?
                };
                let Some(winner) = candidates.first() else {
                    continue;
                };
                for duplicate in candidates.iter().skip(1) {
                    transaction.execute(
                        "INSERT INTO user_data(user_id,item_id,position_ticks,played,favorite,updated_at)
                         SELECT user_id,?1,position_ticks,played,favorite,updated_at
                         FROM user_data WHERE item_id=?2
                         ON CONFLICT(user_id,item_id) DO UPDATE SET
                           position_ticks=MAX(position_ticks,excluded.position_ticks),
                           played=MAX(played,excluded.played),
                           favorite=MAX(favorite,excluded.favorite),
                           updated_at=MAX(updated_at,excluded.updated_at)",
                        params![winner, duplicate],
                    )?;
                    transaction.execute(
                        "UPDATE playlist_items SET item_id=?1 WHERE item_id=?2",
                        params![winner, duplicate],
                    )?;
                    removed +=
                        transaction.execute("DELETE FROM items WHERE id=?1", [duplicate])?;
                }
            }
            transaction.commit()?;
            Ok(removed)
        })
        .await
}
pub(crate) async fn probe(executable: &str, path: &str) -> Option<(Option<i64>, String)> {
    use tokio::io::AsyncReadExt;
    const MAX_OUTPUT: u64 = 1024 * 1024;
    let mut child = Command::new(executable)
        .args([
            "-v", "error", "-protocol_whitelist", "file,pipe",
            "-show_entries",
            "format=duration:stream=index,codec_type,codec_name,width,height,channels,sample_rate:stream_tags=language:stream_disposition=default",
            "-of", "json", path,
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn().ok()?;
    let stdout = child.stdout.take()?;
    let bytes = tokio::time::timeout(Duration::from_secs(30), async move {
        let mut bytes = Vec::new();
        stdout
            .take(MAX_OUTPUT + 1)
            .read_to_end(&mut bytes)
            .await
            .ok()?;
        if bytes.len() as u64 > MAX_OUTPUT {
            return None;
        }
        if !child.wait().await.ok()?.success() {
            return None;
        }
        Some(bytes)
    })
    .await
    .ok()??;
    let data: Value = serde_json::from_slice(&bytes).ok()?;
    let runtime = data["format"]["duration"]
        .as_str()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n >= 0.0)
        .map(|n| (n * 10_000_000.0) as i64);
    let streams=data["streams"].as_array()?.iter().map(|s|json!({
        "Index":s["index"],"Type":match s["codec_type"].as_str(){Some("video")=>"Video",Some("audio")=>"Audio",Some("subtitle")=>"Subtitle",_=>"Unknown"},
        "Codec":s["codec_name"],"Width":s["width"],"Height":s["height"],"Channels":s["channels"],
        "SampleRate":s["sample_rate"].as_str().and_then(|s|s.parse::<u32>().ok()),
        "Language":s["tags"]["language"],"Title":s["tags"]["title"],"IsDefault":s["disposition"]["default"]==1,"IsForced":s["disposition"]["forced"]==1,"IsExternal":false
    })).collect::<Vec<_>>();
    Some((runtime, serde_json::to_string(&streams).ok()?))
}

/// A Unix directory's device/inode pair detects replaced mounts and root directories.
/// Non-Unix targets currently retain canonical-path validation only.
pub fn root_identity(metadata: &std::fs::Metadata) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(format!("{}:{}", metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EpisodeHierarchy {
    series: String,
    season: u32,
    episode: Option<u32>,
}

fn clean_series_name(name: &str) -> String {
    name.replace(['.', '_'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_owned()
}

fn parse_season_folder(name: &str) -> Option<u32> {
    static MINISERIES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^mini[\s._-]*series(?:[\s._-]+[0-9]{4}|[\s._-]*\([0-9]{4}\))?$")
            .unwrap()
    });
    if MINISERIES.is_match(name.trim()) {
        return Some(1);
    }
    static SEASON: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^(?:specials?|0{1,2}|(?:season|series|s)[\s._-]*([0-9]{1,3}))$").unwrap()
    });
    let Some(captures) = SEASON.captures(name.trim()) else {
        return release_season_folder(name).map(|(_, season)| season);
    };
    match captures.get(1) {
        Some(number) => number.as_str().parse().ok(),
        None => Some(0),
    }
}

fn release_season_folder(name: &str) -> Option<(&str, u32)> {
    static RELEASE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^(?:(.*?)[\s._-]+)?s([0-9]{1,3})(?:$|[\s._\-\[(])").unwrap()
    });
    let captures = RELEASE.captures(name.trim())?;
    Some((captures.get(1).map_or("", |prefix| prefix.as_str()), captures[2].parse().ok()?))
}

fn parse_episode_number(name: &str) -> Option<u32> {
    static EPISODE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)(?:^([0-9]{1,3})|(?:^|[\s._\-\[(])(?:episode|ep|e|part|pt)[\s._-]*([0-9]{1,3}))(?:$|[\s._\-\])])",
        ).unwrap()
    });
    let captures = EPISODE.captures(name.trim())?;
    captures.get(1).or_else(|| captures.get(2))?.as_str().parse().ok()
}

fn detect_episode_hierarchy(
    root: &std::path::Path,
    path: &std::path::Path,
) -> Option<EpisodeHierarchy> {
    let relative = path.strip_prefix(root).ok()?;

    let stem = path.file_stem()?.to_str()?;

    let directories: Vec<String> = relative
        .parent()?
        .components()
        .filter_map(|component| {
            component
                .as_os_str()
                .to_str()
                .map(str::to_owned)
        })
        .collect();

    // Prefer the first directory below the library root as the series.
    let directory_series = directories
        .first()
        .and_then(|name| {
            if let Some((title, _)) = release_season_folder(name) {
                Some(clean_series_name(title))
            } else {
                (parse_season_folder(name).is_none()).then(|| clean_series_name(name))
            }
        })
        .filter(|name| !name.is_empty());

    // Find the season directory, if present.
    let directory_season = directories
        .iter()
        .rev()
        .find_map(|name| parse_season_folder(name));

    // First try the existing filename parser.
    if let Some(reference) = crate::tmdb::parse_episode(stem) {
        return Some(EpisodeHierarchy {
            series: directory_series.unwrap_or(reference.show),
            season: reference.season,
            episode: Some(reference.episode),
        });
    }

    // Try parsing a filename such as S01E01 using the directory name.
    if let Some(series) = directory_series.as_ref() {
        let combined = format!("{series} {stem}");

        if let Some(reference) = crate::tmdb::parse_episode(&combined) {
            return Some(EpisodeHierarchy {
                series: series.clone(),
                season: reference.season,
                episode: Some(reference.episode),
            });
        }
    }

    let titled_number = parse_titled_episode_number(stem);
    if let (Some(series), Some(season)) = (directory_series, directory_season) {
        return Some(EpisodeHierarchy {
            series,
            season,
            episode: parse_episode_number(stem).or_else(|| titled_number.map(|(_, episode)| episode)),
        });
    }

    None
}

fn parse_titled_episode_number(stem: &str) -> Option<(&str, u32)> {
    static NUMBER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(.+?)[\s._-]+([0-9]{1,3})$").unwrap()
    });
    let captures = NUMBER.captures(stem.trim())?;
    let episode = captures[2].parse().ok()?;
    (episode > 0).then(|| (captures.get(1).unwrap().as_str(), episode))
}

pub(crate) type AbsoluteOrders = HashMap<String, Vec<(u32, u32)>>;

fn absolute_episode(order: &[(u32, u32)], mut number: u32) -> Option<(u32, u32)> {
    for &(season, count) in order {
        if number <= count {
            return Some((season, number));
        }
        number -= count;
    }
    None
}

pub(crate) async fn ensure_hierarchy(
    state: &AppState,
    library: &str,
    root: &str,
    path: &str,
    generation: &str,
    absolute_orders: &mut AbsoluteOrders,
) -> Result<Option<(String, Option<u32>, Option<u32>)>> {
    let root = std::path::Path::new(root);
    let path = std::path::Path::new(path);

    let mut reference = detect_episode_hierarchy(root, path);
    if reference.is_none()
        && let Some((title, episode)) = path.file_stem().and_then(|s| s.to_str()).and_then(parse_titled_episode_number)
    {
        let series = clean_series_name(title);
        let key = series.to_lowercase();
        if let std::collections::hash_map::Entry::Vacant(entry) = absolute_orders.entry(key.clone()) {
            let order = match crate::tmdb::aired_season_counts(state, &series).await {
                Ok(order) => order,
                Err(error) => {
                    tracing::warn!(%series, %error, "TMDb absolute episode lookup failed");
                    Vec::new()
                }
            };
            entry.insert(order);
        }
        reference = absolute_episode(&absolute_orders[&key], episode)
            .map(|(season, episode)| EpisodeHierarchy { series, season, episode: Some(episode) });
        if reference.is_none() {
            let file = path.to_string_lossy().into_owned();
            let existing = state.db.call(move |c| {
                Ok(c.query_row(
                    "SELECT parent_id,parent_index_number,index_number FROM items WHERE path=?1 AND kind='Episode' AND parent_id IS NOT NULL",
                    [file],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<u32>>(1)?, row.get::<_, Option<u32>>(2)?)),
                ).optional()?)
            }).await?;
            if let Some((parent, season, episode)) = existing {
                let generation = generation.to_owned();
                let season_id = parent.clone();
                state.db.call(move |c| {
                    c.execute(
                        "UPDATE items SET scan_id=?1 WHERE id=?2 OR id=(SELECT parent_id FROM items WHERE id=?2)",
                        params![generation, season_id],
                    )?;
                    Ok(())
                }).await?;
                return Ok(Some((parent, season, episode)));
            }
        }
    }
    // Files directly inside a show folder still belong to the show even
    // when their filenames don't supply an episode number.
    if reference.is_none()
        && let Ok(relative) = path.strip_prefix(root)
        && let Some(folder) = relative.parent()
        && folder.components().count() == 1
        && let Some(folder) = folder.to_str()
        && parse_season_folder(folder).is_none()
    {
        let series = clean_series_name(folder);
        if !series.is_empty() {
            reference = Some(EpisodeHierarchy { series, season: 1, episode: None });
        }
    }
    let folders: Vec<_> = path.strip_prefix(root).ok()
        .and_then(|relative| relative.parent())
        .into_iter()
        .flat_map(|parent| parent.components())
        .filter_map(|component| component.as_os_str().to_str())
        .collect();
    let (series_key, season, episode, season_name) = if let [show, group, ..] = folders.as_slice()
        && parse_season_folder(show).is_none()
        && folders[1..].iter().all(|folder| parse_season_folder(folder).is_none())
    {
        (clean_series_name(show), None,
            reference.as_ref().and_then(|item| item.episode).or_else(|| {
                path.file_stem().and_then(|stem| stem.to_str()).and_then(parse_episode_number)
            }),
            (*group).to_owned())
    } else if let Some(reference) = reference {
        let season_name = folders.iter().rev().find(|folder| {
            parse_season_folder(folder) == Some(reference.season)
        }).map(|name| (*name).to_owned()).unwrap_or_else(|| {
            if reference.season == 0 { "Specials".to_owned() }
            else { format!("Season {}", reference.season) }
        });
        (reference.series, Some(reference.season), reference.episode, season_name)
    } else {
        tracing::debug!(
            path = %path.display(),
            "Could not determine television hierarchy"
        );

        return Ok(None);
    };

    let library = library.to_owned();
    let generation = generation.to_owned();

    let series_name = folders.first()
        .filter(|name| clean_series_name(name).eq_ignore_ascii_case(&series_key))
        .map_or_else(|| series_key.clone(), |name| (*name).to_owned());

    let parent = state
        .db
        .call(move |connection| {
            let transaction = connection.transaction()?;

            let series_key = series_key.to_lowercase();

            let series_path = format!(
                "series://{}/{}",
                library,
                hex::encode(series_key.as_bytes())
            );

            transaction.execute(
                "INSERT INTO items(
                    id,
                    library_id,
                    path,
                    name,
                    kind,
                    container,
                    size,
                    modified,
                    scan_id
                )
                VALUES (
                    ?1, ?2, ?3, ?4,
                    'Series', '', 0, 0, ?5
                )
                ON CONFLICT(path)
                DO UPDATE SET
                    scan_id = excluded.scan_id,
                    name = CASE WHEN items.tmdb_id IS NULL THEN excluded.name ELSE items.name END",
                params![
                    id(),
                    library,
                    series_path,
                    series_name,
                    generation
                ],
            )?;

            let series_id: String = transaction.query_row(
                "SELECT id FROM items WHERE path=?1",
                [&series_path],
                |row| row.get(0),
            )?;

            let season_path = match season {
                Some(number) => format!("{series_path}/season/{number}"),
                None => format!("{series_path}/group/{}", hex::encode(season_name.as_bytes())),
            };

            transaction.execute(
                "INSERT INTO items(
                    id,
                    library_id,
                    path,
                    name,
                    kind,
                    container,
                    size,
                    modified,
                    scan_id,
                    parent_id,
                    index_number
                )
                VALUES (
                    ?1, ?2, ?3, ?4,
                    'Season', '', 0, 0,
                    ?5, ?6, ?7
                )
                ON CONFLICT(path)
                DO UPDATE SET
                    scan_id = excluded.scan_id,
                    name = CASE WHEN items.tmdb_id IS NULL THEN excluded.name ELSE items.name END,
                    parent_id = excluded.parent_id,
                    index_number = excluded.index_number",
                params![
                    id(),
                    library,
                    season_path,
                    season_name,
                    generation,
                    series_id,
                    season
                ],
            )?;

            let season_id: String = transaction.query_row(
                "SELECT id FROM items WHERE path=?1",
                [&season_path],
                |row| row.get(0),
            )?;

            transaction.commit()?;

            Ok(season_id)
        })
        .await?;

    Ok(Some((parent, season, episode)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_episode_hierarchy_from_naming_patterns() {
        let root = std::path::Path::new("/media/tv");
        for (series, folder, file, season, episode) in [
            ("Example Show", "Season 01", "Example Show S01E01.mkv", 1, 1),
            ("Second Show", "Series_2", "S02E03.mkv", 2, 3),
            ("Third Show", "Season-3", "04.mkv", 3, 4),
            ("Fourth Show", "Season04", "Bonus [Episode_05].mkv", 4, 5),
            ("Another Show", "Season 00", "Episode 01 - Bonus.mkv", 0, 1),
            ("Sample Show", "Season 0", "S00E01.mkv", 0, 1),
            ("Bonus Show", "00", "01.mkv", 0, 1),
            ("Final Show", "Specials", "Extra - Ep.02.mkv", 0, 2),
            ("Example Miniseries", "Miniseries (1998)", "Part 1.mp4", 1, 1),
            ("Example Drama", "Mini-Series", "Pt.02.1080p.mkv", 1, 2),
            ("Example Drama", "Miniseries.2001", "S02E03.mkv", 2, 3),
            ("Example Show", "Example.Show.S01.COMPLETE.720p.AMZN.WEBRip", "03.mkv", 1, 3),
            ("Example Show", "Example.Show.S02.COMPLETE.720p.AMZN.WEBRip", "S02E04.mkv", 2, 4),
        ] {
            let path = root.join(series).join(folder).join(file);
            let result = detect_episode_hierarchy(root, &path).unwrap();
            assert_eq!((result.series.as_str(), result.season, result.episode), (series, season, Some(episode)));
        }
        let path = root.join("Example.Show.S02.COMPLETE.720p.AMZN.WEBRip/03.mkv");
        let result = detect_episode_hierarchy(root, &path).unwrap();
        assert_eq!((result.series.as_str(), result.season, result.episode), ("Example Show", 2, Some(3)));
    }

    #[test]
    fn ignores_titles_and_release_tags_without_episode_markers() {
        let root = std::path::Path::new("/media/tv");
        for file in ["Unknown.mkv", "Extra.1080p.mkv", "2024 Special.mkv", "720p.mkv"] {
            let path = root.join("Example Show").join("Specials").join(file);
            let item = detect_episode_hierarchy(root, &path).unwrap();
            assert_eq!((item.series.as_str(), item.season, item.episode), ("Example Show", 0, None));
        }
        assert_eq!(parse_season_folder("Season 2 of Life"), None);
        assert_eq!(parse_season_folder("Example.Show.S02E04"), None);
    }
}
