use super::*;
use std::io::Read;
use tempfile::TempDir;

fn sample() -> (TempDir, State, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("图库 A");
    let dir = root.join("combos/0001_abcdef");
    fs::create_dir_all(&dir).unwrap();
    let state = State::new(
        tmp.path().join(".viewer-config.json"),
        tmp.path().to_path_buf(),
    );

    fs::write(dir.join("asset-01.jpg"), b"fixture-bytes").unwrap();
    save(&dir,"card.json",&json!({"id":"abcdef","title":"测试","items":[{"id":"asset-01","file":"asset-01.jpg","prompt":"original"}]})).unwrap();
    save(
        &root,
        "_index.json",
        &json!({"combos":[{"folder":"0001_abcdef","id":"abcdef"}]}),
    )
    .unwrap();
    state
        .route("POST", "/api/root", &json!({"root":root}))
        .unwrap();
    (tmp, state, root)
}
fn combo() -> V {
    json!({"section":"combos","folder":"0001_abcdef"})
}
#[test]
fn raw_cache_overlay_conflicts_and_root_switch() {
    let (tmp, state, root) = sample();
    let get = || state.route("GET", "/api/combo", &combo()).unwrap();
    assert_eq!(get()["items"][0]["prompt"], "original");
    let patch = json!({"expectedRoot":root,"expectedRevision":0,"item":{"id":"asset-01","fav":true,"tags":["测试"]}});
    assert_eq!(
        state.route("PUT", "/api/meta", &patch).unwrap()["meta"]["revision"],
        1
    );
    assert_eq!(get()["card"]["inheritedFav"], true);
    assert_eq!(get()["card"]["tags"], json!(["测试"]));
    let conflict = state.route("PUT", "/api/meta", &patch).unwrap_err();
    assert_eq!(conflict.1, "meta_conflict");
    assert_eq!(conflict.3["actualRevision"], 1);
    assert_eq!(
        state.route("GET", "/api/flat", &json!({})).unwrap()["items"][0]["fav"],
        true
    );
    assert_eq!(
        state
            .route(
                "POST",
                "/api/cards",
                &json!({"section":"combos","folders":["0001_abcdef"]})
            )
            .unwrap()["cards"][0]["count"],
        1
    );
    let second = state
        .route(
            "POST",
            "/api/library/create",
            &json!({"parent":tmp.path(),"name":"second"}),
        )
        .unwrap();
    assert_eq!(second["library"]["combos"], json!([]));
    assert_eq!(
        state.route("PUT", "/api/meta", &patch).unwrap_err().1,
        "library_changed"
    );
    assert_eq!(
        state.route("GET", "/api/config", &json!({})).unwrap()["history"][1]["path"],
        json!(root)
    );
}
#[test]
fn read_only_when_metadata_is_corrupt() {
    let (_tmp, state, root) = sample();
    let file = root.join(".viewer-meta.json");
    for data in [
        "{",
        r#"{"version":99}"#,
        r#"{"version":2,"revision":0,"items":false}"#,
    ] {
        fs::write(&file, data).unwrap();
        assert_eq!(
            state.route("GET", "/api/library", &json!({})).unwrap()["metaKnown"],
            false
        );
        assert!(state
            .route(
                "PUT",
                "/api/meta",
                &json!({"expectedRoot":root,"expectedRevision":0,"addTag":"test"})
            )
            .is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), data);
    }
}
#[test]
fn trash_roundtrip_tamper_and_purge() {
    let (_tmp, state, root) = sample();
    let payload =
        json!({"expectedRoot":root,"section":"combos","folder":"0001_abcdef","ids":["asset-01"]});
    let action = |path| state.route("POST", path, &payload).unwrap();
    let file = root.join("combos/0001_abcdef/asset-01.jpg");
    assert_eq!(action("/api/trash")["moved"][0]["id"], "asset-01");
    assert!(!file.exists());
    assert_eq!(
        state.route("GET", "/api/trash", &json!({})).unwrap()["items"][0]["id"],
        "asset-01"
    );
    assert!(state
        .resource("/media/combos/0001_abcdef/asset-01.jpg", &V::Null)
        .is_err());
    fs::write(&file, b"do not overwrite").unwrap();
    assert_eq!(
        action("/api/trash/restore")["conflicts"][0]["id"],
        "asset-01"
    );
    assert_eq!(fs::read(&file).unwrap(), b"do not overwrite");
    fs::remove_file(&file).unwrap();
    assert_eq!(action("/api/trash/restore")["restored"][0], "asset-01");
    assert_eq!(fs::read(&file).unwrap(), b"fixture-bytes");
    action("/api/trash");
    let control = root.join(".trash/by-id/asset-01.json");
    let original = fs::read(&control).unwrap();
    fs::write(&control, b"{}").unwrap();
    assert_eq!(action("/api/trash/purge")["errors"][0]["id"], "asset-01");
    fs::write(&control, original).unwrap();
    assert_eq!(action("/api/trash/purge")["purged"][0], "asset-01");
    assert_eq!(
        document(&root, ".trash/by-id/asset-01.json").unwrap()["phase"],
        "purged"
    );
}
#[test]
fn dedup_rescans_and_quarantines_only_copy() {
    let (_tmp, state, root) = sample();
    let other = root.join("combos/0002_abcdef");
    fs::create_dir(&other).unwrap();
    let file = other.join("asset-01.jpg");
    fs::write(&file, b"fixture-bytes").unwrap();
    fs::write(other.join("asset-02.jpg"), b"unique").unwrap();
    let scan = || {
        state
            .route("POST", "/api/library/dedup", &json!({"expectedRoot":root}))
            .unwrap()
    };
    let apply = |v: &V| {
        state.route("POST","/api/library/dedup",&json!({"expectedRoot":root,"apply":true,"planToken":v["planToken"],"actions":{"combos/abcdef":"merge"}}))
    };
    let plan = scan();
    assert_eq!(plan["groups"][0]["keep"]["folder"], "0001_abcdef");
    fs::write(&file, b"changed").unwrap();
    assert_eq!(apply(&plan).unwrap_err().1, "dedup_plan_changed");
    fs::write(&file, b"fixture-bytes").unwrap();
    let moved = apply(&scan()).unwrap();
    assert_eq!(moved["errors"], json!([]));
    assert_eq!(arr(&moved["moved"]).len(), 2);
    assert_eq!(
        state.route("GET", "/api/combo", &combo()).unwrap()["card"]["count"],
        2
    );
    assert!(!file.exists());
    assert!(!root.join(".trash/by-id/asset-01.json").exists());
    let id = &moved["moved"][0]["id"];
    assert!(s(id).starts_with("copy:"));
    assert_eq!(
        state
            .route(
                "POST",
                "/api/trash/restore",
                &json!({"expectedRoot":root,"ids":[id]})
            )
            .unwrap()["restored"][0],
        *id
    );
}
#[test]
fn native_only_bind_and_scoped_history() {
    let (_tmp, state, root) = sample();
    let canon = root.canonicalize().unwrap();
    let service = ServerLease::serve(state).unwrap();
    let session = service.session();
    assert!(matches!(
        bind_download_account(session, &canon, "account-1", true).unwrap(),
        DownloadBindOutcome::Bound(_)
    ));
    assert_eq!(
        bind_download_account(session, &canon, "account-2", true).unwrap(),
        DownloadBindOutcome::AccountMismatch
    );
    assert!(session
        .state
        .route("PUT", "/api/download/bind", &json!({"expectedRoot":root}))
        .is_err());
    let data = |p: V| {
        session
            .state
            .route("GET", "/api/download/history", &p)
            .unwrap()
    };
    let record = |id| {
        let t = session.task(&canon, id, None).unwrap();
        assert_eq!(
            session
                .state
                .select(&json!({"root":root}), false, true)
                .unwrap_err()
                .0,
            423
        );
        let mut r = crate::download::DownloadRunResult::success();
        t.finish(&mut r);
        assert_eq!(r.persistence.history_state, "persisted")
    };
    record(1);
    record(2);
    let first = data(json!({"limit":"1"}));
    record(3);
    assert_eq!(first["items"][0]["runId"], 2);
    let next = data(json!({"limit":"1","cursor":first["nextCursor"]}));
    assert_eq!(next["items"][0]["runId"], 1);
    assert_eq!(next["nextCursor"], "");
    let mut db = lock(session.state.history.as_ref().unwrap());
    assert_eq!(
        db.list(Path::new("other"), &json!({})).unwrap()["items"],
        json!([])
    );
}
#[test]
fn http_cookie_origin_and_ranges() {
    let (_tmp, state, _root) = sample();
    let server = ServerLease::serve(state).unwrap();
    let app = server.session();
    assert!(app.verify_identity());
    let port = app.url.port().unwrap();
    let cookie = server.cookie();
    let call = |method: &str, path: &str, auth: bool, extra: &str| {
        let mut conn = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let header = if auth {
            format!("Cookie: {cookie}\r\n")
        } else {
            String::new()
        };
        write!(conn,"{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n{header}{extra}\r\n").unwrap();
        let mut raw = String::new();
        conn.read_to_string(&mut raw).unwrap();
        raw
    };
    assert!(call("GET", "/", false, "").starts_with("HTTP/1.1 403"));
    assert!(call("GET", "/api/health", true, "").contains("\"backend\":\"rust\""));
    assert!(call("GET", "/api/library", true, "").contains("asset-01"));
    assert!(call(
        "PUT",
        "/api/meta",
        true,
        "Origin: http://localhost\r\nContent-Length: 0\r\n"
    )
    .starts_with("HTTP/1.1 403"));
    let path = "/media/combos/0001_abcdef/asset-01.jpg";
    let r = call("GET", path, true, "Range: bytes=1-3\r\n");
    assert!(r.starts_with("HTTP/1.1 206") && r.ends_with("ixt"), "{r}");
    assert!(call("GET", path, true, "Range: bytes=80-\r\n").starts_with("HTTP/1.1 416"));
    assert!(call("HEAD", path, true, "").ends_with("\r\n\r\n"));
    assert!(call("GET", "/media/combos/%2e%2e/x.jpg", true, "").starts_with("HTTP/1.1 400"));
}

