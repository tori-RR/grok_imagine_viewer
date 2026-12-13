use super::*;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use std::time::{Instant, SystemTime};

pub(super) struct Gallery {
    pub path: PathBuf,
    pub mode: &'static str,
    pub generation: u64,
}
pub(super) fn kind(file: &str) -> Option<&'static str> {
    match Path::new(file)
        .extension()?
        .to_str()?
        .to_ascii_lowercase()
        .as_str()
    {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "avif" | "bmp" => Some("image"),
        "mp4" | "webm" | "m4v" | "mov" | "mkv" | "avi" => Some("video"),
        _ => None,
    }
}
pub(super) fn stem(file: &str) -> &str {
    file.rsplit_once('.').map_or(file, |x| x.0)
}
pub(super) fn encode(v: &str) -> String {
    utf8_percent_encode(v, NON_ALPHANUMERIC).to_string()
}
pub(super) fn group(g: &Gallery, sec: &str, f: &str) -> Res<PathBuf> {
    match (g.mode, sec) {
        ("single", "_root" | "combos") => Ok(g.path.clone()),
        ("loose", "loose" | "combos") if !f.starts_with(['.', '_']) => child(&g.path, name(f)?),
        ("index" | "combos", "combos" | "_other") => child(&g.path, &format!("{sec}/{}", name(f)?)),
        _ => Err(invalid()),
    }
}
fn detect(path: &Path) -> Res<&'static str> {
    Ok(if child(path, "_index.json")?.try_exists()? {
        "index"
    } else if child(path, "combos")?.is_dir() {
        "combos"
    } else if child(path, "card.json")?.is_file() {
        "single"
    } else {
        "loose"
    })
}
pub(super) fn read_index(g: &Gallery) -> Res<V> {
    let index = document(&g.path, "_index.json")?;
    if g.mode == "index"
        && (!index["combos"].is_array() || index.get("other").is_some_and(|v| !v.is_array()))
    {
        return Err(corrupt());
    }
    Ok(index)
}
pub(super) fn groups(g: &Gallery) -> Res<V> {
    let mut index = read_index(g)?;
    if g.mode == "single" {
        return Ok(json!({"combos":[{"section":"_root","folder":""}],"other":[],"summary":{}}));
    }
    let mut out = json!({"combos":[],"other":[],"summary":index["summary"].as_object().cloned().unwrap_or_default()});
    for (field, section) in [
        ("combos", if g.mode == "loose" { "loose" } else { "combos" }),
        ("other", "_other"),
    ] {
        if g.mode == "loose" && field == "other" {
            continue;
        }
        let mut seen = HashSet::new();
        let mut rows = Vec::new();
        for mut row in index[field].take().as_array().cloned().unwrap_or_default() {
            let folder = s(&row["folder"]).to_owned();
            if name(&folder).is_err() || !seen.insert(folder) {
                continue;
            }
            row["section"] = json!(section);
            rows.push(row)
        }
        let base = if section == "loose" {
            g.path.clone()
        } else {
            child(&g.path, section)?
        };
        if base.try_exists()? {
            let mut extra = Vec::new();
            for e in fs::read_dir(&base)? {
                let e = e?;
                let f = e.file_name().to_string_lossy().into_owned();
                if !e.file_type()?.is_dir() || f.starts_with(['.', '_']) || seen.contains(&f) {
                    continue;
                }
                let Ok(dir) = group(g, section, &f) else {
                    continue;
                };
                if !dir.join("card.json").is_file()
                    && !fs::read_dir(&dir).is_ok_and(|mut list| {
                        list.any(|e| {
                            e.is_ok_and(|it| kind(&it.file_name().to_string_lossy()).is_some())
                        })
                    })
                {
                    continue;
                }
                extra.push(json!({"folder":f,"section":section,"source":"disk_leftover"}));
            }
            extra.sort_by(|a, b| s(&a["folder"]).cmp(s(&b["folder"])));
            rows.extend(extra);
        }
        out[field] = V::Array(rows);
    }
    if g.mode == "loose" && arr(&out["combos"]).is_empty() {
        return Err(err(400, "unrecognized", "无法识别图库。"));
    }
    Ok(out)
}

