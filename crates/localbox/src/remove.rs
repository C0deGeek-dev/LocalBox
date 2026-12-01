//! Removing downloaded models: one quant, one model's files, a model's
//! catalog entry with its files, or every downloaded model at once.
//!
//! Every removal is planned first and the plan is what gets shown, so a
//! preview (`--check`, or the guided launcher's confirm screen) lists exactly
//! the files that would go. Files are only ever deleted inside the GGUF root,
//! a file another catalog model also uses is kept, and a file a running server
//! has loaded stops the removal before anything is deleted.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use localbox_launcher::catalog::Catalog;
use localbox_launcher::fetch::{identity_path, partial_path, DownloadKind};
use localbox_launcher::launcher::LlamaLauncher;

use crate::live::RunningModel;

/// What to remove for one model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// The weights of one quant; the projector and draft model stay.
    Quant(String),
    /// Every downloaded file of the model; it stays in the catalog.
    Files,
    /// Every downloaded file, and the model's catalog entry.
    Everything,
}

/// The files one removal deletes, and what it deliberately keeps.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemovalPlan {
    /// The canonical catalog key.
    pub key: String,
    /// Each file to delete with its size in bytes, including the partial
    /// download sidecars of the same file.
    pub files: Vec<(PathBuf, u64)>,
    /// Files on disk this model uses that another catalog model also uses.
    pub shared: Vec<PathBuf>,
    /// Whether the catalog entry is removed as well.
    pub drop_entry: bool,
}

impl RemovalPlan {
    /// The bytes the plan frees.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.files.iter().map(|(_, size)| size).sum()
    }

    /// Whether carrying it out would change nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && !self.drop_entry
    }
}

/// Every file a model can have on disk: (the quant a GGUF belongs to, its
/// kind, its path). Shards, the projector and the draft model are included.
fn model_files(
    catalog: &Catalog,
    launcher: &LlamaLauncher,
    key: &str,
) -> Vec<(Option<String>, DownloadKind, PathBuf)> {
    let Some(def) = catalog.model(key) else {
        return Vec::new();
    };
    let quants: Vec<Option<String>> = if def.quants.is_empty() {
        vec![None]
    } else {
        def.quants.keys().cloned().map(Some).collect()
    };
    let mut seen = BTreeSet::new();
    let mut files = Vec::new();
    for quant in quants {
        let Ok(targets) = launcher.model_download_targets(key, quant.as_deref()) else {
            continue;
        };
        for target in targets {
            if seen.insert(target.path.clone()) {
                let owner = (target.kind == DownloadKind::Gguf)
                    .then(|| quant.clone())
                    .flatten();
                files.push((owner, target.kind, target.path));
            }
        }
    }
    files
}

/// Whether `path` is strictly inside `root`, with no `..` on the way.
fn inside(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(|rest| {
        rest.components().next().is_some()
            && rest.components().all(|c| matches!(c, Component::Normal(_)))
    })
}

fn file_size(path: &Path) -> Option<u64> {
    std::fs::metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_file)
        .map(|meta| meta.len())
}

/// Plan the removal of `key` (a canonical catalog key) at `scope`.
///
/// # Errors
/// A message for a key the catalog does not know or a quant it does not have.
pub fn plan_removal(
    catalog: &Catalog,
    launcher: &LlamaLauncher,
    gguf_root: &Path,
    key: &str,
    scope: &Scope,
) -> Result<RemovalPlan, String> {
    let def = catalog
        .model(key)
        .ok_or_else(|| format!("unknown model '{key}'"))?;
    if let Scope::Quant(quant) = scope {
        if !def.quants.contains_key(quant) {
            let known: Vec<&str> = def.quants.keys().map(String::as_str).collect();
            return Err(if known.is_empty() {
                format!("'{key}' has a single build and no quants; remove the model instead")
            } else {
                format!(
                    "'{key}' has no quant '{quant}' (it has: {})",
                    known.join(", ")
                )
            });
        }
    }
    let others: BTreeSet<PathBuf> = catalog
        .model_keys()
        .into_iter()
        .filter(|other| *other != key)
        .flat_map(|other| model_files(catalog, launcher, other))
        .map(|(_, _, path)| path)
        .collect();
    let mut plan = RemovalPlan {
        key: key.to_string(),
        drop_entry: *scope == Scope::Everything,
        ..RemovalPlan::default()
    };
    for (owner, kind, path) in model_files(catalog, launcher, key) {
        let wanted = match scope {
            Scope::Quant(quant) => kind == DownloadKind::Gguf && owner.as_deref() == Some(quant),
            Scope::Files | Scope::Everything => true,
        };
        if !wanted || !inside(gguf_root, &path) {
            continue;
        }
        let present: Vec<(PathBuf, u64)> =
            [path.clone(), partial_path(&path), identity_path(&path)]
                .into_iter()
                .filter_map(|candidate| file_size(&candidate).map(|size| (candidate, size)))
                .collect();
        if present.is_empty() {
            continue;
        }
        if others.contains(&path) {
            plan.shared.push(path);
            continue;
        }
        plan.files.extend(present);
    }
    Ok(plan)
}

