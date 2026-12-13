//! The HTTP listener and download engine share a single selected gallery.
use crate::download::{gallery_lock::GalleryWriteLease, layout};
use serde_json::{json, Value as V};
use std::{
    collections::{HashMap, HashSet},
    env,
    error::Error,
    ffi::OsStr,
    fmt, fs,
    io::Write,
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
    thread,
    time::Duration,
};
use url::Url;

mod dedup;
mod history;
mod http;
mod library;
mod media;
mod store;
#[cfg(test)]
mod tests;
mod trash;
use history::History;
use library::{Cache, Gallery};
use store::*;

#[derive(Debug, Clone, Copy)]
pub struct LaunchError(&'static str);
impl fmt::Display for LaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}
impl Error for LaunchError {}

#[derive(Debug)]
struct ApiError(u16, &'static str, &'static str, V);
type Res<T> = Result<T, ApiError>;
fn err(status: u16, code: &'static str, message: &'static str) -> ApiError {
    ApiError(status, code, message, V::Null)
}
fn invalid() -> ApiError {
    err(400, "invalid_request", "请求参数无效。")
}
fn changed() -> ApiError {
    err(409, "library_changed", "图库已切换，请刷新后重试。")
}
fn busy() -> ApiError {
    err(423, "library_busy", "图库正在写入，请稍后重试。")
}
fn corrupt() -> ApiError {
    err(409, "store_corrupt", "记录无效，已保留原文件。")
}
fn io_error() -> ApiError {
    err(503, "io_error", "无法读取或写入文件。")
}
impl From<std::io::Error> for ApiError {
    fn from(_: std::io::Error) -> Self {
        io_error()
    }
}
fn s(v: &V) -> &str {
    v.as_str().unwrap_or_default()
}
fn arr(v: &V) -> &[V] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}
fn flag(v: &V) -> bool {
    v.as_bool().unwrap_or_default()
}
fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}
fn token() -> Res<String> {
    random_bytes::<16>()
        .map(|v| encode_hex(&v))
        .map_err(|_| io_error())
}
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