// Cache only the raw card and directory membership. Favorites, visibility and
// cover selection are overlaid for each request, including warm cache hits.
struct Entry {
    at: Instant,
    stamp: (Option<SystemTime>, Option<SystemTime>),
    card: V,
    items: Vec<V>,
}
type Slot = Arc<Mutex<Option<Entry>>>;
#[derive(Default)]
pub(super) struct Cache {
    groups: Mutex<GroupCache>,
}
#[derive(Default)]
struct GroupCache {
    entries: HashMap<PathBuf, Slot>,
    order: std::collections::VecDeque<PathBuf>,
}
impl GroupCache {
    fn slot(&mut self, dir: &Path) -> Slot {
        if let Some(slot) = self.entries.get(dir) {
            return slot.clone();
        }
        // Drop a single old entry, retaining hot groups across the capacity boundary.
        if self.entries.len() >= 1024 {
            if let Some(old) = self.order.pop_front() {
                self.entries.remove(&old);
            }
        }
        self.order.push_back(dir.to_owned());
        self.entries.entry(dir.to_owned()).or_default().clone()
    }
}
impl Cache {
    pub fn clear(&self) {
        *lock(&self.groups) = GroupCache::default();
    }
    fn raw(&self, dir: &Path) -> Res<(V, Vec<V>)> {
        let slot = lock(&self.groups).slot(dir);
        let mut saved = lock(&slot);
        let card_file = child(dir, "card.json")?;
        let stamp = (
            fs::metadata(dir)?.modified().ok(),
            fs::metadata(card_file).and_then(|m| m.modified()).ok(),
        );
        if let Some(hit) = saved
            .as_ref()
            .filter(|e| e.at.elapsed() < Duration::from_secs(2) && e.stamp == stamp)
        {
            return Ok((hit.card.clone(), hit.items.clone()));
        }
        let mut card =
            document(dir, "card.json").unwrap_or_else(|_| json!({"cardError":"card_corrupt"}));
        if card
            .get("items")
            .is_some_and(|v| !v.is_null() && !v.is_array())
        {
            card = json!({"cardError":"card_corrupt"});
        }
        let mut listed = HashMap::new();
        for it in arr(&card["items"]) {
            listed.insert(s(&it["file"]).to_owned(), it.clone());
        }
        card.as_object_mut().unwrap().remove("items");
        let mut items = Vec::new();
        let mut markers = HashSet::new();
        for e in fs::read_dir(dir)? {
            let e = e?;
            let file = e.file_name().to_string_lossy().into_owned();
            if let Some(original) = file.strip_suffix(".trashed") {
                markers.insert(original.to_owned());
                continue;
            }
            let Some(media) = kind(&file) else { continue };
            if name(&file).is_err()
                || !e.file_type()?.is_file()
                || layout::is_reparse(&e.metadata()?)
            {
                continue;
            }
            let mut it = listed
                .remove(&file)
                .unwrap_or_else(|| json!({"file":file,"status":"linked"}));
            if s(&it["id"]).is_empty() {
                it["id"] = json!(stem(&file))
            }
            it["mime"] = json!(mime_guess::from_path(&file)
                .first_or_octet_stream()
                .essence_str());
            it["media"] = json!(media);
            it["title"] = json!(s(&card["title"]));
            for k in ["created", "prompt"] {
                it[k] = json!(s(&it[k]))
            }
            items.push(it);
        }
        items.retain(|it| !markers.contains(s(&it["file"])));
        items.sort_by(|a, b| {
            s(&a["created"])
                .cmp(s(&b["created"]))
                .then(s(&a["file"]).cmp(s(&b["file"])))
        });
        *saved = Some(Entry {
            at: Instant::now(),
            stamp,
            card: card.clone(),
            items: items.clone(),
        });
        Ok((card, items))
    }
}
pub(super) struct View {
    pub meta: V,
    pub known: bool,
    pub trash: trash::Visibility,
}
impl View {
    pub fn new(g: &Gallery) -> Res<Self> {
        let (meta, known) = read_meta(g);
        Ok(Self {
            meta,
            known,
            trash: trash::visibility(g)?,
        })
    }
    fn decorate(&self, v: &mut V) {
        v["metaKnown"] = json!(self.known);
        v["metaError"] = json!(if self.known {
            ""
        } else {
            "metadata_unavailable"
        });
        if !self.trash.invalid.is_empty() {
            v["trashIssueCount"] = json!(self.trash.invalid.len());
            v["warnings"] = json!(["trash_records_corrupt"])
        }
    }
}
impl State {
    pub(super) fn select(&self, p: &V, create: bool, hydrate: bool) -> Res<V> {
        let mut selected = self.selection.write().unwrap_or_else(|p| p.into_inner());
        if lock(&self.active).is_some() {
            return Err(busy());
        }
        let raw = p["root"].as_str().or(p["path"].as_str()).unwrap_or("");
        let path = if create {
            let target = if raw.is_empty() {
                directory(Path::new(s(&p["parent"])))?.join(name(s(&p["name"]))?)
            } else {
                PathBuf::from(raw)
            };
            directory(target.parent().ok_or_else(invalid)?)?;
            name(
                target
                    .file_name()
                    .and_then(OsStr::to_str)
                    .ok_or_else(invalid)?,
            )?;
            fs::create_dir(&target)
                .map_err(|_| err(409, "directory_exists", "新图库目录必须尚不存在。"))?;
            for d in ["combos", "_other", "_state"] {
                fs::create_dir(target.join(d))?
            }
            save(
                &target,
                "_index.json",
                &json!({"combos":[],"other":[],"summary":{}}),
            )?;
            target
        } else {
            directory(Path::new(raw))?
        };
        let path = if path.file_name() == Some(OsStr::new("combos")) {
            let parent = path.parent().ok_or_else(invalid)?;
            if regular(&child(parent, "_index.json")?).is_ok() {
                parent.to_owned()
            } else {
                path
            }
        } else {
            path
        };
        let g = Gallery {
            mode: detect(&path)?,
            path,
            generation: selected.as_ref().map_or(1, |g| g.generation + 1),
        };
        self.cache.clear();
        let lib = if hydrate {
            self.library(&g, false)?
        } else {
            read_index(&g)?;
            V::Null
        };
        self.remember(&g.path)?;
        let result = json!({"ok":true,"root":g.path,"created":create,"library":lib});
        self.media.on_switch(g.generation);
        *selected = Some(g);
        Ok(result)
    }
    pub(super) fn combo(&self, g: &Gallery, view: &View, sec: &str, f: &str) -> Res<V> {
        let dir = group(g, sec, f)?;
        let (raw, mut items) = self.cache.raw(&dir)?;
        let mut unavailable = vec![];
        items.retain(|it| {
            let id = s(&it["id"]);
            if view.trash.invalid.contains(id) {
                unavailable.push(id.to_string());
                return false;
            }
            !view.trash.ids.contains(id)
        });
        let mut inherited = vec![];
        let mut fav = false;
        let valid = raw["cardError"].is_null();
        for it in &mut items {
            let flags = &view.meta["items"][s(&it["id"])];
            let file = encode(s(&it["file"]));
            it["url"] = json!(if sec == "_root" {
                format!("/media/_root/{file}")
            } else {
                format!("/media/{sec}/{}/{file}", encode(f))
            });
            if it["media"] == "video" {
                if let Some(d) = media::duration(&g.path, &dir.join(s(&it["file"]))) {
                    it["duration"] = json!(d);
                }
            }
            it["section"] = json!(sec);
            it["folder"] = json!(f);
            it["fav"] = json!(flag(&flags["fav"]));
            it["dislike"] = json!(flag(&flags["dislike"]));
            it["tags"] = tags(&flags["tags"]);
            it["metaKnown"] = json!(view.known);
            it["metadataKnown"] = json!(valid);
            fav |= flag(&flags["fav"]);
            inherited.extend(arr(&flags["tags"]).iter().map(s));
        }
        let own = &view.meta["groups"][&key(sec, f)];
        let last = s(&own["lastViewedId"]);
        let cover = items
            .iter()
            .find(|v| v["id"] == last)
            .or_else(|| items.iter().rev().find(|v| v["media"] == "image"))
            .or_else(|| items.last())
            .unwrap_or(&V::Null);
        let videos = items.iter().filter(|v| v["media"] == "video").count();
        inherited.sort_unstable();
        let members: Vec<_> = items.iter().map(|v| &v["id"]).collect();
        let mut card = json!({"id":raw["id"],"n":raw["n"],"title":s(&raw["title"]),"created":s(&raw["created"]),"source":s(&raw["source"]),
            "section":sec,"folder":f,"count":items.len(),"images":items.len()-videos,"videos":videos,"missing":raw["missing"].as_u64().unwrap_or(0),
            "live":unavailable.is_empty(),"countKnown":unavailable.is_empty(),"state":if !unavailable.is_empty(){"unavailable"}else if valid{"available"}else{"corrupt"},
            "metadataKnown":valid,"cardError":s(&raw["cardError"]),"unavailable":!unavailable.is_empty(),"unavailableIds":unavailable,
            "lastViewedId":last,"latestItemCreatedAt":items.last().map_or("",|v|s(&v["created"])),"memberIds":members,
            "coverId":s(&cover["id"]),"coverMedia":s(&cover["media"]),"coverFile":s(&cover["file"]),"coverUrl":s(&cover["url"]),"coverReady":cover["media"]=="image" || (cover["media"]=="video" && media::cached(&g.path,&dir.join(s(&cover["file"]))).is_some()),"duration":cover["duration"].as_f64().unwrap_or_default(),
            "ownFav":flag(&own["fav"]),"inheritedFav":fav,"fav":fav||flag(&own["fav"]),"dislike":flag(&own["dislike"]),
            "ownTags":tags(&own["tags"]),"inheritedTags":unique(inherited.iter().copied()),"tags":unique(arr(&own["tags"]).iter().map(s).chain(inherited))});
        view.decorate(&mut card);
        let mut out = json!({"ok":true,"root":g.path,"generation":g.generation,"section":sec,"folder":f,"items":items,"card":card,"lastViewedId":last,"coverId":card["coverId"],"coverMedia":card["coverMedia"]});
        view.decorate(&mut out);
        Ok(out)
    }
    pub(super) fn library(&self, g: &Gallery, force: bool) -> Res<V> {
        if force {
            self.cache.clear()
        }
        let view = View::new(g)?;
        let mut lib = groups(g)?;
        let mut live = true;
        for (i, row) in lib
            .as_object_mut()
            .unwrap()
            .iter_mut()
            .filter(|(k, _)| matches!(k.as_str(), "combos" | "other"))
            .flat_map(|(_, v)| v.as_array_mut().unwrap())
            .enumerate()
        {
            if i >= 120 {
                live = false;
                break;
            }
            let card = self.card(g, &view, s(&row["section"]), s(&row["folder"]));
            live &= flag(&card["countKnown"]);
            for (k, v) in card.as_object().unwrap() {
                if !v.is_null() && !(v == "" && !s(&row[k]).is_empty()) {
                    row[k] = v.clone()
                }
            }
        }
        lib["ok"] = json!(true);
        lib["root"] = json!(g.path);
        lib["mode"] = json!(g.mode);
        lib["generation"] = json!(g.generation);
        lib["tags"] = view.meta["tags"].clone();
        lib["hasTrash"] = json!(view.trash.any);
        lib["hasOther"] = json!(!arr(&lib["other"]).is_empty() || g.path.join("_other").is_dir());
        lib["live"] = json!(live);
        view.decorate(&mut lib);
        Ok(lib)
    }
    fn card(&self, g: &Gallery, v: &View, sec: &str, f: &str) -> V {
        match self.combo(g, v, sec, f) {
            Ok(mut response) => response["card"].take(),
            Err(_) => json!({
                "section":sec,"folder":f,"state":"unavailable","unavailable":true,
                "live":false,"countKnown":false,"metadataKnown":false
            }),
        }
    }
    pub(super) fn read_groups(&self, g: &Gallery, path: &str, p: &V) -> Res<V> {
        let view = View::new(g)?;
        let sec = p["section"].as_str().unwrap_or("combos");
        let mut out = json!({"ok":true,"root":g.path,"generation":g.generation});
        match path {
            "/api/combo" => return self.combo(g, &view, sec, s(&p["folder"])),
            "/api/cards" => {
                out["section"] = json!(sec);
                out["cards"] = V::Array(
                    arr(&p["folders"])
                        .iter()
                        .take(120)
                        .map(|f| self.card(g, &view, sec, s(f)))
                        .collect(),
                )
            }
            _ => {
                let lib = groups(g)?;
                let rows: Vec<_> = arr(&lib["combos"])
                    .iter()
                    .chain(arr(&lib["other"]))
                    .collect();
                let mut items = vec![];
                let mut issues = vec![];
                let jobs = rows.len().min(4);
                let batches = thread::scope(|scope| {
                    let mut tasks = vec![];
                    for chunk in rows.chunks(rows.len().div_ceil(jobs.max(1)).max(1)) {
                        let v = &view;
                        tasks.push(scope.spawn(move || {
                            chunk
                                .iter()
                                .map(|row| self.combo(g, v, s(&row["section"]), s(&row["folder"])))
                                .collect::<Vec<_>>()
                        }))
                    }
                    tasks
                        .into_iter()
                        .map(|task| task.join().map_err(|_| io_error()))
                        .collect::<Res<Vec<_>>>()
                })?;
                for (row, batch) in rows.iter().zip(batches.into_iter().flatten()) {
                    if let Ok(mut data) = batch {
                        items.append(data["items"].as_array_mut().unwrap())
                    } else {
                        issues.push(row)
                    }
                }
                items.sort_by(|a, b| s(&a["created"]).cmp(s(&b["created"])));
                out["items"] = V::Array(items);
                out["unavailableGroups"] = json!(issues);
            }
        }
        view.decorate(&mut out);
        Ok(out)
    }
}
