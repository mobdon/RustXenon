//! `xenon-play`: the launcher's headless part. Finds built game folders,
//! keeps the recent list, builds the game's command line, edits the player's
//! default settings, lists the mods folder, and draws the launcher screen
//! into a pixel buffer.
//!
//! On-disk layout, all under the launcher's home folder:
//!
//! ```text
//! rustxenon-play.exe        the launcher
//! settings.toml             player defaults ([window], [draw]) and the
//!                           launcher's own [launcher] keys
//! recent.txt                one built game folder per line, newest first
//! games/<sha256>/game.exe   a built game program
//! games/<sha256>/run.toml   its run settings (title, exe, game, update, data)
//! games/<sha256>/icon.png   its icon, stored from its executable (or the player's own)
//! mods/                     one folder or file per mod (not loaded into games yet)
//! ```

pub mod draw;
mod font;
pub mod gate;
#[cfg(windows)]
pub mod job;
#[cfg(windows)]
pub mod pick;
pub mod settings;
pub mod title;

use serde::Deserialize;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Time between launcher frames: about 30 a second for the pulse.
pub const FRAME_GAP: Duration = Duration::from_millis(33);
/// Time between frames while a game runs: the window sits behind the game,
/// so a frame only has to notice the game ending.
pub const FRAME_GAP_RUNNING: Duration = Duration::from_millis(1000);

/// Whether the launcher draws a frame now, and when the next one is due.
/// `due` is when this one was due; an input event makes it due at once.
/// Only a due frame may ask for a redraw: winit wakes the loop at once on a
/// redraw request, so asking on every wake keeps the launcher busy on a core.
pub fn next_frame(now: Instant, due: Instant, running: bool) -> (bool, Instant) {
    if now < due {
        return (false, due);
    }
    let gap = if running {
        FRAME_GAP_RUNNING
    } else {
        FRAME_GAP
    };
    (true, now + gap)
}

/// Most folders kept in `recent.txt`.
pub const RECENT_MAX: usize = 20;

/// One built game folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Game {
    pub dir: PathBuf,
    pub title: String,
    pub exe: String,
    pub game: String,
    pub update: Option<String>,
    pub data: Option<String>,
    /// Listed in `recent.txt`.
    pub recent: bool,
    /// The title's own icon, from its executable.
    pub icon: Option<title::Icon>,
}

/// The `run.toml` keys the launcher reads; the rest are the game's.
#[derive(Deserialize)]
struct RunToml {
    title: Option<String>,
    exe: String,
    game: String,
    update: Option<String>,
    data: Option<String>,
}

/// The game's icon, stored in its folder.
pub const ICON_FILE: &str = "icon.png";

/// Reads a built game folder, or says why it is not one (without the path:
/// the caller names the folder as it fits).
pub fn load_game(dir: &Path) -> Result<Game, String> {
    if !dir.is_dir() {
        return Err("no such folder".into());
    }
    if !dir.join("game.exe").is_file() {
        return Err("no game.exe in it".into());
    }
    let text = std::fs::read_to_string(dir.join("run.toml")).map_err(|_| "no run.toml in it")?;
    let r: RunToml = toml::from_str(&text).map_err(|e| {
        let first = e.to_string();
        let first = first.lines().next().unwrap_or("").to_string();
        format!("run.toml: {first}")
    })?;
    // The game starts in its folder, so a relative exe is under it.
    let own = title::read(&dir.join(&r.exe)).unwrap_or_default();
    // A stored icon wins (the player may put their own picture there); else
    // the executable's is stored for next time. A failed store only means
    // it is read from the executable again.
    let stored = dir.join(ICON_FILE);
    let png = std::fs::read(&stored).ok().or_else(|| {
        let b = own.icon?;
        let _ = std::fs::write(&stored, &b);
        Some(b)
    });
    let icon = png.as_deref().and_then(title::decode_png);
    let chosen = r.title.filter(|t| !t.trim().is_empty());
    let title = chosen.or(own.name).unwrap_or_else(|| {
        // No title chosen or in the executable: the unpacked game folder's name.
        // Split by hand: run.toml holds Windows paths on any system.
        let seps = ['\\', '/'];
        let name = r.game.trim_end_matches(seps).rsplit(seps).next();
        match name.filter(|n| !n.is_empty() && !n.ends_with(':')) {
            Some(n) => n.to_string(),
            None => dir
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
        }
    });
    Ok(Game {
        dir: dir.to_path_buf(),
        title,
        exe: r.exe,
        game: r.game,
        update: r.update,
        data: r.data,
        recent: false,
        icon,
    })
}