#[test]
fn history_migration_is_atomic_and_future_schemas_are_preserved() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("stack-evo-state");
    fs::create_dir(&state).unwrap();
    let path = state.join("history.sqlite");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE runs(id TEXT PRIMARY KEY,run_id INTEGER,root TEXT,started_at TEXT,finished_at TEXT,phase TEXT,code TEXT,published INTEGER,counts TEXT,failures TEXT);
        INSERT INTO runs VALUES('prior',1,'lib','bad stamp','','running','',0,'{}','[]');PRAGMA user_version=1;").unwrap();
    drop(db);
    assert!(History::open(tmp.path()).is_err());
    let db = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        db.query_row("pragma user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    db.execute_batch("UPDATE runs SET started_at='2026-01-01T00:00:00Z'")
        .unwrap();
    drop(db);
    let mut db = History::open(tmp.path()).unwrap();
    assert_eq!(
        db.list(Path::new("lib"), &json!({})).unwrap()["items"][0]["phase"],
        "interrupted"
    );
    assert!(History::open(tmp.path()).is_err());
    drop(db);
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("PRAGMA user_version=99").unwrap();
    drop(db);
    assert!(History::open(tmp.path()).is_err());
    let db = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        99
    );
}

#[test]
fn cover_cache_requires_fresh_source_and_respects_preferences() {
    let (_tmp, state, root) = sample();
    let video = root.join("combos/0001_abcdef/clip.mp4");
    fs::write(&video, b"video").unwrap();
    let stamp = regular(&video)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    save(
        &root,
        ".viewer-cache/covers/clip.json",
        &json!({"size":5,"mtime_ns":stamp,"duration":1.25}),
    )
    .unwrap();
    let jpg = root.join(".viewer-cache/covers/clip.jpg");
    fs::write(&jpg, b"legacy thumbnail").unwrap();
    assert_eq!(media::cached(&root, &video).unwrap(), jpg);
    assert_eq!(media::duration(&root, &video), Some(1.25));
    fs::write(&video, b"replacement").unwrap();
    assert!(media::cached(&root, &video).is_none());
    assert!(media::duration(&root, &video).is_none());
    let cfg = state
        .route(
            "PUT",
            "/api/accel",
            &json!({"mode":"compat","backend":"cuda"}),
        )
        .unwrap();
    assert_eq!(cfg["backendPreference"], "cuda");
    assert_eq!(cfg["candidateBackend"], "cpu");
    assert!(state
        .route(
            "PUT",
            "/api/accel",
            &json!({"mode":"auto","backend":"unknown"})
        )
        .is_err());
    assert_eq!(state.load_cfg().unwrap()["coverBackend"], "cuda");
}

