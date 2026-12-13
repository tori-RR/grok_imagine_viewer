use super::http_fetch;
use super::*;
use std::{
    collections::HashMap,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, mpsc, Arc, Mutex},
    thread,
    time::Duration,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TaskBudget {
    actual_bytes: u64,
    remaining_known_bytes: u64,
    pending_layout_copy_bytes: u64,
}

impl TaskBudget {
    fn observe_unknown(&mut self, observed: &mut Option<u64>, size: u64) -> Result<(), String> {
        if let Some(previous) = *observed {
            return if previous == size {
                Ok(())
            } else {
                Err("同一媒体重试时返回了不同大小，已停止下载。".into())
            };
        }
        let next = self
            .actual_bytes
            .checked_add(size)
            .filter(|total| *total <= MAX_DOWNLOAD_TASK_BYTES)
            .ok_or_else(|| "本次下载媒体总量超过安全上限。".to_string())?;
        self.actual_bytes = next;
        *observed = Some(size);
        Ok(())
    }

    fn required_space(&self, current_unknown_bytes: u64) -> Result<u64, String> {
        let future_media = self
            .remaining_known_bytes
            .checked_add(current_unknown_bytes)
            .and_then(|bytes| bytes.checked_mul(2))
            .ok_or_else(|| "下载空间预算溢出。".to_string())?;
        MIN_FREE_BYTES
            .checked_add(self.pending_layout_copy_bytes)
            .and_then(|bytes| bytes.checked_add(future_media))
            .ok_or_else(|| "下载空间预算溢出。".to_string())
    }

    fn finish_asset(
        &mut self,
        declared_size: Option<u64>,
        committed_size: Option<u64>,
    ) -> Result<(), String> {
        if let Some(size) = declared_size {
            self.remaining_known_bytes = self
                .remaining_known_bytes
                .checked_sub(size)
                .ok_or_else(|| "下载空间预算状态冲突。".to_string())?;
        }
        if let Some(size) = committed_size {
            self.pending_layout_copy_bytes = self
                .pending_layout_copy_bytes
                .checked_add(size)
                .ok_or_else(|| "下载空间预算溢出。".to_string())?;
        }
        Ok(())
    }
}

fn build_task_budget(
    library: &Library,
    existing: &HashMap<String, PathBuf>,
    trashed: &std::collections::HashSet<String>,
) -> Result<(u64, TaskBudget), String> {
    let mut missing_total = 0_u64;
    let mut known_bytes = 0_u64;
    for asset in &library.assets {
        let lookup = asset.id.to_ascii_lowercase();
        if trashed.contains(&lookup) || existing.contains_key(&lookup) {
            continue;
        }
        missing_total = missing_total
            .checked_add(1)
            .ok_or_else(|| "本次下载媒体数量溢出。".to_string())?;
        if let Some(size) = asset.sz.filter(|size| *size > 0) {
            if size > MAX_MEDIA_BYTES {
                return Err("待下载媒体超过 512 MiB 单文件准入上限。".into());
            }
            known_bytes = known_bytes
                .checked_add(size)
                .filter(|total| *total <= MAX_DOWNLOAD_TASK_BYTES)
                .ok_or_else(|| "本次下载媒体总量超过 256 GiB 安全上限。".to_string())?;
        }
    }
    Ok((
        missing_total,
        TaskBudget {
            actual_bytes: known_bytes,
            remaining_known_bytes: known_bytes,
            pending_layout_copy_bytes: 0,
        },
    ))
}

fn ensure_available_space(root: &Path, required: u64) -> Result<(), String> {
    let available =
        fs2::available_space(root).map_err(|_| "无法确认图库可用空间，已停止下载。".to_string())?;
    if !space_is_sufficient(available, required) {
        return Err("图库可用空间不足，已停止下载。".into());
    }
    Ok(())
}
fn space_is_sufficient(available: u64, required: u64) -> bool {
    available >= required
}

use crate::backend::{bind_download_account, BackendSession, DownloadBindOutcome, ServerLease};

