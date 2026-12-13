use super::*;
use library::{group, kind, stem, View};
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, OnceLock,
    },
    time::Instant,
};

#[derive(Default)]
pub(super) struct Tools {
    pending: Arc<Mutex<HashSet<PathBuf>>>,
    queue: OnceLock<mpsc::SyncSender<Work>>,
    generation: Arc<AtomicU64>,
    probe: Mutex<Option<(PathBuf, Vec<String>)>>,
}
fn tool(which: &str, cfg: &V) -> Option<PathBuf> {
    let exe = format!("{which}{}", env::consts::EXE_SUFFIX);
    let base = env::current_exe().ok()?.parent()?.to_owned();
    let mut dirs = vec![base.join("video-tools"), base];
    if let Some(path) = env::var_os("PATH") {
        dirs.extend(env::split_paths(&path))
    }
    if let Some(local) = env::var_os("LOCALAPPDATA") {
        dirs.push(PathBuf::from(local).join("Microsoft/WinGet/Links"))
    }
    let explicit = env::var_os(format!("VIEWER_{}", which.to_ascii_uppercase())).map(PathBuf::from);
    explicit
        .into_iter()
        .chain([PathBuf::from(s(&cfg[which]))])
        .chain(dirs.into_iter().map(|dir| dir.join(&exe)))
        .find(|file| file.is_absolute() && file.is_file())
}
fn run(bin: &Path, args: &[&str]) -> Res<String> {
    let mut cmd = Command::new(bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let mut child = cmd
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let begin = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                return Err(io_error());
            }
            let mut text = String::new();
            child
                .stdout
                .take()
                .unwrap()
                .take(16384)
                .read_to_string(&mut text)?;
            return Ok(text);
        }
        if begin.elapsed() > Duration::from_secs(20) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io_error());
        }
        thread::sleep(Duration::from_millis(25));
    }
}
fn cache_file(root: &Path, src: &Path) -> Res<PathBuf> {
    let m = regular(src)?;
    let rel = src
        .strip_prefix(root)
        .map_err(|_| invalid())?
        .to_string_lossy()
        .replace('\\', "/");
    let ns = m
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| invalid())?
        .as_nanos();
    let key = encode_hex(&Sha256::digest(format!(
        "cover-v1\n{rel}\n{}\n{ns}",
        m.len()
    )));
    child(root, &format!(".viewer-cache/go-covers/{key}.jpg"))
}
// Pre-Go covers are keyed by id only. Never reuse them without verifying
// both the source size and its unrounded nanosecond timestamp.
fn legacy(root: &Path, src: &Path) -> Option<(V, PathBuf)> {
    let id = name(src.file_stem()?.to_str()?).ok()?;
    let rel = format!(".viewer-cache/covers/{id}");
    let json = child(root, &format!("{rel}.json")).ok()?;
    if !json.is_file() {
        return None;
    }
    let doc = document(root, &format!("{rel}.json")).ok()?;
    let meta = regular(src).ok()?;
    let ns = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    if doc["size"].as_u64()? != meta.len() || doc["mtime_ns"].as_u64()? as u128 != ns {
        return None;
    }
    Some((doc, child(root, &format!("{rel}.jpg")).ok()?))
}
fn valid_jpeg(path: &Path) -> bool {
    regular(path).is_ok_and(|m| m.len() > 0)
}
pub(super) fn cached(root: &Path, src: &Path) -> Option<PathBuf> {
    let jpg = cache_file(root, src).ok()?;
    if valid_jpeg(&jpg) {
        return Some(jpg);
    }
    legacy(root, src).map(|(_, p)| p).filter(|p| valid_jpeg(p))
}
pub(super) fn duration(root: &Path, src: &Path) -> Option<f64> {
    let file = cache_file(root, src).ok()?.with_extension("json");
    let value = |doc: V| doc["duration"].as_f64().filter(|v| *v > 0. && *v <= 86400.);
    document(file.parent()?, file.file_name()?.to_str()?)
        .ok()
        .and_then(value)
        .or_else(|| value(legacy(root, src)?.0))
}
fn write_duration(root: &Path, src: &Path, value: f64) -> Res<()> {
    if value <= 0. || value > 86400. || !value.is_finite() {
        return Err(invalid());
    }
    let file = cache_file(root, src)?.with_extension("json");
    let mut doc = document(
        file.parent().unwrap(),
        file.file_name().unwrap().to_str().unwrap(),
    )?;
    doc["duration"] = json!(value);
    layout::atomic_json(root, &file, &doc).map_err(|_| io_error())
}
pub(super) const BACKENDS: &[&str] = &["cuda", "d3d11va", "dxva2", "qsv", "vaapi", "videotoolbox"];

