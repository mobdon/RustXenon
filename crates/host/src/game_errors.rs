//! Logs a title's own error reports, then runs them as before. Release
//! builds often still format their asserts and errors and throw the text
//! away, and a debug-break trap may follow, so the log line says why a run
//! stopped. Two functions, named by role in the game's `hooks.toml`:
//!
//! - `error_report` (object, type, id, message, source file, line): a
//!   library's assert and error report. Logged as `[game error]`.
//! - `script_error` (state, printf-style message, arguments): the script
//!   machine's runtime error, before it unwinds. Logged as `[script error]`.
//!
//! A game without a role logs nothing more for it.

use std::sync::OnceLock;
use xenon_rt::{Context, GuestFn, Runtime};

use crate::kernel::rtl::{format, Args};
use crate::kernel::{arg, cstr};

static REPORT: OnceLock<GuestFn> = OnceLock::new();
static SCRIPT: OnceLock<GuestFn> = OnceLock::new();

/// Longest guest text read for one line.
const TEXT_MAX: u32 = 512;

/// Wraps the roles this game's hook file names. Call before
/// [`Runtime::share`], after the game's functions are registered.
pub fn install(rt: &mut Runtime, sha256: &str) {
    let [report, script] = crate::hook_roles::each_role(sha256, ["error_report", "script_error"]);
    if let Some(a) = report {
        crate::hook_roles::wrap(rt, [a], [(&REPORT, error_report)], "error report");
    }
    if let Some(a) = script {
        crate::hook_roles::wrap(rt, [a], [(&SCRIPT, script_error)], "script error");
    }
}

/// Guest text at `a`, or `?` for a pointer that cannot be read.
fn text(rt: &Runtime, a: u32) -> String {
    if a == 0 || !xenon_rt::guard::readable(a, TEXT_MAX) {
        return "?".into();
    }
    cstr(rt, a).chars().take(TEXT_MAX as usize).collect()
}

fn error_report(rt: &Runtime, c: &mut Context) {
    let (kind, id, line) = (arg(rt, c, 1), arg(rt, c, 2), arg(rt, c, 5));
    let (message, file) = (text(rt, arg(rt, c, 3)), text(rt, arg(rt, c, 4)));
    crate::log(&format!(
        "[game error] type {kind} {file}({line}) [{id:#x}]: {}",
        message.trim_end()
    ));
    (REPORT.get().unwrap())(rt, c);
}

fn script_error(rt: &Runtime, c: &mut Context) {
    let fmt = text(rt, arg(rt, c, 1));
    let args = Args::Regs {
        next: 5,
        stack: c.r[1] as u32 + 0x50,
    };
    crate::log(&format!(
        "[script error] {}",
        format(rt, c, &fmt, args).trim_end()
    ));
    (SCRIPT.get().unwrap())(rt, c);
}

#[cfg(test)]
mod tests {
    use super::*;
    use xenon_rt::GuestMemory;

    /// The new title's hook file names both roles; a wrapped report still
    /// runs the game's own function.
    #[test]
    fn wrapped_report_still_runs_the_original() {
        const SHA: &str = "afce439f1c552bb526d7a97c90c08d92479e96196824734ae3006073ddc5c0fc";
        let [report, script] = crate::hook_roles::each_role(SHA, ["error_report", "script_error"]);
        let (report, _) = (report.unwrap(), script.unwrap());
        fn original(_: &Runtime, c: &mut Context) {
            c.r[3] = 7;
        }
        let mut rt = Runtime::new(GuestMemory::new(1 << 16));
        rt.register(report, original);
        install(&mut rt, SHA);
        rt.mem.write_bytes(0x100, b"bad thing\0");
        rt.mem.write_bytes(0x200, b"Source\\File.cpp\0");
        let mut c = Context::new();
        (c.r[4], c.r[5], c.r[6], c.r[7], c.r[8]) = (2, 0x1234, 0x100, 0x200, 42);
        rt.call(&mut c, report);
        assert_eq!(c.r[3], 7);
    }
}
