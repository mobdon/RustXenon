//! Where compiled pipelines are kept between runs: one folder per build
//! under `<root>/builds/`, so a build never loads another build's pipelines
//! (the driver keeps every loaded one in memory, and a rebuild that changes
//! the shaders finds none of them), and the least recently run builds'
//! folders are removed.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Builds whose folders are kept, this one included: one for each build
/// kept side by side to play.
pub const KEPT_BUILDS: usize = 3;

/// The file whose modified time says when a build last ran.
const LAST_RUN: &str = "last-run";

/// The single cache file of the layout before build folders, directly in
/// the root.
const OLD_CACHE_PREFIX: &str = "wgpu_pipeline_cache_";

/// Makes `<root>/builds/<build>`, marks it as run now, and removes saves a
/// crash left half written in it.
pub fn build_dir(root: &Path, build: &str) -> io::Result<PathBuf> {
    let dir = root.join("builds").join(build);
    fs::create_dir_all(&dir)?;
    // Set, not written: truncating an empty file keeps its old time.
    fs::File::create(dir.join(LAST_RUN))?.set_modified(SystemTime::now())?;
    for e in fs::read_dir(&dir)?.flatten() {
        if e.path().extension().is_some_and(|x| x == "tmp") {
            fs::remove_file(e.path())?;
        }
    }
    Ok(dir)
}

/// Removes the folders of all builds but `current` and the `keep - 1` most
/// recently run others, and the old one-file cache in `root`. Returns what
/// could not be removed, for the log: a failed removal never stops a run.
pub fn prune(root: &Path, current: &Path, keep: usize) -> Vec<String> {
    let mut failed = Vec::new();
    let mut remove = |p: &Path, r: io::Result<()>| {
        if let Err(e) = r {
            failed.push(format!("{}: {e}", p.display()));
        }
    };
    let mut others: Vec<(SystemTime, PathBuf)> = fs::read_dir(root.join("builds"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path() != current && e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| (last_run(&e.path()), e.path()))
        .collect();
    others.sort_by_key(|o| std::cmp::Reverse(o.0));
    for (_, old) in others.iter().skip(keep.saturating_sub(1)) {
        remove(old, fs::remove_dir_all(old));
    }
    for e in fs::read_dir(root).into_iter().flatten().flatten() {
        let old = e
            .file_name()
            .to_string_lossy()
            .starts_with(OLD_CACHE_PREFIX);
        if old && e.file_type().is_ok_and(|t| t.is_file()) {
            remove(&e.path(), fs::remove_file(e.path()));
        }
    }
    failed
}

/// When the build in `dir` last ran; never, without its mark.
fn last_run(dir: &Path) -> SystemTime {
    fs::metadata(dir.join(LAST_RUN))
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xenon-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    /// A build folder whose last run was `ago` seconds before now.
    fn ran(root: &Path, build: &str, ago: u64) {
        let dir = build_dir(root, build).unwrap();
        let mark = fs::File::options()
            .write(true)
            .open(dir.join(LAST_RUN))
            .unwrap();
        mark.set_modified(SystemTime::now() - Duration::from_secs(ago))
            .unwrap();
    }

    #[test]
    fn keeps_this_build_and_the_most_recently_run_others() {
        let root = temp("pipeline-dirs-keep");
        ran(&root, "oldest", 400);
        ran(&root, "recent", 100);
        ran(&root, "older", 300);
        ran(&root, "newer", 200);
        let current = build_dir(&root, "this").unwrap();
        assert!(prune(&root, &current, KEPT_BUILDS).is_empty());
        let mut left: Vec<String> = fs::read_dir(root.join("builds"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["newer", "recent", "this"]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_build_run_again_counts_as_recent() {
        let root = temp("pipeline-dirs-again");
        ran(&root, "a", 300);
        ran(&root, "b", 200);
        let current = build_dir(&root, "a").unwrap();
        assert!(prune(&root, &current, 2).is_empty());
        assert!(root.join("builds/a").is_dir());
        assert!(root.join("builds/b").is_dir());
        let current = build_dir(&root, "c").unwrap();
        assert!(prune(&root, &current, 2).is_empty());
        assert!(root.join("builds/a").is_dir(), "a ran after b");
        assert!(!root.join("builds/b").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn removes_half_written_saves_and_the_old_layout_only() {
        let root = temp("pipeline-dirs-old");
        fs::create_dir_all(root.join("builds/x")).unwrap();
        fs::write(root.join("builds/x/cache.1-2.tmp"), b"partial").unwrap();
        fs::write(root.join("builds/x/cache"), b"kept").unwrap();
        fs::write(root.join("wgpu_pipeline_cache_vulkan_1_2-record"), b"old").unwrap();
        fs::create_dir_all(root.join("manifest")).unwrap();
        fs::write(root.join("notes.txt"), b"not ours").unwrap();
        let current = build_dir(&root, "x").unwrap();
        assert!(prune(&root, &current, 1).is_empty());
        assert!(!root.join("builds/x/cache.1-2.tmp").exists());
        assert!(root.join("builds/x/cache").is_file());
        assert!(!root.join("wgpu_pipeline_cache_vulkan_1_2-record").exists());
        assert!(root.join("manifest").is_dir());
        assert!(root.join("notes.txt").is_file());
        fs::remove_dir_all(&root).unwrap();
    }
}