struct Work {
    key: PathBuf,
    pending: Arc<Mutex<HashSet<PathBuf>>>,
    generation: Arc<AtomicU64>,
    epoch: u64,
    root: PathBuf,
    file: PathBuf,
    ff: Option<PathBuf>,
    probe: Option<PathBuf>,
    hw: String,
}
impl Drop for Work {
    fn drop(&mut self) {
        lock(&self.pending).remove(&self.key);
    }
}
impl Tools {
    pub fn on_switch(&self, epoch: u64) {
        self.generation.store(epoch, Ordering::Release);
    }
    fn workers(&self) -> &mpsc::SyncSender<Work> {
        self.queue.get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel::<Work>(128);
            let rx = Arc::new(Mutex::new(rx));
            for _ in 0..2 {
                let rx = rx.clone();
                thread::spawn(move || loop {
                    let result = lock(&rx).recv();
                    let Ok(job) = result else { break };
                    let _ = job.render();
                });
            }
            tx
        })
    }
    pub fn environment(&self, cfg: &V) -> V {
        let mut result = json!({});
        let mut ready = true;
        for n in ["ffmpeg", "ffprobe"] {
            let bin = tool(n, cfg);
            let version = bin
                .as_ref()
                .and_then(|b| run(b, &["-version"]).ok())
                .and_then(|v| v.lines().next().map(str::to_owned))
                .unwrap_or_default();
            let ok = version.starts_with(&format!("{n} version "));
            ready &= ok;
            result[n] = json!({"ready":ok,"reason":if ok{""}else if bin.is_some(){"unavailable"}else{"missing"},"path":bin,"version":version})
        }
        json!({"ok":true,"backend":"rust","runtime":"rust","ffmpeg":{"ready":ready,"tools":result}})
    }
    pub fn status(&self, cfg: &V) -> V {
        let ff = tool("ffmpeg", cfg);
        let fp = tool("ffprobe", cfg);
        let mode = if cfg["accel"] == "compat" {
            "compat"
        } else {
            "auto"
        };
        let pref = cfg["coverBackend"]
            .as_str()
            .filter(|s| BACKENDS.contains(s))
            .unwrap_or("auto");
        let compiled = if let Some(bin) = &ff {
            let mut cache = lock(&self.probe);
            if cache.as_ref().map(|e| &e.0) != Some(bin) {
                let text = run(bin, &["-hide_banner", "-hwaccels"]).unwrap_or_default();
                *cache = Some((
                    bin.clone(),
                    text.split_whitespace()
                        .filter(|n| BACKENDS.contains(n))
                        .map(String::from)
                        .collect(),
                ));
            }
            cache.as_ref().unwrap().1.clone()
        } else {
            vec![]
        };
        let order: &[&str] = match env::consts::OS {
            "windows" => &["d3d11va", "cuda", "dxva2", "qsv"],
            "macos" => &["videotoolbox"],
            "linux" => &["vaapi", "cuda", "qsv"],
            _ => &[],
        };
        let available: Vec<_> = order
            .iter()
            .copied()
            .filter(|b| compiled.iter().any(|n| n == b))
            .collect();
        let hw = available
            .iter()
            .copied()
            .find(|b| mode == "auto" && (pref == "auto" || *b == pref));
        json!({
            "ok":true, "mode":mode,"backendPreference":pref,
            "effective":if hw.is_some(){"hardware"}else{"compat"},
            "candidateBackend":hw.unwrap_or("cpu"), "hwaccel":hw.unwrap_or_default(),
            "hwaccels":compiled,"availableBackends":available,"decodeStatus":"not_observed",
            "coverDecode":if hw.is_some(){"hardware-then-cpu"}else{"cpu"},
            "ffmpeg":ff.as_deref().unwrap_or(Path::new("")),"ffprobe":fp.as_deref().unwrap_or(Path::new("")),
            "scaleBackend":"cpu","encodeBackend":"cpu","covers":ff.is_some(),"durationProbe":fp.is_some(),"workers":2
        })
    }
    fn prepare(&self, g: &Gallery, file: &Path, cfg: &V, thumbnail: bool) -> Res<V> {
        let video = kind(&file.to_string_lossy()) == Some("video");
        let ready = cached(&g.path, file).is_some();
        let ff = if (video || thumbnail) && !ready {
            tool("ffmpeg", cfg)
        } else {
            None
        };
        let probe = if video && duration(&g.path, file).is_none() {
            tool("ffprobe", cfg)
        } else {
            None
        };
        let (cover, timing) = (ff.is_some(), probe.is_some());
        let mut queued = false;
        if cover || timing {
            let key = cache_file(&g.path, file)?;
            if lock(&self.pending).insert(key.clone()) {
                let hw = if video && cover {
                    s(&self.status(cfg)["hwaccel"]).to_owned()
                } else {
                    String::new()
                };
                let job = Work {
                    key,
                    pending: self.pending.clone(),
                    generation: self.generation.clone(),
                    epoch: g.generation,
                    root: g.path.clone(),
                    file: file.to_owned(),
                    ff,
                    probe,
                    hw,
                };
                queued = self.workers().try_send(job).is_ok();
            }
        }
        Ok(
            json!({"ok":true,"queued":queued,"coverQueued":cover&&queued,"durationQueued":timing&&queued,"cacheState":if ready{"verified"}else{"missing"}}),
        )
    }
}
impl Work {
    fn current(&self) -> bool {
        self.epoch == self.generation.load(Ordering::Acquire)
            && directory(&self.root).is_ok()
            && self.file.parent().is_some_and(|p| directory(p).is_ok())
            && cache_file(&self.root, &self.file).is_ok_and(|key| key == self.key)
    }
    fn render(&self) -> Res<()> {
        if !self.current() {
            return Ok(());
        }
        let file = &self.file;
        let dest = &self.key;
        let src = file.to_str().ok_or_else(invalid)?;
        if let Some(probe) = self.probe.as_deref() {
            if duration(&self.root, file).is_none() {
                if let Ok(out) = run(
                    probe,
                    &[
                        "-v",
                        "error",
                        "-protocol_whitelist",
                        "file",
                        "-show_entries",
                        "format=duration",
                        "-of",
                        "default=noprint_wrappers=1:nokey=1",
                        src,
                    ],
                ) {
                    if let Ok(value) = out.trim().parse() {
                        if self.current() && duration(&self.root, file).is_none() {
                            let _ = write_duration(&self.root, file, value);
                        }
                    }
                }
            }
        }
        let Some(ff) = self.ff.as_deref() else {
            return Ok(());
        };
        if !self.current() || valid_jpeg(dest) {
            return Ok(());
        }
        layout::ensure_safe_dir(&self.root, dest.parent().unwrap()).map_err(|_| io_error())?;
        let tmp = dest.with_file_name(format!(".{}.jpg", token()?));
        let process = |hw: bool| {
            let mut args = vec![
                "-nostdin",
                "-v",
                "error",
                "-n",
                "-protocol_whitelist",
                "file",
            ];
            if hw {
                args.extend(["-hwaccel", self.hw.as_str()])
            }
            args.extend([
                "-i",
                src,
                "-frames:v",
                "1",
                "-vf",
                "scale=512:512:force_original_aspect_ratio=decrease",
                "-q:v",
                "4",
                tmp.to_str().unwrap(),
            ]);
            run(ff, &args)
        };
        let result = if !self.hw.is_empty() {
            process(true).or_else(|_| {
                let _ = fs::remove_file(&tmp);
                process(false)
            })
        } else {
            process(false)
        };
        if result.is_err()
            || !valid_jpeg(&tmp)
            || !self.current()
            || layout::rename_capture_no_replace(&tmp, dest).is_err()
        {
            let _ = fs::remove_file(tmp);
        }
        Ok(())
    }
}
fn save_copy(g: &Gallery, src: &Path, dir: &Path) -> Res<V> {
    if dir.canonicalize()?.starts_with(g.path.canonicalize()?) {
        return Err(err(
            409,
            "invalid_destination",
            "另存为目录不能位于图库内。",
        ));
    }
    let file = src
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(invalid)?;
    let tmp = child(dir, &format!(".giv-save-{}.part", token()?))?;
    let mut output = fs::File::create_new(&tmp)?;
    let result = (|| {
        let mut input = fs::File::open(src)?;
        let bytes = std::io::copy(&mut input, &mut output)?;
        output.sync_all()?;
        drop(output);
        if bytes != regular(src)?.len()
            || trash::fingerprint(src)?["hash"] != trash::fingerprint(&tmp)?["hash"]
        {
            return Err(changed());
        }
        for i in 0..1000 {
            let n = if i == 0 {
                file.to_owned()
            } else {
                format!(
                    "{} ({i}).{}",
                    stem(file),
                    src.extension().unwrap().to_string_lossy()
                )
            };
            let target = child(dir, &n)?;
            if target.try_exists()? {
                continue;
            }
            layout::rename_capture_no_replace(&tmp, &target)?;
            return Ok(json!({"ok":true,"root":g.path,"path":target,"name":n,"bytes":bytes}));
        }
        Err(io_error())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
impl State {
    fn target(&self, g: &Gallery, sec: &str, f: &str, id: &str, file: &str) -> Res<PathBuf> {
        let data = self.combo(g, &View::new(g)?, sec, f)?;
        let id = if id.is_empty() {
            s(&data["coverId"])
        } else {
            id
        };
        let item = arr(&data["items"])
            .iter()
            .find(|v| {
                if file.is_empty() {
                    v["id"] == id
                } else {
                    v["file"] == file
                }
            })
            .ok_or_else(|| err(404, "missing_media", "媒体不存在。"))?;
        let path = child(&group(g, sec, f)?, name(s(&item["file"]))?)?;
        regular(&path)?;
        Ok(path)
    }
    pub(super) fn resource(&self, path: &str, p: &V) -> Res<PathBuf> {
        let selected = self.selected();
        let g = selected.as_ref().ok_or_else(changed)?;
        if let Some(raw) = path.strip_prefix("/media/") {
            let parts: Vec<_> = raw.split('/').collect();
            let (sec, f, file) = match parts.as_slice() {
                ["_root", file] => ("_root", "", *file),
                [sec, f, file] => (*sec, *f, *file),
                _ => return Err(invalid()),
            };
            if kind(file).is_none() {
                return Err(invalid());
            }
            let dir = group(g, sec, f)?;
            let src = child(&dir, name(file)?)?;
            if child(&dir, &format!("{file}.trashed"))?.try_exists()?
                || child(&g.path, &format!(".trash/by-id/{}.json", stem(file)))?.try_exists()?
            {
                return Err(err(404, "trashed", "媒体不可用。"));
            }
            return Ok(src);
        }
        if matches!(path, "/resource/trash/file" | "/api/trash/file") {
            return trash::resource(g, s(&p["id"]));
        }
        if !matches!(path, "/resource/cover" | "/api/cover") {
            return Err(err(404, "not_found", "未找到资源。"));
        }
        let src = self.target(g, s(&p["section"]), s(&p["folder"]), s(&p["id"]), "")?;
        if p["as"] == "media" {
            return Ok(src);
        }
        if let Some(jpg) = cached(&g.path, &src) {
            return Ok(jpg);
        }
        if kind(&src.to_string_lossy()) == Some("image") {
            return Ok(src);
        }
        Err(err(204, "pending", ""))
    }
    pub(super) fn media_action(
        &self,
        g: &Gallery,
        path: &str,
        p: &V,
        sec: &str,
        f: &str,
    ) -> Res<V> {
        if path != "/api/cover/prepare" && s(&p["expectedRoot"]).is_empty() {
            return Err(changed());
        }
        let src = self.target(g, sec, f, s(&p["id"]), "")?;
        match path {
            "/api/duration" => {
                if kind(&src.to_string_lossy()) != Some("video") {
                    return Err(invalid());
                }
                write_duration(&g.path, &src, p["duration"].as_f64().ok_or_else(invalid)?)?;
                Ok(json!({"ok":true,"id":p["id"],"duration":p["duration"]}))
            }
            "/api/save-copy" => {
                if src.file_stem().and_then(OsStr::to_str) != p["id"].as_str() {
                    return Err(invalid());
                }
                save_copy(g, &src, &self.save_dir()?)
            }
            _ => self
                .media
                .prepare(g, &src, &self.load_cfg()?, flag(&p["imageThumbnail"])),
        }
    }
}
