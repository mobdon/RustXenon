//! Emits a guest function as one Rust function: a `loop { match pc { .. } }`
//! with one arm per instruction. Local branches set `pc`; a jump to an
//! address outside the function (a tail call, or a jump table landing
//! elsewhere) goes through `Runtime::call`.
//!
//! This is the simple layout used by the per-instruction tests. Step 2 adds
//! basic-block grouping, function discovery and splitting of huge functions.

use std::fmt::Write as _;

use crate::ppc::{translate, Func};

/// Prelude a generated file needs before any emitted function.
pub const PRELUDE: &str =
    "#[allow(unused_imports)]\nuse xenon_rt::{fpu, ops, vmx, Context, Runtime};\n";

/// Emits `words` (starting at guest address `start`) as `pub fn {name}`.
/// Falling off the end returns to the caller.
pub fn function(name: &str, start: u32, words: &[u32]) -> String {
    let end = start + 4 * words.len() as u32;
    let func = Func { start, end };
    let mut s = String::new();
    let _ = writeln!(
        s,
        "#[allow(unused_mut, unused_variables, unreachable_code, unused_braces, clippy::all)]"
    );
    let _ = writeln!(
        s,
        "#[allow(unused_mut, unused_variables, unreachable_code, unused_braces, clippy::all)]
pub fn {name}(rt: &Runtime, c: &mut Context) {{"
    );
    let _ = writeln!(s, "    let mut pc: u32 = {start:#010x};");
    let _ = writeln!(s, "    loop {{");
    let _ = writeln!(s, "        match pc {{");
    for (i, &w) in words.iter().enumerate() {
        let pc = start + 4 * i as u32;
        let ins = translate(w, pc, &func);
        let _ = writeln!(s, "            // {w:08X} {}", ins.name);
        let fall = if ins.ends {
            String::new()
        } else {
            format!(" pc = {:#010x};", pc + 4)
        };
        let _ = writeln!(s, "            {pc:#010x} => {{ {}{fall} }}", ins.code);
    }
    let _ = writeln!(s, "            {end:#010x} => return,");
    let _ = writeln!(s, "            _ => {{ rt.call(c, pc); return; }}");
    let _ = writeln!(s, "        }}");
    let _ = writeln!(s, "    }}");
    let _ = writeln!(s, "}}");
    s
}

/// Emits one guest function of a whole executable: one match arm per basic
/// block. `extra` adds block starts the instructions do not show (jump-table
/// targets). Falling off the end is a tail call into the next function.
/// A function longer than `max_part` instructions becomes several Rust
/// functions over consecutive block ranges plus a dispatcher, so the host
/// compiler never sees one enormous function.
pub fn block_function(
    name: &str,
    start: u32,
    words: &[u32],
    extra: &[u32],
    max_part: usize,
) -> String {
    let end = start + 4 * words.len() as u32;
    let func = Func { start, end };
    let ins: Vec<_> = words
        .iter()
        .enumerate()
        .map(|(i, &w)| translate(w, start + 4 * i as u32, &func))
        .collect();
    let mut starts = std::collections::BTreeSet::from([start]);
    for (i, x) in ins.iter().enumerate() {
        starts.extend(x.targets.iter().copied().filter(|t| func.local(*t)));
        if x.ends && i + 1 < ins.len() {
            starts.insert(start + 4 * (i as u32 + 1));
        }
    }
    starts.extend(
        extra
            .iter()
            .copied()
            .filter(|&t| func.local(t) && t % 4 == 0),
    );

    // Blocks as (first instruction index, one-past-last), cut into parts.
    let idx: Vec<usize> = starts.iter().map(|&a| ((a - start) / 4) as usize).collect();
    let mut parts: Vec<Vec<(usize, usize)>> = vec![vec![]];
    let mut size = 0;
    for (k, &b) in idx.iter().enumerate() {
        let e = idx.get(k + 1).copied().unwrap_or(ins.len());
        if size >= max_part {
            parts.push(vec![]);
            size = 0;
        }
        parts.last_mut().unwrap().push((b, e));
        size += e - b;
    }

    let arms = |s: &mut String, blocks: &[(usize, usize)]| {
        for &(b, e) in blocks {
            let _ = writeln!(s, "            {:#010x} => {{", start + 4 * b as u32);
            for (i, x) in ins.iter().enumerate().take(e).skip(b) {
                let _ = writeln!(s, "                // {:08X} {}", words[i], x.name);
                let _ = writeln!(s, "                {}", x.code);
            }
            if !ins[e - 1].ends {
                let _ = writeln!(s, "                pc = {:#010x};", start + 4 * e as u32);
            }
            let _ = writeln!(s, "            }}");
        }
        let _ = writeln!(
            s,
            "            {end:#010x} => {{ rt.call(c, {end:#010x}); return; }}"
        );
    };
    let range = |p: &[(usize, usize)]| {
        let a = start + 4 * p[0].0 as u32;
        let b = start + 4 * p.last().unwrap().1 as u32;
        (a, b)
    };

    let mut s = String::new();
    if parts.len() == 1 {
        let _ = writeln!(
            s,
            "#[allow(unused_mut, unused_variables, unreachable_code, unused_braces, clippy::all)]
pub fn {name}(rt: &Runtime, c: &mut Context) {{"
        );
        let _ = writeln!(s, "    let mut pc: u32 = {start:#010x};");
        let _ = writeln!(s, "    loop {{\n        match pc {{");
        arms(&mut s, &parts[0]);
        let _ = writeln!(s, "            _ => {{ rt.call(c, pc); return; }}");
        let _ = writeln!(s, "        }}\n    }}\n}}");
        return promote(&s);
    }
    // Parts leave through `next`: another part's address, or u32::MAX for a
    // guest return (every `return;` in translated code).
    let _ = writeln!(
        s,
        "#[allow(unused_mut, unused_variables, unreachable_code, unused_braces, clippy::all)]
pub fn {name}(rt: &Runtime, c: &mut Context) {{"
    );
    let _ = writeln!(s, "    let mut next: u32 = {start:#010x};");
    let _ = writeln!(s, "    loop {{\n        match next {{");
    for (k, p) in parts.iter().enumerate() {
        let (a, b) = range(p);
        let _ = writeln!(
            s,
            "            {a:#010x}..={:#010x} => {name}_p{k}(rt, c, &mut next),",
            b - 1
        );
    }
    let _ = writeln!(s, "            _ => return,\n        }}\n    }}\n}}");
    let mut out = s;
    for (k, p) in parts.iter().enumerate() {
        let (a, b) = range(p);
        let mut s = String::new();
        let _ = writeln!(
            s,
            "#[allow(unused_mut, unused_variables, unreachable_code, unused_braces, clippy::all)]
fn {name}_p{k}(rt: &Runtime, c: &mut Context, next: &mut u32) {{"
        );
        let _ = writeln!(s, "    let mut pc: u32 = *next;\n    *next = u32::MAX;");
        let _ = writeln!(s, "    loop {{\n        match pc {{");
        arms(&mut s, p);
        let _ = writeln!(
            s,
            "            x if ({start:#010x}..{end:#010x}).contains(&x) && !({a:#010x}..{b:#010x}).contains(&x) => {{ *next = x; return; }}"
        );
        let _ = writeln!(s, "            _ => {{ rt.call(c, pc); return; }}");
        let _ = writeln!(s, "        }}\n    }}\n}}");
        out.push_str(&promote(&s));
    }
    out
}

/// Marks a Rust function [`promote`] rewrote (counted by codegen).
pub const PROMOTED: &str = "// guest registers in locals\n";

/// A guest register as the translator spells it: `c.r[N]`, `c.f[N]`,
/// `c.v[N]`, `c.lr` or `c.ctr` (the only spellings it uses).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reg {
    R(u32),
    F(u32),
    V(u32),
    Lr,
    Ctr,
}

impl Reg {
    fn field(self) -> String {
        match self {
            Reg::R(n) => format!("c.r[{n}]"),
            Reg::F(n) => format!("c.f[{n}]"),
            Reg::V(n) => format!("c.v[{n}]"),
            Reg::Lr => "c.lr".into(),
            Reg::Ctr => "c.ctr".into(),
        }
    }
    fn local(self) -> String {
        match self {
            Reg::R(n) => format!("pr{n}"),
            Reg::F(n) => format!("pf{n}"),
            Reg::V(n) => format!("pv{n}"),
            Reg::Lr => "plr".into(),
            Reg::Ctr => "pctr".into(),
        }
    }
}

fn ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// One token of a generated body that [`promote`] cares about.
enum Tok {
    Reg(Reg),
    /// `rt.call(c, ` that is followed by `return` (a tail call).
    Call,
    /// `return;` or (in [`function`]'s end arm) `return,`.
    Return,
    /// `rt.trap(c`, `rt.syscall(c` or `rt.unknown(c`: these never return.
    Stop,
}

/// The token at `s[i..]` and its length, `Err` for a use of `c` the pass
/// cannot rewrite, `Ok(None)` for anything else.
fn token(s: &str, i: usize) -> Result<Option<(Tok, usize)>, ()> {
    let b = s.as_bytes();
    if i > 0 && (ident(b[i - 1]) || b[i - 1] == b'.') {
        return Ok(None);
    }
    let rest = &s[i..];
    if rest.starts_with("return") && !rest["return".len()..].bytes().next().is_some_and(ident) {
        return Ok(Some((Tok::Return, "return".len())));
    }
    for stop in ["rt.trap(c,", "rt.syscall(c,", "rt.unknown(c,"] {
        if rest.starts_with(stop) {
            return Ok(Some((Tok::Stop, stop.len())));
        }
    }
    if rest.starts_with("rt.call(c, ") {
        return Ok(Some((Tok::Call, "rt.call(c, ".len())));
    }
    if !rest.starts_with('c') || rest.len() > 1 && ident(b[i + 1]) {
        return Ok(None);
    }
    // A bare `c`: only field accesses are allowed.
    let Some(f) = rest.strip_prefix("c.") else {
        return Err(());
    };
    let n = f.bytes().take_while(|&x| ident(x)).count();
    let (name, after) = f.split_at(n);
    let reg = match name {
        "lr" => Reg::Lr,
        "ctr" => Reg::Ctr,
        "r" | "f" | "v" => {
            let digits = after
                .strip_prefix('[')
                .map(|a| a.bytes().take_while(u8::is_ascii_digit).count())
                .unwrap_or(0);
            if digits == 0 || after.as_bytes()[1 + digits] != b']' {
                return Err(());
            }
            let k: u32 = after[1..1 + digits].parse().unwrap();
            let len = 2 + n + digits + 2;
            let r = match name {
                "r" => Reg::R(k),
                "f" => Reg::F(k),
                _ => Reg::V(k),
            };
            return Ok(Some((Tok::Reg(r), len)));
        }
        _ => return Ok(None),
    };
    Ok(Some((Tok::Reg(reg), 2 + n)))
}

/// Whether the tail call at `s[i..]` (just after `rt.call(c, `, which
/// starts at `at`) returns right away: `t); } return;` closing a
/// `{ let t: u32 = ..; ` block, or `x); return;`.
fn tail_call(s: &str, at: usize, i: usize) -> bool {
    let Some(close) = s[i..].find(");") else {
        return false;
    };
    let rest = s[i + close + 2..].trim_start();
    if rest.starts_with("return;") {
        return true;
    }
    let Some(rest) = rest.strip_prefix('}') else {
        return false;
    };
    // The brace must close the `{ let t: u32 = ..;` that holds the call.
    let line = &s[s[..at].rfind('\n').map_or(0, |n| n + 1)..at];
    let Some(open) = line.rfind("{ let t: u32 = ") else {
        return false;
    };
    !line[open + 1..].contains(['{', '}']) && rest.trim_start().starts_with("return;")
}

/// Keeps the guest registers one emitted Rust function uses in locals
/// (`pr3`, `pf1`, `pv5`, `plr`, `pctr`) instead of the context, so the
/// host compiler can hold them in its own registers. Only for functions
/// that make no call that returns into them (leaves: every `rt.call` is a
/// tail call): the locals are loaded at entry and stored back before each
/// tail call and each return. Paths that stop the thread (`rt.trap` and
/// friends, bounds-check panics) store nothing: nothing reads a stopped
/// context. Anything else returns `f` unchanged.
pub fn promote(f: &str) -> String {
    let Some(open) = f.find(") {\n").map(|i| i + 4) else {
        return f.into();
    };
    let body = &f[open..];
    let mut regs = std::collections::BTreeSet::new();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < body.len() {
        match token(body, i) {
            Err(()) => return f.into(),
            Ok(None) => i += body[i..].chars().next().map_or(1, char::len_utf8),
            Ok(Some((t, n))) => {
                match t {
                    Tok::Reg(r) => {
                        regs.insert(r);
                    }
                    Tok::Call if !tail_call(body, i, i + n) => return f.into(),
                    _ => {}
                }
                toks.push((i, n, t));
                i += n;
            }
        }
    }
    if regs.is_empty() {
        return f.into();
    }
    let store: String = regs
        .iter()
        .map(|r| format!("{} = {}; ", r.field(), r.local()))
        .collect();
    // Entry loads the body overwrites before reading trip
    // `unused_assignments`, and `mr rN,rN` becomes `prN = prN`, which
    // rustc reports under `dead_code`.
    let mut out = f[..open].replacen(
        "#[allow(unused_mut,",
        "#[allow(dead_code, unused_assignments, unused_mut,",
        1,
    );
    out.push_str(PROMOTED);
    for r in &regs {
        let _ = writeln!(out, "    let mut {} = {};", r.local(), r.field());
    }
    let mut last = 0;
    let mut after_call = false;
    for (i, n, t) in toks {
        out.push_str(&body[last..i]);
        last = i + n;
        match t {
            Tok::Reg(r) => out.push_str(&r.local()),
            Tok::Call => {
                out.push_str(&store);
                out.push_str(&body[i..i + n]);
                after_call = true;
            }
            Tok::Return if after_call => {
                out.push_str("return");
                after_call = false;
            }
            Tok::Return => {
                // `return;` or `return,`: a block in the same place.
                let end = body.as_bytes()[i + n];
                out.push_str(&format!("{{ {store}return; }}"));
                if end == b';' {
                    last += 1;
                }
            }
            Tok::Stop => out.push_str(&body[i..i + n]),
        }
    }
    out.push_str(&body[last..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Registers appear only in the entry loads and the stores before each
    /// tail call and return; a function with a returning call is left as is.
    #[test]
    fn promote_keeps_registers_in_locals_of_leaves_only() {
        // li r3,1; cmpwi r3,0; beq +8 (to blr); addi r4,r3,2; stfd f1,0(r4);
        // blr; b 0x82100000 is not reached: a leaf with a return and a
        // fallback tail call.
        let words = [
            0x3860_0001,
            0x2C03_0000,
            0x4182_000C,
            0x3883_0002,
            0xD824_0000,
            0x4E80_0020,
        ];
        let f = block_function("f", 0x8200_0000, &words, &[], 4000);
        assert!(f.contains(PROMOTED), "{f}");
        let store = "c.r[3] = pr3; c.r[4] = pr4; c.f[1] = pf1; ";
        let mut rest = f.split_once(PROMOTED).unwrap().1.to_string();
        for l in [
            "let mut pf1 = c.f[1];",
            "let mut pr3 = c.r[3];",
            "let mut pr4 = c.r[4];",
        ] {
            assert!(rest.contains(l), "{l}: {f}");
            rest = rest.replacen(l, "", 1);
        }
        assert!(rest.contains(&format!("{store}rt.call(c, ")), "{f}");
        assert!(rest.contains(&format!("{{ {store}return; }}")), "{f}");
        let rest = rest.replace(store, "");
        for reg in ["c.r[", "c.f[", "c.v["] {
            assert!(!rest.contains(reg), "{reg} left: {f}");
        }
        // bl 0x82100000; blr: the call returns here, so nothing changes.
        let g = block_function("g", 0x8200_0000, &[0x4810_0001, 0x4E80_0020], &[], 4000);
        assert!(!g.contains(PROMOTED), "{g}");
        // lmw indexes registers at run time.
        let h = block_function("h", 0x8200_0000, &[0xBBA1_FFF4, 0x4E80_0020], &[], 4000);
        assert!(!h.contains(PROMOTED), "{h}");
    }

    /// Only a call followed by `return`, directly or after closing its own
    /// `{ let t: u32 = ..; }` block, is a tail call; a bare `c` stops the
    /// pass, and other context fields and longer words are left alone.
    #[test]
    fn tail_calls_and_tokens() {
        let call = "rt.call(c, ";
        for (s, want) in [
            ("_ => { rt.call(c, pc); return; }", true),
            ("{ let t: u32 = 0x82100000; rt.call(c, t); } return;", true),
            ("{ let t: u32 = 0x82100000; rt.call(c, t); } pc = 8;", false),
            ("if true { rt.call(c, t); } return;", false),
            ("rt.call(c, t)", false),
        ] {
            let at = s.find(call).unwrap();
            assert_eq!(tail_call(s, at, at + call.len()), want, "{s}");
        }
        assert!(token("f(c, 1)", 2).is_err());
        assert!(matches!(token("c.cr", 0), Ok(None)));
        assert!(matches!(
            token("c.r[12] ", 0),
            Ok(Some((Tok::Reg(Reg::R(12)), 7)))
        ));
        assert!(matches!(token("pc", 1), Ok(None)));
        assert!(matches!(token("returned", 0), Ok(None)));
        assert!(matches!(token("return;", 0), Ok(Some((Tok::Return, 6)))));
    }
}
