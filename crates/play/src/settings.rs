//! The player's defaults in `<home>/settings.toml`: the `[window]` and
//! `[draw]` keys a game's `run.toml` can override, and the launcher's own
//! `[launcher]` keys, which games skip. A save changes only the key that
//! changed: other keys, comments and layout are kept.

use std::path::Path;
use toml_edit::{DocumentMut, Item};

pub enum Kind {
    /// The default.
    Bool(bool),
    /// The values offered, smallest first, the default, and whether the game
    /// takes only these values (it turns anything else off).
    Int(&'static [i64], i64, bool),
    /// A folder the player picks; unset by default. The text is the
    /// picker's title.
    Folder(&'static str),
}

pub struct Field {
    pub table: &'static str,
    pub key: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    pub kind: Kind,
}

/// Each default is what the game uses when the key is missing.
pub const FIELDS: [Field; 9] = [
    Field {
        table: "window",
        key: "width",
        label: "Window width",
        help: "Width of the game window in pixels when it is not full screen.",
        kind: Kind::Int(&[960, 1280, 1600, 1920, 2560, 3840], 1280, false),
    },
    Field {
        table: "window",
        key: "height",
        label: "Window height",
        help: "Height of the game window in pixels when it is not full screen.",
        kind: Kind::Int(&[540, 720, 900, 1080, 1440, 2160], 720, false),
    },
    Field {
        table: "window",
        key: "fullscreen",
        label: "Full screen",
        help: "Start games full screen (borderless; the monitor keeps its refresh rate).",
        kind: Kind::Bool(false),
    },
    Field {
        table: "window",
        key: "refresh",
        label: "Frame rate",
        help: "Frames a second the game aims for. Only 60 works for now; 120 and 165 come later.",
        kind: Kind::Int(&[60, 120, 165], 60, false),
    },
    Field {
        table: "draw",
        key: "aniso",
        label: "Anisotropic filter",
        help: "Texture sharpness at steep angles, at least this much. 1 keeps the game's own, 16 is sharpest.",
        kind: Kind::Int(&[1, 2, 4, 8, 16], 1, true),
    },
    Field {
        table: "draw",
        key: "force_linear",
        label: "Force linear filter",
        help: "Smooth every texture, even ones the game draws with sharp pixels.",
        kind: Kind::Bool(false),
    },
    Field {
        table: "draw",
        key: "scale",
        label: "Render scale",
        help: "Draw at this many times the console's resolution. Higher is sharper and slower.",
        kind: Kind::Int(&[1, 2, 3, 4], 1, false),
    },
    Field {
        table: "draw",
        key: "distance_blur",
        label: "Distance blur",
        help: "The game's blur of far scenery. Off keeps it sharp, in games whose blur is known.",
        kind: Kind::Bool(true),
    },
    Field {
        table: "launcher",
        key: "discs",
        label: "Game discs folder",
        help: "Where your game discs and disc images sit. Press A (Enter) or click to pick the folder.",
        kind: Kind::Folder("Choose the folder your game discs sit in"),
    },
];

/// The first line of a TOML error and its reason, without the source snippet.
fn toml_error(e: &toml_edit::TomlError) -> String {
    let text = e.to_string();
    let mut parts = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.contains('|'));
    let first = parts.next().unwrap_or("");
    match parts.next() {
        Some(why) => format!("{first}: {why}"),
        None => first.into(),
    }
}

#[derive(Clone, Debug, Default)]
pub struct Settings(pub DocumentMut);

impl Settings {
    /// A missing file is all defaults. Errors say what is wrong, not where
    /// the file is (the Settings page shows that).
    pub fn load(path: &Path) -> Result<Settings, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => text
                .parse::<DocumentMut>()
                .map(Settings)
                .map_err(|e| toml_error(&e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Writes a new file and renames it over the old one, so a crash part
    /// way leaves the old file whole.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if std::fs::metadata(path).is_ok_and(|m| m.permissions().readonly()) {
            return Err("the file is read-only".into());
        }
        let tmp = path.with_extension("toml.new");
        let r = std::fs::write(&tmp, self.0.to_string()).and_then(|()| std::fs::rename(&tmp, path));
        if r.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        r.map_err(|e| e.to_string())
    }

