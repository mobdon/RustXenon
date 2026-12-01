//! Writes a whole executable as a local Cargo workspace of generated Rust.
//!
//! - One crate per fixed guest address range, so a change in one place
//!   rebuilds one crate and Cargo compiles the ranges in parallel.
//! - A file is written only when its text changes, so an unchanged range
//!   keeps its timestamp and Cargo does not rebuild it.
//! - Functions longer than `max_part` instructions are split (see
//!   [`crate::emit::block_function`]).
//! - Parallel compile jobs are capped by a memory budget (`.cargo/config.toml`),
//!   which also builds for the building machine's CPU (`target-cpu=native`):
//!   a built game is for that machine.
//!
//! The output is derived from the player's game and never goes in git.

use crate::analysis::{Analysis, Source};
use crate::emit;
use crate::xex::Image;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};

pub struct Options {
    /// Guest bytes per generated crate.
    pub range: u32,
    /// Largest function part, in instructions.
    pub max_part: usize,
    /// Parallel rustc jobs.
    pub jobs: usize,
    /// Path of the repository's `crates` folder.
    pub crates: PathBuf,
    /// Executable SHA-256, checked by the host at start.
    pub sha256: String,
    /// The title's setjmp (the `setjmp` role): functions that call it
    /// resume after a longjmp.
    pub setjmp: Option<u32>,
    /// The title's longjmp (the `longjmp` role): built as the runtime's
    /// unwind to the matching setjmp call.
    pub longjmp: Option<u32>,
}

/// Default guest bytes per generated crate. Measured on a synthetic
/// 300k-instruction executable, 4 jobs: 0x40000 took 41 s from nothing and
/// 23 s after a one-function change; 0x10000 took 30 s and 6 s; 0x8000 took
/// 37 s and 3 s.
pub const DEFAULT_RANGE: u32 = 0x10000;

/// Estimated peak memory of one rustc job on a generated crate, in GB.
pub const GB_PER_JOB: usize = 3;

/// Jobs that fit in `mem_gb` of memory, at most `cpus`.
pub fn jobs_for(mem_gb: usize, cpus: usize) -> usize {
    (mem_gb / GB_PER_JOB).clamp(1, cpus.max(1))
}

#[derive(Debug, Default)]
pub struct Stats {
    pub crates: usize,
    pub functions: usize,
    pub split: usize,
    /// Functions with registers kept in locals in at least one part
    /// ([`emit::promote`]).
    pub promoted: usize,
    /// Guest instructions of those functions, all their parts counted.
    pub promoted_instructions: usize,
    /// Functions that call setjmp, each run inside the runtime's frame.
    pub setjmp_callers: usize,
    pub instructions: usize,
    pub written: usize,
    pub unchanged: usize,
    /// Instruction words the translator does not know: how often each
    /// occurs and its lowest address. Each stops the run where it is
    /// reached, so the build lists them before anything compiles.
    pub untranslated: BTreeMap<u32, (usize, u32)>,
}

/// Writes `path` only when `text` differs from what is there.
fn put(path: &Path, text: &str, st: &mut Stats) -> io::Result<()> {
    if std::fs::read(path).ok().as_deref() == Some(text.as_bytes()) {
        st.unchanged += 1;
        return Ok(());
    }
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    st.written += 1;
    std::fs::write(path, text)
}

