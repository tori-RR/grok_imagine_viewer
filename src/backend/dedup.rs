//! Only act on an explicit short-lived preview. Never quarantine an unverified
//! copy, or a second group that is still referenced by the published index.
use super::*;
use library::{group, groups, View};
use std::{collections::BTreeMap, time::Instant};
use trash::{fingerprint, quarantine};

pub(super) struct Plan {
    token: String,
    at: Instant,
    generation: u64,
    signature: V,
}

fn merge_card(g: &Gallery, sec: &str, f: &str, entry: &V, retained: &str) -> Res<()> {
    let dir = group(g, sec, f)?;
    let mut card = document(&dir, "card.json")?;
    if card.get("items").is_none() {
        card["items"] = json!([])
    }
    let items = card["items"].as_array_mut().ok_or_else(corrupt)?;
    let mut it = entry.clone();
    for k in [
        "section",
        "folder",
        "url",
        "media",
        "title",
        "fav",
        "dislike",
        "tags",
        "metaKnown",
        "metadataKnown",
    ] {
        it.as_object_mut().ok_or_else(corrupt)?.remove(k);
    }
    let mut matching = items.iter().filter(|v| v["id"] == it["id"]);
    if let Some(old) = matching.next() {
        if old["file"] != retained || matching.next().is_some() {
            return Err(corrupt());
        }
        for (k, v) in old.as_object().ok_or_else(corrupt)? {
            if !v.is_null() && v != "" {
                it[k] = v.clone()
            }
        }
    }
    it["file"] = json!(retained);
    it["status"] = json!("linked");
    if let Some(row) = items.iter_mut().find(|v| v["id"] == it["id"]) {
        *row = it
    } else {
        items.push(it)
    }
    let videos = items
        .iter()
        .filter(|v| library::kind(s(&v["file"])) == Some("video"))
        .count();
    let count = items.len();
    let missing = items.iter().filter(|v| v["status"] == "missing").count();
    let members = items
        .iter()
        .filter(|v| !matches!(s(&v["status"]), "missing" | "trashed"));
    let latest = members
        .clone()
        .map(|v| s(&v["created"]))
        .max()
        .unwrap_or_default()
        .to_owned();
    let ids = members.map(|v| v["id"].clone()).collect();
    card["memberIds"] = V::Array(ids);
    card["count"] = json!(count);
    card["images"] = json!(count - videos);
    card["videos"] = json!(videos);
    card["missing"] = json!(missing);
    card["latestItemCreatedAt"] = json!(latest);
    save(&dir, "card.json", &card)?;
    if g.mode == "index" {
        let mut index = document(&g.path, "_index.json")?;
        let rows = index[if sec == "combos" { "combos" } else { "other" }]
            .as_array_mut()
            .ok_or_else(corrupt)?;
        if rows.iter().filter(|r| r["folder"] == f).count() != 1 {
            return Err(corrupt());
        }
        let row = rows.iter_mut().find(|r| r["folder"] == f).unwrap();
        for k in [
            "memberIds",
            "count",
            "images",
            "videos",
            "missing",
            "latestItemCreatedAt",
        ] {
            row[k] = card[k].clone()
        }
        save(&g.path, "_index.json", &index)?;
    }
    Ok(())
}
fn scan(state: &State, g: &Gallery) -> Res<(V, Vec<V>)> {
    if !matches!(g.mode, "index" | "combos") {
        return Err(invalid());
    }
    let index = document(&g.path, "_index.json")?;
    let lib = groups(g)?;
    let view = View::new(g)?;
    if !view.trash.invalid.is_empty() {
        return Err(corrupt());
    }
    let mut buckets = BTreeMap::<String, Vec<(bool, &V)>>::new();
    for field in ["combos", "other"] {
        for row in arr(&lib[field]) {
            let folder = s(&row["folder"]);
            let Some((n, suffix)) = folder.split_once('_') else {
                continue;
            };
            if n.is_empty()
                || !n.bytes().all(|b| b.is_ascii_digit())
                || suffix.len() < 6
                || !suffix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                continue;
            }
            let indexed = arr(&index[field]).iter().any(|r| r["folder"] == folder);
            buckets
                .entry(key(s(&row["section"]), suffix))
                .or_default()
                .push((indexed, row));
        }
    }
    let mut private = json!({});
    let mut groups = vec![];
    for (k, mut members) in buckets {
        if members.len() < 2 {
            continue;
        }
        members.sort_by(|a, b| b.0.cmp(&a.0).then(s(&b.1["folder"]).cmp(s(&a.1["folder"]))));
        let mut related = vec![];
        let mut held = json!({});
        let (mut others, mut unique_files, mut conflicts, mut would) = (vec![], vec![], vec![], 0);
        let keep = members[0].1;
        for (i, (indexed, row)) in members.into_iter().enumerate() {
            if i > 0 && indexed {
                continue;
            }
            let (sec, f) = (s(&row["section"]), s(&row["folder"]));
            let dir = group(g, sec, f)?;
            let data = state.combo(g, &view, sec, f)?;
            if !flag(&data["card"]["metadataKnown"]) {
                return Err(corrupt());
            }
            let mut files = json!({});
            for it in arr(&data["items"]) {
                let id = name(s(&it["id"]))?;
                if files.get(id).is_some() || id != library::stem(s(&it["file"])) {
                    return Err(corrupt());
                }
                let fp = fingerprint(&child(&dir, s(&it["file"]))?)?;
                files[id] = json!({"item":it,"fp":fp});
            }
            let map = files.as_object().unwrap();
            if i == 0 {
                held = files.clone()
            } else {
                if !map.keys().any(|id| held.get(id).is_some()) {
                    continue;
                }
                others.push(json!({"folder":f,"section":sec,"n":row["n"]}));
                for (id, entry) in map {
                    would += 1;
                    if held.get(id).is_none() {
                        unique_files.push(json!({"id":id,"folder":f}))
                    } else if held[id]["fp"]["hash"] != entry["fp"]["hash"] {
                        conflicts.push(json!({"id":id,"keepFolder":keep["folder"],"otherFolder":f,"keepSize":held[id]["fp"]["size"],"otherSize":entry["fp"]["size"]}))
                    }
                }
            }
            related.push(
                json!({"files":files,"folder":f,"section":sec,"card":document(&dir,"card.json")?}),
            );
        }
        if others.is_empty() {
            continue;
        }
        groups.push(json!({"key":k,"keep":keep,"others":others,"identical":conflicts.is_empty()&&unique_files.is_empty(),"uniqueOthers":unique_files,"conflicts":conflicts,"files":held.as_object().unwrap().len()+would,"oversized":would>10000||others.len()>100,"wouldTrash":would,"reason":""}));
        private[&k] = V::Array(related);
    }
    Ok((json!({"index":index,"groups":private}), groups))
}
fn isolate(g: &Gallery, keep: &mut V, entry: &V, merge: bool) -> Res<Option<V>> {
    let it = &entry["item"];
    let id = s(&it["id"]);
    let src = child(
        &group(g, s(&it["section"]), s(&it["folder"]))?,
        s(&it["file"]),
    )?;
    let (sec, f) = (s(&keep["section"]), s(&keep["folder"]));
    let dir = group(g, sec, f)?;
    let old = &keep["files"][id];
    let file = if old.is_null() {
        if !merge {
            return Ok(None);
        }
        let file = name(s(&it["file"]))?;
        let dest = child(&dir, file)?;
        if dest.try_exists()? || child(&dir, &format!("{file}.trashed"))?.try_exists()? {
            return Err(changed());
        }
        let tmp = child(&dir, &format!(".dedup-{}.part", token()?))?;
        let mut output = fs::File::create_new(&tmp)?;
        std::io::copy(&mut fs::File::open(&src)?, &mut output)?;
        output.sync_all()?;
        drop(output);
        if fingerprint(&tmp)?["hash"] != entry["fp"]["hash"] {
            return Err(changed());
        }
        layout::rename_capture_no_replace(&tmp, &dest)?;
        file
    } else {
        if old["fp"]["hash"] != entry["fp"]["hash"] {
            return Err(err(
                409,
                "dedup_asset_content_conflict",
                "同一标识的内容不同。",
            ));
        }
        s(&old["item"]["file"])
    };
    let retained = child(&dir, file)?;
    if retained.canonicalize()? == src.canonicalize()?
        || fingerprint(&retained)?["hash"] != entry["fp"]["hash"]
    {
        return Err(changed());
    }
    if merge {
        merge_card(g, sec, f, it, file)?
    }
    if old.is_null() {
        keep["files"][id] = entry.clone()
    }
    quarantine(g, it, true, Some(&entry["fp"])).map(Some)
}
impl State {
    pub(super) fn dedup(&self, g: &Gallery, p: &V) -> Res<V> {
        let (mut data, mut list) = scan(self, g)?;
        let truncated = list.len() > 80;
        list.truncate(80);
        if !flag(&p["apply"]) {
            let tk = token()?;
            let identical = list.iter().filter(|v| flag(&v["identical"])).count();
            let folders: usize = list.iter().map(|v| arr(&v["others"]).len()).sum();
            let would: u64 = list
                .iter()
                .filter(|v| flag(&v["identical"]))
                .filter_map(|v| v["wouldTrash"].as_u64())
                .sum();
            *lock(&self.plan) = Some(Plan {
                token: tk.clone(),
                generation: g.generation,
                at: Instant::now(),
                signature: data,
            });
            return Ok(
                json!({"ok":true,"root":g.path,"planToken":tk,"groups":list,"identical":identical,"mixed":list.len()-identical,"leftoverFolders":folders,"wouldTrash":would,"truncated":truncated}),
            );
        }
        let plan = lock(&self.plan)
            .take()
            .filter(|v| {
                v.generation == g.generation
                    && p["planToken"] == v.token
                    && v.at.elapsed() < Duration::from_secs(900)
            })
            .ok_or_else(|| err(409, "dedup_preview_required", "请先扫描重复组合。"))?;
        if plan.signature != data {
            return Err(err(409, "dedup_plan_changed", "文件已变化，请重新扫描。"));
        }
        let actions = p["actions"].as_object().ok_or_else(invalid)?;
        if actions.iter().any(|(k, a)| {
            !list.iter().any(|r| r["key"] == k.as_str())
                || !matches!(s(a), "merge" | "skip" | "keep_newest")
        }) {
            return Err(invalid());
        }
        let (mut moved, mut errors) = (vec![], vec![]);
        for row in &list {
            let k = s(&row["key"]);
            let action = s(&p["actions"][k]);
            if matches!(action, "" | "skip") {
                continue;
            }
            if flag(&row["oversized"]) {
                errors.push(json!({"error":"oversized_group"}));
                continue;
            }
            let (keep, others) = data["groups"][k]
                .as_array_mut()
                .and_then(|v| v.split_first_mut())
                .ok_or_else(corrupt)?;
            for folder in others {
                for (id, item) in folder["files"].as_object().ok_or_else(corrupt)? {
                    match isolate(g, keep, item, action == "merge") {
                        Ok(Some(t)) => moved.push(t),
                        Ok(None) => (),
                        Err(e) => errors.push(json!({"id":id,"error":e.1})),
                    }
                }
            }
        }
        Ok(json!({"ok":true,"root":g.path,"moved":moved,"errors":errors,"groups":list.len()}))
    }
}
