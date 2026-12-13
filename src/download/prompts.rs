//! Only previously bound media entries are eligible for prompt updates.
use super::*;
use serde_json::Value;
use std::collections::BTreeMap;
#[cfg(test)]
use std::fs;
use std::time::Duration;

struct Binding {
    card: PathBuf,
    group: String,
    file: String,
    target: PromptTarget,
}
pub(super) struct Repairs(Vec<Binding>);

fn present(root: &Path, card: &Path, id: &str, file: &str) -> bool {
    let Some(dir) = card.parent() else {
        return false;
    };
    let path = Path::new(file);
    if path.file_stem().and_then(|v| v.to_str()) != Some(id)
        || file.contains(['/', '\\', ':'])
        || path.components().count() != 1
        || !matches!(
            path.extension().and_then(|v| v.to_str()),
            Some("jpg" | "jpeg" | "png" | "webp" | "gif" | "avif" | "mp4" | "webm" | "mov")
        )
    {
        return false;
    }
    layout::safe_existing_file_metadata(root, &dir.join(file)).is_some()
        && !dir
            .join(format!("{file}.trashed"))
            .try_exists()
            .unwrap_or(true)
        && !root
            .join(".trash/by-id")
            .join(format!("{id}.json"))
            .try_exists()
            .unwrap_or(true)
}
impl Repairs {
    pub(super) fn scan(root: &Path, user: &str, cancel: &AtomicBool) -> Self {
        let mut bindings = vec![];
        let start = Instant::now();
        let Some(meta) = layout::read_json(root, &root.join(".viewer-meta.json"), 64 << 20) else {
            return Self(bindings);
        };
        if meta["grokUserId"] != user {
            return Self(bindings);
        }
        let Some(index) = layout::read_json(root, &root.join("_index.json"), 32 << 20) else {
            return Self(bindings);
        };
        let mut bytes = 0;
        for (key, section) in [("combos", "combos"), ("other", "_other")] {
            for row in index[key].as_array().into_iter().flatten() {
                if cancel.load(Ordering::Acquire) || start.elapsed() > Duration::from_secs(5) {
                    return Self(bindings);
                }
                let (Some(f), Some(gid)) = (row["folder"].as_str(), row["id"].as_str()) else {
                    continue;
                };
                if !layout::valid_folder_name(f) || !is_stable_id(gid) {
                    continue;
                }
                let path = root.join(section).join(f).join("card.json");
                let Some(card) = layout::read_json(root, &path, 16 << 20) else {
                    continue;
                };
                if card["id"] != gid {
                    continue;
                }
                let Some(items) = card["items"].as_array() else {
                    continue;
                };
                let mut counts = HashMap::new();
                for it in items {
                    *counts.entry(it["id"].as_str()).or_insert(0) += 1
                }
                for it in items {
                    if cancel.load(Ordering::Acquire)
                        || start.elapsed() > Duration::from_secs(5)
                        || bindings.len() >= 8192
                        || bytes >= (1536 << 10)
                    {
                        return Self(bindings);
                    }
                    let (Some(id), Some(file)) = (it["id"].as_str(), it["file"].as_str()) else {
                        continue;
                    };
                    let conv = it["conversationId"].as_str().unwrap_or_default();
                    if counts[&Some(id)] != 1
                        || !is_stable_id(id)
                        || (!conv.is_empty() && !is_stable_id(conv))
                        || matches!(it["status"].as_str(), Some("missing" | "trashed"))
                        || !present(root, &path, id, file)
                    {
                        continue;
                    }
                    let mut random = [0u8; 16];
                    if getrandom::fill(&mut random).is_err() {
                        return Self(bindings);
                    }
                    let token = random.iter().map(|b| format!("{b:02x}")).collect();
                    let target = PromptTarget {
                        token,
                        id: id.into(),
                        conv: conv.into(),
                    };
                    bytes += id.len() + conv.len() + 80;
                    bindings.push(Binding {
                        target,
                        file: file.into(),
                        card: path.clone(),
                        group: gid.into(),
                    });
                }
            }
        }
        Self(bindings)
    }
    pub(super) fn targets(&self) -> Vec<PromptTarget> {
        self.0.iter().map(|b| b.target.clone()).collect()
    }
    pub(super) fn apply(
        self,
        root: &Path,
        user: &str,
        updates: Vec<PromptUpdate>,
    ) -> Result<(), String> {
        if updates.is_empty() {
            return Ok(());
        }
        if !layout::read_json(root, &root.join(".viewer-meta.json"), 64 << 20)
            .is_some_and(|m| m["grokUserId"] == user)
        {
            return Err("图库绑定账号已变化。".into());
        }
        let mut allowed: HashMap<_, _> = self
            .0
            .into_iter()
            .map(|b| (b.target.token.clone(), b))
            .collect();
        let mut cards = BTreeMap::<PathBuf, Vec<(Binding, String)>>::new();
        let mut bytes = 0;
        for mut u in updates.into_iter().take(8192) {
            let Some(b) = allowed.remove(&u.token) else {
                continue;
            };
            if b.target.id != u.id || b.target.conv != u.conv || u.prompt.trim().is_empty() {
                continue;
            }
            truncate_on_char_boundary(&mut u.prompt, 100_000);
            bytes += u.prompt.len();
            if bytes > 4 << 20 {
                break;
            }
            cards.entry(b.card.clone()).or_default().push((b, u.prompt))
        }
        for (file, entries) in cards {
            let Some(mut card) = layout::read_json(root, &file, 16 << 20) else {
                continue;
            };
            let mut dirty = false;
            for (b, text) in entries {
                if card["id"] != b.group || !present(root, &file, &b.target.id, &b.file) {
                    continue;
                }
                let Some(list) = card["items"].as_array_mut() else {
                    continue;
                };
                let mut matches = list.iter_mut().filter(|it| it["id"] == b.target.id);
                let Some(member) = matches.next() else {
                    continue;
                };
                if matches.next().is_some()
                    || member["file"] != b.file
                    || member["conversationId"].as_str().unwrap_or_default() != b.target.conv
                    || matches!(member["status"].as_str(), Some("missing" | "trashed"))
                {
                    continue;
                }
                if member["prompt"] != text {
                    member["prompt"] = Value::String(text);
                    dirty = true;
                }
            }
            if dirty {
                layout::atomic_json(root, &file, &card)?
            }
        }
        Ok(())
    }
}
#[test]
fn only_bound_exact_members_can_be_repaired() {
    use serde_json::json;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let folder = root.join("combos/0001_abcdef");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("asset-01.jpg"), b"sample").unwrap();
    for (path, value) in [
        (".viewer-meta.json", json!({"grokUserId":"account-a"})),
        (
            "_index.json",
            json!({"combos":[{"folder":"0001_abcdef","id":"abcdef"}]}),
        ),
        (
            "combos/0001_abcdef/card.json",
            json!({"id":"abcdef","items":[{"id":"asset-01","file":"asset-01.jpg","conversationId":"abcdef","prompt":"old"}]}),
        ),
    ] {
        layout::atomic_json(root, &root.join(path), &value).unwrap();
    }
    let cancel = AtomicBool::new(false);
    assert!(Repairs::scan(root, "account-b", &cancel)
        .targets()
        .is_empty());
    for (conv, expected) in [("other-id", "old"), ("abcdef", "new")] {
        let repairs = Repairs::scan(root, "account-a", &cancel);
        let token = repairs.targets()[0].token.clone();
        repairs
            .apply(
                root,
                "account-a",
                vec![PromptUpdate {
                    token,
                    id: "asset-01".into(),
                    conv: conv.into(),
                    prompt: "new".into(),
                }],
            )
            .unwrap();
        assert_eq!(
            layout::read_json(root, &folder.join("card.json"), 8192).unwrap()["items"][0]["prompt"],
            expected
        );
    }
}
