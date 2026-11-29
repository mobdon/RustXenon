//! Where compiled pipelines are kept between runs: one folder per build
//! under `<root>/builds/`, so a build does not load another build's
//! pipelines (the driver keeps every loaded one in memory, and a rebuild
//! that changes the shaders finds none of them), and the least recently
//! run builds' folders are removed. Rebuilds of one commit's uncommitted
//! changes share its `-dirty` folder.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Builds whose folders are kept, this one included: one for each build
/// kept side by side to play.
pub const KEPT_BUILDS: usize = 3;

/// The file whose modified time says when a build last ran; a folder
/// without it is not one of ours and is never removed.
const LAST_RUN: &str = "last-run";

/// How often a running build marks its folder again ([`mark_run`]).
pub const MARK_EVERY_MS: u32 = 5_000;

/// A folder marked this recently may belong to a running build, and is
/// never pruned: twice [`MARK_EVERY_MS`], for a late tick.
const RUNNING_MS: u32 = 2 * MARK_EVERY_MS;

/// Makes `<root>/builds/<build>` and marks it as run now.
pub fn build_dir(root: &Path, build: &str) -> io::Result<PathBuf> {
    let dir = root.join("builds").join(build);
    fs::create_dir_all(&dir)?;
    mark_run(&dir)?;
    Ok(dir)
}

/// Marks the build folder `dir` as run now. A running build marks it again
/// every [`MARK_EVERY_MS`], so a build started later never prunes the
/// folder of one still running (see [`prune`]).
pub fn mark_run(dir: &Path) -> io::Result<()> {
    // Set, not written: truncating an empty file keeps its old time.
    fs::File::create(dir.join(LAST_RUN))?.set_modified(SystemTime::now())
}

/// Removes the build folders under `root` but `current`, the `keep - 1`
/// most recently run others, and any marked in the last [`RUNNING_MS`].
/// Returns what could not be removed, for the log: a failed removal never
/// stops a run. The single cache file of the layout before build folders
/// stays, for builds from before them.
///
/// Why the window: a running build's mark is up to [`MARK_EVERY_MS`] old,
/// and a build that just quit keeps its last one, which can be newer; so
/// order alone could pick a running build's folder.
pub fn prune(root: &Path, current: &Path, keep: usize) -> Vec<String> {
    let now = SystemTime::now();
    let running = |at: SystemTime| {
        now.duration_since(at)
            .map_or(true, |ago| ago.as_millis() < u128::from(RUNNING_MS))
    };
    let mut others: Vec<(SystemTime, PathBuf)> = fs::read_dir(root.join("builds"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path() != current && e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| Some((last_run(&e.path())?, e.path())))
        .collect();
    others.sort_by_key(|o| std::cmp::Reverse(o.0));
    let old = others.iter().skip(keep.saturating_sub(1));
    old.filter(|(at, _)| !running(*at))
        .filter_map(|(_, dir)| {
            let e = fs::remove_dir_all(dir).err()?;
            Some(format!("{}: {e}", dir.display()))
        })
        .collect()
}

/// When the build in `dir` last ran, or None for a folder without the mark.
fn last_run(dir: &Path) -> Option<SystemTime> {
    fs::metadata(dir.join(LAST_RUN))
        .and_then(|m| m.modified())
        .ok()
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

    fn left(root: &Path) -> Vec<String> {
        let mut left: Vec<String> = fs::read_dir(root.join("builds"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        left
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
        assert_eq!(left(&root), ["newer", "recent", "this"]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_build_run_again_counts_as_recent() {
        let root = temp("pipeline-dirs-again");
        ran(&root, "a", 300);
        ran(&root, "b", 200);
        let current = build_dir(&root, "a").unwrap();
        assert!(prune(&root, &current, 2).is_empty());
        assert_eq!(left(&root), ["a", "b"]);
        let current = build_dir(&root, "c").unwrap();
        assert!(prune(&root, &current, 2).is_empty());
        assert_eq!(left(&root), ["a", "c"], "a ran after b");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_folder_marked_lately_is_kept_past_the_count() {
        let root = temp("pipeline-dirs-running");
        // Still running, last marked 4 s ago; two that quit since, marked
        // later; one that quit long ago.
        ran(&root, "running", 4);
        ran(&root, "quit-1s", 1);
        ran(&root, "quit-2s", 2);
        ran(&root, "old", 300);
        let current = build_dir(&root, "new").unwrap();
        assert!(prune(&root, &current, KEPT_BUILDS).is_empty());
        assert_eq!(left(&root), ["new", "quit-1s", "quit-2s", "running"]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn leaves_what_is_not_a_build_folder() {
        let root = temp("pipeline-dirs-ours");
        ran(&root, "old", 100);
        fs::create_dir_all(root.join("builds/unmarked")).unwrap();
        fs::write(root.join("builds/a-file"), b"not a folder").unwrap();
        let old_layout = root.join("wgpu_pipeline_cache_vulkan_1_2-record");
        fs::write(&old_layout, b"older builds").unwrap();
        fs::create_dir_all(root.join("manifest")).unwrap();
        let current = build_dir(&root, "x").unwrap();
        assert!(prune(&root, &current, 1).is_empty());
        assert_eq!(left(&root), ["a-file", "unmarked", "x"]);
        assert!(old_layout.is_file());
        assert!(root.join("manifest").is_dir());
        fs::remove_dir_all(&root).unwrap();
    }
}
