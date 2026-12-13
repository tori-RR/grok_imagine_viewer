//! Synchronize a validated manifest with the selected gallery.
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Instant,
};
use url::Url;

pub(crate) mod gallery_lock;
mod http_fetch;
mod journal;
pub(crate) mod layout;
mod prompts;
mod sync;

pub use http_fetch::{HttpBackend, HttpFetchError, HttpProbe};
pub use sync::{MediaSource, SyncOptions};

pub type StatusCallback = Arc<dyn Fn(String) + Send + Sync + 'static>;
pub(super) const MAX_MEDIA_BYTES: u64 = 512 * 1024 * 1024;
const MAX_MANIFEST_ASSET_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_MANIFEST_BYTES: u64 = 2 * 1024 * 1024 * 1024 * 1024;
pub(super) const MAX_DOWNLOAD_TASK_BYTES: u64 = 256 * 1024 * 1024 * 1024;
pub(super) const MIN_FREE_BYTES: u64 = 512 * 1024 * 1024;
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadFailure {
    pub asset_id: String,
    pub stage: String,
    pub code: String,
    pub message: String,
    pub attempt: u64,
    pub retryable: bool,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u64>,
}

/// Transfer counts for one run, including partially published results.
#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadCounts {
    pub total: u64,
    pub attempted: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub skipped: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadPersistence {
    pub result_version: u32,
    pub history_state: String,
    pub warnings: Vec<String>,
}

