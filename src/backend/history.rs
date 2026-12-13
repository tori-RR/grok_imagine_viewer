//! Schema v3 is shared with the previous Go viewer. A single process owns
//! reconciliation, and a cursor indexes a snapshot for this owner only.
use super::*;
use crate::download::{is_stable_id, DownloadRetry, DownloadRunResult};
use rusqlite::{params, Connection};
use std::time::Instant;

pub(super) fn unavailable() -> ApiError {
    err(
        503,
        "history_unavailable",
        "任务历史数据库不可用，原有记录已保留。",
    )
}
impl From<rusqlite::Error> for ApiError {
    fn from(_: rusqlite::Error) -> Self {
        unavailable()
    }
}
struct Page {
    root: PathBuf,
    at: Instant,
    snapshot: i64,
    ns: i64,
    id: String,
}
pub(super) struct History {
    db: Connection,
    _lease: fs::File,
    dir: PathBuf,
    pages: HashMap<String, Page>,
}
fn migrate(db: &mut Connection) -> Res<()> {
    let tx = db.transaction()?;
    let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    match version {
        0 => tx.execute_batch(
            "CREATE TABLE runs (
          id TEXT PRIMARY KEY, run_id INTEGER NOT NULL, root TEXT NOT NULL,
          started_at TEXT NOT NULL, finished_at TEXT NOT NULL DEFAULT '',
          phase TEXT NOT NULL, code TEXT NOT NULL DEFAULT '', published INTEGER NOT NULL DEFAULT 0,
          counts TEXT NOT NULL DEFAULT '{}', failures TEXT NOT NULL DEFAULT '[]',
          retry_of TEXT NOT NULL DEFAULT '');",
        )?,
        1 => tx.execute_batch("ALTER TABLE runs ADD COLUMN retry_of TEXT NOT NULL DEFAULT '';")?,
        2 | 3 => (),
        _ => return Err(unavailable()),
    }
    if version < 3 {
        tx.execute_batch("ALTER TABLE runs ADD COLUMN started_at_ns INTEGER NOT NULL DEFAULT 0;")?;
        {
            let mut stmt = tx.prepare("SELECT id, started_at FROM runs")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let stamp: String = row.get(1)?;
                let ns = chrono::DateTime::parse_from_rfc3339(&stamp)
                    .ok()
                    .and_then(|v| v.timestamp_nanos_opt())
                    .ok_or_else(unavailable)?;
                tx.execute(
                    "UPDATE runs SET started_at_ns=? WHERE id=?",
                    params![ns, row.get::<_, String>(0)?],
                )?;
            }
        }
        tx.execute_batch("DROP INDEX IF EXISTS runs_root_started; CREATE INDEX runs_root_started_ns ON runs(root,started_at_ns DESC); PRAGMA user_version=3;")?;
    }
    tx.prepare("SELECT id,run_id,root,started_at,finished_at,phase,code,published,counts,failures,retry_of,started_at_ns FROM runs LIMIT 0")?;
    tx.execute_batch("CREATE INDEX IF NOT EXISTS runs_root_history_page ON runs(root,started_at_ns DESC,id DESC)")?;
    tx.commit()?;
    Ok(())
}
impl History {
    pub(super) fn open(base: &Path) -> Res<Self> {
        let dir = child(base, "stack-evo-state")?;
        layout::ensure_safe_dir(base, &dir).map_err(|_| unavailable())?;
        for n in [
            ".owner.lock",
            "history.sqlite",
            "history.sqlite-shm",
            "history.sqlite-wal",
            "history.sqlite-journal",
        ] {
            let path = child(&dir, n)?;
            if path.try_exists()? {
                regular(&path)?;
            }
        }
        let owner = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join(".owner.lock"))?;
        fs2::FileExt::try_lock_exclusive(&owner)?;
        let mut db = Connection::open(dir.join("history.sqlite"))?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;")?;
        migrate(&mut db)?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")?;
        let h = Self {
            db,
            _lease: owner,
            dir,
            pages: HashMap::new(),
        };
        h.reconcile();
        h.db.execute("UPDATE runs SET phase='interrupted',finished_at=?,code='process_interrupted' WHERE phase='running'",[now()])?;
        Ok(h)
    }
    fn reconcile(&self) {
        let Ok(p) = child(&self.dir, "pending") else {
            return;
        };
        let Ok(entries) = fs::read_dir(p) else { return };
        for e in entries.flatten().take(64) {
            let file = e.file_name().to_string_lossy().into_owned();
            let Some(id) = file.strip_suffix(".json").filter(|s| is_stable_id(s)) else {
                continue;
            };
            let Ok(rec) = document(&self.dir, &format!("pending/{file}")) else {
                continue;
            };
            let r = &rec["result"];
            if rec["id"] != id
                || rec["version"] != 1
                || r["resultVersion"] != 1
                || !r["failures"].is_array()
                || !r["counts"].is_object()
                || !["stopped", "ok", "published"]
                    .iter()
                    .all(|k| r[*k].is_boolean())
                || !r["finishedAt"].is_string()
            {
                continue;
            }
            if self.finish(id, s(&rec["root"]), r).is_ok() {
                let _ = fs::remove_file(e.path());
            }
        }
    }
    pub(super) fn start(
        &self,
        root: &Path,
        run: u64,
        retry: Option<&DownloadRetry>,
    ) -> Res<String> {
        self.reconcile();
        let root = root.to_str().ok_or_else(invalid)?;
        let mut parent = "";
        if let Some(r) = retry {
            parent = &r.history_id;
            let (phase, raw): (String, String) = self
                .db
                .query_row(
                    "SELECT phase,failures FROM runs WHERE root=? AND id=?",
                    params![root, parent],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(|_| invalid())?;
            let failures: V = serde_json::from_str(&raw).map_err(|_| corrupt())?;
            let mut seen = HashSet::new();
            if !matches!(
                phase.as_str(),
                "partial" | "failed" | "cancelled" | "interrupted"
            ) || !(1..=200).contains(&r.asset_ids.len())
                || r.asset_ids.iter().any(|id| {
                    !is_stable_id(id)
                        || !seen.insert(id)
                        || !arr(&failures)
                            .iter()
                            .any(|v| flag(&v["retryable"]) && v["assetId"] == id.as_str())
                })
            {
                return Err(err(
                    409,
                    "retry_not_allowed",
                    "所选素材不属于该记录的可重试失败项目。",
                ));
            }
        }
        let id = token()?;
        let at = chrono::Utc::now();
        self.db.execute("INSERT INTO runs(id,run_id,root,started_at,started_at_ns,phase,retry_of) VALUES(?,?,?,?,?,'running',?)",params![id,run,root,at.to_rfc3339_opts(chrono::SecondsFormat::Nanos,true),at.timestamp_nanos_opt(),parent])?;
        Ok(id)
    }
    pub(super) fn finish(&self, id: &str, root: &str, r: &V) -> Res<()> {
        let phase = if flag(&r["stopped"]) {
            "cancelled"
        } else if flag(&r["ok"]) {
            "succeeded"
        } else if flag(&r["published"]) {
            "partial"
        } else {
            "failed"
        };
        let updated=self.db.execute("UPDATE runs SET phase=?,finished_at=?,code=?,published=?,counts=?,failures=? WHERE id=? AND root=? AND phase IN ('running','interrupted')",
            params![phase,s(&r["finishedAt"]),s(&r["code"]),flag(&r["published"]),r["counts"].to_string(),r["failures"].to_string(),id,root])?;
        if updated != 1 {
            return Err(unavailable());
        }
        Ok(())
    }
    fn complete(&self, id: &str, root: &Path, r: &DownloadRunResult) -> &'static str {
        let mut out = json!(r);
        out["finishedAt"] = json!(now());
        let path = format!("pending/{id}.json");
        let saved = save(
            &self.dir,
            &path,
            &json!({"id":id,"version":1,"root":root,"result":out}),
        )
        .is_ok();
        if self
            .finish(id, root.to_str().unwrap_or_default(), &out)
            .is_ok()
        {
            if saved {
                if let Ok(file) = child(&self.dir, &path) {
                    let _ = fs::remove_file(file);
                }
            }
            "persisted"
        } else if saved {
            "pending"
        } else {
            "unavailable"
        }
    }
    pub(super) fn list(&mut self, root: &Path, p: &V) -> Res<V> {
        self.reconcile();
        let limit = if let Some(v) = p.get("limit") {
            s(v).parse::<usize>()
                .ok()
                .filter(|n| (1..=200).contains(n))
                .ok_or_else(invalid)?
        } else {
            50
        };
        if p.get("offset").is_some() {
            return Err(invalid());
        }
        self.pages
            .retain(|_, v| v.at.elapsed() < Duration::from_secs(3600));
        let cursor = s(&p["cursor"]);
        let path = root.to_str().ok_or_else(invalid)?;
        let (snap, ns, id) = if cursor.is_empty() {
            (
                self.db.query_row(
                    "SELECT coalesce(max(rowid),0) FROM runs WHERE root=?",
                    [path],
                    |r| r.get(0),
                )?,
                i64::MAX,
                String::new(),
            )
        } else {
            let page = self
                .pages
                .get(cursor)
                .filter(|v| v.root == root)
                .ok_or_else(|| {
                    err(
                        400,
                        "invalid_history_cursor",
                        "历史分页已失效，请刷新历史。",
                    )
                })?;
            (page.snapshot, page.ns, page.id.clone())
        };
        let mut query=self.db.prepare("SELECT id,run_id,started_at,finished_at,phase,code,published,counts,failures,retry_of,started_at_ns FROM runs WHERE root=? AND rowid<=? AND (?='' OR (started_at_ns,id)<(?,?)) ORDER BY started_at_ns DESC,id DESC LIMIT ?")?;
        let mut rows = query.query(params![path, snap, id, ns, id, limit + 1])?;
        let mut out = vec![];
        let mut next = String::new();
        let mut last = Page {
            root: root.into(),
            at: Instant::now(),
            snapshot: snap,
            ns,
            id,
        };
        while let Some(row) = rows.next()? {
            if out.len() == limit {
                next = token()?;
                if self.pages.len() >= 1024 {
                    if let Some(key) = self
                        .pages
                        .iter()
                        .min_by_key(|(_, p)| p.at)
                        .map(|(k, _)| k.clone())
                    {
                        self.pages.remove(&key);
                    }
                }
                self.pages.insert(next.clone(), last);
                break;
            }
            let text = |n: usize| row.get::<_, String>(n);
            last.ns = row.get(10)?;
            last.id = text(0)?;
            let counts: V = serde_json::from_str(&text(7)?).map_err(|_| corrupt())?;
            let failures: V = serde_json::from_str(&text(8)?).map_err(|_| corrupt())?;
            out.push(json!({"id":last.id,"runId":row.get::<_,u64>(1)?,"startedAt":text(2)?,"finishedAt":text(3)?,"phase":text(4)?,"code":text(5)?,"published":row.get::<_,bool>(6)?,"counts":counts.as_object().cloned().unwrap_or_default(),"failures":arr(&failures),"retryOf":text(9)?}));
        }
        Ok(json!({"ok":true,"root":root,"schemaVersion":3,"nextCursor":next,"items":out}))
    }
}
pub(crate) struct Task {
    state: Arc<State>,
    root: PathBuf,
    id: Option<String>,
}
impl BackendSession {
    pub(crate) fn task(
        &self,
        root: &Path,
        run: u64,
        retry: Option<&DownloadRetry>,
    ) -> Result<Task, String> {
        let selection = self.state.selected();
        let g = selection
            .as_ref()
            .filter(|g| g.path.canonicalize().ok().as_deref() == Some(root))
            .ok_or("图库已切换。")?;
        let mut active = lock(&self.state.active);
        if active.is_some() {
            return Err("已有下载任务正在运行。".into());
        }
        let id = match &self.state.history {
            Some(db) => Some(lock(db).start(&g.path, run, retry).map_err(|e| e.2)?),
            None if retry.is_some() => return Err(unavailable().2.into()),
            None => None,
        };
        *active = Some(run);
        Ok(Task {
            state: self.state.clone(),
            root: g.path.clone(),
            id,
        })
    }
}
impl Task {
    pub(crate) fn finish(&self, result: &mut DownloadRunResult) {
        let state = if let (Some(id), Some(db)) = (&self.id, &self.state.history) {
            lock(db).complete(id, &self.root, result)
        } else {
            "unavailable"
        };
        result.persistence.history_state = state.into();
        if state != "persisted" {
            result
                .persistence
                .warnings
                .push("history_persistence_pending".into())
        }
    }
}
impl Drop for Task {
    fn drop(&mut self) {
        self.state.cache.clear();
        *lock(&self.state.active) = None;
    }
}
