//! Exercise the public entry points with generated media and a fresh database.
use grok_imagine_viewer::{
    download::{Asset, DownloadRetry, HttpFetchError, MediaSource, PromptLibrary, SyncOptions},
    ServerLease,
};
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tempfile::TempDir;

struct Source {
    retry_once: AtomicBool,
}

impl MediaSource for Source {
    fn fetch(
        &self,
        asset: &Asset,
        dest: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<u64, HttpFetchError> {
        if cancelled() {
            return Err(HttpFetchError::Cancelled);
        }
        if asset.id == "asset-second" && self.retry_once.swap(false, Ordering::AcqRel) {
            return Err(HttpFetchError::Network);
        }
        let bytes = b"\x89PNG\r\n\x1a\nsample";
        let mut file = fs::File::create_new(dest).map_err(|_| HttpFetchError::Io)?;
        file.write_all(bytes).map_err(|_| HttpFetchError::Io)?;
        Ok(bytes.len() as u64)
    }
}

fn fixture() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let gallery = dir.path().join("gallery");
    fs::create_dir(&gallery).unwrap();
    fs::write(gallery.join("_index.json"), br#"{"combos":[],"other":[]}"#).unwrap();
    dir
}

fn manifest() -> PromptLibrary {
    serde_json::from_value(json!({
        "assets":[
            {"id":"asset-first","key":"media/one.png","mime":"image/png","conv":"group-test"},
            {"id":"asset-second","key":"media/two.png","mime":"image/png","conv":"group-test"}
        ],
        "conversations":[{"id":"group-test","title":"sample"}]
    }))
    .unwrap()
}

fn read(server: &ServerLease, path: &str) -> Value {
    let url = server.url().join(path).unwrap();
    let response = ureq::get(url.as_str())
        .set("Cookie", &server.cookie())
        .call()
        .unwrap();
    serde_json::from_reader(response.into_reader()).unwrap()
}

#[test]
fn sync_retry_and_restart_preserve_media_and_database() {
    let dir = fixture();
    let data = dir.path().join("state");
    let gallery = dir.path().join("gallery");
    let server = ServerLease::start(&data, Some(&gallery)).unwrap();
    assert!(server.is_bound());
    let mut options = SyncOptions::new(1, "account-sample");
    options.source = Arc::new(Source {
        retry_once: AtomicBool::new(true),
    });
    let partial = server.synchronize(&gallery, &options, |_| Ok(manifest()));
    assert_eq!(partial.code.as_deref(), Some("partial"), "{partial:?}");
    assert_eq!(partial.counts.succeeded, 1);
    assert_eq!(partial.counts.failed, 1);
    assert!(partial.published);
    assert_eq!(partial.persistence.history_state, "persisted");
    let first = read(&server, "api/download/history");
    let record = &first["items"][0];
    assert_eq!(record["phase"], "partial");
    assert_eq!(record["failures"][0]["assetId"], "asset-second");
    assert_eq!(first["schemaVersion"], 3);
    options.run_id += 1;
    options.retry = Some(DownloadRetry {
        history_id: record["id"].as_str().unwrap().to_owned(),
        asset_ids: vec!["asset-second".into()],
    });
    let retry = server.synchronize(&gallery, &options, |_| Ok(manifest()));
    assert!(retry.ok && retry.published, "{retry:?}");
    assert_eq!(retry.counts.succeeded, 1);
    assert_eq!(retry.counts.total, 1);
    drop(server);

    let server = ServerLease::start(&data, Some(&gallery)).unwrap();
    let next = read(&server, "api/download/history");
    assert_eq!(next["items"][0]["retryOf"], record["id"]);
    assert_eq!(next["items"][0]["phase"], "succeeded");
    let flat = read(&server, "api/flat");
    assert_eq!(flat["items"].as_array().unwrap().len(), 2, "{flat}");
    options.retry = None;
    options.run_id += 1;
    let repeat = server.synchronize(&gallery, &options, |_| Ok(manifest()));
    assert!(repeat.ok);
    assert_eq!(repeat.counts.skipped, 2);
    assert_eq!(repeat.counts.attempted, 0);
    let other = SyncOptions::new(4, "another-account");
    let mismatch = server.synchronize(&gallery, &other, |_| {
        panic!("must reject before requesting a manifest")
    });
    assert!(!mismatch.ok);
}

#[test]
fn cancellation_does_not_touch_the_gallery() {
    let dir = fixture();
    let root = dir.path().join("gallery");
    let server = ServerLease::start(&dir.path().join("state"), Some(&root)).unwrap();
    let options = SyncOptions::new(1, "account-sample");
    options.cancel.store(true, Ordering::Release);
    let result = server.synchronize(&root, &options, |_| {
        panic!("cancelled before requesting a manifest")
    });
    assert!(result.stopped);
    assert!(!result.published);
    assert!(!root.join(".viewer-meta.json").exists());
    assert_eq!(
        read(&server, "api/download/history")["items"][0]["phase"],
        "cancelled"
    );
}
