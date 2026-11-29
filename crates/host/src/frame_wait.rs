//! Sleeps instead of spinning while a title waits for the GPU to catch up
//! with the frames it already queued.
//!
//! Some titles poll a frame-count query in a tight loop until fewer frames
//! are in flight, with no kernel call in the loop, so the host thread burns
//! a core for most of every frame. Two functions, named by role in the
//! game's `hooks.toml` (baked in by `build.rs`), are wrapped at run time, so
//! the generated code needs no rebuild:
//!
//! - `frames_in_flight_wait`: the waiting loop. Wrapped only to mark where a
//!   wait starts and ends.
//! - `frame_counts` (device, out buffer): the query the loop polls. Writes
//!   three words to the out buffer.
//!
//! The first query of a wait, and every query outside a wait, runs as
//! before. A repeat in one wait whose answer is the same as the one before
//! it sleeps until the answer changes, so the guest sees the same answers,
//! only fewer repeats. The counters change in the title's graphics
//! interrupt callback, after which the host calls [`frames_retired`]; a
//! change made without that is still seen within the channel's 1 ms nap.
//! The sleep has its own [`WakeChannel`], so guest event and semaphore
//! signals neither pay for it nor wake it. A game without the roles keeps
//! the spin.

use std::cell::Cell;
use std::sync::OnceLock;
use std::time::Duration;
use xenon_rt::sync::WakeChannel;
use xenon_rt::{Context, GuestFn, Runtime};

/// Longest sleep in one query. Running out only hands the unchanged answer
/// back to the guest, which asks again, so this bounds a sleep without
/// changing what the guest sees.
const PATIENCE: Duration = Duration::from_millis(100);

/// Words the query writes to its out buffer.
const ANSWER_WORDS: u32 = 3;

type Answer = [u32; ANSWER_WORDS as usize];

static WAIT: OnceLock<GuestFn> = OnceLock::new();
static QUERY: OnceLock<GuestFn> = OnceLock::new();
/// Where repeated queries sleep until the interrupt callback has run.
static RETIRES: WakeChannel = WakeChannel::new();

thread_local! {
    /// Whether this thread is inside the game's wait.
    static IN_WAIT: Cell<bool> = const { Cell::new(false) };
    /// This thread's previous answer in the current wait; none at its start.
    static LAST: Cell<Option<Answer>> = const { Cell::new(None) };
}

/// Wraps the game's wait and query, when its hook file names them. Call
/// before [`Runtime::share`], after the game's functions are registered.
pub fn install(rt: &mut Runtime, sha256: &str) {
    crate::hook_roles::wrap_roles(
        rt,
        sha256,
        ["frames_in_flight_wait", "frame_counts"],
        [(&WAIT, frames_in_flight_wait), (&QUERY, frame_counts)],
        "frame wait",
    );
}

/// Wakes a sleeping frame-count query. Call after the title's graphics
/// interrupt callback, which retires frames. One atomic load when nobody
/// sleeps.
pub fn frames_retired() {
    RETIRES.signal();
}

fn frames_in_flight_wait(rt: &Runtime, c: &mut Context) {
    LAST.with(|l| l.set(None));
    let outer = IN_WAIT.with(|w| w.replace(true));
    (WAIT.get().unwrap())(rt, c);
    IN_WAIT.with(|w| w.set(outer));
}

/// Runs the game's query and reads back what it wrote to the buffer at `out`.
fn ask(rt: &Runtime, c: &mut Context, out: u32) -> Answer {
    (QUERY.get().unwrap())(rt, c);
    std::array::from_fn(|i| rt.mem.read_u32(out + 4 * i as u32))
}