struct State {
    config: PathBuf,
    desktop: PathBuf,
    settings: Mutex<()>,
    selection: RwLock<Option<Gallery>>,
    cache: Cache,
    history: Option<Mutex<History>>,
    active: Mutex<Option<u64>>,
    media: media::Tools,
    plan: Mutex<Option<dedup::Plan>>,
}
impl State {
    fn new(config: PathBuf, desktop: PathBuf) -> Self {
        let history = History::open(config.parent().unwrap()).ok().map(Mutex::new);
        Self {
            config,
            desktop,
            history,
            settings: Mutex::new(()),
            selection: RwLock::new(None),
            cache: Cache::default(),
            active: Mutex::new(None),
            media: Default::default(),
            plan: Mutex::new(None),
        }
    }
    fn selected(&self) -> std::sync::RwLockReadGuard<'_, Option<Gallery>> {
        self.selection.read().unwrap_or_else(|p| p.into_inner())
    }
    fn route(&self, method: &str, path: &str, p: &V) -> Res<V> {
        let get = method == "GET" || method == "HEAD";
        let section = s(&p["section"]);
        let folder = s(&p["folder"]);
        match (method, path) {
            ("POST", "/api/root" | "/api/library/create") => {
                return self.select(p, path.ends_with("create"), true)
            }
            ("POST", "/api/history/remove" | "/api/history/clear") => {
                return self.edit_recent(p, path.ends_with("clear"))
            }
            ("PUT", "/api/preferences" | "/api/volume" | "/api/accel") => {
                return self.settings(path, Some(p))
            }
            _ => {}
        }
        let selected = self.selected();
        let root = selected
            .as_ref()
            .map(|g| g.path.as_path())
            .unwrap_or(Path::new(""));
        if let Some(expect) = p["expectedRoot"].as_str() {
            if Path::new(expect) != root {
                return Err(changed());
            }
        }
        if get {
            match path {
                "/api/preferences" | "/api/accel" => return self.settings(path, None),
                "/api/health" => {
                    return Ok(
                        json!({"app":"grok_imagine_viewer","backend":"rust","pid":std::process::id(),"ok":true}),
                    )
                }
                "/api/download/status" => {
                    let run = *lock(&self.active);
                    return Ok(
                        json!({"ok":true,"active":run.is_some(),"runId":run,"phase":if run.is_some(){"running"}else{"idle"},"counts":{},"statusLine":""}),
                    );
                }
                "/api/download/history" => {
                    return lock(self.history.as_ref().ok_or_else(history::unavailable)?)
                        .list(root, p)
                }
                "/api/config" => return self.config(root),
                "/api/environment" => return Ok(self.media.environment(&self.load_cfg()?)),
                "/api/browse" => return self.browse(s(&p["path"])),
                "/api/root" => return Ok(json!({"ok":true,"root":root})),
                "/api/library" if selected.is_none() => {
                    return Ok(
                        json!({"ok":false,"root":"","mode":"none","combos":[],"other":[],"tags":["ACG"],"error":"请选择图库目录。"}),
                    )
                }
                "/api/views" if selected.is_none() => {
                    return Ok(json!({"ok":true,"views":views(&V::Null)}))
                }
                _ => {}
            }
        }
        let g = selected.as_ref().ok_or_else(changed)?;
        if get {
            return match path {
                "/api/library" => self.library(g, s(&p["refresh"]) == "1"),
                "/api/meta" => {
                    let (meta, known) = read_meta(g);
                    Ok(
                        json!({"ok":true,"root":root,"generation":g.generation,"meta":meta,"metaKnown":known,"metaError":if known{""}else{"metadata_unavailable"}}),
                    )
                }
                "/api/views" => Ok(
                    json!({"ok":true,"root":root,"views":views(&document(root,".viewer-config.json")?),"configError":""}),
                ),
                "/api/combo" | "/api/flat" => self.read_groups(g, path, p),
                "/api/trash" => trash::list(g),
                "/api/trash/legacy/preview" => trash::preview(g, s(&p["id"])),
                _ => Err(err(404, "not_found", "未找到资源。")),
            };
        }
        match (method, path) {
            ("POST", "/api/cards") => return self.read_groups(g, path, p),
            ("POST", "/api/cover/prepare" | "/api/duration" | "/api/save-copy") => {
                return self.media_action(g, path, p, section, folder)
            }
            _ => {}
        }
        if s(&p["expectedRoot"]).is_empty() {
            return Err(changed());
        }
        let _lease = lease(root)?;
        match (method, path) {
            ("PUT", "/api/meta") => patch_meta(g, p),
            ("PUT", "/api/views") => {
                let mut cfg = document(root, ".viewer-config.json")?;
                cfg["views"] = views(&p["views"]);
                save(root, ".viewer-config.json", &cfg)?;
                Ok(json!({"ok":true,"root":root,"views":cfg["views"]}))
            }
            (
                "POST",
                "/api/trash" | "/api/trash/restore" | "/api/trash/purge" | "/api/library/dedup",
            ) => {
                let result = self.mutate(g, path, p);
                self.cache.clear();
                result
            }
            _ => Err(err(405, "method_not_allowed", "操作不受支持。")),
        }
    }
}