impl Default for DownloadPersistence {
    fn default() -> Self {
        Self {
            result_version: 1,
            history_state: "not_applicable".into(),
            warnings: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadRunResult {
    #[serde(flatten)]
    pub persistence: Box<DownloadPersistence>,
    pub ok: bool,
    pub stopped: bool,
    /// True when this run committed media and rewrote `_state` / cards /
    /// `_index.json`, even if some media failed.
    pub published: bool,
    pub counts: DownloadCounts,
    pub failures: Vec<DownloadFailure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl DownloadRunResult {
    fn blank(ok: bool, stopped: bool) -> Self {
        Self {
            persistence: Box::default(),
            ok,
            stopped,
            published: false,
            counts: DownloadCounts::default(),
            failures: Vec::new(),
            code: None,
            error: None,
        }
    }

    pub fn success() -> Self {
        Self::blank(true, false)
    }

    fn failure(message: impl Into<String>) -> Self {
        Self {
            error: Some(message.into()),
            ..Self::blank(false, false)
        }
    }

    fn coded(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: Some(code.to_owned()),
            ..Self::failure(message)
        }
    }
}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Asset {
    pub id: String,
    #[serde(default)]
    pub mime: String,
    #[serde(default)]
    pub sz: Option<u64>,
    #[serde(default)]
    pub t: String,
    pub key: String,
    #[serde(default)]
    pub src: String,
    #[serde(default)]
    pub conv: String,
    #[serde(default, rename = "rootConv")]
    pub root_conv: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub quality: String,
    #[serde(default, rename = "variantOf", skip_serializing_if = "Option::is_none")]
    pub variant_of: Option<String>,
    // Optional explicit source link only. Never treat an asset id as a post id.
    // Omitting empty links preserves old canonical journal snapshots.
    #[serde(
        default,
        rename = "remoteUrl",
        skip_serializing_if = "String::is_empty"
    )]
    pub remote_url: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Conversation {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub t: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Library {
    pub assets: Vec<Asset>,
    pub conversations: Vec<Conversation>,
}

// Optional metadata repair belongs to the current run's canonical target allowlist.
// Keep it outside Library so legacy immutable journal serialization is unchanged.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PromptTarget {
    pub token: String,
    pub id: String,
    #[serde(default)]
    pub conv: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PromptUpdate {
    pub token: String,
    pub id: String,
    #[serde(default)]
    pub conv: String,
    pub prompt: String,
}

#[derive(Debug, Deserialize)]
pub struct PromptLibrary {
    #[serde(flatten)]
    pub library: Library,
    #[serde(default, rename = "promptUpdates")]
    pub prompt_updates: Vec<PromptUpdate>,
}

impl Library {
    pub fn validate(mut self) -> Result<Self, String> {
        if self.assets.len() > 200_000 || self.conversations.len() > 200_000 {
            return Err("Grok 返回的图库规模超出安全上限。".into());
        }
        let mut asset_ids = std::collections::HashSet::new();
        let mut declared_bytes = 0_u64;
        for asset in &mut self.assets {
            if !is_stable_id(&asset.id)
                || !is_asset_key(&asset.key)
                || (!asset.conv.is_empty() && !is_stable_id(&asset.conv))
                || (!asset.root_conv.is_empty() && !is_stable_id(&asset.root_conv))
                || asset.parent.as_deref().is_some_and(|id| !is_stable_id(id))
                || asset
                    .variant_of
                    .as_deref()
                    .is_some_and(|id| !is_stable_id(id))
            {
                return Err("Grok 返回了无效的媒体标识。".into());
            }
            if asset.variant_of.as_deref() == Some(asset.id.as_str()) {
                asset.variant_of = None;
            }
            truncate_on_char_boundary(&mut asset.quality, 40);
            if !asset_ids.insert(asset.id.to_ascii_lowercase()) {
                return Err("Grok 返回了重复的媒体标识。".into());
            }
            asset.remote_url = trusted_post_url(&asset.remote_url)
                .map(|url| url.to_string())
                .unwrap_or_default();
            if !is_supported_media_mime(&asset.mime) {
                return Err("Grok 返回了不支持的媒体类型。".into());
            }
            if let Some(size) = asset.sz.filter(|size| *size > 0) {
                if size > MAX_MANIFEST_ASSET_BYTES {
                    return Err("Grok 返回的媒体超过清单兼容上限。".into());
                }
                declared_bytes = declared_bytes
                    .checked_add(size)
                    .filter(|total| *total <= MAX_MANIFEST_BYTES)
                    .ok_or_else(|| "Grok 返回的媒体清单总量超出安全上限。".to_string())?;
            }
            truncate_on_char_boundary(&mut asset.prompt, 100_000);
        }
        let mut conversation_ids = std::collections::HashSet::new();
        for conversation in &mut self.conversations {
            if !is_stable_id(&conversation.id)
                || !conversation_ids.insert(conversation.id.to_ascii_lowercase())
            {
                return Err("Grok 返回了无效或重复的会话标识。".into());
            }
            truncate_on_char_boundary(&mut conversation.title, 10_000);
        }
        Ok(self)
    }
}

fn truncate_on_char_boundary(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureFailure {
    Conflict,
    Failed,
    Uncertain,
    PathMismatch,
    MissingFile,
    SizeMismatch { expected: u64, received: u64 },
    SignatureInvalid,
    Storage,
}

#[derive(Debug)]
enum CaptureCompletion {
    Finished {
        success: bool,
        reported_path: Option<PathBuf>,
        expected_size: u64,
        part_path: PathBuf,
        final_path: PathBuf,
        forced_failure: Option<CaptureFailure>,
    },
}
#[derive(Clone, Debug)]
pub struct DownloadRetry {
    pub history_id: String,
    pub asset_ids: Vec<String>,
}

pub(crate) fn is_stable_id(value: &str) -> bool {
    (6..=200).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        && !matches!(value, "." | "..")
}

fn is_stable_user_id(value: &str) -> bool {
    is_stable_id(value) && !value.contains('.')
}

fn is_supported_media_mime(value: &str) -> bool {
    matches!(
        value,
        "image/jpeg" | "image/png" | "image/webp" | "video/mp4" | "video/webm"
    )
}

fn is_asset_key(value: &str) -> bool {
    if value.is_empty()
        || value.len() > 1024
        || value.starts_with('/')
        || value.ends_with('/')
        || value.contains('\\')
        || value.contains('?')
        || value.contains('#')
    {
        return false;
    }
    value.split('/').all(|segment| {
        !segment.is_empty()
            && !matches!(segment, "." | "..")
            && segment.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~')
            })
    })
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn is_conversation_query(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.len() == 8 {
        return bytes.iter().all(|b| b.is_ascii_hexdigit());
    }
    bytes.len() == 36
        && raw.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

fn trusted_post_url(raw: &str) -> Option<Url> {
    if raw.len() > 2048 {
        return None;
    }
    let mut url = Url::parse(raw).ok()?;
    if url.scheme() != "https"
        || url.host_str() != Some("grok.com")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port_or_known_default() != Some(443)
    {
        return None;
    }
    let id = url
        .path()
        .strip_prefix("/imagine/post/")?
        .trim_end_matches('/');
    if id.len() != 36
        || !id.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
    {
        return None;
    }
    let conversation = url
        .query_pairs()
        .find(|(key, _)| key == "conversation")
        .map(|(_, value)| value.into_owned());
    url.set_query(None);
    url.set_fragment(None);
    if let Some(conversation) = conversation.filter(|value| is_conversation_query(value)) {
        url.set_query(Some(&format!(
            "conversation={}",
            conversation.to_ascii_lowercase()
        )));
    }
    Some(url)
}
