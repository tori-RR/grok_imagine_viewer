use super::*;
use crate::download::is_stable_id;
pub(super) fn name(v: &str) -> Res<&str> {
    if v.is_empty()
        || v.len() > 255
        || v.ends_with([' ', '.'])
        || v.chars()
            .any(|c| c.is_control() || r#"\/:*?"<>|"#.contains(c))
    {
        return Err(invalid());
    }
    let stem = v.split('.').next().unwrap().trim_end().to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "AUX" | "PRN" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ((stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem.len() == 4
        && stem.as_bytes()[3].is_ascii_digit())
    {
        return Err(invalid());
    }
    Ok(v)
}
pub(super) fn child(base: &Path, rel: &str) -> Res<PathBuf> {
    let mut path = base.to_owned();
    for part in rel.split('/') {
        path.push(name(part)?);
        match fs::symlink_metadata(&path) {
            Ok(m) if layout::is_reparse(&m) => return Err(invalid()),
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(io_error()),
            _ => (),
        }
    }
    Ok(path)
}
pub(super) fn regular(path: &Path) -> Res<fs::Metadata> {
    let m = fs::symlink_metadata(path).map_err(|_| err(404, "not_found", "文件不存在。"))?;
    if !m.is_file() || layout::is_reparse(&m) {
        return Err(invalid());
    }
    Ok(m)
}
pub(super) fn directory(path: &Path) -> Res<PathBuf> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        || path.to_string_lossy().starts_with(r"\\.\")
    {
        return Err(invalid());
    }
    for a in path.ancestors() {
        let meta = fs::symlink_metadata(a)?;
        if !meta.is_dir() || layout::is_reparse(&meta) {
            return Err(invalid());
        }
    }
    Ok(path.to_owned())
}
pub(super) fn lease(path: &Path) -> Res<GalleryWriteLease> {
    let lease = GalleryWriteLease::try_acquire(path, "rust-gallery").map_err(|_| busy())?;
    if child(path, "_state/.giv-go-download.json")?.try_exists()? {
        return Err(err(
            409,
            "pending_download",
            "检测到未完成的 Go 下载事务，请先用原版本恢复。",
        ));
    }
    Ok(lease)
}
pub(super) fn document(dir: &Path, rel: &str) -> Res<V> {
    let file = child(dir, rel)?;
    if !file.try_exists()? {
        return Ok(json!({}));
    }
    if regular(&file)?.len() > 64 * 1024 * 1024 {
        return Err(corrupt());
    }
    let raw = fs::read(file)?;
    let v: V = serde_json::from_slice(raw.strip_prefix(&[239, 187, 191]).unwrap_or(&raw))
        .map_err(|_| corrupt())?;
    if !v.is_object() {
        return Err(corrupt());
    }
    Ok(v)
}
pub(super) fn save(dir: &Path, rel: &str, v: &V) -> Res<()> {
    layout::atomic_json(dir, &child(dir, rel)?, v).map_err(|_| io_error())
}
pub(super) fn unique<'a>(values: impl IntoIterator<Item = &'a str>) -> V {
    let mut set = HashSet::new();
    V::Array(
        values
            .into_iter()
            .map(str::trim)
            .filter(|v| !v.is_empty() && set.insert(*v))
            .map(V::from)
            .collect(),
    )
}
pub(super) fn tags(v: &V) -> V {
    unique(arr(v).iter().map(s))
}
pub(super) fn key(section: &str, folder: &str) -> String {
    if section == "_root" {
        section.into()
    } else {
        format!("{section}/{folder}")
    }
}
fn blank_meta() -> V {
    json!({"version":2,"revision":0,"tags":["ACG"],"items":{},"groups":{},"grokUserId":""})
}
const MAX_REV: u64 = (1 << 53) - 1;
pub(super) fn meta(g: &Gallery) -> Res<V> {
    let mut m = document(&g.path, ".viewer-meta.json")?;
    match m.get("version") {
        None => m["revision"] = json!(0),
        Some(v) if v == 1 => m["revision"] = json!(0),
        Some(v) if v == 2 && m["revision"].as_u64().is_some_and(|r| r <= MAX_REV) => (),
        _ => return Err(corrupt()),
    }
    for k in ["groups", "items"] {
        if m[k].is_null() {
            m[k] = json!({})
        }
        if !m[k].is_object() {
            return Err(corrupt());
        }
    }
    m["version"] = json!(2);
    m["tags"] = unique(std::iter::once("ACG").chain(arr(&m["tags"]).iter().map(s)));
    if m.get("grokUserId")
        .is_some_and(|v| !v.is_string() || (!s(v).is_empty() && !is_stable_id(s(v))))
    {
        return Err(corrupt());
    }
    Ok(m)
}
pub(super) fn read_meta(g: &Gallery) -> (V, bool) {
    match meta(g) {
        Ok(m) => (m, true),
        Err(_) => (blank_meta(), false),
    }
}
pub(super) fn save_meta(g: &Gallery, m: &mut V) -> Res<()> {
    let rev = m["revision"]
        .as_u64()
        .filter(|n| *n < MAX_REV)
        .ok_or_else(corrupt)?;
    m["revision"] = json!(rev + 1);
    save(&g.path, ".viewer-meta.json", m)
}
pub(super) fn bind(g: &Gallery, user: &str, commit: bool) -> Res<DownloadBindOutcome> {
    if !is_stable_id(user) {
        return Err(invalid());
    }
    let _lease = lease(&g.path)?;
    library::read_index(g)?;
    let mut m = meta(g)?;
    let bound = s(&m["grokUserId"]);
    if !bound.is_empty() && bound != user {
        return Ok(DownloadBindOutcome::AccountMismatch);
    }
    if bound.is_empty() && commit {
        m["grokUserId"] = json!(user);
        save_meta(g, &mut m)?
    }
    Ok(DownloadBindOutcome::Bound(g.path.clone()))
}
pub(super) fn patch_meta(g: &Gallery, p: &V) -> Res<V> {
    if p.get("grokUserId").is_some() {
        return Err(invalid());
    }
    let mut m = meta(g)?;
    if p["expectedRevision"] != m["revision"] {
        return Err(ApiError(
            409,
            "meta_conflict",
            "元数据已被更新，请重试。",
            json!({"root":g.path,"actualRevision":m["revision"],"meta":m}),
        ));
    }
    let old = m.clone();
    let base = p.get("tags").unwrap_or(&m["tags"]);
    if !base.is_array() {
        return Err(invalid());
    }
    m["tags"] = unique(
        std::iter::once("ACG")
            .chain(arr(base).iter().map(s))
            .chain([s(&p["addTag"]), s(&p["add_tag"])]),
    );
    for (one, many, k) in [
        ("item", "itemPatches", "items"),
        ("group", "groupPatches", "groups"),
    ] {
        for patch in p.get(one).into_iter().chain(arr(&p[many])) {
            let field = |n: &str| {
                patch
                    .get(n)
                    .or_else(|| p.get(n))
                    .and_then(V::as_str)
                    .unwrap_or_default()
            };
            let id = if k == "items" {
                name(field("id"))?.to_string()
            } else {
                let id = if field("key").is_empty() {
                    key(field("section"), field("folder"))
                } else {
                    field("key").to_string()
                };
                if id != "_root" {
                    let (sec, f) = id.split_once('/').ok_or_else(invalid)?;
                    if !matches!(sec, "combos" | "_other" | "loose") {
                        return Err(invalid());
                    }
                    name(f)?;
                }
                id
            };
            let rec = &mut m[k][&id];
            if rec.is_null() {
                *rec = json!({"fav":false,"dislike":false,"tags":[]})
            }
            if !rec.is_object() {
                return Err(corrupt());
            }
            for (a, b) in [("fav", "dislike"), ("dislike", "fav")] {
                if let Some(v) = patch.get(a) {
                    rec[a] = json!(flag(v));
                    if flag(v) {
                        rec[b] = json!(false)
                    }
                }
            }
            if let Some(ts) = patch.get("tags") {
                if !ts.is_array() {
                    return Err(invalid());
                }
                rec["tags"] = tags(ts)
            }
            if k == "groups" {
                if let Some(last) = patch.get("lastViewedId") {
                    if !s(last).is_empty() {
                        name(s(last))?;
                    }
                    rec["lastViewedId"] = json!(s(last))
                }
            }
        }
    }
    if old != m {
        save_meta(g, &mut m)?
    }
    Ok(json!({"ok":true,"root":g.path,"meta":m}))
}
pub(super) fn views(raw: &V) -> V {
    let raw = raw.get("views").unwrap_or(raw);
    let mut out = json!({});
    for k in ["combos", "flat", "other"] {
        let row = &raw[k];
        let tile = row["tile"].as_i64().unwrap_or(0);
        let sort = match s(&row["sort"]) {
            "asc" | "fav" | "count" => s(&row["sort"]),
            _ => "desc",
        };
        out[k] = json!({"density":if row["density"]=="expanded"{"expanded"}else{"compact"},"tile":if tile>0{tile.clamp(96,240)}else{0},"sort":sort,"cats":tags(&row["cats"])});
    }
    out
}
fn recent(cfg: &V) -> V {
    V::Array(arr(&cfg["history"]).iter().filter_map(V::as_str).map(|p|{
    let path=Path::new(p);json!({"path":p,"exists":path.is_dir(),"name":path.file_name().unwrap_or_default().to_string_lossy(),"markers":[]})
}).collect())
}
fn volume(p: &V) -> V {
    json!({"level":p["level"].as_i64().unwrap_or(100).clamp(0,100),"muted":flag(&p["muted"])})
}
fn prefs(cfg: &V, desktop: &Path) -> V {
    let mut out = json!({"version":1,"language":"auto","saveDirectory":desktop,"audioOutputId":"","wheelVolumeStep":5,"sidebarCollapsed":false,"shortcuts":{"previousItem": "ArrowUp", "nextItem": "ArrowDown", "previousGroup": "Ctrl+ArrowLeft", "nextGroup": "Ctrl+ArrowRight", "seekBack": "ArrowLeft", "seekForward": "ArrowRight", "seekBackFar": "Shift+ArrowLeft", "seekForwardFar": "Shift+ArrowRight", "previousFrame": "KeyD", "nextFrame": "KeyF", "setA": "BracketLeft", "setB": "BracketRight", "clearAB": "Backslash", "loop": "KeyL", "play": "Space", "mute": "KeyM", "size50": "Ctrl+Digit1", "size100": "Ctrl+Digit2", "size150": "Ctrl+Digit3", "size150Alt": "Ctrl+Digit4", "fullscreen": "Ctrl+KeyF"}});
    let raw = &cfg["preferences"];
    for k in [
        "language",
        "saveDirectory",
        "audioOutputId",
        "wheelVolumeStep",
        "sidebarCollapsed",
    ] {
        if valid_pref(k, &raw[k]) {
            out[k] = raw[k].clone()
        }
    }
    for (action, chord) in out["shortcuts"].as_object_mut().unwrap() {
        let v = &raw["shortcuts"][action.as_str()];
        if v.is_string() && s(v).len() <= 128 {
            *chord = v.clone()
        }
    }
    out
}
fn valid_pref(k: &str, v: &V) -> bool {
    match k {
        "language" => matches!(s(v), "zh-CN" | "auto" | "en"),
        "saveDirectory" => Path::new(s(v)).is_absolute(),
        "audioOutputId" => v.is_string() && s(v).chars().count() <= 512 && !s(v).contains('\0'),
        "wheelVolumeStep" => v.as_u64().is_some_and(|n| (1..=20).contains(&n)),
        "sidebarCollapsed" => v.is_boolean(),
        _ => false,
    }
}
impl State {
    pub(super) fn load_cfg(&self) -> Res<V> {
        document(
            self.config.parent().ok_or_else(invalid)?,
            ".viewer-config.json",
        )
    }
    pub(super) fn update_cfg(&self, change: impl FnOnce(&mut V) -> Res<()>) -> Res<V> {
        let _guard = lock(&self.settings);
        let mut cfg = self.load_cfg()?;
        if ["volume", "preferences"]
            .iter()
            .any(|k| cfg.get(k).is_some_and(|v| !v.is_object()))
            || cfg.get("history").is_some_and(|v| !v.is_array())
        {
            return Err(corrupt());
        }
        change(&mut cfg)?;
        save(self.config.parent().unwrap(), ".viewer-config.json", &cfg)?;
        Ok(cfg)
    }
    pub(super) fn remember(&self, root: &Path) -> Res<()> {
        self.update_cfg(|cfg| {
            cfg["history"] = unique(
                std::iter::once(root.to_str().ok_or_else(invalid)?)
                    .chain(arr(&cfg["history"]).iter().map(s)),
            );
            cfg["history"].as_array_mut().unwrap().truncate(12);
            cfg["root"] = json!(root);
            Ok(())
        })?;
        Ok(())
    }
    pub(super) fn edit_recent(&self, p: &V, all: bool) -> Res<V> {
        let cfg = self.update_cfg(|cfg| {
            if let Some(list) = cfg["history"].as_array_mut() {
                list.retain(|v| !all && v != &p["path"])
            }
            if all || cfg["root"] == p["path"] {
                cfg["root"] = json!("")
            }
            Ok(())
        })?;
        Ok(json!({"ok":true,"history":recent(&cfg)}))
    }
    pub(super) fn config(&self, root: &Path) -> Res<V> {
        let cfg = self.load_cfg()?;
        Ok(
            json!({"app":"grok_imagine_viewer","backend":"rust","configPath":self.config,"root":root,"downloadBindOnly":true,"lastRoot":s(&cfg["root"]),"history":recent(&cfg),"defaultRoot":"","exists":root.is_dir(),"ok":root.is_dir(),"volume":volume(&cfg["volume"]),"accel":self.media.status(&cfg)}),
        )
    }
    pub(super) fn settings(&self, path: &str, p: Option<&V>) -> Res<V> {
        let cfg = if let Some(input) = p {
            self.update_cfg(|cfg| {
                match path {
                    "/api/volume" => {
                        let v = volume(input);
                        cfg["volume"]["level"] = v["level"].clone();
                        cfg["volume"]["muted"] = v["muted"].clone()
                    }
                    "/api/accel" => {
                        if !matches!(s(&input["mode"]), "auto" | "compat") {
                            return Err(invalid());
                        }
                        let backend = s(&input["backend"]);
                        if !backend.is_empty() {
                            if backend != "auto" && !media::BACKENDS.contains(&backend) {
                                return Err(invalid());
                            }
                            cfg["coverBackend"] = json!(backend);
                        }
                        cfg["accel"] = input["mode"].clone()
                    }
                    _ => {
                        let defaults = prefs(cfg, &self.desktop);
                        let raw = &mut cfg["preferences"];
                        if raw.is_null() {
                            *raw = json!({})
                        }
                        if raw.get("version").is_some_and(|v| v != 1) {
                            return Err(corrupt());
                        }
                        for (k, v) in input.as_object().ok_or_else(invalid)? {
                            if k == "shortcuts" {
                                if !raw[k].is_null() && !raw[k].is_object() {
                                    return Err(corrupt());
                                }
                                for (action, chord) in v.as_object().ok_or_else(invalid)? {
                                    if defaults[k].get(action).is_none()
                                        || !chord.is_string()
                                        || s(chord).len() > 128
                                    {
                                        return Err(invalid());
                                    }
                                    raw[k][action] = chord.clone();
                                }
                            } else if valid_pref(k, v) {
                                if k == "saveDirectory" {
                                    directory(Path::new(s(v)))?;
                                }
                                raw[k] = v.clone();
                            } else if k != "version" {
                                return Err(invalid());
                            }
                        }
                        raw["version"] = json!(1);
                    }
                }
                Ok(())
            })?
        } else {
            self.load_cfg()?
        };
        Ok(match path {
            "/api/volume" => json!({"ok":true,"volume":volume(&cfg["volume"])}),
            "/api/accel" => self.media.status(&cfg),
            _ => json!({"ok":true,"preferences":prefs(&cfg,&self.desktop),"systemLanguage":"auto"}),
        })
    }
    pub(super) fn save_dir(&self) -> Res<PathBuf> {
        directory(Path::new(s(
            &prefs(&self.load_cfg()?, &self.desktop)["saveDirectory"]
        )))
    }
    pub(super) fn browse(&self, raw: &str) -> Res<V> {
        let raw = raw.trim();
        let mut dirs = vec![];
        if raw.is_empty() {
            let roots = if cfg!(windows) {
                ('A'..='Z').map(|c| format!("{c}:\\")).collect()
            } else {
                vec!["/".to_string()]
            };
            for path in roots {
                if Path::new(&path).is_dir() {
                    dirs.push(json!({"name":path,"path":path}))
                }
            }
            return Ok(
                json!({"ok":true,"kind":"computer","path":"","parent":null,"dirs":dirs,"places":[],"markers":[],"selectable":false}),
            );
        }
        let path = directory(Path::new(
            raw.strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .unwrap_or(raw),
        ))?;
        for entry in fs::read_dir(&path)?.flatten() {
            let n = entry.file_name().to_string_lossy().into_owned();
            if !n.starts_with('.')
                && entry.file_type().is_ok_and(|t| t.is_dir())
                && child(&path, &n).is_ok()
            {
                dirs.push(json!({"name":n,"path":entry.path()}))
            }
        }
        dirs.sort_by_cached_key(|v| s(&v["name"]).to_lowercase());
        let markers: Vec<_> = ["_index.json", "card.json", "combos", "_other"]
            .into_iter()
            .filter(|n| path.join(n).exists())
            .collect();
        Ok(
            json!({"ok":true,"kind":"directory","path":path,"parent":path.parent().unwrap_or(Path::new("")),"dirs":dirs,"places":[],"markers":markers,"selectable":true}),
        )
    }
}
