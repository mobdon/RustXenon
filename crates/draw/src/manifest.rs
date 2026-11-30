//! The pipelines a title asked for, kept between runs so a later run makes
//! them before its draws need them ([`crate::Drawer::set_manifest_dir`]).
//!
//! The manifest file starts with a header line saying how many of the keys
//! after it the last run used; each line after it is one pipeline key, the
//! last run's keys first, and each program's microcode sits once in
//! `shaders/<name>.bin`. The file keeps what the
//! title asked for, not a translation: a later build translates the
//! microcode again, so a translator change needs no invalidation. It holds
//! the title's microcode, so it belongs in the player's data folder, never
//! in the repository or a test fixture.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;

/// The line layout version; a line of another version is skipped.
const VERSION: u32 = 1;

/// One line: the version, the two programs' names and the key.
#[derive(Serialize, Deserialize)]
struct Line<K> {
    v: u32,
    vs: String,
    ps: String,
    key: K,
}

/// The header line: how many key lines after it the last run used, and how
/// many of those it drew with itself (the others it carried over from the
/// run before: see [`uses`]).
#[derive(Serialize, Deserialize)]
struct Header {
    v: u32,
    used: usize,
    drawn: usize,
}

/// The header line for `used` keys, `drawn` of them drawn, without the
/// newline.
pub(crate) fn header(used: usize, drawn: usize) -> String {
    let h = Header {
        v: VERSION,
        used,
        drawn,
    };
    serde_json::to_string(&h).expect("a header always serializes")
}

/// The used and drawn counts, when `line` is a header of this version.
fn parse_header(line: &str) -> Option<(usize, usize)> {
    let h: Header = serde_json::from_str(line).ok()?;
    (h.v == VERSION).then_some((h.used, h.drawn))
}

/// How many keys the last run drew with, and the lines after the header of
/// a manifest file's `text`, each with whether the last run used it: those
/// the header counts (a damaged line among them too). A file from before
/// the header counts every line as used, and drawn.
pub(crate) fn lines(text: &str) -> (usize, impl Iterator<Item = (bool, &str)>) {
    let mut lines = text.lines().peekable();
    let (used, drawn) = (lines.next_if(|l| parse_header(l).is_some()))
        .and_then(parse_header)
        .unwrap_or((usize::MAX, usize::MAX));
    (drawn, lines.enumerate().map(move |(at, l)| (at < used, l)))
}

/// How a save counts a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Use {
    /// This run drew with it.
    Drawn,
    /// The last run used it, and this run has not yet drawn with as many
    /// keys as the last run drew with.
    Carried,
    Unused,
}

/// How a save counts each key, from whether this run drew with it and
/// whether the last run used it, `last_drawn` being how many the last run
/// drew with: a run that ends early does not undo what a whole one used,
/// and a run's keys are carried at most one run on.
pub(crate) fn uses(keys: &[(bool, bool)], last_drawn: usize) -> Vec<Use> {
    let carry = keys.iter().filter(|k| k.0).count() < last_drawn;
    keys.iter()
        .map(|&(now, last)| match (now, carry && last) {
            (true, _) => Use::Drawn,
            (false, true) => Use::Carried,
            (false, false) => Use::Unused,
        })
        .collect()
}

/// A manifest file's header counts (used, drawn) and lines from its keys'
/// `lines`, each with its [`Use`]: drawn, then carried, then the rest, each
/// part in its own order (so a boot's keys stay first), at most `cap` in
/// all. The drawn come first so a warm-up cut short of the whole file (it
/// warms in file order) makes this run's.
pub(crate) fn order<'a>(
    lines: impl Iterator<Item = (&'a str, Use)> + Clone,
    cap: usize,
) -> (usize, usize, Vec<String>) {
    let part = |u: Use| lines.clone().filter(move |l| l.1 == u).map(|l| l.0);
    let out: Vec<String> = (part(Use::Drawn).chain(part(Use::Carried)))
        .chain(part(Use::Unused))
        .take(cap)
        .map(str::to_string)
        .collect();
    let drawn = part(Use::Drawn).count();
    let used = drawn + part(Use::Carried).count();
    (used.min(cap), drawn.min(cap), out)
}