#[test]
fn go_journal_and_bad_index_block_writes_and_combos_selects_parent() {
    let (_tmp, state, root) = sample();
    let result = state
        .route("POST", "/api/root", &json!({"root":root.join("combos")}))
        .unwrap();
    assert_eq!(result["root"], json!(root));
    let patch =
        json!({"expectedRoot":root,"expectedRevision":0,"item":{"id":"asset-01","fav":true}});
    save(
        &root,
        "_state/.giv-go-download.json",
        &json!({"phase":"publishing"}),
    )
    .unwrap();
    assert_eq!(
        state.route("PUT", "/api/meta", &patch).unwrap_err().1,
        "pending_download"
    );
    fs::remove_file(root.join("_state/.giv-go-download.json")).unwrap();
    fs::write(root.join("_index.json"), "{").unwrap();
    assert!(bind(state.selected().as_ref().unwrap(), "person-01", true).is_err());
    assert!(!root.join(".viewer-meta.json").exists());
    assert!(state.select(&json!({"root":root}), false, false).is_err());
}

#[test]
fn corrupt_cards_are_display_only_and_markers_hide_members() {
    let (_tmp, state, root) = sample();
    let dir = root.join("combos/0001_abcdef");
    let file = dir.join("asset-01.jpg");
    save(&dir, "card.json", &json!({"items":"corrupt"})).unwrap();
    state.cache.clear();
    let data = state.route("GET", "/api/combo", &combo()).unwrap();
    assert_eq!(data["items"][0]["id"], "asset-01");
    assert_eq!(data["card"]["metadataKnown"], false);
    let payload =
        json!({"expectedRoot":root,"section":"combos","folder":"0001_abcdef","ids":["asset-01"]});
    let result = state.route("POST", "/api/trash", &payload).unwrap();
    assert_eq!(result["errors"][0]["error"], "invalid_group");
    assert!(file.is_file());
    fs::write(dir.join("asset-01.jpg.trashed"), b"reserved").unwrap();
    state.cache.clear();
    assert_eq!(
        state.route("GET", "/api/combo", &combo()).unwrap()["items"],
        json!([])
    );
}
