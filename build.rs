use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};

fn is_safe_relative_ref(path: &str) -> bool {
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn resolve_git_dirs(manifest_dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let dot_git = manifest_dir
        .ancestors()
        .map(|dir| dir.join(".git"))
        .find(|path| path.exists())?;

    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let contents = fs::read_to_string(&dot_git).ok()?;
        let raw = contents.lines().next()?.strip_prefix("gitdir:")?.trim();
        if raw.is_empty() {
            return None;
        }
        let path = PathBuf::from(raw);
        if path.is_absolute() {
            path
        } else {
            dot_git.parent()?.join(path)
        }
    };
    if !git_dir.is_dir() {
        return None;
    }

    let common_dir = fs::read_to_string(git_dir.join("commondir"))
        .ok()
        .and_then(|contents| {
            let raw = contents.lines().next()?.trim();
            if raw.is_empty() {
                return None;
            }
            let path = PathBuf::from(raw);
            Some(if path.is_absolute() { path } else { git_dir.join(path) })
        })
        .filter(|path| path.is_dir())
        .unwrap_or_else(|| git_dir.clone());

    Some((git_dir, common_dir))
}

fn emit_git_rerun_paths(manifest_dir: &Path) {
    let Some((git_dir, common_dir)) = resolve_git_dirs(manifest_dir) else {
        return;
    };

    let head_path = git_dir.join("HEAD");
    let mut candidates = vec![
        head_path.clone(),
        git_dir.join("packed-refs"),
        common_dir.join("packed-refs"),
        git_dir.join("logs").join("HEAD"),
    ];

    if let Ok(head_contents) = fs::read_to_string(&head_path) {
        let mut current = head_contents;
        for _ in 0..5 {
            let Some(symbolic_ref) = current
                .lines()
                .next()
                .and_then(|line| line.strip_prefix("ref:"))
                .map(str::trim)
                .filter(|target| is_safe_relative_ref(target))
            else {
                break;
            };
            let local_ref = git_dir.join(symbolic_ref);
            let shared_ref = common_dir.join(symbolic_ref);
            let next_contents = fs::read_to_string(&local_ref)
                .or_else(|_| fs::read_to_string(&shared_ref))
                .ok();
            candidates.push(local_ref);
            candidates.push(shared_ref);
            match next_contents {
                Some(contents) => current = contents,
                None => break,
            }
        }
    }

    let mut emitted = BTreeSet::new();
    for path in candidates {
        if path.is_file() {
            let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if emitted.insert(canonical) {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
    }
}

fn main() {
    built::write_built_file().expect("Failed to acquire build-time information");

    println!("cargo:rerun-if-changed=build.rs");
    let manifest_dir = env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    emit_git_rerun_paths(&manifest_dir);
}
