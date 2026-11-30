//! Run-time wrappers for game functions named by role in the game's
//! `hooks.toml` (baked in by `build.rs`). One path for every feature that
//! wraps such functions, so a fix to the lookup lands once.

use std::sync::OnceLock;
use xenon_rt::{GuestFn, Runtime};

include!(concat!(env!("OUT_DIR"), "/games.rs"));

/// One function to wrap: where the game's original goes, and the hook that
/// replaces it (and calls the original through that slot).
pub(crate) type Wrap<'a> = (&'a OnceLock<GuestFn>, GuestFn);

/// The text of the hook file baked in for the executable `sha256`, if any.
fn hook_file(sha256: &str) -> Option<&'static str> {
    GAMES
        .iter()
        .find(|g| g.0.eq_ignore_ascii_case(sha256))
        .map(|g| g.1)
}

/// The addresses of the roles `names` in the hook file `text` for
/// `sha256`, when it names them all.
fn roles_in<const N: usize>(text: &str, sha256: &str, names: [&str; N]) -> Option<[u32; N]> {
    let h = xenon_recomp::hooks::Hooks::parse(text, sha256).ok()?;
    let mut addrs = [0; N];
    for (a, name) in addrs.iter_mut().zip(names) {
        *a = *h.hooks.get(name)?;
    }
    Some(addrs)
}

/// The addresses of the roles `names` in the hook file baked in for the
/// executable `sha256`, when it names them all.
pub(crate) fn roles<const N: usize>(sha256: &str, names: [&str; N]) -> Option<[u32; N]> {
    hook_file(sha256).and_then(|t| roles_in(t, sha256, names))
}

/// Wraps the functions at the roles `names` with `wraps`, in the same
/// order, when this game's hook file names them all. `what` names the
/// feature in the log. Call before [`Runtime::share`], after the game's
/// functions are registered.
pub(crate) fn wrap_roles<const N: usize>(
    rt: &mut Runtime,
    sha256: &str,
    names: [&str; N],
    wraps: [Wrap; N],
    what: &str,
) {
    if let Some(addrs) = roles(sha256, names) {
        wrap(rt, addrs, wraps, what);
    }
}

/// Wraps the functions at `addrs` with `wraps`, or none of them when the
/// build lacks any: a hook with an empty original slot would panic.
pub(crate) fn wrap<const N: usize>(
    rt: &mut Runtime,
    addrs: [u32; N],
    wraps: [Wrap; N],
    what: &str,
) {
    let originals = addrs.map(|a| rt.function(a));
    if originals.iter().any(Option::is_none) {
        crate::log(&format!(
            "{what}: the hook file names functions this build lacks"
        ));
        return;
    }
    for ((addr, original), (slot, hook)) in addrs.into_iter().zip(originals).zip(wraps) {
        let _ = slot.set(original.unwrap());
        rt.set_override(addr, hook);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xenon_rt::{Context, GuestMemory};

    const SHA: &str = "00000000000000000000000000000000000000000000000000000000000000aa";
    const NAMES: [&str; 2] = ["first_role", "second_role"];

    #[test]
    fn reads_all_roles_or_none() {
        let both = format!(
            "sha256 = \"{SHA}\"\n[hooks]\nfirst_role = 0x82000100\n\
             second_role = 0x82000200\nframe_present = 0x82000300\n"
        );
        assert_eq!(
            roles_in(&both, SHA, NAMES),
            Some([0x8200_0100, 0x8200_0200])
        );
        let one = "[hooks]\nsecond_role = 0x82000200\n";
        assert_eq!(roles_in(one, SHA, NAMES), None);
        let other_game = SHA.replace("aa", "bb");
        assert_eq!(roles_in(&both, &other_game, NAMES), None);
        assert_eq!(roles_in("not toml [", SHA, NAMES), None);
    }

    #[test]
    fn a_game_without_a_hook_file_wraps_nothing() {
        static SLOT: OnceLock<GuestFn> = OnceLock::new();
        let mut rt = Runtime::new(GuestMemory::new(1 << 16));
        rt.register(0x8200_0100, plain);
        wrap_roles(&mut rt, SHA, ["first_role"], [(&SLOT, hook)], "test");
        assert!(SLOT.get().is_none());
    }

    /// Stand-ins that say which ran: the game's function, and a hook.
    fn plain(_: &Runtime, c: &mut Context) {
        c.r[3] = 1;
    }
    fn hook(_: &Runtime, c: &mut Context) {
        c.r[3] = 2;
    }

    #[test]
    fn a_build_lacking_one_function_wraps_none() {
        static FIRST: OnceLock<GuestFn> = OnceLock::new();
        static SECOND: OnceLock<GuestFn> = OnceLock::new();
        let mut rt = Runtime::new(GuestMemory::new(1 << 16));
        rt.register(0x8200_0100, plain); // 0x82000200 is missing
        wrap(
            &mut rt,
            [0x8200_0100, 0x8200_0200],
            [(&FIRST, hook), (&SECOND, hook)],
            "test",
        );
        assert!(FIRST.get().is_none() && SECOND.get().is_none());
        let mut c = Context::new();
        rt.call(&mut c, 0x8200_0100);
        assert_eq!(c.r[3], 1, "the plain function still runs");
    }

    #[test]
    fn wraps_every_function_when_all_are_there() {
        static ONLY: OnceLock<GuestFn> = OnceLock::new();
        let mut rt = Runtime::new(GuestMemory::new(1 << 16));
        rt.register(0x8200_0100, plain);
        wrap(&mut rt, [0x8200_0100], [(&ONLY, hook)], "test");
        assert!(ONLY.get().is_some());
        let mut c = Context::new();
        rt.call(&mut c, 0x8200_0100);
        assert_eq!(c.r[3], 2, "the hook runs");
    }
}