    fn get(&self, f: &Field) -> Option<&Item> {
        self.0.get(f.table)?.as_table_like()?.get(f.key)
    }

    /// The value the game uses, by the host's rules (a flag is true or false,
    /// a number is a whole number above 0), and whether the file's value, if
    /// it has one, is taken. A value the game does not take gives the default.
    fn value(&self, i: usize) -> (i64, bool) {
        let f = &FIELDS[i];
        let (d, got) = match f.kind {
            Kind::Bool(d) => (d as i64, self.get(f).map(|v| v.as_bool().map(i64::from))),
            Kind::Int(choices, d, only) => {
                let ok =
                    |v: &i64| (1..=u32::MAX as i64).contains(v) && (!only || choices.contains(v));
                (d, self.get(f).map(|v| v.as_integer().filter(ok)))
            }
            // Not a number: only whether the file's value is text matters.
            Kind::Folder(_) => (0, self.get(f).map(|v| v.as_str().map(|_| 0))),
        };
        match got {
            None => (d, true),
            Some(Some(v)) => (v, true),
            Some(None) => (d, false),
        }
    }

    pub fn int(&self, i: usize) -> i64 {
        self.value(i).0
    }

    /// False when settings.toml has a value for field `i` that the game does
    /// not take (it uses the default instead).
    pub fn valid(&self, i: usize) -> bool {
        self.value(i).1
    }

    /// The value as the Settings page shows it; a folder by its own name.
    pub fn show(&self, i: usize) -> String {
        match FIELDS[i].kind {
            Kind::Bool(_) => if self.int(i) != 0 { "On" } else { "Off" }.into(),
            Kind::Int(..) => self.int(i).to_string(),
            Kind::Folder(_) => match self.folder(i) {
                // Split by hand: the path is a Windows one on any system.
                Some(p) => {
                    let seps = ['\\', '/'];
                    let name = p.trim_end_matches(seps).rsplit(seps).next();
                    name.filter(|n| !n.is_empty()).unwrap_or(p).into()
                }
                None => "Not set".into(),
            },
        }
    }

    /// Folder field `i`'s path, when it is set.
    pub fn folder(&self, i: usize) -> Option<&str> {
        let f = &FIELDS[i];
        matches!(f.kind, Kind::Folder(_))
            .then(|| self.get(f)?.as_str())
            .flatten()
            .filter(|p| !p.is_empty())
    }

    /// Sets folder field `i` to `path`.
    pub fn set_folder(&mut self, i: usize, path: &str) {
        if matches!(FIELDS[i].kind, Kind::Folder(_)) {
            self.put(&FIELDS[i], path.into());
        }
    }

    /// Moves field `i` one value up (`dir` > 0) or down, wrapping round at
    /// either end so a single button reaches every value; a bool flips. A
    /// folder does not step: it is picked ([`Settings::set_folder`]).
    pub fn step(&mut self, i: usize, dir: i32) {
        let f = &FIELDS[i];
        let v: toml_edit::Value = match f.kind {
            Kind::Bool(_) => (self.int(i) == 0).into(),
            Kind::Int(choices, ..) => {
                let cur = self.int(i);
                let next = if dir > 0 {
                    let up = choices.iter().copied().find(|&c| c > cur);
                    up.unwrap_or(choices[0])
                } else {
                    let down = choices.iter().rev().copied().find(|&c| c < cur);
                    down.unwrap_or(choices[choices.len() - 1])
                };
                next.into()
            }
            Kind::Folder(_) => return,
        };
        self.put(f, v);
    }