fn frame_counts(rt: &Runtime, c: &mut Context) {
    if !IN_WAIT.with(Cell::get) {
        // Only the wait's own repeats are known to be polling.
        return (QUERY.get().unwrap())(rt, c);
    }
    let out = c.r[4] as u32;
    let mut answer = ask(rt, c, out);
    if LAST.with(Cell::get) == Some(answer) {
        // Each check re-runs the query, so the last run leaves the buffer
        // and registers exactly as one plain call would.
        let seen = answer;
        answer = RETIRES
            .wait(Some(PATIENCE), || {
                Some(ask(rt, c, out)).filter(|a| *a != seen)
            })
            .unwrap_or(seen);
    }
    LAST.with(|l| l.set(Some(answer)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Instant;
    use xenon_rt::GuestMemory;

    const WAIT_AT: u32 = 0x8200_0100;
    const QUERY_AT: u32 = 0x8200_0200;
    /// Stand-in device counters: frames submitted, frames retired.
    const SUBMITTED: u32 = 0x100;
    const RETIRED: u32 = 0x104;
    /// The query's out buffer.
    const OUT: u32 = 0x200;
    /// Frames the stand-in wait lets be in flight.
    const MAX_IN_FLIGHT: u32 = 2;

    thread_local! {
        /// Query calls the stand-in game made on this thread.
        static QUERIES: Cell<u32> = const { Cell::new(0) };
    }

    /// Stand-in for the game's query: (0, submitted, submitted - retired),
    /// clobbering a scratch register as the real one does.
    fn game_query(rt: &Runtime, c: &mut Context) {
        QUERIES.with(|q| q.set(q.get() + 1));
        let (s, r) = (rt.mem.read_u32(SUBMITTED), rt.mem.read_u32(RETIRED));
        let out = c.r[4] as u32;
        rt.mem.write_u32(out, 0);
        rt.mem.write_u32(out + 4, s);
        rt.mem.write_u32(out + 8, s.wrapping_sub(r));
        c.r[11] = s.wrapping_sub(r) as u64;
    }

    /// Stand-in for the game's wait: polls the query until fewer than
    /// [`MAX_IN_FLIGHT`] frames are in flight.
    fn game_wait(rt: &Runtime, c: &mut Context) {
        loop {
            c.r[4] = OUT as u64;
            rt.call(c, QUERY_AT);
            if rt.mem.read_u32(OUT + 8) < MAX_IN_FLIGHT {
                return;
            }
        }
    }

    /// A runtime with the stand-ins wrapped, `in_flight` frames queued.
    fn game(in_flight: u32) -> Runtime {
        let mut rt = Runtime::new(GuestMemory::new(1 << 16));
        rt.register(WAIT_AT, game_wait);
        rt.register(QUERY_AT, game_query);
        let _ = WAIT.set(game_wait);
        let _ = QUERY.set(game_query);
        rt.set_override(WAIT_AT, frames_in_flight_wait);
        rt.set_override(QUERY_AT, frame_counts);
        rt.mem.write_u32(SUBMITTED, 10);
        rt.mem.write_u32(RETIRED, 10 - in_flight);
        rt
    }

    /// Runs `f` as if inside a new wait, as the game's wait loop is.
    fn in_wait(f: impl FnOnce()) {
        LAST.with(|l| l.set(None));
        IN_WAIT.with(|w| w.set(true));
        f();
        IN_WAIT.with(|w| w.set(false));
    }

    /// One query; returns how many times the game's query ran for it, so 1
    /// means it did not sleep.
    fn query(rt: &Runtime, c: &mut Context) -> u32 {
        let before = QUERIES.with(Cell::get);
        c.r[4] = OUT as u64;
        rt.call(c, QUERY_AT);
        QUERIES.with(Cell::get) - before
    }

    #[test]
    fn first_query_and_changed_answers_return_at_once() {
        let rt = game(2);
        let mut c = Context::new();
        in_wait(|| {
            assert_eq!(query(&rt, &mut c), 1);
            assert_eq!(rt.mem.read_u32(OUT + 8), 2);
            rt.mem.write_u32(RETIRED, 9); // a frame retired between the calls
            assert_eq!(query(&rt, &mut c), 1);
        });
        assert_eq!(rt.mem.read_u32(OUT + 8), 1);
        assert_eq!(c.r[11], 1, "registers as the plain query leaves them");
    }

    #[test]
    fn a_repeat_outside_a_wait_never_sleeps() {
        let rt = game(2);
        let mut c = Context::new();
        assert_eq!(query(&rt, &mut c), 1);
        assert_eq!(query(&rt, &mut c), 1, "same answer, but no wait");
    }

    #[test]
    fn a_repeat_sleeps_until_frames_retire() {
        let rt = game(2);
        let mut c = Context::new();
        let delay = Duration::from_millis(30);
        let t = Instant::now();
        in_wait(|| {
            query(&rt, &mut c);
            std::thread::scope(|s| {
                s.spawn(|| {
                    std::thread::sleep(delay);
                    rt.mem.write_u32(RETIRED, 9);
                    frames_retired();
                });
                assert!(query(&rt, &mut c) > 1, "it slept");
            });
        });
        assert!(t.elapsed() >= delay, "{:?}", t.elapsed());
        assert_eq!(rt.mem.read_u32(OUT + 8), 1);
    }

    #[test]
    fn an_unsignalled_change_is_still_seen() {
        let rt = game(2);
        let mut c = Context::new();
        let mut slept_for = Duration::ZERO;
        in_wait(|| {
            query(&rt, &mut c);
            let t = Instant::now();
            std::thread::scope(|s| {
                s.spawn(|| {
                    std::thread::sleep(Duration::from_millis(10));
                    rt.mem.write_u32(RETIRED, 9); // no frames_retired
                });
                query(&rt, &mut c);
            });
            slept_for = t.elapsed();
        });
        assert!(slept_for < PATIENCE, "{slept_for:?}");
        assert_eq!(rt.mem.read_u32(OUT + 8), 1);
    }

    #[test]
    fn a_repeat_with_no_change_returns_after_patience() {
        let rt = game(2);
        let mut c = Context::new();
        in_wait(|| {
            query(&rt, &mut c);
            let t = Instant::now();
            query(&rt, &mut c);
            assert!(t.elapsed() >= PATIENCE, "{:?}", t.elapsed());
        });
        assert_eq!(rt.mem.read_u32(OUT + 8), 2, "the unchanged answer");
        assert_eq!(c.r[11], 2);
    }

    #[test]
    fn frames_retired_wakes_the_sleeper() {
        let (looked, first_look) = mpsc::channel();
        let done = AtomicBool::new(false);
        let before = RETIRES.signals();
        let bumped = std::thread::scope(|s| {
            s.spawn(|| {
                RETIRES.wait(None, || {
                    let _ = looked.send(());
                    done.load(Ordering::SeqCst).then_some(())
                })
            });
            first_look.recv().unwrap(); // the sleeper is counted in
                                        // Signal before letting the sleeper go: it stays counted in until
                                        // it sees `done`, so the signal always finds it.
            frames_retired();
            let bumped = RETIRES.signals() > before;
            done.store(true, Ordering::SeqCst);
            bumped
        });
        assert!(bumped, "the signal found the sleeper");
    }

    #[test]
    fn the_wait_ends_when_frames_retire_without_spinning() {
        let rt = game(3);
        let mut c = Context::new();
        let before = QUERIES.with(Cell::get);
        std::thread::scope(|s| {
            s.spawn(|| {
                for retired in [8, 9] {
                    std::thread::sleep(Duration::from_millis(10));
                    rt.mem.write_u32(RETIRED, retired);
                    frames_retired();
                }
            });
            rt.call(&mut c, WAIT_AT);
        });
        assert_eq!(rt.mem.read_u32(OUT + 8), 1);
        // A spin makes thousands of queries in 20 ms; a sleep, one per nap.
        let calls = QUERIES.with(Cell::get) - before;
        assert!(calls < 200, "{calls} queries");
        assert!(!IN_WAIT.with(Cell::get), "the wait's end is marked");
    }

    #[test]
    fn a_new_wait_never_sleeps_on_the_first_query() {
        let rt = game(1);
        let mut c = Context::new();
        rt.call(&mut c, WAIT_AT); // ends with one in flight
        let before = QUERIES.with(Cell::get);
        rt.call(&mut c, WAIT_AT); // same answer, but a new wait
        assert_eq!(QUERIES.with(Cell::get) - before, 1);
    }
}