/// Each invocation must write a new file at the supplied staging path and
/// return its exact byte count. The built-in transport never uses credentials.
pub trait MediaSource: Send + Sync + 'static {
    fn fetch(
        &self,
        asset: &Asset,
        destination: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<u64, HttpFetchError>;
}
impl MediaSource for HttpBackend {
    fn fetch(
        &self,
        asset: &Asset,
        destination: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<u64, HttpFetchError> {
        http_fetch::fetch_asset(self, asset, destination, cancelled)
    }
}

/// Settings shared by all transfers in a single synchronization.
pub struct SyncOptions {
    pub run_id: u64,
    pub user_id: String,
    pub retry: Option<DownloadRetry>,
    pub cancel: Arc<AtomicBool>,
    pub status: StatusCallback,
    pub source: Arc<dyn MediaSource>,
}

impl SyncOptions {
    pub fn new(run_id: u64, user_id: impl Into<String>) -> Self {
        Self {
            run_id,
            user_id: user_id.into(),
            retry: None,
            cancel: Arc::new(AtomicBool::new(false)),
            status: Arc::new(|_| {}),
            source: Arc::new(HttpBackend::default()),
        }
    }
}

impl ServerLease {
    /// Synchronize a complete manifest supplied by a trusted host. The host
    /// authenticates the account and provides the matching user ID. The slice
    /// contains optional prompt repair targets from the same bound gallery.
    /// Run this blocking operation on a worker thread. Retry filters only affect
    /// transfers, never the complete manifest used for recovery or publication.
    pub fn synchronize(
        &self,
        root: &Path,
        options: &SyncOptions,
        manifest: impl FnOnce(&[PromptTarget]) -> Result<PromptLibrary, String>,
    ) -> DownloadRunResult {
        if !is_stable_user_id(&options.user_id)
            || !root.is_absolute()
            || options.run_id > i64::MAX as u64
        {
            return DownloadRunResult::coded("invalid_request", "Invalid account, path or run ID.");
        }
        let Ok(root) = root.canonicalize() else {
            return DownloadRunResult::failure("Gallery unavailable.");
        };
        let task = match self
            .session()
            .task(&root, options.run_id, options.retry.as_ref())
        {
            Ok(v) => v,
            Err(e) => return DownloadRunResult::failure(e),
        };
        let mut result = DownloadRunResult::success();
        if let Err(e) = run(self.session(), &root, options, manifest, &mut result) {
            if options.cancel.load(Ordering::Acquire) {
                result.stopped = true;
            } else {
                result.ok = false;
                result.code.get_or_insert_with(|| "download_failed".into());
                result.error = Some(e);
            }
        }
        task.finish(&mut result);
        result
    }
}

fn bind(session: &BackendSession, root: &Path, user: &str, commit: bool) -> Result<(), String> {
    match bind_download_account(session, root, user, commit).map_err(|e| e.to_string())? {
        DownloadBindOutcome::Bound(_) => Ok(()),
        DownloadBindOutcome::RootChanged => Err("Gallery selection changed.".into()),
        DownloadBindOutcome::UnsupportedMode => Err("An indexed gallery is required.".into()),
        DownloadBindOutcome::AccountMismatch => {
            Err("Account does not match the selected gallery.".into())
        }
    }
}

fn run(
    session: &BackendSession,
    root: &Path,
    options: &SyncOptions,
    manifest: impl FnOnce(&[PromptTarget]) -> Result<PromptLibrary, String>,
    result: &mut DownloadRunResult,
) -> Result<(), String> {
    let cancel = &options.cancel;
    let user = &options.user_id;
    let check = || {
        if cancel.load(Ordering::Acquire) {
            Err("Cancelled.")
        } else {
            Ok(())
        }
    };
    check()?;
    bind(session, root, user, false)?;
    let repairs = prompts::Repairs::scan(root, user, cancel);
    let incoming = manifest(&repairs.targets())?;
    let library = incoming.library.validate()?;
    check()?;
    let selected = options.retry.as_ref().map(|r| {
        r.asset_ids
            .iter()
            .map(String::as_str)
            .collect::<HashSet<_>>()
    });
    if let Some(wanted) = &selected {
        if wanted.is_empty()
            || library
                .assets
                .iter()
                .filter(|a| wanted.contains(a.id.as_str()))
                .count()
                != wanted.len()
        {
            result.code = Some("retry_manifest_mismatch".into());
            return Err("Retry items are missing from the manifest.".into());
        }
    }
    if library.assets.is_empty()
        && incoming.prompt_updates.is_empty()
        && layout::indexed_item_count(root) > 0
    {
        result.code = Some("empty_manifest_guard".into());
        return Err("Refusing to replace a populated gallery with an empty manifest.".into());
    }
    bind(session, root, user, true)?;
    let _lease = gallery_lock::GalleryWriteLease::try_acquire(
        root,
        &format!("rust-download-{}", options.run_id),
    )
    .map_err(|e| e.to_string())?;
    if root
        .join("_state/.giv-go-download.json")
        .try_exists()
        .unwrap_or(true)
    {
        return Err("An unfinished legacy transaction must be recovered first.".into());
    }
    if !layout::read_json(root, &root.join(".viewer-meta.json"), 64 << 20)
        .is_some_and(|m| m["grokUserId"] == user.as_str())
    {
        return Err("Account binding changed.".into());
    }
    let trashed = layout::load_trashed_ids(root);
    let publish = |lib: &Library, existing: &HashMap<String, PathBuf>| {
        layout::write_state(root, lib)?;
        layout::write_layout(
            root,
            lib,
            existing,
            &trashed,
            Some(&options.status),
            Some(cancel),
        )
    };
    if let journal::RecoveryState::Publishing(previous) = journal::DownloadJournal::recover(root)? {
        publish(&previous, &layout::scan_existing(root, &previous))?;
        journal::DownloadJournal::finish_recovered_publish(root)?;
    }
    check()?;
    if library.assets.is_empty() && !incoming.prompt_updates.is_empty() {
        repairs.apply(root, user, incoming.prompt_updates)?;
        result.published = true;
        return Ok(());
    }
    let mut existing = layout::scan_existing(root, &library);
    let mut excluded = trashed.clone();
    if let Some(ids) = &selected {
        excluded.extend(
            library
                .assets
                .iter()
                .filter(|a| !ids.contains(a.id.as_str()))
                .map(|a| a.id.to_ascii_lowercase()),
        );
    }
    let (total, mut budget) = build_task_budget(&library, &existing, &excluded)?;
    result.counts.total = total;
    result.counts.skipped =
        (selected.as_ref().map_or(library.assets.len(), HashSet::len) as u64).saturating_sub(total);
    let missing: Vec<_> = library
        .assets
        .iter()
        .filter(|asset| {
            let id = asset.id.to_ascii_lowercase();
            !existing.contains_key(&id) && !excluded.contains(&id)
        })
        .collect();
    if total > 0 {
        ensure_available_space(root, budget.required_space(0)?)?;
    }
    let mut journal = journal::DownloadJournal::begin(root, &library)?;
    let inbox = root.join("_inbox/0000_inbox");
    layout::ensure_safe_dir(root, &inbox)?;
    if !missing.is_empty() {
        drain_http(
            options,
            &missing,
            root,
            &inbox,
            &mut journal,
            &mut existing,
            &mut budget,
            result,
        )?;
    }
    check()?;
    let complete = journal.mark_publishing()?;
    publish(&complete, &existing)?;
    result.published = true;
    if repairs.apply(root, user, incoming.prompt_updates).is_err() {
        result
            .persistence
            .warnings
            .push("prompt_update_failed".into());
    }
    journal.finish()?;
    if result.counts.failed != 0 {
        result.ok = false;
        result.code = Some(
            if result.counts.succeeded > 0 {
                "partial"
            } else {
                "download_failed"
            }
            .into(),
        );
        result.error = Some("Some media could not be downloaded.".into());
    }
    Ok(())
}

fn record_failure(
    report: &mut DownloadRunResult,
    asset: &Asset,
    error: &HttpFetchError,
    attempt: u64,
) {
    report.counts.failed += 1;
    if report.failures.len() >= 200 {
        return;
    }
    let http_status = match error {
        HttpFetchError::Status(s) | HttpFetchError::Auth(s) => Some(u64::from(*s)),
        _ => None,
    };
    let retryable = matches!(
        error,
        HttpFetchError::Network
            | HttpFetchError::Status(408 | 429 | 500..=599)
            | HttpFetchError::Io
    );
    let code = match error {
        HttpFetchError::Input => "invalid_asset",
        HttpFetchError::Auth(_) => "authentication_required",
        HttpFetchError::Status(429) => "rate_limited",
        HttpFetchError::Status(_) => "http_status",
        HttpFetchError::Network => "network",
        HttpFetchError::Size => "size_mismatch",
        HttpFetchError::Mime => "invalid_media",
        HttpFetchError::Redirect => "invalid_redirect",
        HttpFetchError::Cancelled => "cancelled",
        HttpFetchError::Io => "storage_failed",
    };
    report.failures.push(DownloadFailure {
        asset_id: asset.id.clone(),
        stage: "http".into(),
        code: code.into(),
        message: error.status_line(),
        attempt,
        retryable,
        elapsed_ms: 0,
        http_status,
    });
}

/// Own a unique staging directory, not an arbitrary shared temporary path.
/// Dropping a queued result, a failed worker send or an early return cleans it.
struct HttpStage {
    directory: PathBuf,
    path: PathBuf,
    size: u64,
}

impl HttpStage {
    fn create() -> Result<Self, http_fetch::HttpFetchError> {
        let mut bytes = [0_u8; 16];
        getrandom::fill(&mut bytes).map_err(|_| http_fetch::HttpFetchError::Io)?;
        let token = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let directory = std::env::temp_dir().join(format!("giv-http-{token}"));
        fs::create_dir(&directory).map_err(|_| http_fetch::HttpFetchError::Io)?;
        Ok(Self {
            path: directory.join("media.part"),
            directory,
            size: 0,
        })
    }
}

impl Drop for HttpStage {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        // Never recursively delete a directory that may now contain other files.
        let _ = fs::remove_dir(&self.directory);
    }
}