/// Two spellings of one path: equal after normalising separators, and on
/// Windows regardless of case.
fn same_path(left: &str, right: &Path) -> bool {
    let norm = |s: &str| {
        let s = s.replace('\\', "/");
        if cfg!(windows) {
            s.to_lowercase()
        } else {
            s
        }
    };
    norm(left) == norm(&right.to_string_lossy())
}

/// The running servers that have loaded a file the plan deletes.
#[must_use]
pub fn servers_using<'a>(plan: &RemovalPlan, running: &'a [RunningModel]) -> Vec<&'a RunningModel> {
    running
        .iter()
        .filter(|server| {
            server
                .path
                .as_deref()
                .is_some_and(|loaded| plan.files.iter().any(|(path, _)| same_path(loaded, path)))
        })
        .collect()
}

/// The refusal for a plan whose files a running server holds, or `None`.
#[must_use]
pub fn in_use_refusal(plan: &RemovalPlan, running: &[RunningModel]) -> Option<String> {
    let using = servers_using(plan, running);
    if using.is_empty() {
        return None;
    }
    let owned: Vec<RunningModel> = using.into_iter().cloned().collect();
    Some(format!(
        "'{}' is loaded by a running server, so nothing was deleted. Stop it first \
         (`localbox stop`):\n{}",
        plan.key,
        crate::live::describe_running(&owned)
    ))
}

/// What a carried-out removal did.
#[derive(Debug, Default)]
pub struct RemovalOutcome {
    /// The files deleted.
    pub removed: Vec<PathBuf>,
    /// The bytes those files held.
    pub freed: u64,
    /// The files that could not be deleted, with the reason.
    pub failed: Vec<String>,
    /// Whether the catalog entry was removed.
    pub entry_removed: bool,
}

/// Carry out a plan: delete its files, drop the folders that leaves empty
/// (never the GGUF root itself), then, only when every file went, remove the
/// catalog entry so a failed delete can be retried from the same entry.
///
/// # Errors
/// A message when the catalog entry could not be removed.
pub fn execute(
    plan: &RemovalPlan,
    catalog_dir: &Path,
    gguf_root: &Path,
) -> Result<RemovalOutcome, String> {
    let mut outcome = RemovalOutcome::default();
    let mut parents = BTreeSet::new();
    for (path, size) in &plan.files {
        if !inside(gguf_root, path) {
            continue;
        }
        match std::fs::remove_file(path) {
            Ok(()) => {
                outcome.removed.push(path.clone());
                outcome.freed += size;
                if let Some(parent) = path.parent() {
                    parents.insert(parent.to_path_buf());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => outcome.failed.push(format!("{}: {error}", path.display())),
        }
    }
    for parent in parents {
        remove_empty_dirs(&parent, gguf_root);
    }
    if plan.drop_entry && outcome.failed.is_empty() {
        remove_catalog_entry(catalog_dir, &plan.key)?;
        outcome.entry_removed = true;
    }
    Ok(outcome)
}

/// Remove `dir` and its empty ancestors, stopping at (and keeping) `root`.
fn remove_empty_dirs(dir: &Path, root: &Path) {
    let mut current = Some(dir);
    while let Some(dir) = current {
        if !inside(root, dir) || std::fs::remove_dir(dir).is_err() {
            return;
        }
        current = dir.parent();
    }
}

/// Delete `key` from the user's catalog (`llm-models.json`), along with the
/// command aliases that point at it. Nothing else in the file changes.
///
/// # Errors
/// A message when the catalog cannot be read, parsed or written, or does not
/// hold the model.
pub fn remove_catalog_entry(catalog_dir: &Path, key: &str) -> Result<(), String> {
    let path = catalog_dir.join("llm-models.json");
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| format!("could not read {}: {e}", path.display()))?;
    let mut document: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(raw.trim_start_matches('\u{feff}')).map_err(|e| {
            format!(
                "{} is not valid JSON ({e}); fix it before removing a model",
                path.display()
            )
        })?;
    let removed = document
        .get_mut("Models")
        .and_then(serde_json::Value::as_object_mut)
        .and_then(|models| models.remove(key));
    if removed.is_none() {
        return Err(format!("'{key}' is not in {}", path.display()));
    }
    if let Some(aliases) = document
        .get_mut("CommandAliases")
        .and_then(serde_json::Value::as_object_mut)
    {
        aliases.retain(|_, target| target.as_str() != Some(key));
    }
    let pretty = serde_json::to_string_pretty(&serde_json::Value::Object(document))
        .map_err(|e| e.to_string())?;
    std::fs::write(&path, pretty + "\n")
        .map_err(|e| format!("could not write {}: {e}", path.display()))
}

/// The total size of the files under `dir`.
#[must_use]
pub fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => dir_size(&entry.path()),
            Ok(kind) if kind.is_file() => entry.metadata().map_or(0, |meta| meta.len()),
            _ => 0,
        })
        .sum()
}

