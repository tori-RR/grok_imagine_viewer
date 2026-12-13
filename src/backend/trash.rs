//! Disk records match the existing viewer. Derive paths from identity fields,
//! verify both records and content, and never overwrite a restored destination.
use super::*;
use library::{group, kind, stem, View};
use sha2::{Digest, Sha256};
use std::io::Read;

pub(super) struct Visibility {
    pub ids: HashSet<String>,
    pub invalid: HashSet<String>,
    pub any: bool,
}
fn ids(g: &Gallery, copies: bool) -> Res<Vec<String>> {
    let dir = child(
        &g.path,
        if copies {
            ".trash/copies"
        } else {
            ".trash/by-id"
        },
    )?;
    if !dir.try_exists()? {
        return Ok(vec![]);
    }
    let mut out = vec![];
    for item in fs::read_dir(dir)? {
        let item = item?;
        let n = item.file_name().into_string().map_err(|_| corrupt())?;
        if copies {
            if item.file_type()?.is_dir() {
                out.push(format!("copy:{n}"))
            }
        } else if let Some(id) = n.strip_suffix(".json") {
            out.push(id.to_string())
        }
    }
    Ok(out)
}
pub(super) fn visibility(g: &Gallery) -> Res<Visibility> {
    let mut v = Visibility {
        ids: HashSet::new(),
        invalid: HashSet::new(),
        any: !ids(g, true)?.is_empty(),
    };
    for id in ids(g, false)? {
        v.any = true;
        if load(g, &id).is_ok() {
            v.ids.insert(id);
        } else {
            v.invalid.insert(id);
        }
    }
    Ok(v)
}
pub(super) fn fingerprint(file: &Path) -> Res<V> {
    let before = regular(file)?;
    let mut hash = Sha256::new();
    let n = std::io::copy(&mut fs::File::open(file)?.take(before.len() + 1), &mut hash)?;
    let after = regular(file)?;
    if n != before.len() || after.len() != n || before.modified()? != after.modified()? {
        return Err(changed());
    }
    Ok(json!({"size":n,"mtimeNs":mtime(&after)?,"hash":encode_hex(&hash.finalize())}))
}
fn mtime(m: &fs::Metadata) -> Res<i64> {
    m.modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| corrupt())?
        .as_nanos()
        .try_into()
        .map_err(|_| corrupt())
}
fn check(file: &Path, t: &V, full: bool) -> Res<()> {
    let m = regular(file)?;
    if t["size"] != m.len()
        || t["mtimeNs"] != mtime(&m)?
        || (full && fingerprint(file)?["hash"] != t["hash"])
    {
        return Err(corrupt());
    }
    Ok(())
}
fn is_token(v: &str) -> bool {
    v.len() == 32
        && v.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}