    /// Writes `v` as field `f`, making its table if needed.
    fn put(&mut self, f: &Field, v: toml_edit::Value) {
        let root = self.0.as_table_mut();
        if !root.get(f.table).is_some_and(Item::is_table_like) {
            root.insert(f.table, toml_edit::table());
        }
        let Some(t) = root.get_mut(f.table).and_then(Item::as_table_like_mut) else {
            return;
        };
        // Keep a comment after the old value.
        match t.get_mut(f.key).and_then(Item::as_value_mut) {
            Some(old) => {
                let decor = old.decor().clone();
                *old = v;
                *old.decor_mut() = decor;
            }
            None => {
                t.insert(f.key, Item::Value(v));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_field_reaches_every_value_both_ways() {
        for (i, f) in FIELDS.iter().enumerate() {
            let n = match f.kind {
                Kind::Bool(_) => 2,
                Kind::Int(c, ..) => c.len(),
                Kind::Folder(_) => continue,
            };
            for dir in [1, -1] {
                let mut s = Settings::default();
                let mut seen = std::collections::BTreeSet::new();
                for _ in 0..n {
                    s.step(i, dir);
                    seen.insert(s.show(i));
                }
                assert_eq!(seen.len(), n, "{} dir {dir}", f.key);
                // n steps in one direction come back to the start.
                assert_eq!(s.show(i), Settings::default().show(i), "{}", f.key);
            }
        }
    }

    #[test]
    fn defaults_steps_and_unknown_keys() {
        let mut s = Settings::default();
        assert_eq!(s.show(0), "1280");
        assert_eq!(s.show(2), "Off");
        // A missing key keeps the game's own anisotropy.
        assert_eq!(s.show(4), "1");
        s.step(0, 1);
        assert_eq!(s.int(0), 1600);
        s.step(0, -1);
        s.step(0, -1);
        assert_eq!(s.int(0), 960);
        s.step(0, -1);
        assert_eq!(s.int(0), 3840, "wraps from the smallest to the largest");
        s.step(0, 1);
        assert_eq!(s.int(0), 960, "and back");
        s.step(2, 1);
        assert_eq!(s.show(2), "On");
        s.step(2, -1);
        assert_eq!(s.show(2), "Off");

        // A value not offered steps to its neighbour; other keys survive.
        let dir = crate::tests::temp("settings");
        let path = dir.join("settings.toml");
        std::fs::write(
            &path,
            "[window]\nwidth = 1000\nmine = 'kept'\n[other]\nx = 1\n",
        )
        .unwrap();
        let mut s = Settings::load(&path).unwrap();
        s.step(0, 1);
        assert_eq!(s.int(0), 1280);
        s.save(&path).unwrap();
        let back = Settings::load(&path).unwrap();
        assert_eq!(back.int(0), 1280);
        assert_eq!(back.0["window"]["mine"].as_str(), Some("kept"));
        assert_eq!(back.0["other"]["x"].as_integer(), Some(1));
        assert!(Settings::load(&dir.join("missing.toml"))
            .unwrap()
            .0
            .is_empty());
    }

    /// A save keeps the player's comments, key order and layout.
    #[test]
    fn save_keeps_comments_and_order() {
        let dir = crate::tests::temp("settings-keep");
        let path = dir.join("settings.toml");
        let text = "# my notes\ntop = 1\n[window]\nwidth = 1920 # wide\n\
                    fullscreen = false\n[draw]\nscale = 2\n[zzz]\nq = 'x'\n";
        std::fs::write(&path, text).unwrap();
        let mut s = Settings::load(&path).unwrap();
        s.step(2, 1);
        s.step(0, 1);
        s.save(&path).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            text.replace("1920", "2560")
                .replace("fullscreen = false", "fullscreen = true")
        );
        assert!(!dir.join("settings.toml.new").exists());
        // A new key goes into its table.
        s.step(3, 1);
        assert!(s
            .0
            .to_string()
            .contains("[window]\nwidth = 2560 # wide\nfullscreen = true\nrefresh = 120\n"));
    }

    /// The page shows what the game uses: a value the host does not take
    /// shows the default and is marked.
    #[test]
    fn values_the_game_does_not_take() {
        let load = |text: &str| Settings(text.parse().unwrap());
        let s = load(
            "[window]\nfullscreen = 1\nwidth = 'wide'\nheight = 0\nrefresh = 75\n\
             [draw]\naniso = 3\nforce_linear = 'yes'\nscale = 2.5\n",
        );
        for (i, shown) in [
            (0, "1280"),
            (1, "720"),
            (2, "Off"),
            (4, "1"),
            (5, "Off"),
            (6, "1"),
        ] {
            assert_eq!((s.show(i), s.valid(i)), (shown.into(), false), "{i}");
        }
        // 75 is not offered, but the game takes it.
        assert_eq!((s.show(3), s.valid(3)), ("75".into(), true));
        let s = load("[window]\nfullscreen = true\n[draw]\naniso = 8\n");
        assert_eq!((s.show(2), s.valid(2)), ("On".into(), true));
        assert_eq!((s.show(4), s.valid(4)), ("8".into(), true));
        assert!(Settings::default().valid(0));
    }

    /// The discs folder: unset at first, shown by its name, never stepped,
    /// and saved into `[launcher]` next to what the player wrote there.
    #[test]
    fn folder_field() {
        let i = FIELDS
            .iter()
            .position(|f| matches!(f.kind, Kind::Folder(_)))
            .unwrap();
        let mut s = Settings::default();
        assert_eq!(
            (s.show(i), s.folder(i), s.valid(i)),
            ("Not set".into(), None, true)
        );
        s.step(i, 1);
        assert!(s.0.is_empty(), "a folder does not step");
        s.set_folder(i, "D:\\Games\\Discs\\");
        assert_eq!(s.show(i), "Discs");
        assert_eq!(s.folder(i), Some("D:\\Games\\Discs\\"));
        s.set_folder(i, "D:\\");
        assert_eq!(s.show(i), "D:");
        // set_folder leaves other fields alone.
        s.set_folder(0, "x");
        assert!(s.0.get("window").is_none(), "{}", s.0);

        let dir = crate::tests::temp("settings-folder");
        let path = dir.join("settings.toml");
        std::fs::write(&path, "[launcher]\ndiscs = 'C:\\old' # mine\nown = 1\n").unwrap();
        let mut s = Settings::load(&path).unwrap();
        assert_eq!(s.show(i), "old");
        s.set_folder(i, "E:\\new");
        s.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.ends_with(" # mine\nown = 1\n"), "{text}");
        assert_eq!(Settings::load(&path).unwrap().folder(i), Some("E:\\new"));
        // Not text, or empty: not a folder.
        let s = Settings("[launcher]\ndiscs = 3\n".parse().unwrap());
        assert_eq!((s.show(i), s.valid(i)), ("Not set".into(), false));
        let s = Settings("[launcher]\ndiscs = ''\n".parse().unwrap());
        assert_eq!((s.show(i), s.valid(i)), ("Not set".into(), true));
    }

    #[test]
    fn errors_say_what_is_wrong() {
        let dir = crate::tests::temp("settings-err");
        let path = dir.join("settings.toml");
        std::fs::write(&path, "[window]\nwidth = 1920\nheight = \n").unwrap();
        let e = Settings::load(&path).unwrap_err();
        assert!(e.starts_with("TOML parse error at line 3"), "{e}");
        assert!(!e.contains(&*dir.to_string_lossy()), "{e}");
        assert!(!e.contains('\n'), "{e}");

        // A read-only file is not changed, and says why.
        std::fs::write(&path, "[window]\nwidth = 1280\n").unwrap();
        let mut p = std::fs::metadata(&path).unwrap().permissions();
        p.set_readonly(true);
        std::fs::set_permissions(&path, p.clone()).unwrap();
        let mut s = Settings::load(&path).unwrap();
        s.step(0, 1);
        assert_eq!(s.save(&path).unwrap_err(), "the file is read-only");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[window]\nwidth = 1280\n"
        );
        #[allow(clippy::permissions_set_readonly_false)]
        p.set_readonly(false);
        std::fs::set_permissions(&path, p).unwrap();
    }
}