type HttpResult = (Asset, Result<HttpStage, http_fetch::HttpFetchError>);

struct HttpWorkers {
    stop: Arc<AtomicBool>,
    jobs: Option<mpsc::SyncSender<Asset>>,
    results: Option<mpsc::Receiver<HttpResult>>,
    threads: Vec<thread::JoinHandle<()>>,
}

impl HttpWorkers {
    fn start(backend: Arc<dyn MediaSource>, cancel: Arc<AtomicBool>) -> Result<Self, String> {
        let (job_tx, job_rx) = mpsc::sync_channel::<Asset>(http_fetch::HTTP_WORKERS);
        let (done_tx, done_rx) = mpsc::sync_channel::<HttpResult>(http_fetch::HTTP_WORKERS);
        let job_rx = Arc::new(Mutex::new(job_rx));
        let mut pool = Self {
            stop: Arc::new(AtomicBool::new(false)),
            jobs: Some(job_tx),
            results: Some(done_rx),
            threads: Vec::new(),
        };
        for index in 0..http_fetch::HTTP_WORKERS {
            let job_rx = Arc::clone(&job_rx);
            let done_tx = done_tx.clone();
            let backend = backend.clone();
            let cancel = Arc::clone(&cancel);
            let stop = Arc::clone(&pool.stop);
            let worker = thread::Builder::new()
                .name(format!("giv-http-{index}"))
                .spawn(move || {
                    let cancelled =
                        || cancel.load(Ordering::Acquire) || stop.load(Ordering::Acquire);
                    loop {
                        let asset = match lock(&job_rx).recv() {
                            Ok(asset) => asset,
                            Err(_) => return,
                        };
                        if cancelled() {
                            return;
                        }
                        let result = HttpStage::create().and_then(|mut staged| {
                            staged.size = backend.fetch(&asset, &staged.path, &cancelled)?;
                            Ok(staged)
                        });
                        if done_tx.send((asset, result)).is_err() {
                            return;
                        }
                    }
                })
                .map_err(|_| "无法启动下载线程。".to_string())?;
            pool.threads.push(worker);
        }
        Ok(pool)
    }
}

