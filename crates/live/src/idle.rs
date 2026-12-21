//! Notices that nobody uses the call any more, so that a forgotten one does
//! not stay open and billed.
//!
//! Idle means: the user is not talking, the assistant is not audible and no
//! function call is running. After a while of that the call is announced to
//! end, and some time later it ends.

use std::time::Duration;
use tokio::time::Instant;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdlePolicy {
    /// Silence before the warning.
    pub warn_after: Duration,
    /// From the warning to the end of the call.
    pub close_after: Duration,
    /// Said aloud by the assistant, in its own words, along with the warning.
    pub notice: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Warn,
    Close,
}

pub struct IdleTimer {
    /// Absent when the feature is off.
    policy: Option<IdlePolicy>,
    /// The last moment somebody did something.
    since: Instant,
    warned: Option<Instant>,
    running_tools: usize,
}

impl IdleTimer {
    pub fn new(policy: Option<IdlePolicy>, now: Instant) -> Self {
        Self {
            policy,
            since: now,
            warned: None,
            running_tools: 0,
        }
    }

    pub fn policy(&self) -> Option<&IdlePolicy> {
        self.policy.as_ref()
    }

    /// Restarts the timer. Returns whether that withdrew a warning.
    pub fn activity(&mut self, now: Instant) -> bool {
        self.since = now;
        self.warned.take().is_some()
    }

    /// Like [`Self::activity`], and idle time stands still until the call ends.
    pub fn tool_started(&mut self, now: Instant) -> bool {
        self.running_tools += 1;
        self.activity(now)
    }

    pub fn tool_finished(&mut self, now: Instant) {
        self.running_tools = self.running_tools.saturating_sub(1);
        self.activity(now);
    }

    /// What is due now. `speaking` is whether the assistant is audible. That
    /// postpones the warning, but never withdraws one: the warning itself is
    /// spoken. The end waits until the assistant has finished its sentence.
    pub fn step(&mut self, now: Instant, speaking: bool) -> Option<Step> {
        let policy = self.policy.as_ref()?;
        if let Some(warned) = self.warned {
            return (!speaking && now - warned >= policy.close_after).then_some(Step::Close);
        }
        if speaking || self.running_tools > 0 {
            self.since = now;
        }
        if now - self.since < policy.warn_after {
            return None;
        }
        self.warned = Some(now);
        Some(Step::Warn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn s(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    fn timer() -> (IdleTimer, Instant) {
        let start = Instant::now();
        let policy = IdlePolicy {
            warn_after: s(180),
            close_after: s(60),
            notice: String::new(),
        };
        (IdleTimer::new(Some(policy), start), start)
    }

    #[test]
    fn warns_once_and_closes_later() {
        let (mut timer, start) = timer();
        assert_eq!(timer.step(start + s(179), false), None);
        assert_eq!(timer.step(start + s(180), false), Some(Step::Warn));
        assert_eq!(timer.step(start + s(181), false), None);
        assert_eq!(timer.step(start + s(239), false), None);
        assert_eq!(timer.step(start + s(240), false), Some(Step::Close));
    }

    #[test]
    fn activity_restarts_the_timer_and_withdraws_the_warning() {
        let (mut timer, start) = timer();
        assert!(!timer.activity(start + s(100)), "nothing to withdraw");
        assert_eq!(timer.step(start + s(279), false), None);
        assert_eq!(timer.step(start + s(280), false), Some(Step::Warn));
        assert!(timer.activity(start + s(330)));
        assert_eq!(timer.step(start + s(340), false), None, "no close");
        assert_eq!(timer.step(start + s(509), false), None);
        assert_eq!(timer.step(start + s(510), false), Some(Step::Warn));
    }

    #[test]
    fn the_assistant_postpones_the_warning_but_does_not_withdraw_it() {
        let (mut timer, start) = timer();
        assert_eq!(timer.step(start + s(200), true), None);
        assert_eq!(timer.step(start + s(379), false), None);
        assert_eq!(timer.step(start + s(380), false), Some(Step::Warn));
        assert_eq!(timer.step(start + s(383), true), None, "the warning");
        assert_eq!(timer.step(start + s(440), true), None, "mid-sentence");
        assert_eq!(timer.step(start + s(441), false), Some(Step::Close));
    }

    #[test]
    fn idle_time_starts_after_the_last_running_tool() {
        let (mut timer, start) = timer();
        timer.tool_started(start);
        timer.tool_started(start);
        assert_eq!(timer.step(start + s(1000), false), None);
        timer.tool_finished(start + s(1000));
        assert_eq!(timer.step(start + s(2000), false), None, "one is left");
        timer.tool_finished(start + s(2000));
        assert_eq!(timer.step(start + s(2179), false), None);
        assert_eq!(timer.step(start + s(2180), false), Some(Step::Warn));
        assert!(timer.tool_started(start + s(2190)), "withdraws the warning");
        assert_eq!(timer.step(start + s(9000), false), None);
    }

    #[test]
    fn without_a_policy_nothing_happens() {
        let start = Instant::now();
        let mut timer = IdleTimer::new(None, start);
        assert_eq!(timer.step(start + s(100_000), false), None);
    }
}