/// Whether `name` has the form [`program_name`] gives: 16 lower-case hex
/// digits, so a name read from the file can never reach another path.
fn is_program_name(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The name of a program's microcode file: FNV-1a over its words, the same
/// across builds and toolchains (the key's program hashes come from std's
/// hasher, which promises neither).
pub(crate) fn program_name(words: &[u32]) -> String {
    format!("{:016x}", fnv1a(words.iter().flat_map(|w| w.to_le_bytes())))
}

/// 64-bit FNV-1a of `bytes`.
fn fnv1a(bytes: impl Iterator<Item = u8>) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    bytes.fold(OFFSET, |h, b| (h ^ u64::from(b)).wrapping_mul(PRIME))
}

/// One manifest line for `key` and its programs' names, without the newline.
pub(crate) fn line<K: Serialize>(key: &K, vs: &str, ps: &str) -> String {
    let l = Line {
        v: VERSION,
        vs: vs.into(),
        ps: ps.into(),
        key,
    };
    serde_json::to_string(&l).expect("a pipeline key always serializes")
}

/// The key and program names of a manifest line, or None for a line of
/// another version or one cut short by a crash.
pub(crate) fn parse<K: DeserializeOwned>(line: &str) -> Option<(K, String, String)> {
    let l: Line<K> = serde_json::from_str(line).ok()?;
    (l.v == VERSION).then_some((l.key, l.vs, l.ps))
}

/// The microcode of program `name` in `shaders`, or None when the file is
/// missing or does not hold the program of that name (cut short).
pub(crate) fn read_program(shaders: &Path, name: &str) -> Option<Arc<[u32]>> {
    if !is_program_name(name) {
        return None;
    }
    let bytes = fs::read(shaders.join(format!("{name}.bin"))).ok()?;
    let words: Arc<[u32]> = (bytes.chunks_exact(4))
        .map(|w| u32::from_le_bytes(w.try_into().unwrap()))
        .collect();
    (bytes.len() % 4 == 0 && program_name(&words) == name).then_some(words)
}