/// Every built game folder under `<home>/games`.
pub fn discover(home: &Path) -> Vec<Game> {
    let Ok(rd) = std::fs::read_dir(home.join("games")) else {
        return Vec::new();
    };
    rd.flatten()
        .filter_map(|e| load_game(&e.path()).ok())
        .collect()
}

/// The mods folder under home.
pub const MODS_DIR: &str = "mods";

/// A file of this name in a mod's folder switches the mod off. Games read
/// it too (`MOD_OFF` in crates/host's cheat menu).
pub const MOD_OFF: &str = "disabled";

/// One entry of the mods folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mod {
    pub name: String,
    /// A folder; else a file, such as an archive not unpacked yet.
    pub folder: bool,
    /// A folder without the [`MOD_OFF`] file: games that know it load it.
    pub on: bool,
}

/// The entries of `<home>/mods` by name, making the folder first so the
/// player finds it there.
pub fn mods(home: &Path) -> std::io::Result<Vec<Mod>> {
    let dir = home.join(MODS_DIR);
    std::fs::create_dir_all(&dir)?;
    let mut out: Vec<Mod> = std::fs::read_dir(&dir)?
        .flatten()
        .map(|e| {
            let folder = e.file_type().is_ok_and(|t| t.is_dir());
            Mod {
                name: e.file_name().to_string_lossy().into_owned(),
                folder,
                on: folder && !e.path().join(MOD_OFF).exists(),
            }
        })
        .collect();
    out.sort_by_cached_key(|m| (m.name.to_lowercase(), m.name.clone()));
    Ok(out)
}

/// Switches the mod folder `name` on or off by removing or making its
/// [`MOD_OFF`] file.
pub fn set_mod_on(home: &Path, name: &str, on: bool) -> std::io::Result<()> {
    let off = home.join(MODS_DIR).join(name).join(MOD_OFF);
    if on {
        match std::fs::remove_file(&off) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    } else {
        std::fs::write(&off, b"")
    }
}

/// A path compared loosely: separators, a trailing separator and letter case
/// ignored. shortcut: case is ignored on every system (Windows is the only
/// one played on), compare exactly if another system ever is.
fn key(p: &Path) -> String {
    p.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}

/// `recent.txt`. Lines that are not built game folders now are kept (the
/// drive may be unplugged): [`merged`] leaves them out. A relative line is
/// under `home`.
pub fn load_recent(home: &Path) -> Vec<PathBuf> {
    let text = std::fs::read_to_string(home.join("recent.txt")).unwrap_or_default();
    let list: Vec<PathBuf> = text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        // A trailing separator would show in the list.
        .map(|l| home.join(l.trim_end_matches(['\\', '/'])))
        .collect();
    dedupe(list)
}

/// The launcher window's first size in logical pixels: 1280x720, or 16:9
/// and smaller so it fits a `screen` of that logical size with room for the
/// title bar and the taskbar.
pub fn window_size(screen: (f64, f64)) -> (f64, f64) {
    let w = (screen.0 * 0.9).min((screen.1 - 120.0) * 16.0 / 9.0);
    let w = w.clamp(MIN_WINDOW.0, 1280.0).round();
    (w, (w * 9.0 / 16.0).round())
}

/// The smallest launcher window, in logical pixels: below this the small
/// text is not readable.
pub const MIN_WINDOW: (f64, f64) = (768.0, 432.0);

fn dedupe(list: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<PathBuf> = list.into_iter().filter(|p| seen.insert(key(p))).collect();
    out.truncate(RECENT_MAX);
    out
}

/// `dir` moved to the front of `list`, once.
pub fn add_recent(list: &[PathBuf], dir: &Path) -> Vec<PathBuf> {
    dedupe(
        std::iter::once(dir.to_path_buf())
            .chain(list.iter().cloned())
            .collect(),
    )
}

