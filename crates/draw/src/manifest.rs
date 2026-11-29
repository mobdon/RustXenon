//! The pipelines a title asked for, kept between runs so a later run makes
//! them before its draws need them ([`crate::Drawer::set_manifest_dir`]).
//!
//! Each line of the manifest file is one pipeline key, and each program's
//! microcode sits once in `shaders/<name>.bin`. The file keeps what the
//! title asked for, not a translation: a later build translates the
//! microcode again, so a translator change needs no invalidation. It holds
//! the title's microcode, so it belongs in the player's data folder, never
//! in the repository or a test fixture.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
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
    let bytes = fs::read(shaders.join(format!("{name}.bin"))).ok()?;
    let words: Arc<[u32]> = (bytes.chunks_exact(4))
        .map(|w| u32::from_le_bytes(w.try_into().unwrap()))
        .collect();
    (bytes.len() % 4 == 0 && program_name(&words) == name).then_some(words)
}

/// Writes `programs` into `shaders`, then appends `lines` to `file`: a
/// line never names a program that is not on disk.
pub(crate) fn append(
    file: &Path,
    shaders: &Path,
    lines: &[String],
    programs: &[(String, Arc<[u32]>)],
) -> io::Result<()> {
    for (name, words) in programs {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        fs::write(shaders.join(format!("{name}.bin")), bytes)?;
    }
    if lines.is_empty() {
        return Ok(());
    }
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)?;
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    f.write_all(text.as_bytes())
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
    fn programs_are_written_before_their_lines_and_checked_on_read() {
        let dir = temp("append");
        let shaders = dir.join("shaders");
        fs::create_dir_all(&shaders).unwrap();
        let file = dir.join("m.jsonl");
        let words: Arc<[u32]> = Arc::from([1u32, 0xdead_beef, 3]);
        let name = program_name(&words);
        let first = line(&Key { a: 1, b: None }, &name, &name);
        append(
            &file,
            &shaders,
            std::slice::from_ref(&first),
            &[(name.clone(), words.clone())],
        )
        .unwrap();
        let second = line(&Key { a: 2, b: None }, &name, &name);
        append(&file, &shaders, std::slice::from_ref(&second), &[]).unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            format!("{first}\n{second}\n")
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
}