/// The model folders a purge deletes, with their sizes: the ones on disk.
#[must_use]
pub fn purge_folders(catalog: &Catalog, gguf_root: &Path) -> Vec<(PathBuf, u64)> {
    crate::manage::purge_targets(catalog, gguf_root)
        .into_iter()
        .filter(|folder| folder.is_dir())
        .map(|folder| {
            let size = dir_size(&folder);
            (folder, size)
        })
        .collect()
}

/// Shorten a path under the GGUF root for display.
#[must_use]
pub fn shown(path: &Path, gguf_root: &Path) -> String {
    path.strip_prefix(gguf_root)
        .unwrap_or(path)
        .display()
        .to_string()
}

/// The plan in plain lines: what goes, what stays and why.
#[must_use]
pub fn describe(plan: &RemovalPlan, gguf_root: &Path) -> String {
    use localbox_launcher::fetch::human_bytes;
    let mut lines = Vec::new();
    if plan.files.is_empty() {
        lines.push(format!("No downloaded files of '{}' to delete.", plan.key));
    } else {
        lines.push(format!(
            "Deletes {} file(s) of '{}', {}:",
            plan.files.len(),
            plan.key,
            human_bytes(plan.bytes())
        ));
        for (path, size) in &plan.files {
            lines.push(format!(
                "  {} ({})",
                shown(path, gguf_root),
                human_bytes(*size)
            ));
        }
    }
    for path in &plan.shared {
        lines.push(format!(
            "Keeps {}: another model in your list uses it too.",
            shown(path, gguf_root)
        ));
    }
    if plan.drop_entry {
        lines.push(format!(
            "Removes '{}' from your model list (add it again from Hugging Face any time).",
            plan.key
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const CATALOG: &str = r#"{
        "Models": {
            "m": {
                "Repo": "o/m",
                "Root": "m",
                "Quants": { "q4": "m-Q4.gguf", "q8": "m-Q8.gguf" },
                "Quant": "q4",
                "VisionModule": "mmproj.gguf"
            },
            "twin": {
                "Repo": "o/m",
                "Root": "m",
                "Quants": { "q8": "m-Q8.gguf" },
                "Quant": "q8"
            },
            "other": { "Repo": "o/x", "Root": "x", "File": "x.gguf" }
        },
        "CommandAliases": { "mm": "m", "xx": "other" }
    }"#;

    struct Fixture {
        _temp: tempfile::TempDir,
        dir: PathBuf,
        root: PathBuf,
        catalog: Catalog,
        launcher: LlamaLauncher,
    }

    fn fixture() -> Fixture {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().to_path_buf();
        let root = home.join("gguf");
        let dir = home.join(".local-llm");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("llm-models.json"), CATALOG).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            serde_json::json!({ "LlamaCppGgufRoot": root.to_string_lossy() }).to_string(),
        )
        .unwrap();
        let catalog = Catalog::load(&dir).unwrap();
        let launcher = LlamaLauncher::new(catalog.clone(), "0.0.0", home, 24);
        Fixture {
            _temp: temp,
            dir,
            root,
            catalog,
            launcher,
        }
    }

    fn put(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn names(plan: &RemovalPlan) -> Vec<String> {
        plan.files
            .iter()
            .map(|(path, _)| path.file_name().unwrap().to_string_lossy().to_string())
            .collect()
    }

    fn located(f: &Fixture, name: &str) -> PathBuf {
        f.launcher
            .model_download_targets("m", Some("q4"))
            .unwrap()
            .into_iter()
            .chain(f.launcher.model_download_targets("m", Some("q8")).unwrap())
            .find(|t| t.path.file_name().unwrap() == name)
            .unwrap()
            .path
    }

    #[test]
    fn a_quant_removal_takes_its_weights_and_partials_only() {
        let f = fixture();
        let q4 = located(&f, "m-Q4.gguf");
        put(&q4, b"q4q4");
        put(&partial_path(&located(&f, "m-Q8.gguf")), b"half");
        put(&located(&f, "mmproj.gguf"), b"proj");

        let plan = plan_removal(
            &f.catalog,
            &f.launcher,
            &f.root,
            "m",
            &Scope::Quant("q4".into()),
        )
        .unwrap();
        assert_eq!(names(&plan), vec!["m-Q4.gguf"]);
        assert!(!plan.drop_entry);
        assert_eq!(plan.bytes(), 4);

        let err = plan_removal(
            &f.catalog,
            &f.launcher,
            &f.root,
            "m",
            &Scope::Quant("q2".into()),
        )
        .unwrap_err();
        assert!(err.contains("q4, q8"), "{err}");
    }

    #[test]
    fn a_file_another_model_uses_is_kept() {
        let f = fixture();
        let q8 = located(&f, "m-Q8.gguf");
        put(&q8, b"shared");
        put(&located(&f, "m-Q4.gguf"), b"own");
        let plan = plan_removal(&f.catalog, &f.launcher, &f.root, "m", &Scope::Files).unwrap();
        assert_eq!(names(&plan), vec!["m-Q4.gguf"]);
        assert_eq!(plan.shared, vec![q8]);
        assert!(describe(&plan, &f.root).contains("another model in your list uses it"));
    }

    #[test]
    fn removing_everything_deletes_files_folders_entry_and_aliases() {
        let f = fixture();
        let x = f.launcher.model_download_targets("other", None).unwrap()[0]
            .path
            .clone();
        put(&x, b"xx");
        let plan = plan_removal(
            &f.catalog,
            &f.launcher,
            &f.root,
            "other",
            &Scope::Everything,
        )
        .unwrap();
        assert_eq!(names(&plan), vec!["x.gguf"]);
        let outcome = execute(&plan, &f.dir, &f.root).unwrap();
        assert_eq!(outcome.freed, 2);
        assert!(outcome.entry_removed);
        assert!(!x.exists());
        assert!(!x.parent().unwrap().exists(), "the emptied folder goes too");
        assert!(f.root.is_dir(), "the GGUF root itself stays");

        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(f.dir.join("llm-models.json")).unwrap())
                .unwrap();
        assert!(after["Models"].get("other").is_none());
        assert!(after["Models"].get("m").is_some());
        assert!(after["CommandAliases"].get("xx").is_none());
        assert_eq!(after["CommandAliases"]["mm"], "m");
    }

    #[test]
    fn a_model_with_nothing_downloaded_can_still_leave_the_list() {
        let f = fixture();
        let files = plan_removal(&f.catalog, &f.launcher, &f.root, "other", &Scope::Files).unwrap();
        assert!(files.is_empty());
        let all = plan_removal(
            &f.catalog,
            &f.launcher,
            &f.root,
            "other",
            &Scope::Everything,
        )
        .unwrap();
        assert!(!all.is_empty());
    }

    #[test]
    fn a_loaded_file_refuses_the_removal() {
        let f = fixture();
        let q4 = located(&f, "m-Q4.gguf");
        put(&q4, b"q4");
        let plan = plan_removal(&f.catalog, &f.launcher, &f.root, "m", &Scope::Files).unwrap();
        let server = RunningModel {
            pid: 7,
            port: Some(8080),
            model: Some("m-Q4.gguf".into()),
            path: Some(q4.to_string_lossy().to_string()),
            argv: Vec::new(),
        };
        let refusal = in_use_refusal(&plan, std::slice::from_ref(&server)).unwrap();
        assert!(refusal.contains("localbox stop"), "{refusal}");
        let elsewhere = RunningModel {
            path: Some("/elsewhere/other.gguf".into()),
            ..server
        };
        assert!(in_use_refusal(&plan, &[elsewhere]).is_none());
    }

    #[test]
    fn nothing_outside_the_root_is_ever_a_target() {
        let root = Path::new("/gguf");
        assert!(inside(root, Path::new("/gguf/m/a.gguf")));
        assert!(!inside(root, Path::new("/gguf")));
        assert!(!inside(root, Path::new("/gguf/../etc/passwd")));
        assert!(!inside(root, Path::new("/other/a.gguf")));
    }
}
