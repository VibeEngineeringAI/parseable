// SPDX-License-Identifier: AGPL-3.0-or-later
//! Lightweight Git SHA resolution for `build.rs` (zero external dependencies).
//!
//! Debug builds default to `"dev"` without touching `.git` so local commits,
//! rebases, and branch switches never force a full crate rebuild. Explicit
//! `VERGEN_GIT_SHA` overrides (e.g. Docker/CI builds) always take precedence.
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Debug, PartialEq, Eq)]
pub struct GitShaResolution {
    pub sha: String,
    pub rerun_paths: Vec<PathBuf>,
}

pub fn resolve(env_sha: Option<&str>, debug: bool) -> GitShaResolution {
    if let Some(sha) = env_sha.map(str::trim).filter(|s| !s.is_empty()) {
        return GitShaResolution {
            sha: sha.to_string(),
            rerun_paths: Vec::new(),
        };
    }

    if debug {
        return GitShaResolution {
            sha: "dev".to_string(),
            rerun_paths: Vec::new(),
        };
    }

    let sha =
        git_output(&["rev-parse", "--short", "HEAD"]).unwrap_or_else(|| "unknown".to_string());
    let rerun_paths = collect_git_watch_paths(|rel| {
        git_output(&["rev-parse", "--git-path", rel]).map(PathBuf::from)
    });
    GitShaResolution { sha, rerun_paths }
}

