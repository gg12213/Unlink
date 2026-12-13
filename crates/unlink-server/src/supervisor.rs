//! Repeated connection attempts with bounded backoff, cancellation and exhaustion.
//!
//! Pure policy: the caller supplies the attempt, the wait (which can report cancellation) and a
//! message sink, so tests run with fakes and no clock. Status: unit-tested only.

/// How one attempt ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attempt {
    /// A headset connected, streamed (or tried to) and the session ended.
    Served,
    /// A recoverable failure; the message is shown and the attempt retried after a delay.
    Failed(String),
    /// A failure retrying cannot fix (for example a changed certificate).
    Fatal(String),
    Cancelled,
}

#[derive(Debug, Clone, Copy)]
pub struct Policy {
    pub initial_ms: u64,
    pub max_ms: u64,
    /// Give up after this many failures in a row (a served session resets the count).
    pub max_consecutive_failures: u32,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            initial_ms: 1_000,
            max_ms: 30_000,
            max_consecutive_failures: 10,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ending {
    Cancelled,
    Fatal(String),
    Exhausted { failures: u32, last: String },
}

/// Run attempts until cancelled, fatally failed, or out of retries. `wait(ms)` returns `false`
/// when the user cancelled during the wait.
pub fn supervise(
    policy: Policy,
    attempt: &mut impl FnMut() -> Attempt,
    wait: &mut impl FnMut(u64) -> bool,
    say: &mut impl FnMut(&str),
) -> Ending {
    let mut delay = policy.initial_ms;
    let mut failures = 0u32;
    loop {
        match attempt() {
            Attempt::Cancelled => return Ending::Cancelled,
            Attempt::Fatal(m) => return Ending::Fatal(m),
            Attempt::Served => {
                failures = 0;
                delay = policy.initial_ms;
            }
            Attempt::Failed(m) => {
                failures += 1;
                if failures >= policy.max_consecutive_failures {
                    return Ending::Exhausted { failures, last: m };
                }
                say(&m);
                say(&format!(
                    "Waiting for the headset again in {} s (attempt {} of {}).",
                    delay.div_ceil(1000),
                    failures + 1,
                    policy.max_consecutive_failures
                ));
                if !wait(delay) {
                    return Ending::Cancelled;
                }
                delay = (delay * 2).min(policy.max_ms);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(
        results: Vec<Attempt>,
        policy: Policy,
        cancel_wait_at: Option<usize>,
    ) -> (Ending, Vec<u64>, usize) {
        let mut results = results.into_iter();
        let mut waits = Vec::new();
        let mut attempts = 0;
        let end = supervise(
            policy,
            &mut || {
                attempts += 1;
                results.next().unwrap_or(Attempt::Cancelled)
            },
            &mut |ms| {
                waits.push(ms);
                cancel_wait_at != Some(waits.len())
            },
            &mut |_| {},
        );
        (end, waits, attempts)
    }

    fn failed() -> Attempt {
        Attempt::Failed("x".into())
    }

    #[test]
    fn delays_double_up_to_the_cap() {
        let p = Policy {
            initial_ms: 1_000,
            max_ms: 5_000,
            max_consecutive_failures: 99,
        };
        let (end, waits, _) = run(vec![failed(); 6], p, None);
        assert_eq!(end, Ending::Cancelled);
        assert_eq!(waits, [1000, 2000, 4000, 5000, 5000, 5000]);
    }

    #[test]
    fn a_served_session_resets_delay_and_failure_count() {
        let p = Policy {
            initial_ms: 1_000,
            max_ms: 30_000,
            max_consecutive_failures: 3,
        };
        let results = vec![
            failed(),
            failed(),
            Attempt::Served,
            failed(),
            failed(),
            Attempt::Cancelled,
        ];
        let (end, waits, _) = run(results, p, None);
        assert_eq!(end, Ending::Cancelled, "never reached three in a row");
        assert_eq!(waits, [1000, 2000, 1000, 2000]);
    }

    #[test]
    fn retries_are_exhausted_after_the_limit() {
        let p = Policy {
            initial_ms: 10,
            max_ms: 100,
            max_consecutive_failures: 3,
        };
        let (end, waits, attempts) = run(vec![failed(); 10], p, None);
        assert_eq!(
            end,
            Ending::Exhausted {
                failures: 3,
                last: "x".into()
            }
        );
        assert_eq!((waits.len(), attempts), (2, 3));
    }

    #[test]
    fn fatal_and_cancelled_end_at_once() {
        let p = Policy::default();
        let (end, waits, attempts) = run(vec![Attempt::Fatal("rotated".into())], p, None);
        assert_eq!(
            (end, waits.len(), attempts),
            (Ending::Fatal("rotated".into()), 0, 1)
        );
        let (end, _, attempts) = run(vec![Attempt::Cancelled], p, None);
        assert_eq!((end, attempts), (Ending::Cancelled, 1));
    }

    #[test]
    fn cancelling_during_the_wait_stops_without_another_attempt() {
        let (end, waits, attempts) = run(vec![failed(), failed()], Policy::default(), Some(1));
        assert_eq!((end, waits.len(), attempts), (Ending::Cancelled, 1, 1));
    }

    #[test]
    fn messages_name_the_wait_and_attempt_numbers() {
        let mut lines = Vec::new();
        let mut once = vec![failed(), Attempt::Cancelled].into_iter();
        supervise(
            Policy::default(),
            &mut || once.next().unwrap(),
            &mut |_| true,
            &mut |m| lines.push(m.to_string()),
        );
        assert_eq!(lines[0], "x");
        assert!(lines[1].contains("in 1 s") && lines[1].contains("attempt 2 of 10"));
    }
}