pub fn save_recent(home: &Path, list: &[PathBuf]) -> std::io::Result<()> {
    let mut text = String::new();
    for p in list {
        text.push_str(&p.to_string_lossy());
        text.push('\n');
    }
    std::fs::write(home.join("recent.txt"), text)
}

/// The games to list: recent ones first (newest first), then every other
/// folder under `<home>/games` by title.
pub fn merged(home: &Path) -> Vec<Game> {
    let recent = load_recent(home);
    let mut out: Vec<Game> = recent
        .iter()
        .filter_map(|p| load_game(p).ok())
        .map(|g| Game { recent: true, ..g })
        .collect();
    let keys: std::collections::HashSet<String> = recent.iter().map(|p| key(p)).collect();
    let mut rest: Vec<Game> = discover(home)
        .into_iter()
        .filter(|g| !keys.contains(&key(&g.dir)))
        .collect();
    rest.sort_by_cached_key(|g| (g.title.to_lowercase(), key(&g.dir)));
    out.extend(rest);
    out
}

/// The folder a dropped path means: the folder itself, or the folder of a
/// dropped `game.exe` or `run.toml`.
pub fn dropped_folder(p: &Path) -> PathBuf {
    let is_part = p.is_file()
        && p.file_name().is_some_and(|n| {
            let n = n.to_string_lossy().to_lowercase();
            n == "game.exe" || n == "run.toml"
        });
    match p.parent() {
        Some(parent) if is_part => parent.to_path_buf(),
        _ => p.to_path_buf(),
    }
}

/// The game program's arguments: `--window --home <home> --exe <exe>
/// --game <game> [--update <u>] [--data <d>]`.
pub fn args(home: &Path, g: &Game) -> Vec<OsString> {
    let mut a: Vec<OsString> = vec![
        "--window".into(),
        "--home".into(),
        home.into(),
        "--exe".into(),
        (&g.exe).into(),
        "--game".into(),
        (&g.game).into(),
    ];
    for (flag, v) in [("--update", &g.update), ("--data", &g.data)] {
        if let Some(v) = v {
            a.push(flag.into());
            a.push(v.into());
        }
    }
    a
}

