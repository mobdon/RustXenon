//! The last GPU submissions and when the GPU finished each, so a log tells
//! a GPU hang or a slow submission apart from a CPU stall
//! ([`crate::Drawer::watch_submits`]).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Submissions kept, for the dump when the device is lost.
pub(crate) const KEPT: usize = 32;

/// A submission the GPU has not finished after this long is reported, once.
pub(crate) const UNFINISHED: Duration = Duration::from_secs(1);

/// A finished submission this long or longer is reported when it is the
/// longest yet.
pub(crate) const SLOW: Duration = Duration::from_millis(250);

/// How often the watch thread polls the device and reports.
pub(crate) const EVERY: Duration = Duration::from_millis(250);

struct Entry {
    seq: u64,
    at: Instant,
    /// Batches merged into the submission, and its command buffers.
    jobs: usize,
    buffers: usize,
    done: Option<Instant>,
    /// Reported as unfinished already.
    late: bool,
}

/// The last [`KEPT`] submissions.
#[derive(Default)]
pub(crate) struct Ring {
    entries: VecDeque<Entry>,
    next: u64,
    longest: Duration,
    /// Finished submissions that were the longest yet, to report.
    slow: Vec<String>,
}

impl Ring {
    /// Notes a submission of `jobs` batches in `buffers` command buffers,
    /// made at `at`; returns its number for [`Ring::finished`].
    pub(crate) fn submitted(&mut self, at: Instant, jobs: usize, buffers: usize) -> u64 {
        let seq = self.next;
        self.next += 1;
        if self.entries.len() == KEPT {
            self.entries.pop_front();
        }
        self.entries.push_back(Entry {
            seq,
            at,
            jobs,
            buffers,
            done: None,
            late: false,
        });
        seq
    }

    /// Marks submission `seq` finished by the GPU at `at`. Runs in wgpu's
    /// work-done callback, inside another thread's poll or submit: no I/O.
    pub(crate) fn finished(&mut self, seq: u64, at: Instant) {
        let Some(e) = self.entries.iter_mut().find(|e| e.seq == seq) else {
            return;
        };
        e.done = Some(at);
        let took = at.saturating_duration_since(e.at);
        if took > self.longest {
            self.longest = took;
            if took >= SLOW {
                self.slow
                    .push(format!("{}, the longest yet", describe(e, at)));
            }
        }
    }

    /// What is new to report at `now`: each submission still unfinished
    /// after [`UNFINISHED`] (once), and each finished one that was the
    /// longest yet from [`SLOW`] up.
    pub(crate) fn check(&mut self, now: Instant) -> Vec<String> {
        let mut out = std::mem::take(&mut self.slow);
        for e in &mut self.entries {
            if e.done.is_none() && !e.late && now.saturating_duration_since(e.at) >= UNFINISHED {
                e.late = true;
                out.push(describe(e, now));
            }
        }
        out
    }

    /// Every kept submission, oldest first, for a lost device.
    pub(crate) fn dump(&self, now: Instant) -> Vec<String> {
        self.entries.iter().map(|e| describe(e, now)).collect()
    }

    /// Submissions noted, and those of the kept ones not finished.
    pub(crate) fn counts(&self) -> (u64, usize) {
        let open = self.entries.iter().filter(|e| e.done.is_none()).count();
        (self.next, open)
    }
}

/// One line for a submission, as of `now`.
fn describe(e: &Entry, now: Instant) -> String {
    let state = match e.done {
        Some(d) => format!("took {} ms", d.saturating_duration_since(e.at).as_millis()),
        None => format!(
            "unfinished after {} ms",
            now.saturating_duration_since(e.at).as_millis()
        ),
    };
    format!(
        "GPU submission {} ({} batches, {} command buffers) {state}",
        e.seq, e.jobs, e.buffers
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn an_unfinished_submission_is_reported_once_after_a_second() {
        let t0 = Instant::now();
        let mut r = Ring::default();
        let seq = r.submitted(t0, 2, 3);
        assert!(r.check(t0 + 999 * MS).is_empty());
        let late = r.check(t0 + UNFINISHED);
        assert_eq!(
            late,
            ["GPU submission 0 (2 batches, 3 command buffers) unfinished after 1000 ms"]
        );
        assert!(r.check(t0 + 2 * UNFINISHED).is_empty(), "once");
        r.finished(seq, t0 + 3 * UNFINISHED);
        assert_eq!(r.counts(), (1, 0));
    }

    #[test]
    fn only_a_new_longest_from_slow_up_is_reported() {
        let t0 = Instant::now();
        let mut r = Ring::default();
        for took in [100, 300, 260, 400] {
            let seq = r.submitted(t0, 1, 1);
            r.finished(seq, t0 + took * MS);
        }
        // 100 ms is the longest yet but fast; 260 is not the longest.
        assert_eq!(
            r.check(t0),
            [
                "GPU submission 1 (1 batches, 1 command buffers) took 300 ms, the longest yet",
                "GPU submission 3 (1 batches, 1 command buffers) took 400 ms, the longest yet",
            ]
        );
        assert!(r.check(t0).is_empty());
    }

    #[test]
    fn keeps_the_last_submissions_and_ignores_an_evicted_one() {
        let t0 = Instant::now();
        let mut r = Ring::default();
        for _ in 0..KEPT + 5 {
            r.submitted(t0, 1, 1);
        }
        r.finished(0, t0 + 2 * UNFINISHED);
        let dump = r.dump(t0 + 10 * MS);
        assert_eq!(dump.len(), KEPT);
        assert!(dump[0].starts_with("GPU submission 5 "), "{}", dump[0]);
        assert!(
            r.check(t0 + 10 * MS).is_empty(),
            "an evicted one is not the longest"
        );
        assert_eq!(r.counts(), ((KEPT + 5) as u64, KEPT));
    }
}