fn record(id: &str) -> Res<String> {
    if let Some(t) = id.strip_prefix("copy:") {
        if !is_token(t) {
            return Err(invalid());
        }
        Ok(format!(".trash/copies/{t}/record.json"))
    } else {
        Ok(format!(".trash/by-id/{}.json", name(id)?))
    }
}
fn marker(t: &V) -> V {
    let mut m = json!({"phase":"trashing"});
    for k in [
        "id", "file", "section", "folder", "from", "to", "token", "size", "mtimeNs",
    ] {
        m[k] = t[k].clone()
    }
    if t["scope"] == "copy" {
        for k in ["scope", "assetId", "hash"] {
            m[k] = t[k].clone()
        }
    }
    m
}
struct Paths {
    src: PathBuf,
    body: PathBuf,
    binding: String,
    rec: String,
}
fn paths(g: &Gallery, t: &V) -> Res<Paths> {
    let (id, f, sec, file) = (
        s(&t["id"]),
        s(&t["folder"]),
        s(&t["section"]),
        name(s(&t["file"]))?,
    );
    if kind(file).is_none() {
        return Err(invalid());
    }
    let dir = group(g, sec, f)?;
    let src = child(&dir, file)?;
    let from = src
        .strip_prefix(&g.path)
        .map_err(|_| invalid())?
        .to_string_lossy()
        .replace('\\', "/");
    let (to, binding) = if let Some(key) = id.strip_prefix("copy:") {
        if t["scope"] != "copy" || t["token"] != key || t["assetId"] != stem(file) {
            return Err(corrupt());
        }
        (
            format!(".trash/copies/{key}/{file}"),
            format!(".trash/copies/{key}/binding.json"),
        )
    } else {
        if id != stem(file) || t.get("scope").is_some() {
            return Err(corrupt());
        }
        let to = if sec == "_root" {
            format!(".trash/_root/{file}")
        } else {
            format!(".trash/{sec}/{f}/{file}")
        };
        (to, format!("{from}.trashed"))
    };
    if t["from"] != from || t["to"] != to {
        return Err(corrupt());
    }
    let card = document(&dir, "card.json")?;
    if arr(&card["items"])
        .iter()
        .any(|it| it["file"] == file && it["id"] != stem(file))
    {
        return Err(corrupt());
    }
    Ok(Paths {
        src,
        body: child(&g.path, &to)?,
        binding,
        rec: record(id)?,
    })
}
fn load(g: &Gallery, id: &str) -> Res<(V, Paths)> {
    let t = document(&g.path, &record(id)?)?;
    if t["id"] != id || !is_token(s(&t["token"])) || s(&t["hash"]).len() != 64 {
        return Err(corrupt());
    }
    let paths = paths(g, &t)?;
    let phase = s(&t["phase"]);
    if !matches!(
        phase,
        "trashing" | "trashed" | "restoring" | "purging" | "purged"
    ) {
        return Err(corrupt());
    }
    let optional = phase == "purged"
        || (!paths.body.try_exists()?
            && (phase == "purging"
                || (matches!(phase, "trashing" | "restoring") && paths.src.try_exists()?)));
    if (!optional || child(&g.path, &paths.binding)?.try_exists()?)
        && document(&g.path, &paths.binding)? != marker(&t)
    {
        return Err(corrupt());
    }
    Ok((t, paths))
}
pub(super) fn resource(g: &Gallery, id: &str) -> Res<PathBuf> {
    let (t, p) = load(g, id)?;
    if matches!(s(&t["phase"]), "purged" | "purging") {
        return Err(invalid());
    }
    check(&p.body, &t, true)?;
    Ok(p.body)
}
pub(super) fn preview(g: &Gallery, id: &str) -> Res<V> {
    let t = document(&g.path, &record(id)?)?;
    if t["id"] != id
        || ["token", "scope", "phase"]
            .iter()
            .any(|k| t.get(k).is_some())
    {
        return Err(invalid());
    }
    let mut v = json!({"ok":true,"legacy":true,"recoverable":false,"root":g.path,"generation":g.generation,"id":id,"file":t["file"],"section":t["section"],"folder":t["folder"],"deletedAt":t["deletedAt"],"verified":false,"exists":false,"state":"legacy_blocked","reason":"legacy_unverified","recoveryHint":"请保留历史回收站文件和原始记录。"});
    if let Ok(p) = paths(g, &t) {
        if let Ok(fp) = fingerprint(&p.body) {
            v["exists"] = json!(true);
            v["size"] = fp["size"].clone();
            let m = document(&g.path, &p.binding)?;
            if !p.src.try_exists()?
                && m["id"] == id
                && ["file", "from", "to", "folder", "section"]
                    .iter()
                    .all(|k| m[*k] == t[*k])
                && ["hash", "size", "mtimeNs"]
                    .iter()
                    .all(|k| t.get(*k).is_none_or(|v| v == &fp[*k]))
            {
                v["state"] = json!("legacy");
                v["reason"] = json!("legacy_recovery_required");
                v["hash"] = fp["hash"].clone();
                v["verified"] = json!(true)
            }
        }
    }
    Ok(v)
}
pub(super) fn list(g: &Gallery) -> Res<V> {
    let (mut items, mut legacy, mut warnings) = (vec![], vec![], 0);
    for id in ids(g, false)?.into_iter().chain(ids(g, true)?) {
        let Ok((mut t, p)) = load(g, &id) else {
            warnings += 1;
            if let Ok(row) = preview(g, &id) {
                legacy.push(row)
            }
            continue;
        };
        if t["phase"] == "purged" {
            continue;
        }
        let moved = p.body.try_exists()?;
        if !(moved && check(&p.body, &t, false).is_ok()
            || !moved
                && matches!(s(&t["phase"]), "trashing" | "restoring")
                && check(&p.src, &t, true).is_ok())
        {
            warnings += 1;
            continue;
        }
        let file = s(&t["file"]).to_string();
        t["cover"] = json!(format!("/resource/trash/file?id={}", library::encode(&id)));
        t["exists"] = json!(true);
        t["media"] = json!(kind(&file));
        t["mime"] = json!(mime_guess::from_path(&file)
            .first_or_octet_stream()
            .essence_str());
        items.push(t)
    }
    items.sort_by(|a, b| s(&b["deletedAt"]).cmp(s(&a["deletedAt"])));
    Ok(
        json!({"ok":true,"root":g.path,"generation":g.generation,"items":items,"legacyItems":legacy,"warnings":warnings}),
    )
}
pub(super) fn quarantine(g: &Gallery, it: &V, copy: bool, expected: Option<&V>) -> Res<V> {
    let (file, id, sec, f) = (
        name(s(&it["file"]))?,
        s(&it["id"]),
        s(&it["section"]),
        s(&it["folder"]),
    );
    if stem(file) != id {
        return Err(invalid());
    }
    let src = child(&group(g, sec, f)?, file)?;
    let fp = fingerprint(&src)?;
    if expected.is_some_and(|v| v != &fp) {
        return Err(changed());
    }
    let tk = token()?;
    let mut t = json!({"id":id,"file":file,"section":sec,"folder":f,"from":src.strip_prefix(&g.path).map_err(|_|invalid())?.to_string_lossy().replace('\\',"/"),"token":tk,"size":fp["size"],"mtimeNs":fp["mtimeNs"],"hash":fp["hash"],"phase":"trashing","deletedAt":now()});
    if copy {
        t["id"] = json!(format!("copy:{tk}"));
        t["scope"] = json!("copy");
        t["assetId"] = json!(id);
        t["to"] = json!(format!(".trash/copies/{tk}/{file}"));
    } else {
        t["to"] = json!(if sec == "_root" {
            format!(".trash/_root/{file}")
        } else {
            format!(".trash/{sec}/{f}/{file}")
        })
    }
    let p = paths(g, &t)?;
    if p.body.try_exists()?
        || child(&g.path, &p.binding)?.try_exists()?
        || child(&g.path, &p.rec)?.try_exists()?
    {
        return Err(corrupt());
    }
    layout::ensure_safe_dir(&g.path, p.body.parent().unwrap()).map_err(|_| io_error())?;
    save(&g.path, &p.rec, &t)?;
    save(&g.path, &p.binding, &marker(&t))?;
    check(&src, &t, true)?;
    layout::rename_capture_no_replace(&src, &p.body)?;
    check(&p.body, &t, true)?;
    t["phase"] = json!("trashed");
    save(&g.path, &p.rec, &t)?;
    Ok(t)
}
fn change(g: &Gallery, id: &str, purge: bool) -> Res<()> {
    let (mut t, p) = load(g, id)?;
    let body = p.body.try_exists()?;
    if purge {
        if t["phase"] == "purged" {
            return Ok(());
        }
        if body {
            check(&p.body, &t, true)?
        } else if t["phase"] != "purging" {
            return Err(corrupt());
        }
        t["phase"] = json!("purging");
        save(&g.path, &p.rec, &t)?;
        if body {
            fs::remove_file(&p.body)?
        }
    } else {
        if matches!(s(&t["phase"]), "purged" | "purging") {
            return Err(corrupt());
        }
        if body {
            if p.src.try_exists()? {
                return Err(err(409, "restore_conflict", "原位置已有文件。"));
            }
            check(&p.body, &t, true)?;
        } else if !matches!(s(&t["phase"]), "trashing" | "restoring") {
            return Err(corrupt());
        } else {
            check(&p.src, &t, true)?
        }
        t["phase"] = json!("restoring");
        save(&g.path, &p.rec, &t)?;
        if body {
            layout::ensure_safe_dir(&g.path, p.src.parent().unwrap()).map_err(|_| io_error())?;
            layout::rename_capture_no_replace(&p.body, &p.src)?
        }
        check(&p.src, &t, true)?;
    }
    let marker = child(&g.path, &p.binding)?;
    if marker.try_exists()? {
        fs::remove_file(marker)?
    }
    if purge {
        t["phase"] = json!("purged");
        save(&g.path, &p.rec, &t)?
    } else {
        fs::remove_file(child(&g.path, &p.rec)?)?
    }
    Ok(())
}
impl State {
    pub(super) fn mutate(&self, g: &Gallery, path: &str, p: &V) -> Res<V> {
        self.cache.clear();
        if path == "/api/library/dedup" {
            return self.dedup(g, p);
        }
        let (mut done, mut errors, mut conflicts) = (vec![], vec![], vec![]);
        let field = if path == "/api/trash" {
            let view = View::new(g)?;
            let groups = if p.get("groups").is_some() {
                arr(&p["groups"])
            } else {
                std::slice::from_ref(p)
            };
            for row in groups {
                let (sec, f) = match g.mode {
                    "single" => ("_root", ""),
                    "loose" => ("loose", s(&row["folder"])),
                    _ => (s(&row["section"]), s(&row["folder"])),
                };
                let Ok(data) = self.combo(g, &view, sec, f) else {
                    errors.push(json!({"folder":f,"error":"invalid_group"}));
                    continue;
                };
                if !flag(&data["card"]["metadataKnown"]) {
                    errors.push(json!({"folder":f,"error":"invalid_group"}));
                    continue;
                }
                for it in arr(&data["items"]) {
                    if (row.get("ids").is_some() || row.get("files").is_some())
                        && !arr(&row["ids"]).contains(&it["id"])
                        && !arr(&row["files"]).contains(&it["file"])
                    {
                        continue;
                    }
                    match quarantine(g, it, false, None) {
                        Ok(t) => done.push(t),
                        Err(e) => errors.push(json!({"id":it["id"],"file":it["file"],"error":e.1})),
                    }
                }
            }
            "moved"
        } else {
            if arr(&p["ids"]).is_empty() {
                return Err(invalid());
            }
            let purge = path.ends_with("purge");
            for id in arr(&p["ids"]) {
                match change(g, s(id), purge) {
                    Ok(()) => done.push(id.clone()),
                    Err(e) => {
                        let row = json!({"id":id,"error":e.1});
                        if e.1 == "restore_conflict" {
                            conflicts.push(row)
                        } else {
                            errors.push(row)
                        }
                    }
                }
            }
            if purge {
                "purged"
            } else {
                "restored"
            }
        };
        Ok(json!({"ok":true,"root":g.path,(field):done,"errors":errors,"conflicts":conflicts}))
    }
}