impl Drop for HttpWorkers {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Disconnect before joining: no sender may block behind an abandoned result.
        self.jobs.take();
        self.results.take();
        for worker in self.threads.drain(..) {
            let _ = worker.join();
        }
    }
}

fn commit_http_file(
    journal: &mut journal::DownloadJournal,
    root: &Path,
    inbox: &Path,
    asset: &Asset,
    source: &Path,
    size: u64,
) -> Result<PathBuf, String> {
    let final_path = inbox.join(format!("{}{}", asset.id, layout::extension(asset)));
    let (part_path, _, token) = unique_attempt_paths(&final_path)?;
    journal.arm(&asset.id, layout::extension(asset), &token, size)?;
    let copied = (|| -> std::io::Result<()> {
        let mut input = fs::File::open(source)?;
        let mut output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part_path)?;
        std::io::copy(&mut input, &mut output)?;
        output.sync_all()
    })();
    if copied.is_err() {
        journal.abort_active()?;
        return Err("无法写入下载临时文件。".into());
    }
    let completion = CaptureCompletion::Finished {
        success: true,
        reported_path: Some(part_path.clone()),
        expected_size: size,
        part_path,
        final_path: final_path.clone(),
        forced_failure: None,
    };
    match layout::prepare_capture_commit(root, completion) {
        Ok(prepared) => {
            journal.mark_ready()?;
            if layout::finalize_capture(root, prepared).is_err() {
                return Err("下载文件落位结果不确定，已保留恢复记录并停止。".into());
            }
            journal.clear_active()?;
            Ok(final_path)
        }
        Err(_) => {
            journal.abort_active()?;
            Err("下载文件校验失败。".into())
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn drain_http(
    options: &SyncOptions,
    missing: &[&Asset],
    root: &Path,
    inbox: &Path,
    journal: &mut journal::DownloadJournal,
    existing: &mut HashMap<String, PathBuf>,
    budget: &mut TaskBudget,
    report: &mut DownloadRunResult,
) -> Result<(), String> {
    let pool = HttpWorkers::start(options.source.clone(), options.cancel.clone())?;
    let status = &options.status;
    let job_tx = pool.jobs.as_ref().expect("live HTTP job queue");
    let done_rx = pool.results.as_ref().expect("live HTTP result queue");
    let mut next = 0_usize;
    let mut inflight = 0_usize;
    let mut stop_queue = false;
    loop {
        if options.cancel.load(Ordering::Acquire) {
            return Err("下载已停止。".into());
        }
        while !stop_queue && inflight < http_fetch::HTTP_WORKERS && next < missing.len() {
            let asset = missing[next];
            next += 1;
            if existing.contains_key(&asset.id.to_ascii_lowercase()) {
                continue;
            }
            job_tx
                .send(asset.clone())
                .map_err(|_| "下载线程已停止。".to_string())?;
            inflight += 1;
        }
        if inflight == 0 && (stop_queue || next >= missing.len()) {
            break;
        }
        let (asset, result) = match done_rx.recv_timeout(Duration::from_millis(200)) {
            Ok(item) => item,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if pool.threads.iter().any(|worker| worker.is_finished()) {
                    return Err("下载线程意外退出；已停止并回收本次暂存文件。".into());
                }
                continue;
            }
            Err(_) => return Err("下载线程已停止。".into()),
        };
        inflight = inflight.saturating_sub(1);
        if options.cancel.load(Ordering::Acquire) {
            return Err("下载已停止。".into());
        }
        match result {
            Ok(staged) => {
                report.counts.attempted += 1;
                if !(1..=MAX_MEDIA_BYTES).contains(&staged.size)
                    || asset
                        .sz
                        .filter(|v| *v > 0)
                        .is_some_and(|v| v != staged.size)
                {
                    record_failure(report, &asset, &HttpFetchError::Size, 1);
                    continue;
                }
                let declared = asset.sz.filter(|value| *value > 0);
                if declared.is_none() {
                    let mut observed = None;
                    budget.observe_unknown(&mut observed, staged.size)?;
                }
                let required =
                    budget.required_space(if declared.is_none() { staged.size } else { 0 })?;
                ensure_available_space(root, required)?;
                let committed =
                    commit_http_file(journal, root, inbox, &asset, &staged.path, staged.size)?;
                budget.finish_asset(declared, Some(staged.size))?;
                report.counts.succeeded += 1;
                existing.insert(asset.id.to_ascii_lowercase(), committed);
            }
            Err(http_fetch::HttpFetchError::Cancelled) => return Err("下载已停止。".into()),
            Err(error) => {
                report.counts.attempted += 1;
                record_failure(report, &asset, &error, 1);
                if !stop_queue && error.stops_queue() {
                    stop_queue = true;
                    for queued in &missing[next..] {
                        record_failure(report, queued, &error, 0);
                    }
                }
            }
        }
        let counts = report.counts;
        status(format!(
            "download {}/{} success {} failed {}",
            counts.attempted, counts.total, counts.succeeded, counts.failed
        ));
    }
    Ok(())
}

fn unique_attempt_paths(final_path: &Path) -> Result<(PathBuf, String, String), String> {
    for _ in 0..8 {
        let mut bytes = [0_u8; 16];
        getrandom::fill(&mut bytes).map_err(|_| "无法生成安全的下载临时名。".to_string())?;
        let token = bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let mut value = OsString::from(final_path.as_os_str());
        value.push(format!(".giv-{token}.part"));
        let part = PathBuf::from(value);
        if part.symlink_metadata().is_err() {
            return Ok((part, format!("giv-{token}.download"), token));
        }
    }
    Err("无法生成唯一的下载临时路径。".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asset(id: &str, size: Option<u64>) -> Asset {
        Asset {
            id: id.into(),
            mime: "image/jpeg".into(),
            sz: size,
            t: String::new(),
            key: format!("assets/{id}/file.jpg"),
            src: String::new(),
            conv: String::new(),
            root_conv: String::new(),
            kind: String::new(),
            prompt: String::new(),
            parent: None,
            quality: String::new(),
            variant_of: None,
            remote_url: String::new(),
        }
    }

    #[test]
    fn idle_http_workers_are_joined_and_dropped_queue_results_are_cleaned() {
        let pool = HttpWorkers::start(
            Arc::new(http_fetch::preferred_detached()),
            Arc::new(AtomicBool::new(true)),
        )
        .unwrap();
        drop(pool); // No queued asset: this must not block waiting for input.
        let stage = HttpStage::create().unwrap();
        fs::write(&stage.path, b"fixture").unwrap();
        let path = stage.path.clone();
        let dir = stage.directory.clone();
        let (tx, rx) = mpsc::sync_channel::<HttpStage>(1);
        tx.send(stage).ok().unwrap();
        drop(rx);
        assert!(!path.exists());
        assert!(!dir.exists());
    }

    #[test]
    fn abandoned_http_stage_is_removed_but_unowned_files_survive() {
        let staged = HttpStage::create().unwrap();
        fs::write(&staged.path, b"fixture").unwrap();
        let dir = staged.directory.clone();
        let path = staged.path.clone();
        let other = dir.join("unowned");
        fs::write(&other, b"keep").unwrap();
        drop(staged);
        assert!(!path.exists());
        assert_eq!(fs::read(&other).unwrap(), b"keep");
        fs::remove_file(other).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn part_path_is_unique_and_stays_next_to_final_file() {
        let final_path = PathBuf::from(r"C:\gallery\_inbox\asset.jpg");
        let (first, first_name, first_token) = unique_attempt_paths(&final_path).unwrap();
        let (second, second_name, second_token) = unique_attempt_paths(&final_path).unwrap();
        assert_eq!(first.parent(), final_path.parent());
        assert_eq!(second.parent(), final_path.parent());
        assert_ne!(first, second);
        assert_ne!(first_name, second_name);
        assert_ne!(first_token, second_token);
        assert!(first.to_string_lossy().ends_with(".part"));
        assert!(first_name.starts_with("giv-") && first_name.ends_with(".download"));
        assert_eq!(first_token.len(), 32);
    }

    #[test]
    fn task_budget_excludes_existing_and_trashed_before_enforcing_limits() {
        let library = Library {
            assets: vec![
                asset("asset-missing", Some(MAX_MEDIA_BYTES)),
                asset("asset-unknown", None),
                asset("asset-existing", Some(MAX_MEDIA_BYTES + 1)),
                asset("asset-trashed", Some(MAX_MEDIA_BYTES + 1)),
            ],
            conversations: vec![],
        };
        let mut existing = HashMap::new();
        existing.insert("asset-existing".into(), PathBuf::from("existing.jpg"));
        let mut trashed = std::collections::HashSet::new();
        trashed.insert("asset-trashed".into());

        let (count, budget) = build_task_budget(&library, &existing, &trashed).unwrap();
        assert_eq!(count, 2);
        assert_eq!(budget.actual_bytes, MAX_MEDIA_BYTES);
        assert_eq!(budget.remaining_known_bytes, MAX_MEDIA_BYTES);

        assert!(build_task_budget(&library, &HashMap::new(), &trashed).is_err());
    }

    #[test]
    fn task_budget_rejects_known_total_above_256_gib() {
        let count = MAX_DOWNLOAD_TASK_BYTES / MAX_MEDIA_BYTES + 1;
        let library = Library {
            assets: (0..count)
                .map(|index| asset(&format!("asset-{index:06}"), Some(MAX_MEDIA_BYTES)))
                .collect(),
            conversations: vec![],
        };
        assert!(
            build_task_budget(&library, &HashMap::new(), &std::collections::HashSet::new())
                .is_err()
        );
    }

    #[test]
    fn unknown_sizes_count_once_and_cannot_change_between_retries() {
        let mut budget = TaskBudget {
            actual_bytes: 100,
            remaining_known_bytes: 100,
            pending_layout_copy_bytes: 5,
        };
        let mut observed = None;
        budget.observe_unknown(&mut observed, 50).unwrap();
        budget.observe_unknown(&mut observed, 50).unwrap();
        assert_eq!(budget.actual_bytes, 150);
        assert!(budget.observe_unknown(&mut observed, 51).is_err());

        assert_eq!(
            budget.required_space(50).unwrap(),
            MIN_FREE_BYTES + 5 + 2 * 150
        );
        budget.finish_asset(Some(100), Some(100)).unwrap();
        assert_eq!(budget.remaining_known_bytes, 0);
        assert_eq!(budget.pending_layout_copy_bytes, 105);
        budget.finish_asset(None, Some(50)).unwrap();
        assert_eq!(budget.pending_layout_copy_bytes, 155);

        let mut capped = TaskBudget {
            actual_bytes: MAX_DOWNLOAD_TASK_BYTES,
            remaining_known_bytes: 0,
            pending_layout_copy_bytes: 0,
        };
        assert!(capped.observe_unknown(&mut None, 1).is_err());
    }

    #[test]
    fn available_space_threshold_is_inclusive() {
        let required = MIN_FREE_BYTES + 123;
        assert!(space_is_sufficient(required, required));
        assert!(!space_is_sufficient(required - 1, required));
    }
}