fn path_str(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

/// The Rust text of one guest function: the runtime's unwind for the
/// title's longjmp, otherwise the translated body, built to resume after
/// a longjmp when it calls the title's setjmp.
fn function_code(name: &str, start: u32, words: &[u32], extra: &[u32], o: &Options) -> String {
    if o.longjmp == Some(start) {
        emit::longjmp(name)
    } else {
        emit::block_function(name, start, words, extra, o.max_part, o.setjmp)
    }
}

pub fn write(img: &Image, a: &Analysis, out: &Path, o: &Options) -> io::Result<Stats> {
    let mut st = Stats::default();
    // Block starts that only jump tables show, by function start.
    let mut extra: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for t in a.jump_tables.values() {
        if let Some(f) = a.function_at(t.bctr) {
            let e = extra.entry(f.start).or_default();
            e.extend(&t.targets);
            e.extend(t.default);
        }
    }
    let mut chunks: BTreeMap<u32, (String, Vec<u32>)> = BTreeMap::new();
    for f in a.functions.values() {
        // Imports are the host's; a function outside the image cannot be built.
        if f.source == Source::Import || f.size == 0 {
            continue;
        }
        let Some(bytes) = img.bytes(f.start, f.size as usize) else {
            continue;
        };
        let words: Vec<u32> = bytes
            .chunks_exact(4)
            .map(|w| u32::from_be_bytes(w.try_into().unwrap()))
            .collect();
        let k = (f.start - img.base) / o.range;
        let (src, fns) = chunks.entry(k).or_default();
        let ex = extra.get(&f.start).map_or(&[][..], Vec::as_slice);
        let name = format!("f_{:08x}", f.start);
        let code = function_code(&name, f.start, &words, ex, o);
        if code.contains("_p1(") {
            st.split += 1;
        }
        if code.contains(emit::SETJMP_FRAME) {
            st.setjmp_callers += 1;
        }
        if code.contains(emit::PROMOTED) {
            st.promoted += 1;
            st.promoted_instructions += words.len();
        }
        if code.contains(emit::RUNTIME_STOP) {
            for (pc, w) in emit::untranslated(f.start, &words) {
                // Functions come in address order: the first is the lowest.
                st.untranslated.entry(w).or_insert((0, pc)).0 += 1;
            }
        }
        src.push_str(&code);
        fns.push(f.start);
        st.functions += 1;
        st.instructions += words.len();
    }

    let rt = path_str(&o.crates.join("rt"));
    let host = path_str(&o.crates.join("host"));
    let icon = path_str(&o.crates.join("icon"));
    let mut members = Vec::new();
    for (k, (src, fns)) in &chunks {
        let name = format!("g{k:03}");
        let dir = out.join("gen").join(&name);
        put(
            &dir.join("Cargo.toml"),
            &format!(
                "[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2021\"\npublish = false\n\n[dependencies]\nxenon-rt = {{ path = \"{rt}\" }}\n"
            ),
            &mut st,
        )?;
        let mut lib =
            String::from("//! Generated from the player's own executable. Never commit.\n");
        lib.push_str(emit::PRELUDE);
        lib.push_str(src);
        lib.push_str("\npub fn register(rt: &mut Runtime) {\n");
        for f in fns {
            let _ = writeln!(lib, "    rt.register({f:#010x}, f_{f:08x});");
        }
        lib.push_str("}\n");
        put(&dir.join("src/lib.rs"), &lib, &mut st)?;
        members.push(name);
    }
    st.crates = members.len();

    let mut deps = String::new();
    let mut regs = String::new();
    for m in &members {
        let _ = writeln!(deps, "{m} = {{ path = \"../gen/{m}\" }}");
        let _ = write!(regs, "{m}::register, ");
    }
    put(
        &out.join("game/Cargo.toml"),
        &format!(
            "[package]\nname = \"game\"\nversion = \"0.0.0\"\nedition = \"2021\"\npublish = false\n\n\
             # `cargo build --features game/player`: no console window.\n\
             [features]\nplayer = []\n\n\
             [dependencies]\nxenon-host = {{ path = \"{host}\" }}\nxenon-rt = {{ path = \"{rt}\" }}\n{deps}\n\
             [build-dependencies]\nxenon-icon = {{ path = \"{icon}\" }}\n"
        ),
        &mut st,
    )?;
    // The launcher's build script: the same exe icon.
    let build = include_str!("../../play/build.rs");
    put(&out.join("game/build.rs"), build, &mut st)?;
    put(
        &out.join("game/src/main.rs"),
        &format!(
            "//! Generated. Never commit.\n#![cfg_attr(feature = \"player\", windows_subsystem = \"windows\")]\nfn main() -> std::process::ExitCode {{\n    xenon_host::run(\"{}\", &[{regs}])\n}}\n",
            o.sha256
        ),
        &mut st,
    )?;
    let list: Vec<String> = members.iter().map(|m| format!("\"gen/{m}\"")).collect();
    put(
        &out.join("Cargo.toml"),
        &format!(
            "[workspace]\nresolver = \"2\"\nmembers = [\"game\", {}]\n\n\
             # Generated code: no debug info or overflow checks, no incremental\n\
             # state (it costs more memory than it saves on crates this size).\n\
             [profile.dev]\nopt-level = 1\ndebug = false\noverflow-checks = false\ndebug-assertions = false\nincremental = false\n\n\
             # The runtime, host, drawer and wgpu are not generated: fully\n\
             # optimised (guest memory copies run about 3x faster than at 1).\n\
             [profile.dev.package.\"*\"]\nopt-level = 3\n",
            list.join(", ")
        ),
        &mut st,
    )?;
    // A formatter run over generated code would rewrite every file and
    // rebuild everything.
    put(
        &out.join("rustfmt.toml"),
        "disable_all_formatting = true\n",
        &mut st,
    )?;
    put(
        &out.join(".cargo/config.toml"),
        &format!(
            "# Memory guard: about {GB_PER_JOB} GB per job.\n[build]\njobs = {}\n\n\
             # The build runs on the machine that built it: code for its CPU\n\
             # (fused multiply-add and wide vectors instead of library calls\n\
             # took about a sixth off a game's render thread).\n\
             rustflags = [\"-C\", \"target-cpu=native\"]\n",
            o.jobs
        ),
        &mut st,
    )?;
    Ok(st)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_fit_the_memory_budget() {
        assert_eq!(jobs_for(32, 24), 10);
        assert_eq!(jobs_for(2, 24), 1);
        assert_eq!(jobs_for(512, 8), 8);
    }

    /// Writes a synthetic executable's workspace to `$XENON_SYNTH_OUT` for
    /// measuring build times (no game bytes): `XENON_SYNTH_FUNCS` functions
    /// of 100 instructions each (default 3000), `XENON_SYNTH_RANGE` bytes per
    /// crate (default [`DEFAULT_RANGE`]); `XENON_SYNTH_EDIT=<n>`
    /// changes one instruction of function n, for a one-function rebuild.
    #[test]
    #[ignore]
    fn synthetic_workspace() {
        use crate::fixture::{Packing, XexSpec};
        use crate::xex::RuntimeFunction;
        let Ok(out) = std::env::var("XENON_SYNTH_OUT") else {
            return;
        };
        let env = |k: &str, d: usize| std::env::var(k).map_or(d, |v| v.parse().unwrap());
        let n = env("XENON_SYNTH_FUNCS", 3000);
        let edit = env("XENON_SYNTH_EDIT", usize::MAX);
        let mut spec = XexSpec::sample();
        let start = spec.base + spec.code_rva();
        spec.code.clear();
        spec.pdata.clear();
        // lwz, addi, stw, add, cmpwi, beq +8, mullw
        let body = [
            0x8083_0000u32,
            0x3884_0001,
            0x9083_0000,
            0x7CA4_1A14,
            0x2C05_0000,
            0x4182_0008,
            0x7CC5_21D6,
        ];
        for f in 0..n {
            let a = start + spec.code.len() as u32 * 4;
            for _ in 0..14 {
                spec.code.extend(body);
            }
            if f == edit {
                let i = spec.code.len() - 6;
                spec.code[i] = 0x3884_0002;
            }
            // bl to the next function, then blr.
            spec.code.push(0x4800_0001 | 8);
            spec.code.push(0x4E80_0020);
            // The exception table has room for 512 entries; the rest are
            // found through the calls.
            if f < 500 {
                spec.pdata.push(RuntimeFunction {
                    start: a,
                    size: 100 * 4,
                    prolog_words: 0,
                });
            }
        }
        let file = spec.build(&spec.image(), Packing::None, None);
        let img = crate::xex::load(&file, &[]).unwrap();
        let a = crate::analysis::analyze(&img, &crate::hooks::Hooks::default());
        let o = Options {
            range: env("XENON_SYNTH_RANGE", DEFAULT_RANGE as usize) as u32,
            max_part: 4000,
            jobs: 4,
            crates: Path::new(env!("CARGO_MANIFEST_DIR")).join(".."),
            sha256: "0".repeat(64),
            setjmp: None,
            longjmp: None,
        };
        let st = write(&img, &a, Path::new(&out), &o).unwrap();
        eprintln!("{st:?}");
    }

    /// The two roles reach the code: the longjmp role is the runtime's
    /// unwind, and a caller of the setjmp role runs in a frame.
    #[test]
    fn setjmp_and_longjmp_roles_pick_the_code() {
        const START: u32 = 0x8200_0000;
        const SETJMP: u32 = START + 0x100;
        // bl SETJMP, then blr.
        let words = [0x4800_0001 | (SETJMP - START), 0x4E80_0020];
        let o = |setjmp, longjmp| Options {
            range: DEFAULT_RANGE,
            max_part: 4000,
            jobs: 1,
            crates: PathBuf::new(),
            sha256: String::new(),
            setjmp,
            longjmp,
        };
        let code = |o: &Options| function_code("f", START, &words, &[], o);
        assert!(code(&o(None, Some(START))).contains("xenon_rt::jump::longjmp(rt, c)"));
        assert!(code(&o(Some(SETJMP), None)).contains(emit::SETJMP_FRAME));
        let plain = code(&o(None, None));
        assert!(!plain.contains("xenon_rt::jump::"), "{plain}");
    }

    /// Each untranslated word is counted with its lowest address; the stop
    /// a vector unpack keeps for a type the runtime lacks is not one.
    #[test]
    fn untranslated_words_are_counted_with_their_first_address() {
        use crate::analysis::Function;
        const BASE: u32 = 0x8200_0000;
        // Word 0 is no instruction.
        const UNKNOWN: u32 = 0;
        const VUPKD3D128: u32 = 0x1860_1FF0;
        const BLR: u32 = 0x4E80_0020;
        let code = [VUPKD3D128, UNKNOWN, BLR, UNKNOWN, BLR];
        let img = Image {
            base: BASE,
            entry: BASE,
            title_id: None,
            version: None,
            data: code.iter().flat_map(|w| w.to_be_bytes()).collect(),
            sections: vec![],
            imports: vec![],
            exception_table: vec![],
        };
        let function = |start: u32, words: u32| {
            let f = Function {
                start,
                size: 4 * words,
                source: Source::Call,
                name: None,
            };
            (start, f)
        };
        let a = Analysis {
            functions: BTreeMap::from([function(BASE, 3), function(BASE + 12, 2)]),
            ..Default::default()
        };
        let o = Options {
            range: DEFAULT_RANGE,
            max_part: 4000,
            jobs: 1,
            crates: PathBuf::new(),
            sha256: String::new(),
            setjmp: None,
            longjmp: None,
        };
        let dir = std::env::temp_dir().join(format!("xenon-untranslated-{}", std::process::id()));
        let st = write(&img, &a, &dir, &o).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(st.untranslated, BTreeMap::from([(UNKNOWN, (2, BASE + 4))]));
    }

    #[test]
    fn unchanged_files_are_not_rewritten() {
        let dir = std::env::temp_dir().join(format!("xenon-codegen-{}", std::process::id()));
        let p = dir.join("a.rs");
        let mut st = Stats::default();
        put(&p, "x", &mut st).unwrap();
        let t = std::fs::metadata(&p).unwrap().modified().unwrap();
        put(&p, "x", &mut st).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().modified().unwrap(), t);
        put(&p, "y", &mut st).unwrap();
        assert_eq!((st.written, st.unchanged), (2, 1));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
