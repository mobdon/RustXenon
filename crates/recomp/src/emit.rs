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
    "#[allow(unused_imports)]\nuse xenon_rt::{cr, fpu, ops, vmx, Context, Runtime};\n";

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
///
/// With `direct`, a call to a constant address it accepts goes straight to
/// that function ([`direct_calls`]), and the entry is exported under its
/// own name (`#[no_mangle]`) so calls from other generated crates link to
/// it; `name` must then be [`function_name`] of `start`.
pub fn block_function(
    name: &str,
    start: u32,
    words: &[u32],
    extra: &[u32],
    max_part: usize,
    direct: Option<&dyn Fn(u32) -> bool>,
) -> String {
    let end = start + 4 * words.len() as u32;
    let func = Func { start, end };
    let mut ins: Vec<_> = words
        .iter()
        .enumerate()
        .map(|(i, &w)| translate(w, start + 4 * i as u32, &func))
        .collect();
    let export = if let Some(direct) = direct {
        for x in &mut ins {
            x.code = direct_calls(&x.code, direct);
        }
        "#[no_mangle]\n"
    } else {
        ""
    };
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
{export}pub fn {name}(rt: &Runtime, c: &mut Context) {{"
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
{export}pub fn {name}(rt: &Runtime, c: &mut Context) {{"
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

/// The Rust name of the generated function for the guest function at `addr`.
pub fn function_name(addr: u32) -> String {
    format!("f_{addr:08x}")
}

/// `code` with each call to a constant address that `direct` accepts made
/// straight to that address's [`function_name`] through
/// `Runtime::call_to`, instead of through the runtime's table. The target
/// must be a function the generated workspace defines and no hook
/// replaces: a direct call never sees an override.
pub fn direct_calls(code: &str, direct: &dyn Fn(u32) -> bool) -> String {
    const HEAD: &str = "{ let t: u32 = 0x";
    const ADDR_DIGITS: usize = 8;
    let mut out = String::with_capacity(code.len());
    let mut rest = code;
    while let Some(i) = rest.find(HEAD) {
        let after = &rest[i + HEAD.len()..];
        let target = after
            .get(..ADDR_DIGITS)
            .and_then(|h| u32::from_str_radix(h, 16).ok());
        let call = target.map(crate::ppc::static_call);
        match (target, call) {
            (Some(t), Some(call)) if direct(t) && rest[i..].starts_with(&call) => {
                out.push_str(&rest[..i]);
                let _ = write!(
                    out,
                    "{{ let t: u32 = {t:#010x}; rt.call_to(c, t, {}); }}",
                    function_name(t)
                );
                rest = &rest[i + call.len()..];
            }
            _ => {
                out.push_str(&rest[..i + HEAD.len()]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// The targets of the direct calls ([`direct_calls`]) in `code`.
pub fn direct_targets(code: &str) -> std::collections::BTreeSet<u32> {
    const HEAD: &str = "rt.call_to(c, t, f_";
    const ADDR_DIGITS: usize = 8;
    code.match_indices(HEAD)
        .filter_map(|(i, _)| code.get(i + HEAD.len()..i + HEAD.len() + ADDR_DIGITS))
        .filter_map(|h| u32::from_str_radix(h, 16).ok())
        .collect()
}

/// Marks a Rust function [`promote`] rewrote (counted by codegen).
pub const PROMOTED: &str = "// guest registers in locals\n";

/// A guest register as the translator spells it: `c.r[N]`, `c.f[N]`,
/// `c.v[N]`, `c.lr`, `c.ctr`, `c.cr` or `c.ca` (the only spellings it uses
/// for them; condition register updates are `c.cr = cr::..(c.cr, ..)`).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reg {
    R(u32),
    F(u32),
    V(u32),
    Lr,
    Ctr,
    Cr,
    Ca,
}

impl Reg {
    fn field(self) -> String {
        match self {
            Reg::R(n) => format!("c.r[{n}]"),
            Reg::F(n) => format!("c.f[{n}]"),
            Reg::V(n) => format!("c.v[{n}]"),
            Reg::Lr => "c.lr".into(),
            Reg::Ctr => "c.ctr".into(),
            Reg::Cr => "c.cr".into(),
            Reg::Ca => "c.ca".into(),
        }
    }
    fn local(self) -> String {
        match self {
            Reg::R(n) => format!("pr{n}"),
            Reg::F(n) => format!("pf{n}"),
            Reg::V(n) => format!("pv{n}"),
            Reg::Lr => "plr".into(),
            Reg::Ctr => "pctr".into(),
            Reg::Cr => "pcr".into(),
            Reg::Ca => "pca".into(),
        }
    }
}

/// `Context` methods translated code may call in a promoted function: they
/// touch only fields that stay in the context (`set_ov`: OV and SO). Any
/// other method could read or write a register behind the locals' back, so
/// a function that calls one is left as it is.
const CONTEXT_METHODS_KEPT: &[&str] = &["set_ov"];

fn ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// One token of a generated body that [`promote`] cares about.
enum Tok {
    /// A register, and whether this use writes it.
    Reg(Reg, bool),
    /// `rt.call(c, ` or `rt.call_to(c, `, and where the call ends when it
    /// returns into the function (`None` for a tail call).
    Call(Option<usize>),
    /// `return;` or (in [`function`]'s end arm) `return,`.
    Return,
    /// `rt.trap(c`, `rt.syscall(c` or `rt.unknown(c`: these never return.
    Stop,
}

/// Whether the register use at `s[start..end]` writes it: an assignment
/// (`=`, `+=` and the like, after any further indexing such as
/// `c.v[1][3]`) or a `&mut` borrow.
fn writes(s: &str, start: usize, end: usize) -> bool {
    if s[..start].ends_with("&mut ") {
        return true;
    }
    let mut rest = &s[end..];
    while let Some(r) = rest.strip_prefix('[') {
        let Some(close) = r.find(']') else {
            return true;
        };
        rest = &r[close + 1..];
    }
    let rest = rest.trim_start();
    let op = rest
        .bytes()
        .take_while(|b| b"+-*/%&|^<>=".contains(b))
        .count();
    let op = &rest[..op];
    op.ends_with('=') && !matches!(op, "==" | "<=" | ">=")
}

/// The token at `s[i..]` and its length, `Err` for a use of `c` the pass
/// cannot rewrite, `Ok(None)` for anything else.
fn token(s: &str, i: usize) -> Result<Option<(Tok, usize)>, ()> {
    let b = s.as_bytes();
    if i > 0 && (ident(b[i - 1]) || b[i - 1] == b'.') {
        return Ok(None);
    }
    let rest = &s[i..];
    if rest.starts_with("return")
        && !rest[6..].starts_with(|ch: char| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return Ok(Some((Tok::Return, 6)));
    }
    for stop in ["rt.trap(c,", "rt.syscall(c,", "rt.unknown(c,"] {
        if rest.starts_with(stop) {
            return Ok(Some((Tok::Stop, stop.len())));
        }
    }
    for call in ["rt.call(c, ", "rt.call_to(c, "] {
        if rest.starts_with(call) {
            let n = call.len();
            if tail_call(s, i, i + n) {
                return Ok(Some((Tok::Call(None), n)));
            }
            // The arguments (a target and maybe a function name) hold no
            // parentheses and no registers; the call ends after its `);`.
            let close = i + n + s[i + n..].find(')').ok_or(())?;
            if !s[close + 1..].starts_with(';') || s[i + n..close].contains("c.") {
                return Err(());
            }
            return Ok(Some((Tok::Call(Some(close + 2)), n)));
        }
    }
    if !rest.starts_with('c') || rest.len() > 1 && ident(b[i + 1]) {
        return Ok(None);
    }
    // A bare `c`: only field accesses and the kept methods are allowed.
    let Some(f) = rest.strip_prefix("c.") else {
        return Err(());
    };
    let n = f.bytes().take_while(|&x| ident(x)).count();
    let (name, after) = f.split_at(n);
    if after.starts_with('(') {
        return if CONTEXT_METHODS_KEPT.contains(&name) {
            Ok(None)
        } else {
            Err(())
        };
    }
    let (reg, len) = match name {
        "lr" => (Reg::Lr, 2 + n),
        "ctr" => (Reg::Ctr, 2 + n),
        "cr" => (Reg::Cr, 2 + n),
        "ca" => (Reg::Ca, 2 + n),
        "r" | "f" | "v" => {
            let digits = after
                .strip_prefix('[')
                .map(|a| a.bytes().take_while(u8::is_ascii_digit).count())
                .unwrap_or(0);
            if digits == 0 || after.as_bytes()[1 + digits] != b']' {
                return Err(());
            }
            let k: u32 = after[1..1 + digits].parse().unwrap();
            let r = match name {
                "r" => Reg::R(k),
                "f" => Reg::F(k),
                _ => Reg::V(k),
            };
            (r, 2 + n + digits + 2)
        }
        _ => return Ok(None),
    };
    Ok(Some((Tok::Reg(reg, writes(s, i, i + len)), len)))
}

/// Whether the tail call at `s[i..]` (just after `rt.call(c, `) returns
/// right away: `t); } return;` closing a `{ let t: u32 = ..; ` block, or
/// `x); return;`.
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
/// (`pr3`, `pf1`, `pv5`, `plr`, `pctr`, `pcr`, `pca`) instead of the
/// context, so the host compiler can hold them in its own registers and
/// drop updates nothing reads (most condition register fields are
/// overwritten by the next compare before anything reads them).
///
/// The locals are loaded at entry. In a function whose calls are all tail
/// calls, the ones it writes are stored back before each call and each
/// return. A function with a call that returns into it writes through
/// instead: each statement that writes a register stores it right after,
/// so nothing is stored at the calls (storing every written register at
/// each call made the hottest callers larger and slower, as most of them
/// are unchanged since the last call). After such a call every local is
/// loaded again, since the callee may change any register (the host
/// compiler drops the loads nothing reads). Paths that stop the thread
/// (`rt.trap` and friends, bounds-check panics) store nothing: nothing
/// reads a stopped context. A function that uses the context in any other
/// way, or writes a register in a statement whose end the pass cannot
/// find, is returned unchanged.
pub fn promote(f: &str) -> String {
    promote_with(f, false)
}

/// [`promote`] with every function written through, as if it made a call
/// that returns: lets the tests run each instruction case in that form.
pub fn promote_written_through(f: &str) -> String {
    promote_with(f, true)
}

/// Where the statement holding the register use that ends at `s[i..]`
/// ends: just after its `;`. The use may sit inside the statement's
/// parentheses or brackets (`f(&mut x, ..);`), but not at the end of a
/// block or an expression without a `;` (`None`), nor across a line.
fn statement_end(s: &str, i: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (k, b) in s.bytes().enumerate().skip(i) {
        match b {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' => depth -= 1,
            b'}' if depth <= 0 => return None,
            b'}' => depth -= 1,
            b';' if depth <= 0 => return Some(k + 1),
            b'\n' => return None,
            _ => {}
        }
    }
    None
}

/// Appends `s[from..to]` to `out`, with each of `stores` whose position is
/// in `from + 1..=to` put in at that position.
fn copy_with_stores(
    out: &mut String,
    s: &str,
    from: usize,
    to: usize,
    stores: &std::collections::BTreeMap<usize, String>,
) {
    let mut at = from;
    for (&k, text) in stores.range(from + 1..=to) {
        out.push_str(&s[at..k]);
        out.push_str(text);
        at = k;
    }
    out.push_str(&s[at..to]);
}

fn promote_with(f: &str, write_through: bool) -> String {
    let Some(open) = f.find(") {\n").map(|i| i + 4) else {
        return f.into();
    };
    let body = &f[open..];
    let mut regs = std::collections::BTreeSet::new();
    let mut written = std::collections::BTreeSet::new();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < body.len() {
        match token(body, i) {
            Err(()) => return f.into(),
            Ok(None) => i += body[i..].chars().next().map_or(1, char::len_utf8),
            Ok(Some((t, n))) => {
                if let Tok::Reg(r, w) = t {
                    regs.insert(r);
                    if w {
                        written.insert(r);
                    }
                }
                toks.push((i, n, t));
                i += n;
            }
        }
    }
    if regs.is_empty() {
        return f.into();
    }
    let through = write_through || toks.iter().any(|t| matches!(t.2, Tok::Call(Some(_))));
    // Written through: the store after each writing statement, by position.
    let mut stores = std::collections::BTreeMap::<usize, String>::new();
    if through {
        for (i, n, t) in &toks {
            if let Tok::Reg(r, true) = t {
                let Some(end) = statement_end(body, i + n) else {
                    return f.into();
                };
                let text = stores.entry(end).or_default();
                let _ = write!(text, " {} = {};", r.field(), r.local());
            }
        }
    }
    let store: String = if through {
        String::new()
    } else {
        written
            .iter()
            .map(|r| format!("{} = {}; ", r.field(), r.local()))
            .collect()
    };
    let reload: String = regs
        .iter()
        .map(|r| format!(" {} = {};", r.local(), r.field()))
        .collect();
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
    let mut after_tail_call = false;
    // The end of the last returning call, where the locals reload; the
    // next token comes after it (the call's arguments hold none).
    let mut reload_at = None;
    for (i, n, t) in toks {
        if let Some(end) = reload_at.take() {
            copy_with_stores(&mut out, body, last, end, &stores);
            out.push_str(&reload);
            last = end;
        }
        copy_with_stores(&mut out, body, last, i, &stores);
        last = i + n;
        match t {
            Tok::Reg(r, _) => out.push_str(&r.local()),
            Tok::Call(end) => {
                out.push_str(&store);
                out.push_str(&body[i..i + n]);
                after_tail_call = end.is_none();
                reload_at = end;
            }
            Tok::Return if after_tail_call || through => {
                out.push_str("return");
                after_tail_call = false;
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
    if let Some(end) = reload_at {
        copy_with_stores(&mut out, body, last, end, &stores);
        out.push_str(&reload);
        last = end;
    }
    copy_with_stores(&mut out, body, last, body.len(), &stores);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Registers appear only in the entry loads and the stores before each
    /// tail call and return; only written registers are stored.
    #[test]
    fn promote_keeps_registers_in_locals() {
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
        let f = block_function("f", 0x8200_0000, &words, &[], 4000, None);
        assert!(f.contains(PROMOTED), "{f}");
        let store = "c.r[3] = pr3; c.r[4] = pr4; c.cr = pcr; ";
        let mut rest = f.split_once(PROMOTED).unwrap().1.to_string();
        for l in [
            "let mut pf1 = c.f[1];",
            "let mut pr3 = c.r[3];",
            "let mut pr4 = c.r[4];",
            "let mut pcr = c.cr;",
        ] {
            assert!(rest.contains(l), "{l}: {f}");
            rest = rest.replacen(l, "", 1);
        }
        assert!(rest.contains(&format!("{store}rt.call(c, ")), "{f}");
        assert!(rest.contains(&format!("{{ {store}return; }}")), "{f}");
        let rest = rest.replace(store, "");
        for reg in ["c.r[", "c.f[", "c.v[", "c.cr"] {
            assert!(!rest.contains(reg), "{reg} left: {f}");
        }
    }

    /// With a call that returns into the function: each write is stored
    /// right after its statement, nothing before the call, and every local
    /// is loaded again after it.
    #[test]
    fn promote_writes_through_and_reloads_after_a_returning_call() {
        // li r3,1; bl 0x82100000; addi r3,r3,1; blr
        let g = block_function(
            "g",
            0x8200_0000,
            &[0x3860_0001, 0x480F_FFFD, 0x3863_0001, 0x4E80_0020],
            &[],
            4000,
            None,
        );
        assert!(g.contains(PROMOTED), "{g}");
        assert!(g.contains("pr3 = 0x1u64; c.r[3] = pr3;"), "{g}");
        assert!(
            g.contains("rt.call(c, t); pr3 = c.r[3]; plr = c.lr; }\n"),
            "{g}"
        );
        assert!(
            g.contains("pr3 = pr3.wrapping_add(0x1); c.r[3] = pr3;"),
            "{g}"
        );
        assert!(!g.contains("c.r[3] = pr3; c.lr = plr; rt.call"), "{g}");
    }

    #[test]
    fn statement_ends_follow_brackets_and_stop_at_blocks() {
        let end = |s: &str, after: &str| statement_end(s, s.find(after).unwrap() + after.len());
        let s = "{ let ea = pr1; pr3 = f(ea, [1, 2]); } x";
        assert_eq!(end(s, "pr3"), Some(s.find("; }").unwrap() + 1));
        let s = "vmx::g(&mut pv3, (pr1 as u32)); y";
        assert_eq!(end(s, "pv3"), Some(s.find("; y").unwrap() + 1));
        assert_eq!(end("{ pr3 = 1 } z;", "pr3"), None);
        assert_eq!(end("pr3 = 1\n;", "pr3"), None);
        assert_eq!(end("0x1 => pr3 = 1, 2 => {}", "pr3"), None);
    }

    /// A write whose statement end the pass cannot find leaves the
    /// function as it is once it writes through.
    #[test]
    fn written_through_needs_each_statement_end() {
        let f = "pub fn f(rt: &Runtime, c: &mut Context) {\n    { c.r[3] = 1 }\n    rt.call(c, 0x82000000);\n    c.r[4] = c.r[3];\n}\n";
        assert_eq!(promote(f), f);
        let g = f.replace("c.r[3] = 1 }", "c.r[3] = 1; }");
        let p = promote(&g);
        assert!(p.contains("pr3 = 1; c.r[3] = pr3; }"), "{p}");
        assert!(
            p.contains("rt.call(c, 0x82000000); pr3 = c.r[3]; pr4 = c.r[4];"),
            "{p}"
        );
        assert!(p.contains("pr4 = pr3; c.r[4] = pr4;"), "{p}");
        assert_eq!(promote_written_through(&g), p);
    }

    /// Uses of the context the pass cannot follow leave the function as it is.
    #[test]
    fn promote_leaves_unknown_context_uses_alone() {
        // lmw indexes registers at run time.
        let h = block_function(
            "h",
            0x8200_0000,
            &[0xBBA1_FFF4, 0x4E80_0020],
            &[],
            4000,
            None,
        );
        assert!(!h.contains(PROMOTED), "{h}");
        // mfxer reads the carry through a method.
        let x = block_function(
            "x",
            0x8200_0000,
            &[0x7C61_02A6, 0x4E80_0020],
            &[],
            4000,
            None,
        );
        assert!(!x.contains(PROMOTED), "{x}");
    }

    #[test]
    fn direct_calls_replace_only_accepted_constant_targets() {
        let code = format!(
            "{} {} {{ let t: u32 = c.ctr as u32; rt.call(c, t); }}",
            crate::ppc::static_call(0x8210_0000),
            crate::ppc::static_call(0x8220_0000)
        );
        let d = direct_calls(&code, &|t| t == 0x8210_0000);
        assert_eq!(
            d,
            "{ let t: u32 = 0x82100000; rt.call_to(c, t, f_82100000); } \
             { let t: u32 = 0x82200000; rt.call(c, t); } \
             { let t: u32 = c.ctr as u32; rt.call(c, t); }"
        );
        assert_eq!(
            direct_targets(&d),
            std::collections::BTreeSet::from([0x8210_0000])
        );
    }

    /// With direct calls the entry is exported, and promotion reloads after
    /// a direct call that returns and returns right after a direct tail
    /// call (the function writes through, so nothing is stored there).
    #[test]
    fn direct_calls_are_exported_and_promoted() {
        // li r3,1; bl 0x82100000; b 0x82200000
        let f = block_function(
            &function_name(0x8200_0000),
            0x8200_0000,
            &[0x3860_0001, 0x480F_FFFD, 0x481F_FFF8],
            &[],
            4000,
            Some(&|_| true),
        );
        assert!(f.contains("#[no_mangle]\npub fn f_82000000("), "{f}");
        assert!(
            f.contains("{ let t: u32 = 0x82100000; rt.call_to(c, t, f_82100000); pr3 = c.r[3]; plr = c.lr; }"),
            "{f}"
        );
        assert!(
            f.contains("{ let t: u32 = 0x82200000; rt.call_to(c, t, f_82200000); } return;"),
            "{f}"
        );
    }

    #[test]
    fn writes_are_assignments_and_mutable_borrows() {
        let s = "c.r[3] = 1; x == c.r[4]; c.v[5][2] = 0; f(&mut c.v[6]); c.cr <= 2; c.ca |= k;";
        let at = |p: &str| s.find(p).unwrap();
        assert!(writes(s, at("c.r[3]"), at("c.r[3]") + 6));
        assert!(!writes(s, at("c.r[4]"), at("c.r[4]") + 6));
        assert!(writes(s, at("c.v[5]"), at("c.v[5]") + 6));
        assert!(writes(s, at("c.v[6]"), at("c.v[6]") + 6));
        assert!(!writes(s, at("c.cr"), at("c.cr") + 4));
        assert!(writes(s, at("c.ca"), at("c.ca") + 4));
    }
}