/// The game program started from its own folder.
pub fn command(home: &Path, g: &Game) -> std::process::Command {
    let mut c = std::process::Command::new(g.dir.join("game.exe"));
    c.args(args(home, g)).current_dir(&g.dir);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // No console window flashing up if the game is a console program.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // Above other programs: a burst of work elsewhere on the PC (an
        // indexer taking every core for a second) otherwise starves the
        // game's threads, and frames and sound stall for 100 ms or more.
        const ABOVE_NORMAL_PRIORITY_CLASS: u32 = 0x0000_8000;
        c.creation_flags(CREATE_NO_WINDOW | ABOVE_NORMAL_PRIORITY_CLASS);
    }
    c
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A fresh empty folder under the system temp folder.
    pub fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xenon-play-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    pub fn make_game(dir: &Path, run: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("game.exe"), b"").unwrap();
        std::fs::write(dir.join("run.toml"), run).unwrap();
    }

    #[test]
    fn a_frame_is_drawn_only_when_due() {
        let t = Instant::now();
        let later = t + Duration::from_millis(5);
        // A wake before the frame is due draws nothing and keeps the time.
        assert_eq!(next_frame(t, later, false), (false, later));
        assert_eq!(next_frame(t, later, true), (false, later));
        // A due frame draws, and the next one waits a whole gap.
        assert_eq!(next_frame(later, t, false), (true, later + FRAME_GAP));
        assert_eq!(next_frame(t, t, true), (true, t + FRAME_GAP_RUNNING));
    }

    #[test]
    fn reads_run_toml() {
        let home = temp("read");
        let d = home.join("games").join("aa");
        make_game(
            &d,
            "title = \"Test Game One\"\nexe = 'C:\\x\\a.xex'\ngame = 'C:\\x\\Unpacked'\n\
             data = 'D'\n[window]\nwidth = 1280\n",
        );
        let g = load_game(&d).unwrap();
        assert_eq!(g.title, "Test Game One");
        assert_eq!(g.exe, "C:\\x\\a.xex");
        assert_eq!((g.update, g.data.as_deref()), (None, Some("D")));
        // No title: the game folder's name.
        make_game(&d, "exe = 'a'\ngame = 'C:\\y\\Folder Name'\n");
        assert_eq!(load_game(&d).unwrap().title, "Folder Name");
        // Missing keys and missing files say why.
        make_game(&d, "title = 'x'\n");
        assert!(load_game(&d).unwrap_err().contains("run.toml"));
        std::fs::remove_file(d.join("game.exe")).unwrap();
        assert!(load_game(&d).unwrap_err().contains("game.exe"));
        assert!(load_game(&home.join("nope"))
            .unwrap_err()
            .contains("no such folder"));
    }

    /// With no title in run.toml, the executable's own name and icon.
    #[test]
    fn title_from_the_executable() {
        let home = temp("own-title");
        let d = home.join("games").join("aa");
        make_game(&d, "exe = 'a.xex'\ngame = 'C:\\y\\Folder'\n");
        let png = title::tests::png_bytes(4, 4);
        let x = title::tests::xex(&title::tests::xdbf("Own Name", &png), false);
        std::fs::write(d.join("a.xex"), x).unwrap();
        let g = load_game(&d).unwrap();
        assert_eq!(g.title, "Own Name");
        assert_eq!(g.icon.map(|i| (i.w, i.h)), Some((4, 4)));
        // A title in run.toml still wins; the icon stays.
        make_game(&d, "title = 'Mine'\nexe = 'a.xex'\ngame = 'g'\n");
        // make_game rewrote game.exe; the executable is still there.
        assert!(d.join("a.xex").is_file());
        let g = load_game(&d).unwrap();
        assert_eq!((g.title.as_str(), g.icon.is_some()), ("Mine", true));
        // The icon was stored, and the stored one is used even with the
        // executable gone; the player's own picture there wins.
        assert_eq!(std::fs::read(d.join(ICON_FILE)).unwrap(), png);
        std::fs::remove_file(d.join("a.xex")).unwrap();
        let g = load_game(&d).unwrap();
        assert_eq!(g.icon.map(|i| (i.w, i.h)), Some((4, 4)));
        std::fs::write(d.join(ICON_FILE), title::tests::png_bytes(2, 3)).unwrap();
        let g = load_game(&d).unwrap();
        assert_eq!(g.icon.map(|i| (i.w, i.h)), Some((2, 3)));
    }

    #[test]
    fn recent_and_merged() {
        let home = temp("merge");
        let g = home.join("games");
        make_game(&g.join("1"), "title='Zeta'\nexe='e'\ngame='g'\n");
        make_game(&g.join("2"), "title='alpha'\nexe='e'\ngame='g'\n");
        make_game(&g.join("3"), "title='Mid'\nexe='e'\ngame='g'\n");
        let elsewhere = home.join("dropped");
        make_game(&elsewhere, "title='Dropped'\nexe='e'\ngame='g'\n");
        std::fs::create_dir_all(g.join("not-a-game")).unwrap();

        // Add to front, dedupe (loosely: case and trailing separator).
        let r = add_recent(&[], &g.join("1"));
        let r = add_recent(&r, &elsewhere);
        // Case differs only where the file system ignores it.
        let one = g.join("1").to_string_lossy().into_owned();
        let one = if cfg!(windows) {
            one.to_uppercase()
        } else {
            one
        };
        let same = PathBuf::from(format!("{one}{}", std::path::MAIN_SEPARATOR));
        let r = add_recent(&r, &same);
        assert_eq!(r, [same.clone(), elsewhere.clone()]);
        // A line that is not a game now is kept (its drive may be
        // unplugged), but not listed.
        let mut lines = r.clone();
        lines.push(home.join("gone"));
        save_recent(&home, &lines).unwrap();
        assert_eq!(load_recent(&home), lines);

        let titles: Vec<_> = merged(&home)
            .into_iter()
            .map(|g| (g.title, g.recent))
            .collect();
        assert_eq!(
            titles,
            [
                ("Zeta".into(), true),
                ("Dropped".into(), true),
                ("alpha".into(), false),
                ("Mid".into(), false)
            ]
        );
        // A byte order mark from a text editor, and a line under home.
        std::fs::write(
            home.join("recent.txt"),
            format!("\u{feff}{}\r\ngames/2\r\n", elsewhere.display()),
        )
        .unwrap();
        assert_eq!(load_recent(&home), [elsewhere.clone(), g.join("2")]);
        // The cap.
        let mut r = Vec::new();
        for i in 0..RECENT_MAX + 5 {
            r = add_recent(&r, Path::new(&format!("C:\\{i}")));
        }
        assert_eq!(r.len(), RECENT_MAX);
        assert_eq!(r[0], Path::new(&format!("C:\\{}", RECENT_MAX + 4)));
    }

    #[test]
    fn window_fits_the_screen() {
        assert_eq!(window_size((2560.0, 1440.0)), (1280.0, 720.0));
        // 100% on 1366x768, 150% on 1920x1080: room for the bars.
        for screen in [(1366.0, 768.0), (1280.0, 720.0)] {
            let (w, h) = window_size(screen);
            assert!(h + 120.0 <= screen.1 && w <= screen.0, "{screen:?}");
            assert_eq!((w * 9.0 / 16.0).round(), h);
        }
        assert_eq!(window_size((320.0, 200.0)), MIN_WINDOW);
    }

    #[test]
    fn command_line() {
        let mut g = Game {
            dir: PathBuf::from("F"),
            title: "t".into(),
            exe: "E x".into(),
            game: "G".into(),
            update: None,
            data: None,
            recent: false,
            icon: None,
        };
        let s = |a: Vec<OsString>| {
            a.into_iter()
                .map(|a| a.into_string().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            s(args(Path::new("H"), &g)),
            ["--window", "--home", "H", "--exe", "E x", "--game", "G"]
        );
        g.update = Some("U".into());
        g.data = Some("D".into());
        assert_eq!(
            s(args(Path::new("H"), &g))[7..],
            ["--update", "U", "--data", "D"]
        );
        let c = command(Path::new("H"), &g);
        assert_eq!(c.get_program(), Path::new("F").join("game.exe"));
    }

    #[test]
    fn mods_folder_made_and_listed() {
        let home = temp("mods");
        assert_eq!(mods(&home).unwrap(), []);
        assert!(home.join(MODS_DIR).is_dir(), "made when missing");
        std::fs::create_dir(home.join(MODS_DIR).join("alpha")).unwrap();
        std::fs::write(home.join(MODS_DIR).join("Beta.zip"), b"").unwrap();
        let m = |name: &str, folder, on| Mod {
            name: name.into(),
            folder,
            on,
        };
        // By name with case ignored: byte order would put "Beta.zip" first.
        assert_eq!(
            mods(&home).unwrap(),
            [m("alpha", true, true), m("Beta.zip", false, false)]
        );
        // Switched off and on again; on twice is fine.
        set_mod_on(&home, "alpha", false).unwrap();
        assert_eq!(mods(&home).unwrap()[0], m("alpha", true, false));
        set_mod_on(&home, "alpha", true).unwrap();
        set_mod_on(&home, "alpha", true).unwrap();
        assert_eq!(mods(&home).unwrap()[0], m("alpha", true, true));
        // A mod that is gone says so.
        assert!(set_mod_on(&home, "gone", false).is_err());
        // A file where the folder goes: says why, makes nothing.
        let home = temp("mods-file");
        std::fs::write(home.join(MODS_DIR), b"").unwrap();
        assert!(mods(&home).is_err());
    }

    #[test]
    fn dropped_paths() {
        let home = temp("drop");
        make_game(&home, "exe='e'\ngame='g'\n");
        assert_eq!(dropped_folder(&home.join("game.exe")), home);
        assert_eq!(dropped_folder(&home.join("run.toml")), home);
        assert_eq!(dropped_folder(&home), home);
    }

    /// The job object tests in `job.rs` exist only on Windows.
    #[cfg(not(windows))]
    #[test]
    fn job_object_tests_skipped_off_windows() {
        eprintln!("note: job object tests skipped: they need Windows");
    }
}
