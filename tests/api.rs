use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use jellymax::{AppState, auth, db::Database, router, tmdb::TmdbConfig};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

struct TestServer {
    app: Router,
    state: AppState,
    dir: TempDir,
    token: String,
    user: String,
}

#[tokio::test]
async fn first_run_setup_is_single_use_and_enables_login() {
    let dir = TempDir::new().unwrap();
    let db = Database::open(&dir.path().join("test.db")).unwrap();
    let state = AppState::new(
        db,
        "First run".into(),
        "ffprobe".into(),
        dir.path().to_path_buf(),
        TmdbConfig::default(),
    )
    .await
    .unwrap();
    let app = router(state);
    let (status, info) = send(&app, "GET", "/System/Info/Public", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(info["StartupWizardCompleted"], false);
    assert_eq!(
        send(
            &app,
            "POST",
            "/System/Setup",
            None,
            Some(json!({"Name":"admin","Password":"short"}))
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );

    let first = send(
        &app,
        "POST",
        "/System/Setup",
        None,
        Some(json!({"Name":"first","Password":"first-admin-password"})),
    );
    let second = send(
        &app,
        "POST",
        "/System/Setup",
        None,
        Some(json!({"Name":"second","Password":"second-admin-password"})),
    );
    let (first, second) = tokio::join!(first, second);
    assert!(matches!(
        (first.0, second.0),
        (StatusCode::CREATED, StatusCode::CONFLICT) | (StatusCode::CONFLICT, StatusCode::CREATED)
    ));
    let (name, password) = if first.0 == StatusCode::CREATED {
        ("first", "first-admin-password")
    } else {
        ("second", "second-admin-password")
    };
    let (_, info) = send(&app, "GET", "/System/Info/Public", None, None).await;
    assert_eq!(info["StartupWizardCompleted"], true);
    let (status, session) = send(
        &app,
        "POST",
        "/Users/AuthenticateByName",
        None,
        Some(json!({"Username":name,"Pw":password})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(session["User"]["Policy"]["IsAdministrator"], true);
    assert_eq!(
        send(
            &app,
            "POST",
            "/System/Setup",
            None,
            Some(json!({"Name":"third","Password":"third-admin-password"}))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn object_store_listing_never_exposes_credentials() {
    let s = TestServer::new().await;
    s.state
        .db
        .call(|connection| {
            connection.execute(
                "INSERT INTO object_stores(id,name,endpoint,region,bucket,prefix,access_key_id,secret_access_key,session_token) VALUES ('store','R2',NULL,'auto','media','','visible-access','private-secret','private-session')",
                [],
            )?;
            connection.execute(
                "INSERT INTO libraries(id,name,path,kind,object_store_id) VALUES ('bucket-library','R2','s3://store/','movies','store')",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let (status, body) = s.call("GET", "/ObjectStores", None).await;
    assert_eq!(status, StatusCode::OK);
    let serialized = body.to_string();
    assert!(!serialized.contains("visible-access"));
    assert!(!serialized.contains("private-secret"));
    assert!(!serialized.contains("private-session"));
    assert_eq!(body[0]["Bucket"], "media");
}

#[tokio::test]
async fn object_store_uploads_are_not_rejected_by_the_json_body_limit() {
    let s = TestServer::new().await;
    let response = s
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/ObjectStores/missing/Uploads/missing/Part?Index=0")
                .header("X-Emby-Token", &s.token)
                .header("Content-Type", "video/x-matroska")
                .body(Body::from(vec![0_u8; 128 * 1024]))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn remote_playback_uses_local_hls_and_static_upstream_input() {
    let s = TestServer::new().await;
    s.state.db.call(|c| {
        c.execute("INSERT INTO remote_servers(id,name,base_url,server_id,user_id,access_token,device_id) VALUES ('remote','Remote','http://127.0.0.1:1/jellyfin','upstream','remote-user','secret','device')", [])?;
        c.execute("INSERT INTO libraries(id,name,path,kind,remote_server_id,remote_item_id) VALUES ('remote-library','Remote','remote://library','movies','remote','view')", [])?;
        c.execute("INSERT INTO items(id,library_id,path,name,kind,container,size,modified,runtime_ticks,media_streams,scan_id,remote_server_id,remote_item_id) VALUES ('remote-movie','remote-library','remote://movie','Movie','Movie','mkv',100,0,600000000,'[{\"Type\":\"Video\",\"Codec\":\"hevc\"},{\"Type\":\"Audio\",\"Codec\":\"aac\"}]','scan','remote','upstream-movie')", [])?;
        Ok(())
    }).await.unwrap();
    let (status, info) = s
        .call(
            "POST",
            "/Items/remote-movie/PlaybackInfo?SupportsHevc=false",
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let source = &info["MediaSources"][0];
    assert_eq!(source["SupportsDirectPlay"], false);
    assert!(
        source["TranscodingUrl"]
            .as_str()
            .unwrap()
            .starts_with("/Videos/remote-movie/hls/master.m3u8")
    );
    assert!(
        source["DirectStreamUrl"]
            .as_str()
            .unwrap()
            .starts_with("/RemoteItems/remote-movie/stream")
    );
}

#[tokio::test]
async fn remote_server_status_reports_reachable_and_offline_origins() {
    let upstream = Router::new().route(
        "/System/Info",
        axum::routing::get(|| async { axum::Json(json!({"ServerName":"Online"})) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let s = TestServer::new().await;
    s.state.db.call(move |c| {
        c.execute("INSERT INTO remote_servers(id,name,base_url,server_id,user_id,access_token,device_id) VALUES ('online','Online',?1,'upstream','user','token','device')", [format!("http://{address}")])?;
        c.execute("INSERT INTO remote_servers(id,name,base_url,server_id,user_id,access_token,device_id) VALUES ('offline','Offline','http://127.0.0.1:1','upstream','user','token','device')", [])?;
        Ok(())
    }).await.unwrap();

    let (status, body) = s.call("GET", "/RemoteServers/Status", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!([
            {"Id":"offline","Online":false},
            {"Id":"online","Online":true}
        ])
    );
    server.abort();
}

#[tokio::test]
async fn remote_external_srt_is_fetched_in_original_format_and_served_as_vtt() {
    let upstream = Router::new()
        .route("/Items/abcd/PlaybackInfo", axum::routing::get(|| async {
            axum::Json(json!({"MediaSources":[{"Id":"source","MediaStreams":[{"Type":"Subtitle","Index":2,"IsExternal":true}]}]}))
        }))
        .route("/Videos/abcd/source/Subtitles/2/Stream.srt", axum::routing::get(|| async {
            "1\n00:00:00,000 --> 00:00:01,000\nRemote subtitle\n"
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let s = TestServer::new().await;
    s.state.db.call(move |c| {
        c.execute("INSERT INTO remote_servers(id,name,base_url,server_id,user_id,access_token,device_id) VALUES ('remote','Remote',?1,'upstream','remote-user','secret','device')", [format!("http://{address}")])?;
        c.execute("INSERT INTO libraries(id,name,path,kind,remote_server_id,remote_item_id) VALUES ('remote-library','Remote','remote://library','movies','remote','view')", [])?;
        c.execute("INSERT INTO items(id,library_id,path,name,kind,container,size,modified,runtime_ticks,media_streams,scan_id,remote_server_id,remote_item_id) VALUES ('remote-movie','remote-library','remote://movie','Movie','Movie','mp4',100,0,10000000,'[{\"Type\":\"Video\",\"Codec\":\"h264\"},{\"Type\":\"Subtitle\",\"Index\":2,\"Codec\":\"SubRip\",\"IsExternal\":true}]','scan','remote','abcd')", [])?;
        Ok(())
    }).await.unwrap();
    let (_, info) = s
        .call("POST", "/Items/remote-movie/PlaybackInfo", Some(json!({})))
        .await;
    let url = info["MediaSources"][0]["MediaStreams"][1]["DeliveryUrl"]
        .as_str()
        .unwrap();
    let request = Request::builder()
        .uri(url)
        .header("X-Emby-Token", &s.token)
        .body(Body::empty())
        .unwrap();
    let response = s.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert!(
        std::str::from_utf8(&bytes)
            .unwrap()
            .contains("WEBVTT\n\n1\n00:00:00.000 --> 00:00:01.000")
    );
    server.abort();
}

/// A minimal JPEG-shaped fixture accepted by remote::valid_jpeg.
///
/// This tests the proxy's current JPEG signature validation, not
/// full image decoding.
fn test_jpeg(marker: u8) -> Vec<u8> {
    vec![0xFF, 0xD8, 0xFF, 0xE0, marker, 0xFF, 0xD9]
}

/// Fetch an item's artwork and return its raw bytes.
async fn artwork(s: &TestServer, item: &str, kind: &str) -> (StatusCode, Vec<u8>) {
    let request = Request::builder()
        .uri(format!("/Items/{item}/Images/{kind}"))
        .header("X-Emby-Token", &s.token)
        .body(Body::empty())
        .unwrap();

    let response = s.app.clone().oneshot(request).await.unwrap();
    let status = response.status();

    let bytes = response.into_body().collect().await.unwrap().to_bytes();

    (status, bytes.to_vec())
}

/// Inserts the remote server, library, and items used by artwork tests.
async fn remote_artwork_server(address: std::net::SocketAddr, items: &str) -> TestServer {
    let s = TestServer::new().await;
    let items = items.to_owned();

    s.state
        .db
        .call(move |c| {
            c.execute(
                "INSERT INTO remote_servers(
                    id,name,base_url,server_id,user_id,access_token,device_id
                 ) VALUES (
                    'remote','Remote',?1,'upstream',
                    'remote-user','secret','device'
                 )",
                [format!("http://{address}")],
            )?;

            c.execute(
                "INSERT INTO libraries(
                    id,name,path,kind,remote_server_id,remote_item_id
                 ) VALUES (
                    'remote-library','Remote','remote://library',
                    'movies','remote','view'
                 )",
                [],
            )?;

            c.execute_batch(&items)?;
            Ok(())
        })
        .await
        .unwrap();

    s
}

/// Primary and backdrop requests must proxy the correct remote image.
/// Backdrop indices must resolve independently.
#[tokio::test]
async fn remote_artwork_proxies_the_image_kind_that_was_requested() {
    let backdrop_0 = test_jpeg(0x10);
    let backdrop_1 = test_jpeg(0x11);
    let primary = test_jpeg(0x20);

    let upstream = Router::new()
        .route(
            "/Items/abcd/Images/Backdrop/0",
            axum::routing::get({
                let bytes = backdrop_0.clone();
                move || {
                    let bytes = bytes.clone();
                    async move { ([("content-type", "image/jpeg")], bytes) }
                }
            }),
        )
        .route(
            "/Items/abcd/Images/Backdrop/1",
            axum::routing::get({
                let bytes = backdrop_1.clone();
                move || {
                    let bytes = bytes.clone();
                    async move { ([("content-type", "image/jpeg")], bytes) }
                }
            }),
        )
        .route(
            "/Items/abcd/Images/Primary",
            axum::routing::get({
                let bytes = primary.clone();
                move || {
                    let bytes = bytes.clone();
                    async move { ([("content-type", "image/jpeg")], bytes) }
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let address = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        axum::serve(listener, upstream).await.unwrap();
    });

    let s = remote_artwork_server(
        address,
        "INSERT INTO items(
            id,library_id,path,name,kind,container,size,
            modified,runtime_ticks,media_streams,scan_id,
            remote_server_id,remote_item_id
         ) VALUES (
            'remote-movie','remote-library','remote://movie',
            'Movie','Movie','mp4',100,0,10000000,
            '[]','scan','remote','abcd'
         );",
    )
    .await;

    // Default backdrop resolves to index 0.
    assert_eq!(
        artwork(&s, "remote-movie", "Backdrop").await,
        (StatusCode::OK, backdrop_0.clone())
    );

    // Explicit index 0 resolves to the same image.
    assert_eq!(
        artwork(&s, "remote-movie", "Backdrop/0").await,
        (StatusCode::OK, backdrop_0.clone())
    );

    // Explicit index 1 must resolve to a different image.
    assert_eq!(
        artwork(&s, "remote-movie", "Backdrop/1").await,
        (StatusCode::OK, backdrop_1.clone())
    );

    // Primary artwork remains independent.
    assert_eq!(
        artwork(&s, "remote-movie", "Primary").await,
        (StatusCode::OK, primary)
    );

    // Confirm that the indexed backdrops use separate cache files.
    let cache = s.state.data_dir.join("remote-artwork");

    assert_eq!(
        std::fs::read(cache.join("remote-movie.hq-backdrop-0.jpg")).unwrap(),
        backdrop_0
    );

    assert_eq!(
        std::fs::read(cache.join("remote-movie.hq-backdrop-1.jpg")).unwrap(),
        backdrop_1
    );

    // Preserve existing Jellyfin-compatible metadata behaviour.
    let item = s.call("GET", "/Items/remote-movie", None).await.1;

    assert_eq!(item["BackdropImageTags"], json!(["backdrop"]));

    assert_eq!(item["ImageTags"]["Primary"], "primary");

    server.abort();
}

/// Seasons borrow ancestor backdrops, while episodes prefer their
/// own primary still when no backdrop is available.
#[tokio::test]
async fn remote_landscape_artwork_borrows_ancestor_backdrops() {
    let series_backdrop = test_jpeg(0x30);
    let episode_still = test_jpeg(0x40);

    let upstream = Router::new()
        .route(
            "/Items/series/Images/Backdrop/0",
            axum::routing::get({
                let bytes = series_backdrop.clone();
                move || {
                    let bytes = bytes.clone();
                    async move { ([("content-type", "image/jpeg")], bytes) }
                }
            }),
        )
        .route(
            "/Items/season/Images/Backdrop/0",
            axum::routing::get(|| async { StatusCode::NOT_FOUND }),
        )
        .route(
            "/Items/season/Images/Primary",
            axum::routing::get(|| async { ([("content-type", "image/jpeg")], test_jpeg(0x50)) }),
        )
        .route(
            "/Items/episode/Images/Backdrop/0",
            axum::routing::get(|| async { StatusCode::NOT_FOUND }),
        )
        .route(
            "/Items/episode/Images/Primary",
            axum::routing::get({
                let bytes = episode_still.clone();
                move || {
                    let bytes = bytes.clone();
                    async move { ([("content-type", "image/jpeg")], bytes) }
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let address = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        axum::serve(listener, upstream).await.unwrap();
    });

    let s = remote_artwork_server(
        address,
        "INSERT INTO items(
            id,library_id,path,name,kind,container,size,
            modified,runtime_ticks,media_streams,scan_id,
            remote_server_id,remote_item_id
         ) VALUES (
            'remote-series','remote-library','remote://series',
            'Series','Series','mp4',100,0,10000000,
            '[]','scan','remote','series'
         );

         INSERT INTO items(
            id,library_id,path,name,kind,container,size,
            modified,runtime_ticks,media_streams,scan_id,
            remote_server_id,remote_item_id,parent_id
         ) VALUES (
            'remote-season','remote-library','remote://season',
            'Season','Season','mp4',100,0,10000000,
            '[]','scan','remote','season','remote-series'
         );

         INSERT INTO items(
            id,library_id,path,name,kind,container,size,
            modified,runtime_ticks,media_streams,scan_id,
            remote_server_id,remote_item_id,parent_id
         ) VALUES (
            'remote-episode','remote-library','remote://episode',
            'Episode','Episode','mp4',100,0,10000000,
            '[]','scan','remote','episode','remote-season'
         );",
    )
    .await;

    // Series uses its own backdrop.
    assert_eq!(
        artwork(&s, "remote-series", "Backdrop").await,
        (StatusCode::OK, series_backdrop.clone())
    );

    // Season borrows its series backdrop, not its portrait poster.
    assert_eq!(
        artwork(&s, "remote-season", "Backdrop").await,
        (StatusCode::OK, series_backdrop)
    );

    // Episode prefers its own primary still.
    assert_eq!(
        artwork(&s, "remote-episode", "Backdrop").await,
        (StatusCode::OK, episode_still)
    );

    server.abort();
}

/// A remote movie with no backdrop falls back to TMDb landscape
/// artwork rather than its portrait poster.
#[tokio::test]
async fn remote_movie_landscape_artwork_falls_back_to_tmdb() {
    let remote_poster = test_jpeg(0x60);
    let tmdb_backdrop = test_jpeg(0x70);

    let upstream = Router::new()
        .route(
            "/Items/nobd/Images/Backdrop/0",
            axum::routing::get(|| async { StatusCode::NOT_FOUND }),
        )
        .route(
            "/Items/nobd/Images/Primary",
            axum::routing::get({
                let bytes = remote_poster.clone();
                move || {
                    let bytes = bytes.clone();
                    async move { ([("content-type", "image/jpeg")], bytes) }
                }
            }),
        )
        .route(
            "/movie/123",
            axum::routing::get(|| async {
                axum::Json(json!({
                    "id": 123,
                    "backdrop_path": "/movie-backdrop.jpg"
                }))
            }),
        )
        .route(
            "/images/w780/movie-backdrop.jpg",
            axum::routing::get({
                let bytes = tmdb_backdrop.clone();
                move || {
                    let bytes = bytes.clone();
                    async move { ([("content-type", "image/jpeg")], bytes) }
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let address = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        axum::serve(listener, upstream).await.unwrap();
    });

    let mut s = remote_artwork_server(
        address,
        "INSERT INTO items(
            id,library_id,path,name,kind,container,size,
            modified,runtime_ticks,media_streams,scan_id,
            remote_server_id,remote_item_id,tmdb_id
         ) VALUES (
            'remote-nobd','remote-library','remote://nobd',
            'No Backdrop','Movie','mp4',100,0,10000000,
            '[]','scan','remote','nobd','123'
         );",
    )
    .await;

    s.state.tmdb = TmdbConfig {
        api_key: Some("test-key".into()),
        api_base: format!("http://{address}"),
        image_base: format!("http://{address}/images/w500"),
        ..Default::default()
    };

    s.state.provider_keys.write().unwrap().tmdb = Some("test-key".into());

    s.app = router(s.state.clone());

    let path = jellymax::tmdb::backdrop_path(&s.state, "movie/123").await;

    assert_eq!(path.as_deref(), Some("/movie-backdrop.jpg"));

    // Remote backdrop is missing, so use TMDb.
    assert_eq!(
        artwork(&s, "remote-nobd", "Backdrop").await,
        (StatusCode::OK, tmdb_backdrop)
    );

    // Primary still comes from the remote Jellyfin server.
    assert_eq!(
        artwork(&s, "remote-nobd", "Primary").await,
        (StatusCode::OK, remote_poster)
    );

    server.abort();
}

/// Invalid remote JPEG data must never be served or cached.
#[tokio::test]
async fn remote_artwork_rejects_corrupted_jpeg() {
    let upstream = Router::new().route(
        "/Items/broken/Images/Primary",
        axum::routing::get(|| async { ([("content-type", "image/jpeg")], vec![0x9B]) }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let address = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        axum::serve(listener, upstream).await.unwrap();
    });

    let s = remote_artwork_server(
        address,
        "INSERT INTO items(
            id,library_id,path,name,kind,container,size,
            modified,runtime_ticks,media_streams,scan_id,
            remote_server_id,remote_item_id
         ) VALUES (
            'remote-broken','remote-library','remote://broken',
            'Broken','Movie','mp4',100,0,10000000,
            '[]','scan','remote','broken'
         );",
    )
    .await;

    let (status, bytes) = artwork(&s, "remote-broken", "Primary").await;

    assert_ne!(status, StatusCode::OK);
    assert_ne!(bytes, vec![0x9B]);

    let cached = s
        .state
        .data_dir
        .join("remote-artwork")
        .join("remote-broken.hq.jpg");

    assert!(!cached.exists(), "Invalid JPEG data must not be cached");

    server.abort();
}

#[tokio::test]
async fn remote_embedded_subrip_uses_the_media_source_that_advertised_it() {
    let dir = TempDir::new().unwrap();
    let subtitle = dir.path().join("track.srt");
    let media = dir.path().join("movie.mkv");
    std::fs::write(
        &subtitle,
        "1\n00:00:01,000 --> 00:00:03,000\nSelected source caption\n",
    )
    .unwrap();
    let generated = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=32x32:r=1",
            "-i",
        ])
        .arg(&subtitle)
        .args(["-t", "4", "-c:v", "mpeg4", "-c:s", "srt"])
        .arg(&media)
        .status()
        .unwrap();
    assert!(generated.success());
    let bytes = std::fs::read(media).unwrap();
    let upstream = Router::new()
        .route("/Items/abcd/PlaybackInfo", axum::routing::get(|| async {
            axum::Json(json!({"MediaSources":[
                {"Id":"wrong-source","MediaStreams":[{"Type":"Subtitle","Index":4,"Codec":"ass","IsExternal":false}]},
                {"Id":"selected-source","MediaStreams":[{"Type":"Subtitle","Index":2,"Codec":"subrip","IsExternal":true},{"Type":"Subtitle","Index":4,"Codec":"subrip","IsExternal":false}]}
            ]}))
        }))
        .route("/Videos/abcd/stream", axum::routing::get(move |axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>| {
            let bytes = bytes.clone();
            async move {
                if query.get("MediaSourceId").map(String::as_str) == Some("selected-source") {
                    Ok::<_, StatusCode>(bytes)
                } else {
                    Err(StatusCode::NOT_FOUND)
                }
            }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let mut s = TestServer::new().await;
    s.state.ffmpeg = "ffmpeg".into();
    s.app = router(s.state.clone());
    s.state.db.call(move |c| {
        c.execute("INSERT INTO remote_servers(id,name,base_url,server_id,user_id,access_token,device_id) VALUES ('remote','Remote',?1,'upstream','remote-user','secret','device')", [format!("http://{address}")])?;
        c.execute("INSERT INTO libraries(id,name,path,kind,remote_server_id,remote_item_id) VALUES ('remote-library','Remote','remote://library','movies','remote','view')", [])?;
        c.execute("INSERT INTO items(id,library_id,path,name,kind,container,size,modified,runtime_ticks,media_streams,scan_id,remote_server_id,remote_item_id) VALUES ('remote-movie','remote-library','remote://movie','Movie','Movie','mkv',100,0,40000000,'[{\"Type\":\"Video\",\"Index\":0,\"Codec\":\"mpeg4\"},{\"Type\":\"Subtitle\",\"Index\":2,\"Codec\":\"SubRip\",\"IsExternal\":true},{\"Type\":\"Subtitle\",\"Index\":4,\"Codec\":\"SubRip\",\"IsExternal\":false}]','scan','remote','abcd')", [])?;
        Ok(())
    }).await.unwrap();
    let request = Request::builder()
        .uri("/Items/remote-movie/Subtitles/4?StartSeconds=0")
        .header("X-Emby-Token", &s.token)
        .body(Body::empty())
        .unwrap();
    let response = s.app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let output = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&output)
    );
    assert!(
        std::str::from_utf8(&output)
            .unwrap()
            .contains("Selected source caption")
    );
    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn embedded_subtitle_response_sends_first_cue_before_extraction_finishes() {
    use std::os::unix::fs::PermissionsExt;
    let upstream = Router::new()
        .route("/Items/abcd/PlaybackInfo", axum::routing::get(|| async {
            axum::Json(json!({"MediaSources":[{"Id":"source","MediaStreams":[{"Type":"Subtitle","Index":2,"Codec":"subrip","IsExternal":false}]}]}))
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let mut s = TestServer::new().await;
    let script = s.dir.path().join("slow-ffmpeg.sh");
    std::fs::write(&script, "#!/bin/sh\nprintf 'WEBVTT\\n\\n00:00:01.000 --> 00:00:04.000\\nFirst caption\\n\\n'\nsleep 2\nprintf '00:00:05.000 --> 00:00:08.000\\nSecond caption\\n\\n'\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    s.state.ffmpeg = script.to_string_lossy().into_owned();
    s.app = router(s.state.clone());
    s.state.db.call(move |c| {
        c.execute("INSERT INTO remote_servers(id,name,base_url,server_id,user_id,access_token,device_id) VALUES ('remote','Remote',?1,'upstream','remote-user','secret','device')", [format!("http://{address}")])?;
        c.execute("INSERT INTO libraries(id,name,path,kind,remote_server_id,remote_item_id) VALUES ('remote-library','Remote','remote://library','movies','remote','view')", [])?;
        c.execute("INSERT INTO items(id,library_id,path,name,kind,container,size,modified,runtime_ticks,media_streams,scan_id,remote_server_id,remote_item_id) VALUES ('remote-movie','remote-library','remote://movie','Movie','Movie','mkv',100,0,100000000,'[{\"Type\":\"Subtitle\",\"Index\":2,\"Codec\":\"subrip\",\"IsExternal\":false}]','scan','remote','abcd')", [])?;
        Ok(())
    }).await.unwrap();
    let request = Request::builder()
        .uri("/Items/remote-movie/Subtitles/2?StartSeconds=0")
        .header("X-Emby-Token", &s.token)
        .body(Body::empty())
        .unwrap();
    let response = s.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut chunks = response.into_body().into_data_stream();
    let first = tokio::time::timeout(std::time::Duration::from_millis(800), chunks.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        std::str::from_utf8(&first)
            .unwrap()
            .contains("First caption")
    );
    let second = tokio::time::timeout(std::time::Duration::from_secs(4), chunks.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        std::str::from_utf8(&second)
            .unwrap()
            .contains("Second caption")
    );
    server.abort();
}
impl TestServer {
    async fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let db = Database::open(&dir.path().join("test.db")).unwrap();
        let user = auth::add_user(&db, "admin".into(), "long-test-password".into(), true)
            .await
            .unwrap();
        let state = AppState::new(
            db,
            "Test".into(),
            "/nonexistent/ffprobe".into(),
            dir.path().to_path_buf(),
            TmdbConfig {
                api_key: None,
                language: "en-US".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let app = router(state.clone());
        let (_, body) = send(
            &app,
            "POST",
            "/Users/AuthenticateByName",
            None,
            Some(json!({"Username":"ADMIN","Pw":"long-test-password"})),
        )
        .await;
        Self {
            app,
            state,
            dir,
            token: body["AccessToken"].as_str().unwrap().into(),
            user: user.id,
        }
    }
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        send(&self.app, method, path, Some(&self.token), body).await
    }
    async fn library(&self) -> String {
        let media = self.dir.path().join("movies");
        std::fs::create_dir_all(&media).unwrap();
        std::fs::write(media.join("Example.Movie.mp4"), b"0123456789").unwrap();
        let (status, result) = self
            .call(
                "POST",
                "/Library/VirtualFolders",
                Some(json!({"Name":"Movies","CollectionType":"movies","Locations":[media]})),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED);
        result["Id"].as_str().unwrap().into()
    }
    async fn scan(&self) -> Value {
        assert_eq!(
            self.call("POST", "/Library/Refresh", None).await.0,
            StatusCode::ACCEPTED
        );
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let status = self.call("GET", "/ScheduledTasks", None).await.1;
                if status[0]["State"] != "Running" {
                    return status[0].clone();
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }
    async fn item(&self) -> String {
        self.library().await;
        assert_eq!(self.scan().await["State"], "Completed");
        self.call("GET", "/Items", None).await.1["Items"][0]["Id"]
            .as_str()
            .unwrap()
            .into()
    }
    async fn other_user(&self) -> (String, String) {
        let (status, user) = self
            .call(
                "POST",
                "/Users/New",
                Some(json!({"Name":"viewer","Password":"viewer-password-123"})),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, session) = send(
            &self.app,
            "POST",
            "/Users/AuthenticateByName",
            None,
            Some(json!({"Username":"viewer","Pw":"viewer-password-123"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        (
            user["Id"].as_str().unwrap().into(),
            session["AccessToken"].as_str().unwrap().into(),
        )
    }
}
async fn send(
    app: &Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        req = req.header("X-Emby-Token", token);
    }
    let body = if let Some(body) = body {
        req = req.header("Content-Type", "application/json");
        Body::from(body.to_string())
    } else {
        Body::empty()
    };
    let response = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn authentication_logout_and_persistent_identity() {
    let s = TestServer::new().await;
    assert_eq!(
        send(&s.app, "GET", "/Items", None, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(
            &s.app,
            "POST",
            "/Users/AuthenticateByName",
            None,
            Some(json!({"Username":"admin","Pw":"wrong"}))
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(s.call("GET", "/Users/Me", None).await.1["Id"], s.user);
    let reopened = Database::open(&s.dir.path().join("test.db")).unwrap();
    let state = AppState::new(
        reopened,
        "Again".into(),
        "ffprobe".into(),
        s.dir.path().to_path_buf(),
        TmdbConfig {
            api_key: None,
            language: "en-US".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(state.server_id, s.state.server_id);
    assert_eq!(
        send(&router(state), "GET", "/Users/Me", Some(&s.token), None)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        s.call("POST", "/Sessions/Logout", None).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        s.call("GET", "/Users/Me", None).await.0,
        StatusCode::UNAUTHORIZED
    );
}
#[tokio::test]
async fn expired_sessions_are_rejected_and_tokens_are_hashed() {
    let s = TestServer::new().await;
    let token = s.token.clone();
    s.state
        .db
        .call(move |c| {
            let hash: String = c.query_row("SELECT token_hash FROM sessions", [], |r| r.get(0))?;
            assert_ne!(hash, token);
            c.execute("UPDATE sessions SET expires_at=0", [])?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        s.call("GET", "/Items", None).await.0,
        StatusCode::UNAUTHORIZED
    );
}
#[tokio::test]
async fn scan_search_pagination_and_rescan_keep_ids() {
    let s = TestServer::new().await;
    let library = s.library().await;
    assert_eq!(s.scan().await["Scanned"], 1);
    let (_, items) = s
        .call(
            "GET",
            &format!("/Items?ParentId={library}&SearchTerm=movie&Limit=1"),
            None,
        )
        .await;
    assert_eq!(items["TotalRecordCount"], 1);
    assert_eq!(items["Items"][0]["Name"], "Example Movie");
    assert!(items["Items"][0].get("Path").is_none());
    let item = items["Items"][0]["Id"].clone();
    s.scan().await;
    assert_eq!(
        s.call("GET", "/Items", None).await.1["Items"][0]["Id"],
        item
    );
    let (_, page) = s.call("GET", "/Items?StartIndex=1&Limit=1", None).await;
    assert_eq!(page["TotalRecordCount"], 1);
    assert_eq!(page["Items"].as_array().unwrap().len(), 0);
    assert_eq!(
        s.call("GET", "/Items?SearchTerm=%27%20OR%201%3D1--", None)
            .await
            .1["TotalRecordCount"],
        0
    );
    assert_eq!(
        s.call("GET", "/Items?Limit=-1", None).await.0,
        StatusCode::BAD_REQUEST
    );
}
#[tokio::test]
async fn local_scan_ignores_object_storage_library_roots() {
    let s = TestServer::new().await;
    s.state.db.call(|connection| {
        connection.execute("INSERT INTO object_stores(id,name,endpoint,region,bucket,prefix,access_key_id,secret_access_key) VALUES ('store','Bucket','https://example.invalid','auto','bucket','Series','key','secret')", [])?;
        connection.execute("INSERT INTO libraries(id,name,path,kind,object_store_id) VALUES ('bucket-library','Series','s3://store/Series','tvshows','store')", [])?;
        Ok(())
    }).await.unwrap();

    let status = s.scan().await;
    assert_eq!(status["State"], "Completed", "{status}");
    assert_eq!(status["Errors"], json!([]));
}

#[tokio::test]
async fn missing_root_does_not_prune_but_deleted_files_do() {
    let s = TestServer::new().await;
    s.item().await;
    let media = s.dir.path().join("movies");
    let offline = s.dir.path().join("offline");
    std::fs::rename(&media, &offline).unwrap();
    assert_eq!(s.scan().await["State"], "Failed");
    assert_eq!(s.call("GET", "/Items", None).await.1["TotalRecordCount"], 1);
    std::fs::rename(&offline, &media).unwrap();
    std::fs::remove_file(media.join("Example.Movie.mp4")).unwrap();
    assert_eq!(s.scan().await["Removed"], 1);
    assert_eq!(s.call("GET", "/Items", None).await.1["TotalRecordCount"], 0);
}
#[tokio::test]
async fn streaming_supports_ranges_head_and_authentication() {
    let s = TestServer::new().await;
    let item = s.item().await;
    let path = format!("/Videos/{item}/stream");
    assert_eq!(
        send(&s.app, "GET", &path, None, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    let request = Request::builder()
        .uri(&path)
        .header("X-Emby-Token", &s.token)
        .header("Range", "bytes=2-5")
        .body(Body::empty())
        .unwrap();
    let response = s.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.headers()["content-range"], "bytes 2-5/10");
    assert_eq!(
        &response.into_body().collect().await.unwrap().to_bytes()[..],
        b"2345"
    );
    let request = Request::builder()
        .method("HEAD")
        .uri(&path)
        .header("Authorization", format!("Bearer {}", s.token))
        .body(Body::empty())
        .unwrap();
    let response = s.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-length"], "10");
    assert!(
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .is_empty()
    );
    let request = Request::builder()
        .uri(&path)
        .header("X-Emby-Token", &s.token)
        .header("Range", "bytes=100-200")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        s.app.clone().oneshot(request).await.unwrap().status(),
        StatusCode::RANGE_NOT_SATISFIABLE
    );
}
#[tokio::test]
async fn user_data_is_private_and_survives_rescanning() {
    let s = TestServer::new().await;
    let item = s.item().await;
    let (other, token) = s.other_user().await;
    assert_eq!(
        s.call(
            "POST",
            "/Sessions/Playing/Progress",
            Some(json!({"ItemId":item,"PositionTicks":12345}))
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    s.call(
        "POST",
        &format!("/Users/{}/FavoriteItems/{item}", s.user),
        None,
    )
    .await;
    s.scan().await;
    let (_, data) = s.call("GET", &format!("/Items/{item}"), None).await;
    assert_eq!(data["UserData"]["PlaybackPositionTicks"], 12345);
    assert_eq!(data["UserData"]["IsFavorite"], true);
    assert_eq!(
        s.call("GET", &format!("/Users/{}/Items/Resume", s.user), None)
            .await
            .1["TotalRecordCount"],
        1
    );
    let (_, data) = send(&s.app, "GET", &format!("/Items/{item}"), Some(&token), None).await;
    assert_eq!(data["UserData"]["PlaybackPositionTicks"], 0);
    assert_eq!(
        s.call("GET", &format!("/Items?UserId={other}"), None)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(
            &s.app,
            "POST",
            &format!("/Users/{}/FavoriteItems/{item}", s.user),
            Some(&token),
            None
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    s.call(
        "POST",
        &format!("/Users/{}/PlayedItems/{item}", s.user),
        None,
    )
    .await;
    assert_eq!(
        s.call("GET", &format!("/Users/{}/Items/Resume", s.user), None)
            .await
            .1["TotalRecordCount"],
        0
    );
    assert_eq!(
        s.call(
            "POST",
            "/Sessions/Playing/Progress",
            Some(json!({"ItemId":item,"PositionTicks":-1}))
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn near_end_progress_marks_played_and_removes_continue_watching() {
    let s = TestServer::new().await;
    let item = s.item().await;
    let item_id = item.clone();
    s.state
        .db
        .call(move |connection| {
            connection.execute(
                "UPDATE items SET runtime_ticks=?2 WHERE id=?1",
                rusqlite::params![item_id, 10_000_i64 * 10_000_000],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    s.call(
        "POST",
        "/Sessions/Playing/Progress",
        Some(json!({"ItemId":item,"PositionTicks":5_000_i64 * 10_000_000})),
    )
    .await;
    assert_eq!(
        s.call("GET", &format!("/Users/{}/Items/Resume", s.user), None)
            .await
            .1["TotalRecordCount"],
        1
    );

    s.call(
        "POST",
        "/Sessions/Playing/Progress",
        Some(json!({"ItemId":item,"PositionTicks":9_100_i64 * 10_000_000})),
    )
    .await;
    let data = s.call("GET", &format!("/Items/{item}"), None).await.1;
    assert_eq!(data["UserData"]["Played"], true);
    assert_eq!(data["UserData"]["PlaybackPositionTicks"], 0);
    assert_eq!(
        s.call("GET", &format!("/Users/{}/Items/Resume", s.user), None)
            .await
            .1["TotalRecordCount"],
        0
    );
}

#[tokio::test]
async fn marking_unplayed_resets_the_resume_position() {
    let s = TestServer::new().await;
    let item = s.item().await;
    // Position without played: the item is in Continue Watching.
    assert_eq!(
        s.call(
            "POST",
            "/Sessions/Playing/Progress",
            Some(json!({"ItemId":item,"PositionTicks":12345}))
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    let (_, resume) = s
        .call("GET", &format!("/Users/{}/Items/Resume", s.user), None)
        .await;
    assert_eq!(resume["TotalRecordCount"], 1);
    // "Remove from Continue Watching" is a mark-unplayed call; it must clear
    // the stored position like Jellyfin, or the item would remain resumable.
    let (_, userdata) = s
        .call(
            "DELETE",
            &format!("/Users/{}/PlayedItems/{item}", s.user),
            None,
        )
        .await;
    assert_eq!(userdata["PlaybackPositionTicks"], 0);
    assert_eq!(userdata["Played"], false);
    let (_, resume) = s
        .call("GET", &format!("/Users/{}/Items/Resume", s.user), None)
        .await;
    assert_eq!(resume["TotalRecordCount"], 0);
    // Play/unplay again: the position stays cleared.
    s.call(
        "POST",
        &format!("/Users/{}/PlayedItems/{item}", s.user),
        None,
    )
    .await;
    s.call(
        "DELETE",
        &format!("/Users/{}/PlayedItems/{item}", s.user),
        None,
    )
    .await;
    let (_, item_data) = s.call("GET", &format!("/Items/{item}"), None).await;
    assert_eq!(item_data["UserData"]["PlaybackPositionTicks"], 0);
}
#[tokio::test]
async fn easylink_matches_jellyfin_quick_connect_and_issues_a_single_session() {
    let s = TestServer::new().await;
    let (other, other_token) = s.other_user().await;

    let (status, enabled) = send(&s.app, "GET", "/QuickConnect/Enabled", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(enabled, true);

    // Jellyfin initiates Quick Connect without a JSON request body.
    let (status, initiated) = send(&s.app, "POST", "/QuickConnect/Initiate", None, None).await;
    assert_eq!(status, StatusCode::OK);
    let code = initiated["Code"].as_str().unwrap().to_string();
    let secret = initiated["Secret"].as_str().unwrap().to_string();
    assert_eq!(code.len(), 6);
    assert!(code.chars().all(|character| character.is_ascii_digit()));
    assert_eq!(secret.len(), 64);
    assert_eq!(initiated["Authenticated"], false);
    assert!(initiated["DateAdded"].is_string());

    let (status, pending) = send(
        &s.app,
        "GET",
        &format!("/QuickConnect/Connect?secret={secret}"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(pending["Authenticated"], false);
    assert_eq!(pending["Code"], code);
    assert!(pending.get("AccessToken").is_none());

    assert_eq!(
        send(
            &s.app,
            "POST",
            &format!("/QuickConnect/Authorize?code={code}"),
            None,
            None,
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(
            &s.app,
            "POST",
            "/QuickConnect/Authorize?code=000000",
            Some(&other_token),
            None,
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            &s.app,
            "POST",
            &format!("/QuickConnect/Authorize?code={code}"),
            Some(&other_token),
            None,
        )
        .await,
        (StatusCode::OK, json!(true))
    );
    // A second user cannot redirect an already-approved request.
    assert_eq!(
        send(
            &s.app,
            "POST",
            &format!("/QuickConnect/Authorize?code={code}"),
            Some(&s.token),
            None,
        )
        .await
        .0,
        StatusCode::CONFLICT
    );

    let (_, approved) = send(
        &s.app,
        "GET",
        &format!("/QuickConnect/Connect?secret={secret}"),
        None,
        None,
    )
    .await;
    assert_eq!(approved["Authenticated"], true);
    assert!(approved.get("AccessToken").is_none());

    let (status, claimed) = send(
        &s.app,
        "POST",
        "/Users/AuthenticateWithQuickConnect",
        None,
        Some(json!({"Secret":secret})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(claimed["User"]["Id"], other.as_str());
    assert_eq!(claimed["User"]["Policy"]["IsAdministrator"], false);
    let token = claimed["AccessToken"].as_str().unwrap();
    let (status, me) = send(&s.app, "GET", "/Users/Me", Some(token), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(me["Id"], other.as_str());

    // The secret is consumed by the token exchange.
    assert_eq!(
        send(
            &s.app,
            "POST",
            "/Users/AuthenticateWithQuickConnect",
            None,
            Some(json!({"Secret":secret})),
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn created_users_are_immediately_listed_on_both_users_routes() {
    let s = TestServer::new().await;
    let (status, created) = s
        .call(
            "POST",
            "/Users/New",
            Some(json!({"Name":"listed-viewer","Password":"viewer-password-123"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);

    for route in ["/Users", "/Users/"] {
        let (status, users) = s.call("GET", route, None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            users
                .as_array()
                .unwrap()
                .iter()
                .any(|user| { user["Id"] == created["Id"] && user["Name"] == "listed-viewer" })
        );
    }
}

#[tokio::test]
async fn administration_is_restricted_and_libraries_cannot_overlap() {
    let s = TestServer::new().await;
    let library = s.library().await;
    let (_, token) = s.other_user().await;
    assert_eq!(
        send(&s.app, "POST", "/Library/Refresh", Some(&token), None)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(&s.app, "GET", "/Users", Some(&token), None).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(&s.app, "GET", "/Library/VirtualFolders", Some(&token), None)
            .await
            .1[0]["Locations"],
        json!([])
    );
    assert_eq!(
        s.call(
            "POST",
            "/Library/VirtualFolders",
            Some(json!({"Name":"Duplicate","CollectionType":"movies","Locations":[s.dir.path()]}))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        send(
            &s.app,
            "DELETE",
            &format!("/Library/VirtualFolders/{library}"),
            Some(&token),
            None
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
}
#[tokio::test]
async fn playlists_are_ordered_private_and_transactional() {
    let s = TestServer::new().await;
    let item = s.item().await;
    let (_, token) = s.other_user().await;
    let (status, body) = s
        .call(
            "POST",
            "/Playlists",
            Some(json!({"Name":"Queue","Ids":[item,item]})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let playlist = body["Id"].as_str().unwrap();
    let path = format!("/Playlists/{playlist}/Items");
    assert_eq!(s.call("GET", &path, None).await.1["TotalRecordCount"], 2);
    assert_eq!(
        send(&s.app, "GET", &path, Some(&token), None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        s.call("POST", &path, Some(json!({"Ids":[item,"missing"]})))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(s.call("GET", &path, None).await.1["TotalRecordCount"], 2);
    assert_eq!(
        s.call(
            "POST",
            "/Playlists",
            Some(json!({"Name":"Invalid","Ids":["missing"]}))
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        s.call("GET", "/Playlists", None).await.1["TotalRecordCount"],
        1
    );
}
#[tokio::test]
async fn concurrent_scans_are_rejected() {
    let s = TestServer::new().await;
    let _permit = s.state.scan_gate.clone().acquire_owned().await.unwrap();
    assert_eq!(
        s.call("POST", "/Library/Refresh", None).await.0,
        StatusCode::CONFLICT
    );
}
#[cfg(unix)]
#[tokio::test]
async fn symlinks_cannot_expose_media_outside_the_library() {
    let s = TestServer::new().await;
    let item = s.item().await;
    let outside = s.dir.path().join("private.mp4");
    std::fs::write(&outside, b"secret").unwrap();
    let media = s.dir.path().join("movies");
    std::os::unix::fs::symlink(&outside, media.join("link.mp4")).unwrap();
    s.scan().await;
    assert_eq!(s.call("GET", "/Items", None).await.1["TotalRecordCount"], 1);
    std::fs::remove_file(media.join("Example.Movie.mp4")).unwrap();
    std::os::unix::fs::symlink(&outside, media.join("Example.Movie.mp4")).unwrap();
    assert_eq!(
        s.call("GET", &format!("/Videos/{item}/stream"), None)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn local_artwork_and_subtitles_are_authenticated_and_discovered() {
    let s = TestServer::new().await;
    let item = s.item().await;
    let media = s.dir.path().join("movies");
    std::fs::write(media.join("poster.jpg"), b"test-image").unwrap();
    let subtitle = b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nHello\n";
    std::fs::write(media.join("Example.Movie.en.vtt"), subtitle).unwrap();
    std::fs::write(media.join("Unrelated.en.vtt"), b"unrelated").unwrap();
    assert_eq!(
        send(
            &s.app,
            "GET",
            &format!("/Items/{item}/Images/Primary"),
            None,
            None
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let request = Request::builder()
        .uri(format!("/Items/{item}/Images/Primary"))
        .header(
            "X-Emby-Authorization",
            format!("MediaBrowser Client=\"Test\", Token=\"{}\"", s.token),
        )
        .body(Body::empty())
        .unwrap();
    let response = s.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        &response.into_body().collect().await.unwrap().to_bytes()[..],
        b"test-image"
    );
    let (_, subtitles) = s
        .call("GET", &format!("/Items/{item}/Subtitles"), None)
        .await;
    assert_eq!(subtitles.as_array().unwrap().len(), 1);
    assert_eq!(subtitles[0]["Language"], "en");
    let delivery = subtitles[0]["DeliveryUrl"].as_str().unwrap();
    let request = Request::builder()
        .uri(delivery)
        .header("X-Emby-Token", &s.token)
        .body(Body::empty())
        .unwrap();
    let response = s.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        &response.into_body().collect().await.unwrap().to_bytes()[..],
        subtitle
    );
    let (_, playback) = s
        .call(
            "POST",
            &format!("/Items/{item}/PlaybackInfo"),
            Some(json!({})),
        )
        .await;
    // The deliberately invalid media fixture cannot be probed, so playback
    // correctly advertises the safe full-transcode fallback.
    assert_eq!(playback["MediaSources"][0]["SupportsTranscoding"], true);
    assert_eq!(
        playback["MediaSources"][0]["MediaStreams"][0]["IsExternal"],
        true
    );
    assert_eq!(
        s.call("GET", &format!("/Items/{item}/Subtitles/9999"), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sidecar_symlinks_cannot_read_private_files() {
    let s = TestServer::new().await;
    let item = s.item().await;
    let secret = s.dir.path().join("secret");
    std::fs::write(&secret, b"private").unwrap();
    let media = s.dir.path().join("movies");
    std::os::unix::fs::symlink(&secret, media.join("poster.jpg")).unwrap();
    std::os::unix::fs::symlink(&secret, media.join("Example.Movie.en.vtt")).unwrap();
    assert_eq!(
        s.call("GET", &format!("/Items/{item}/Images/Primary"), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        s.call("GET", &format!("/Items/{item}/Subtitles"), None)
            .await
            .1,
        json!([])
    );
}

#[tokio::test]
async fn progress_is_clamped_to_known_duration() {
    let s = TestServer::new().await;
    let item = s.item().await;
    let item_id = item.clone();
    s.state
        .db
        .call(move |c| {
            c.execute("UPDATE items SET runtime_ticks=100 WHERE id=?1", [item_id])?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        s.call(
            "POST",
            "/Sessions/Playing/Stopped",
            Some(json!({"ItemId":item,"PositionTicks":1000}))
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        s.call("GET", &format!("/Items/{item}"), None).await.1["UserData"]["PlaybackPositionTicks"],
        0
    );
    assert_eq!(
        s.call("GET", &format!("/Items/{item}"), None).await.1["UserData"]["Played"],
        true
    );
}

#[tokio::test]
async fn login_is_throttled_before_password_work() {
    let s = TestServer::new().await;
    s.state.login_window.lock().unwrap().1 = 30;
    assert_eq!(
        send(
            &s.app,
            "POST",
            "/Users/AuthenticateByName",
            None,
            Some(json!({"Username":"admin","Pw":"long-test-password"}))
        )
        .await
        .0,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[test]
fn future_database_versions_are_not_overwritten() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("future.db");
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection.execute_batch("PRAGMA user_version=999").unwrap();
    assert!(Database::open(&path).is_err());
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 999);
}
#[tokio::test]
async fn directory_browser_is_admin_only_and_lists_subdirectories() {
    let s = TestServer::new().await;
    let (viewer, viewer_token) = s.other_user().await;
    let base = s.dir.path().display().to_string();
    assert_eq!(
        send(
            &s.app,
            "GET",
            &format!("/Library/Paths?Path={base}"),
            Some(&viewer_token),
            None
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let _ = viewer;
    std::fs::create_dir_all(s.dir.path().join("a_dir")).unwrap();
    std::fs::create_dir_all(s.dir.path().join("b_dir")).unwrap();
    std::fs::write(s.dir.path().join("ignored.txt"), b"x").unwrap();
    let (status, listing) = s
        .call("GET", &format!("/Library/Paths?Path={base}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listing["Directories"][0]["Name"], "a_dir");
    assert_eq!(listing["Directories"][1]["Name"], "b_dir");
    assert_eq!(
        listing["Directories"].as_array().unwrap().len(),
        2,
        "files are not directories and must be excluded"
    );
    assert_eq!(
        s.call("GET", "/Library/Paths?Path=%2Fmissing%2Fdirectory", None)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    let (status, listing) = s.call("GET", "/Library/Paths", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(listing["Path"].is_string());
    let (status, roots) = s.call("GET", "/Library/Paths?Roots=true", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(roots["Path"].is_null());
    assert!(roots["Parent"].is_null());
    assert!(!roots["Directories"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn series_seasons_and_episodes_are_persistent_and_numerically_ordered() {
    let s = TestServer::new().await;
    let root = s.dir.path().join("series");
    for file in [
        "Example Show/Season 01/S01E10.mp4",
        "Example Show/Season 01/S01E02.mp4",
        "Example Show/Season 02/Example.Show.S02E01.mp4",
        "Example Show/Specials/Example.Show.S00E01.mp4",
    ] {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"media").unwrap();
    }
    let (status, library) = s
        .call(
            "POST",
            "/Library/VirtualFolders",
            Some(json!({"Name":"Series","CollectionType":"tvshows","Locations":[root]})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(s.scan().await["State"], "Completed");
    let top = s
        .call(
            "GET",
            &format!("/Items?ParentId={}", library["Id"].as_str().unwrap()),
            None,
        )
        .await
        .1;
    assert_eq!(top["TotalRecordCount"], 1);
    let series = &top["Items"][0];
    assert_eq!(series["Type"], "Series");
    assert_eq!(series["IsFolder"], true);
    let seasons = s
        .call(
            "GET",
            &format!("/Items?ParentId={}", series["Id"].as_str().unwrap()),
            None,
        )
        .await
        .1;
    assert_eq!(
        seasons["Items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["IndexNumber"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    let episodes = s
        .call(
            "GET",
            &format!(
                "/Items?ParentId={}",
                seasons["Items"][1]["Id"].as_str().unwrap()
            ),
            None,
        )
        .await
        .1;
    assert_eq!(episodes["Items"][0]["IndexNumber"], 2);
    assert_eq!(episodes["Items"][1]["IndexNumber"], 10);
    let episode = episodes["Items"][0]["Id"].as_str().unwrap();
    assert_eq!(episodes["Items"][0]["SeriesId"], series["Id"]);
    s.call(
        "POST",
        "/Sessions/Playing/Progress",
        Some(json!({"ItemId":episode,"PositionTicks":123})),
    )
    .await;
    s.scan().await;
    assert_eq!(
        s.call("GET", &format!("/Items/{episode}"), None).await.1["UserData"]["PlaybackPositionTicks"],
        123
    );
    assert_eq!(
        s.call(
            "GET",
            &format!("/Items/{}", series["Id"].as_str().unwrap()),
            None
        )
        .await
        .0,
        StatusCode::OK
    );
    std::fs::remove_dir_all(root.join("Example Show/Season 02")).unwrap();
    s.scan().await;
    assert_eq!(
        s.call(
            "GET",
            &format!("/Items?ParentId={}", series["Id"].as_str().unwrap()),
            None
        )
        .await
        .1["TotalRecordCount"],
        2
    );
}

#[test]
fn upgrading_cleans_existing_near_finished_resume_entries() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("resume.db");
    drop(Database::open(&path).unwrap());
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute(
            "INSERT INTO users(id,name,password_hash,is_admin) VALUES ('user','user','x',0)",
            [],
        )
        .unwrap();
    connection.execute("INSERT INTO libraries(id,name,path,kind) VALUES ('library','Movies','/media','movies')", []).unwrap();
    connection.execute("INSERT INTO items(id,library_id,path,name,kind,container,size,modified,runtime_ticks,scan_id) VALUES ('movie','library','/media/movie.mp4','Movie','Movie','mp4',1,1,100000000000,'scan')", []).unwrap();
    connection.execute("INSERT INTO user_data(user_id,item_id,position_ticks,played,updated_at) VALUES ('user','movie',91000000000,0,1)", []).unwrap();
    connection.pragma_update(None, "user_version", 8).unwrap();
    drop(connection);

    drop(Database::open(&path).unwrap());
    let connection = rusqlite::Connection::open(&path).unwrap();
    let state: (i64, bool) = connection
        .query_row(
            "SELECT position_ticks,played FROM user_data WHERE user_id='user' AND item_id='movie'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(state, (0, true));
}

#[test]
fn upgrades_old_databases_before_creating_new_indexes() {
    for version in [1, 2, 3] {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("old.db");
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch("CREATE TABLE libraries(id TEXT PRIMARY KEY,name TEXT,path TEXT,kind TEXT,root_identity TEXT);
          CREATE TABLE items(id TEXT PRIMARY KEY,library_id TEXT,path TEXT UNIQUE,name TEXT,kind TEXT,container TEXT,size INTEGER,modified INTEGER,runtime_ticks INTEGER,media_streams TEXT,scan_id TEXT);
          INSERT INTO items VALUES ('existing','library','/movie.mp4','Keep me','Movie','mp4',1,1,NULL,'[]','old');").unwrap();
        c.pragma_update(None, "user_version", version).unwrap();
        drop(c);
        Database::open(&path).unwrap();
        Database::open(&path).unwrap();
        let c = rusqlite::Connection::open(&path).unwrap();
        assert_eq!(
            c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            12
        );
        assert_eq!(
            c.query_row("SELECT name FROM items WHERE id='existing'", [], |r| r
                .get::<_, String>(
                0
            ))
            .unwrap(),
            "Keep me"
        );
        c.prepare("SELECT parent_id,index_number,parent_index_number,tmdb_id,tvdb_id,episode_order FROM items")
            .unwrap();
    }
}

#[tokio::test]
async fn tmdb_metadata_and_artwork_survive_rescans_restart_and_refresh() {
    use axum::{Json, extract::Request};
    let mock = axum::Router::new().fallback(|request: Request| async move {
        let path=request.uri().path();
        if path.starts_with("/images/") {return axum::response::IntoResponse::into_response(([("content-type","image/jpeg")],b"poster".to_vec()));}
        let data=match path {
            "/search/movie"=>json!({"results":[{"id":42,"title":"Canonical Movie Title","release_date":"2020-01-01","overview":"Movie description","genre_ids":[18],"vote_average":8.0,"poster_path":"/movie.jpg","backdrop_path":"/movie-wide.jpg"}]}),
            "/movie/42/alternative_titles"=>json!({"id":42,"titles":[{"title":"Example: Movie"}]}),
            "/genre/movie/list"=>json!({"genres":[{"id":18,"name":"Drama"}]}),
            "/search/tv"=>json!({"results":[{"id":100,"name":"Example Show: The Full Series Title","first_air_date":"2021-01-01"}]}),
            "/tv/100/alternative_titles"=>json!({"id":100,"results":[{"title":"Example Show UK"}]}),
            "/tv/100"=>json!({"id":100,"name":"Example Show","first_air_date":"2021-01-01","overview":"Series description","genres":[{"id":18,"name":"Drama"}],"poster_path":"/show.jpg","backdrop_path":"/show-wide.jpg",
                "seasons":[{"season_number":3,"episode_count":1},{"season_number":2,"episode_count":10},{"season_number":0,"episode_count":7},{"season_number":1,"episode_count":180}]}),
            "/tv/100/season/1"=>json!({"id":101,"name":"Season One","air_date":"2021-01-01","overview":"Season description","poster_path":"/season.jpg",
                "padding":"x".repeat(1024*1024),
                "episodes":[{"id":102,"name":"The Second Chapter","episode_number":2}]}),
            "/tv/100/season/0"=>json!({"id":99,"episodes":[{"id":98,"name":"Example Show: A Celebration","episode_number":1}]}),
            "/tv/100/season/3"=>json!({"status_message":"No season metadata available"}),
            "/tv/100/season/2"=>json!({"id":201,"name":"Season Two","episodes":[
                {"id":204,"name":"Absolute Episode","episode_number":4},
                {"id":205,"name":"Colony No. 1 (2)","episode_number":5},
                {"id":206,"name":"Colony No. 1 (3)","episode_number":6}
            ]}),
            "/tv/100/season/2/episode/4"=>json!({"id":204,"name":"Absolute Episode"}),
            "/tv/100/season/1/episode/2"=>json!({"id":102,"name":"The Second Chapter","air_date":"2021-01-08","overview":"Episode description","vote_average":9.0,"still_path":"/still.jpg"}),
            _=>return axum::response::IntoResponse::into_response(StatusCode::NOT_FOUND),
        };
        axum::response::IntoResponse::into_response(Json(data))
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, mock).await.unwrap();
    });
    let mut s = TestServer::new().await;
    // Scan once with metadata disabled: enrichment must later target the existing item ID.
    let movie = s.item().await;
    let root = s.dir.path().join("tv");
    let show_folder = root.join("Example Show UK (2021-)");
    std::fs::create_dir_all(&show_folder).unwrap();
    let local_season = show_folder.join("Season 3");
    std::fs::create_dir_all(&local_season).unwrap();
    std::fs::write(local_season.join("Behind the Scenes.mp4"), b"unnumbered").unwrap();
    std::fs::write(local_season.join("Making Of.mp4"), b"unnumbered").unwrap();
    for group in ["Christmas Specials", "Behind the Scenes"] {
        let folder = show_folder.join(group);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(format!("{group} Extra.mp4")), b"extra").unwrap();
    }
    // The mock returns 404 for episode 1. Keep it indexed and continue enrichment.
    std::fs::write(show_folder.join("Example.Show.S01E01.720p.HVEC.mp4"), b"episode").unwrap();
    let release_season = show_folder.join("Example.Show.S01.COMPLETE.720p.AMZN.WEBRip");
    std::fs::create_dir_all(&release_season).unwrap();
    std::fs::write(release_season.join("02.mp4"), b"episode").unwrap();
    std::fs::write(show_folder.join("Example Show S01E03 The Second Chapter Part2 720p.mp4"), b"split episode").unwrap();
    std::fs::write(show_folder.join("Example Show S01E07 Colony No 1-Part 3 - 2160p HDR.mp4"), b"alternate order").unwrap();
    std::fs::write(show_folder.join("Example Show S01E00 A Celebration.mp4"), b"special").unwrap();
    std::fs::write(show_folder.join("Example Show UK (2021-) 184.mp4"), b"absolute episode").unwrap();
    s.call(
        "POST",
        "/Library/VirtualFolders",
        Some(json!({"Name":"TV","CollectionType":"tvshows","Locations":[root]})),
    )
    .await;
    s.state.tmdb = TmdbConfig {
        api_key: Some("test-key".into()),
        api_base: format!("http://{address}"),
        image_base: format!("http://{address}/images/w500"),
        ..Default::default()
    };
    s.state.provider_keys.write().unwrap().tmdb = Some("test-key".into());
    s.app = router(s.state.clone());
    // A second local file which resolves to the same TMDb movie is an
    // alternate copy, not another library tile. Keep the larger playable
    // candidate and clean up the duplicate after metadata enrichment.
    std::fs::write(
        s.dir
            .path()
            .join("movies/Example.Movie.2020.2160p.x265.mkv"),
        b"x",
    )
    .unwrap();
    let status = s.scan().await;
    assert_eq!(status["State"], "Completed", "{status}");
    assert_eq!(status["MetadataFailures"], 2, "{status}");
    assert_eq!(status["Removed"], 1, "{status}");
    let movies = s.call("GET", "/Items?IncludeItemTypes=Movie", None).await.1;
    assert_eq!(movies["TotalRecordCount"], 1);
    assert_eq!(movies["Items"][0]["Id"], movie);
    let movie_data = s.call("GET", &format!("/Items/{movie}"), None).await.1;
    assert_eq!(movie_data["TmdbId"], "42");
    assert_eq!(movie_data["Name"], "Canonical Movie Title");
    assert_eq!(movie_data["Genres"], json!(["Drama"]));
    assert!(
        s.state
            .data_dir
            .join("artwork")
            .join(format!("{movie}-backdrop.jpg"))
            .exists()
    );
    assert_eq!(
        s.call("GET", &format!("/Items/{movie}/Images/Backdrop"), None)
            .await
            .0,
        StatusCode::OK
    );
    let episodes = s
        .call("GET", "/Items?IncludeItemTypes=Episode", None)
        .await
        .1;
    assert_eq!(episodes["TotalRecordCount"], 10);
    for group in ["Christmas Specials", "Behind the Scenes"] {
        let extra = episodes["Items"].as_array().unwrap().iter()
            .find(|item| item["Name"] == format!("{group} Extra")).unwrap();
        assert!(extra["ParentIndexNumber"].is_null());
        let parent = extra["ParentId"].as_str().unwrap();
        let group_item = s.call("GET", &format!("/Items/{parent}"), None).await.1;
        assert_eq!(group_item["Name"], group);
        assert_eq!(group_item["SeriesId"], extra["SeriesId"]);
    }
    assert!(episodes["Items"].as_array().unwrap().iter().any(|item| {
        item["Name"] == "Behind the Scenes" && item["ParentIndexNumber"] == 3
            && item["IndexNumber"].is_null() && item["TmdbId"].is_null()
    }));
    assert!(episodes["Items"].as_array().unwrap().iter().any(|item| {
        item["IndexNumber"] == 7 && item["ParentIndexNumber"] == 1 && item["TmdbId"] == "206"
    }));
    assert!(episodes["Items"].as_array().unwrap().iter().any(|item| {
        item["IndexNumber"] == 3 && item["ParentIndexNumber"] == 1 && item["TmdbId"] == "102"
    }));
    assert!(episodes["Items"].as_array().unwrap().iter().any(|item| {
        item["IndexNumber"] == 0 && item["TmdbId"] == "98"
    }));
    assert!(episodes["Items"].as_array().unwrap().iter().any(|item| {
        item["IndexNumber"] == 4 && item["ParentIndexNumber"] == 2 && item["TmdbId"] == "204"
    }));
    assert!(episodes["Items"].as_array().unwrap().iter().any(|item| {
        item["IndexNumber"] == 1 && item["ParentIndexNumber"] == 1 && item["TmdbId"].is_null()
    }));
    let episode = episodes["Items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["IndexNumber"] == 2)
        .unwrap();
    assert_eq!(episode["Name"], "The Second Chapter");
    assert_eq!(episode["TmdbId"], "102");
    assert_eq!(episode["SeriesTmdbId"], "100");
    let series = episode["SeriesId"].as_str().unwrap();
    let season = episode["ParentId"].as_str().unwrap();
    let eid = episode["Id"].as_str().unwrap();
    assert!(
        s.state
            .data_dir
            .join("artwork")
            .join(format!("{series}-backdrop.jpg"))
            .exists()
    );
    for (id, overview) in [
        (series, "Series description"),
        (season, "Season description"),
        (eid, "Episode description"),
    ] {
        let item = s.call("GET", &format!("/Items/{id}"), None).await.1;
        assert_eq!(item["Overview"], overview);
        assert_eq!(
            s.call("GET", &format!("/Items/{id}/Images/Primary"), None)
                .await
                .0,
            StatusCode::OK
        );
        assert!(
            s.state
                .data_dir
                .join("artwork")
                .join(format!("{id}.jpg"))
                .exists()
        );
    }
    let series_id = series.to_owned();
    let episode_id = eid.to_owned();
    s.state.db.call(move |c| {
        c.execute("UPDATE items SET tmdb_id='999',year=2011 WHERE id=?1", [series_id])?;
        c.execute("UPDATE items SET tmdb_id='998',name='Wrong remake episode' WHERE id=?1", [episode_id])?;
        Ok(())
    }).await.unwrap();
    s.scan().await;
    assert_eq!(
        s.call("GET", &format!("/Items/{eid}"), None).await.1["Name"],
        "The Second Chapter"
    );
    assert_eq!(
        s.call(
            "POST",
            &format!("/Items/{eid}/Metadata/Refresh"),
            Some(json!({}))
        )
        .await
        .1["Matched"],
        true
    );
    let restarted = AppState::new(
        Database::open(&s.dir.path().join("test.db")).unwrap(),
        "Restarted".into(),
        "ffprobe".into(),
        s.dir.path().into(),
        TmdbConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        send(
            &router(restarted),
            "GET",
            &format!("/Items/{eid}"),
            Some(&s.token),
            None
        )
        .await
        .1["TmdbId"],
        "102"
    );
    server.abort();
}