#[derive(Clone)]
pub(crate) struct BackendSession {
    url: Url,
    session_token: String,
    state: Arc<State>,
    // Pin the port even if the accept loop terminates unexpectedly.
    listener: Arc<TcpListener>,
}
impl BackendSession {
    pub(crate) fn url(&self) -> &Url {
        &self.url
    }
    pub(crate) fn verify_identity(&self) -> bool {
        self.listener.local_addr().is_ok_and(|addr| {
            addr.ip() == Ipv4Addr::LOCALHOST && self.url.port() == Some(addr.port())
        })
    }
    fn cookie(&self) -> String {
        format!(
            "GIV_SESSION_{}={}",
            self.url.port().unwrap(),
            self.session_token
        )
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DownloadBindOutcome {
    Bound(PathBuf),
    AccountMismatch,
    UnsupportedMode,
    RootChanged,
}
pub(crate) fn bind_download_account(
    session: &BackendSession,
    root: &Path,
    user: &str,
    commit: bool,
) -> Result<DownloadBindOutcome, LaunchError> {
    let selected = session.state.selected();
    let Some(g) = selected
        .as_ref()
        .filter(|g| g.path.canonicalize().ok().as_deref() == Some(root))
    else {
        return Ok(DownloadBindOutcome::RootChanged);
    };
    if g.mode != "index" {
        return Ok(DownloadBindOutcome::UnsupportedMode);
    }
    bind(g, user, commit)
        .map(|out| match out {
            DownloadBindOutcome::Bound(_) => DownloadBindOutcome::Bound(root.to_owned()),
            other => other,
        })
        .map_err(|e| LaunchError(e.2))
}

pub struct ServerLease {
    session: BackendSession,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    worker: Option<thread::JoinHandle<()>>,
}
impl ServerLease {
    /// Start a loopback-only API. The data directory must be outside the gallery.
    /// Keep the returned lease alive while clients use the service.
    pub fn start(data_dir: &Path, root: Option<&Path>) -> Result<Self, LaunchError> {
        let bad = LaunchError("invalid data directory");
        if !data_dir.is_absolute() {
            return Err(bad);
        }
        fs::create_dir_all(data_dir).map_err(|_| bad)?;
        let dir = directory(data_dir).map_err(|_| bad)?;
        let config = child(&dir, ".viewer-config.json").map_err(|_| bad)?;
        ensure_config_file(&config)?;
        let exports = child(&dir, "exports").map_err(|_| bad)?;
        fs::create_dir_all(&exports).map_err(|_| bad)?;
        let state = State::new(config, exports);
        if state.history.is_none() {
            return Err(LaunchError("cannot open download history"));
        }
        if let Some(root) = root {
            state
                .select(&json!({"root":root}), false, false)
                .map_err(|e| LaunchError(e.2))?;
        }
        Self::serve(state)
    }

    /// Loopback URL, including the automatically allocated port.
    pub fn url(&self) -> &Url {
        self.session.url()
    }

    /// HTTP Cookie header value for trusted local clients. Do not log this secret.
    /// Send the exact server origin in the Origin header on writes.
    pub fn cookie(&self) -> String {
        self.session.cookie()
    }

    /// Check that the lease still owns the loopback socket.
    pub fn is_bound(&self) -> bool {
        self.session.verify_identity()
    }

    fn serve(state: State) -> Result<Self, LaunchError> {
        let failure = LaunchError("cannot start local Rust service");
        let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|_| failure)?;
        socket.set_nonblocking(true).map_err(|_| failure)?;
        let url = Url::parse(&format!(
            "http://{}/",
            socket.local_addr().map_err(|_| failure)?
        ))
        .map_err(|_| failure)?;
        let session = BackendSession {
            url,
            state: Arc::new(state),
            session_token: encode_hex(&random_bytes::<32>()?),
            listener: Arc::new(socket.try_clone().map_err(|_| failure)?),
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(16)
            .enable_all()
            .build()
            .map_err(|_| failure)?;
        let (stop, rx) = tokio::sync::oneshot::channel();
        let app = session.clone();
        let worker = thread::Builder::new()
            .name("giv-gallery".into())
            .spawn(move || {
                runtime.block_on(http::serve(socket, app, rx));
                runtime.shutdown_timeout(Duration::from_secs(10));
            })
            .map_err(|_| failure)?;
        Ok(Self {
            session,
            stop: Some(stop),
            worker: Some(worker),
        })
    }
    pub(crate) fn session(&self) -> &BackendSession {
        &self.session
    }
}
impl Drop for ServerLease {
    fn drop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if let Some(t) = self.worker.take() {
            let _ = t.join();
        }
    }
}
fn ensure_config_file(path: &Path) -> Result<(), LaunchError> {
    if path.is_file() {
        return Ok(());
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|_| LaunchError("application configuration could not be initialized"))?;
    file.write_all(b"{}\n")
        .and_then(|_| file.sync_all())
        .map_err(|_| LaunchError("application configuration could not be initialized"))
}

fn random_bytes<const N: usize>() -> Result<[u8; N], LaunchError> {
    let mut bytes = [0_u8; N];
    getrandom::fill(&mut bytes)
        .map_err(|_| LaunchError("local gallery authentication could not start"))?;
    Ok(bytes)
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut value = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        value.push(HEX[(byte >> 4) as usize] as char);
        value.push(HEX[(byte & 0x0f) as usize] as char);
    }
    value
}