fn git_output(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn parse_symbolic_ref(head_contents: &str) -> Option<&str> {
    let rest = head_contents.trim().strip_prefix("ref:")?;
    let target = rest.trim();
    if target.is_empty() {
        None
    } else {
        Some(target)
    }
}

fn push_unique(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.contains(&path) {
        paths.push(path);
    }
}

fn collect_git_watch_paths<F>(mut git_path: F) -> Vec<PathBuf>
where
    F: FnMut(&str) -> Option<PathBuf>,
{
    const MAX_SYMREF_DEPTH: usize = 8;

    let mut paths = Vec::new();

    // Reftable repositories store refs in reftable/tables.list (HEAD is a stub).
    if let Some(tables_list) = git_path("reftable/tables.list")
        && tables_list.exists()
    {
        push_unique(&mut paths, tables_list);
    }

    let Some(mut cur_path) = git_path("HEAD") else {
        return paths;
    };
    if !cur_path.exists() {
        return paths;
    }
    push_unique(&mut paths, cur_path.clone());

    for _ in 0..MAX_SYMREF_DEPTH {
        let Ok(contents) = fs::read_to_string(&cur_path) else {
            break;
        };
        let Some(symref) = parse_symbolic_ref(&contents) else {
            break;
        };
        let Some(next_path) = git_path(symref) else {
            break;
        };
        if next_path.exists() {
            let already_seen = paths.contains(&next_path);
            push_unique(&mut paths, next_path.clone());
            if already_seen {
                break;
            }
            cur_path = next_path;
        } else {
            // Packed ref: watch packed-refs and the loose ref's existing ancestor
            // directory so creating the loose ref file triggers a rerun without
            // emitting a non-existent path (which Cargo would rerun every build).
            if let Some(packed) = git_path("packed-refs")
                && packed.exists()
            {
                push_unique(&mut paths, packed);
            }
            if let Some(existing_dir) = existing_ancestor_dir(&next_path) {
                push_unique(&mut paths, existing_dir);
            }
            break;
        }
    }

    paths
}

fn existing_ancestor_dir(path: &Path) -> Option<PathBuf> {
    let mut cur = path.parent();
    while let Some(dir) = cur {
        if dir.is_dir() {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_env_sha_overrides_both_debug_and_release() {
        let dbg = resolve(Some("  abc123def  "), true);
        assert_eq!(dbg.sha, "abc123def");
        assert!(dbg.rerun_paths.is_empty());

        let rel = resolve(Some("deadbeef"), false);
        assert_eq!(rel.sha, "deadbeef");
        assert!(rel.rerun_paths.is_empty());
    }

    #[test]
    fn debug_without_env_uses_static_dev_sha_and_no_git_watches() {
        assert_eq!(
            resolve(None, true),
            GitShaResolution {
                sha: "dev".to_string(),
                rerun_paths: Vec::new(),
            }
        );
        assert_eq!(
            resolve(Some("   "), true),
            GitShaResolution {
                sha: "dev".to_string(),
                rerun_paths: Vec::new(),
            }
        );
    }

    #[test]
    fn parse_symbolic_ref_handles_symref_and_detached_head() {
        assert_eq!(
            parse_symbolic_ref("ref: refs/heads/main\n"),
            Some("refs/heads/main")
        );
        assert_eq!(
            parse_symbolic_ref("ref:   refs/heads/feat/fast-builds\r\n"),
            Some("refs/heads/feat/fast-builds")
        );
        assert_eq!(
            parse_symbolic_ref("44c8a166f1234567890abcdef1234567890abcde\n"),
            None
        );
        assert_eq!(parse_symbolic_ref("ref:   \n"), None);
    }

    #[test]
    fn collect_git_watch_paths_handles_detached_loose_chained_packed_and_reftable() {
        let root =
            std::env::temp_dir().join(format!("parseable-git-sha-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("refs/heads")).unwrap();

        // 1. Detached HEAD: only watches HEAD.
        fs::write(
            root.join("HEAD"),
            "44c8a166f1234567890abcdef1234567890abcde\n",
        )
        .unwrap();
        let detached = collect_git_watch_paths(|rel| Some(root.join(rel)));
        assert_eq!(detached, vec![root.join("HEAD")]);

        // 2. Existing loose ref: watches HEAD and the loose ref file.
        fs::write(root.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(
            root.join("refs/heads/main"),
            "44c8a166f1234567890abcdef1234567890abcde\n",
        )
        .unwrap();
        let loose = collect_git_watch_paths(|rel| Some(root.join(rel)));
        assert_eq!(loose, vec![root.join("HEAD"), root.join("refs/heads/main")]);

        // 3. Chained symbolic refs: watches HEAD, intermediate alias, and terminal branch.
        fs::write(root.join("HEAD"), "ref: refs/heads/alias\n").unwrap();
        fs::write(root.join("refs/heads/alias"), "ref: refs/heads/main\n").unwrap();
        let chained = collect_git_watch_paths(|rel| Some(root.join(rel)));
        assert_eq!(
            chained,
            vec![
                root.join("HEAD"),
                root.join("refs/heads/alias"),
                root.join("refs/heads/main"),
            ]
        );

        // 4. Symbolic ref cycle terminates cleanly without duplicates.
        fs::write(root.join("refs/heads/main"), "ref: refs/heads/alias\n").unwrap();
        let cyclic = collect_git_watch_paths(|rel| Some(root.join(rel)));
        assert_eq!(
            cyclic,
            vec![
                root.join("HEAD"),
                root.join("refs/heads/alias"),
                root.join("refs/heads/main"),
            ]
        );

        // 5. Packed ref (loose ref absent): watches HEAD, packed-refs, and existing parent dir.
        fs::write(root.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::remove_file(root.join("refs/heads/main")).unwrap();
        fs::remove_file(root.join("refs/heads/alias")).unwrap();
        fs::write(
            root.join("packed-refs"),
            "44c8a166f1234567890abcdef1234567890abcde refs/heads/main\n",
        )
        .unwrap();
        let packed = collect_git_watch_paths(|rel| Some(root.join(rel)));
        assert_eq!(
            packed,
            vec![
                root.join("HEAD"),
                root.join("packed-refs"),
                root.join("refs/heads"),
            ]
        );
        assert!(packed.iter().all(|p| p.exists()));

        // 6. Reftable repository: watches reftable/tables.list as well.
        fs::create_dir_all(root.join("reftable")).unwrap();
        fs::write(root.join("reftable/tables.list"), "0x00000001.ref\n").unwrap();
        let reftable = collect_git_watch_paths(|rel| Some(root.join(rel)));
        assert!(reftable.contains(&root.join("reftable/tables.list")));
        assert!(reftable.contains(&root.join("HEAD")));

        fs::remove_dir_all(&root).unwrap();
    }
}