/// Writes `programs` into `shaders`, then replaces `file` with a header
/// for `used` keys, `drawn` of them drawn, and `lines`
/// ([`crate::replace_file`]): a line never names a program that is not on
/// disk.
pub(crate) fn write(
    file: &Path,
    shaders: &Path,
    (used, drawn): (usize, usize),
    lines: &[String],
    programs: &[(String, Arc<[u32]>)],
) -> io::Result<()> {
    for (name, words) in programs {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        fs::write(shaders.join(format!("{name}.bin")), bytes)?;
    }
    let mut text = header(used, drawn);
    text.push('\n');
    for l in lines {
        text.push_str(l);
        text.push('\n');
    }
    crate::replace_file(file, text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Key {
        a: u32,
        b: Option<u16>,
    }

    fn temp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("xenon-manifest-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn program_names_are_fnv_1a_of_the_little_endian_words() {
        // The published 64-bit FNV-1a test values for "" and "a".
        assert_eq!(fnv1a(b"".iter().copied()), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a(b"a".iter().copied()), 0xaf63_dc4c_8601_ec8c);
        let le = fnv1a([0x78, 0x56, 0x34, 0x12].into_iter());
        assert_eq!(program_name(&[0x1234_5678]), format!("{le:016x}"));
        assert_ne!(program_name(&[1, 2]), program_name(&[2, 1]));
    }

    #[test]
    fn a_line_round_trips_and_damaged_or_other_version_lines_are_skipped() {
        let key = Key { a: 7, b: Some(3) };
        let l = line(&key, "vs", "ps");
        assert_eq!(parse::<Key>(&l), Some((key, "vs".into(), "ps".into())));
        assert_eq!(parse::<Key>(&l[..l.len() - 2]), None, "cut short");
        assert_eq!(parse::<Key>(&l.replace("\"v\":1", "\"v\":2")), None);
        assert_eq!(parse::<Key>(""), None);
    }

    #[test]
    fn the_header_counts_the_lines_the_last_run_used() {
        let text = format!("{}\nkey a\n{{damaged\nkey b\n", header(2, 1));
        let (drawn, l) = lines(&text);
        let got: Vec<_> = l.collect();
        assert_eq!(got, [(true, "key a"), (true, "{damaged"), (false, "key b")]);
        assert_eq!(drawn, 1);
        // A file from before the header: every line counts as used.
        let (drawn, l) = lines("key a\nkey b\n");
        let got: Vec<_> = l.collect();
        assert_eq!(got, [(true, "key a"), (true, "key b")]);
        assert_eq!(drawn, usize::MAX);
    }

    #[test]
    fn the_last_run_carries_until_this_run_has_drawn_as_many() {
        use Use::*;
        // This run drew with one key; the last run drew with two.
        let keys = [(true, false), (false, true), (false, true), (false, false)];
        assert_eq!(uses(&keys, 2), [Drawn, Carried, Carried, Unused]);
        // Two drawn now: as many as the last run drew with.
        let keys = [(true, false), (true, true), (false, true), (false, false)];
        assert_eq!(uses(&keys, 2), [Drawn, Drawn, Unused, Unused]);
        // A short run before carried keys of the run before it: they do
        // not raise the bar, which is what the last run itself drew.
        let keys = [(true, false), (false, true), (false, true), (false, true)];
        assert_eq!(uses(&keys, 1), [Drawn, Unused, Unused, Unused]);
    }

    #[test]
    fn drawn_then_carried_lines_go_first_and_the_cap_cuts_the_rest() {
        use Use::*;
        let keys = [("a", Unused), ("b", Carried), ("c", Drawn), ("d", Carried)];
        let (used, drawn, out) = order(keys.iter().copied(), 3);
        assert_eq!((used, drawn), (3, 1));
        assert_eq!(out, ["c", "b", "d"]);
        let (used, drawn, out) = order(keys.iter().copied(), 1);
        assert_eq!((used, drawn, out), (1, 1, vec!["c".to_string()]));
    }

    #[test]
    fn a_header_round_trips_and_is_not_a_line() {
        let h = header(3, 2);
        assert_eq!(parse_header(&h), Some((3, 2)));
        assert_eq!(parse::<Key>(&h), None);
        assert_eq!(
            parse_header(&line(&Key { a: 1, b: None }, "vs", "ps")),
            None
        );
        assert_eq!(parse_header(&h.replace("\"v\":1", "\"v\":2")), None);
    }

    #[test]
    fn programs_are_written_before_their_lines_and_checked_on_read() {
        let dir = temp("write");
        let shaders = dir.join("shaders");
        fs::create_dir_all(&shaders).unwrap();
        let file = dir.join("m.jsonl");
        let words: Arc<[u32]> = Arc::from([1u32, 0xdead_beef, 3]);
        let name = program_name(&words);
        let first = line(&Key { a: 1, b: None }, &name, &name);
        let programs = [(name.clone(), words.clone())];
        write(
            &file,
            &shaders,
            (1, 1),
            std::slice::from_ref(&first),
            &programs,
        )
        .unwrap();
        let second = line(&Key { a: 2, b: None }, &name, &name);
        // The whole file is replaced, and no temporary file is left.
        write(
            &file,
            &shaders,
            (0, 0),
            &[second.clone(), first.clone()],
            &[],
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            format!("{}\n{second}\n{first}\n", header(0, 0))
        );
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            2,
            "m.jsonl and shaders"
        );
        assert_eq!(read_program(&shaders, &name).as_deref(), Some(&words[..]));
        // A file cut short no longer matches its name.
        let path = shaders.join(format!("{name}.bin"));
        let bytes = fs::read(&path).unwrap();
        fs::write(&path, &bytes[..8]).unwrap();
        assert_eq!(read_program(&shaders, &name), None);
        fs::write(&path, &bytes[..9]).unwrap();
        assert_eq!(read_program(&shaders, &name), None);
        assert_eq!(read_program(&shaders, "0000000000000000"), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_program_names_are_read() {
        assert!(is_program_name(&program_name(&[1])));
        assert!(!is_program_name("../../0123456789"), "a path");
        assert!(!is_program_name("0123456789ABCDEF"), "upper case");
        assert!(!is_program_name("0123456789abcde"), "15 digits");
        assert!(!is_program_name("0123456789abcdeg"));
    }
}
