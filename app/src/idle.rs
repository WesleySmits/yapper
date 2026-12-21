//! When a call nobody uses ends, and the localized texts around it.

use std::time::Duration;
use t3voice_core::{Locale, t, tf};
use t3voice_live::IdlePolicy;

const WARN_AFTER_S: u64 = 180;
const CLOSE_AFTER_S: u64 = 60;

/// The final status of a call that ended by itself.
pub fn ended(locale: Locale) -> &'static str {
    t(locale, "status.ended_idle")
}

/// `T3VOICE_IDLE_WARN_S` and `T3VOICE_IDLE_CLOSE_S` replace the defaults; 0
/// for either leaves a silent call open.
pub fn from_env_for(locale: Locale) -> Option<IdlePolicy> {
    let var = |name: &str| std::env::var(name).ok();
    policy(
        locale,
        var("T3VOICE_IDLE_WARN_S"),
        var("T3VOICE_IDLE_CLOSE_S"),
    )
}

fn policy(locale: Locale, warn: Option<String>, close: Option<String>) -> Option<IdlePolicy> {
    // A typo must not leave a call open, so it falls back to the default.
    let seconds = |value: Option<String>, default| {
        value
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(default)
    };
    let (warn, close) = (seconds(warn, WARN_AFTER_S), seconds(close, CLOSE_AFTER_S));
    (warn > 0 && close > 0).then(|| IdlePolicy {
        warn_after: Duration::from_secs(warn),
        close_after: Duration::from_secs(close),
        notice: notice_for(locale, close),
    })
}

pub fn notice_for(locale: Locale, close: u64) -> String {
    let time = match close {
        60 => t(locale, "idle.duration.one_minute").to_owned(),
        _ if close.is_multiple_of(60) => {
            let count = (close / 60).to_string();
            tf(locale, "idle.duration.minutes", &[("count", &count)])
        }
        _ => {
            let count = close.to_string();
            tf(locale, "idle.duration.seconds", &[("count", &count)])
        }
    };
    tf(locale, "idle.notice", &[("time", &time)])
}

/// Whole seconds remaining, rounded up, for status and dial formatting.
pub fn remaining_seconds(left: Duration) -> u64 {
    left.as_millis().div_ceil(1000) as u64
}

/// The status line while the warning stands.
pub fn countdown_for(locale: Locale, left: Duration) -> String {
    let seconds = remaining_seconds(left).to_string();
    tf(locale, "idle.countdown", &[("seconds", &seconds)])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn periods(warn: Option<&str>, close: Option<&str>) -> Option<(u64, u64)> {
        policy(
            Locale::Nl,
            warn.map(str::to_owned),
            close.map(str::to_owned),
        )
        .map(|p| (p.warn_after.as_secs(), p.close_after.as_secs()))
    }

    #[test]
    fn zero_switches_it_off_and_nonsense_does_not() {
        assert_eq!(periods(None, None), Some((180, 60)));
        assert_eq!(periods(Some("5"), Some("3")), Some((5, 3)));
        assert_eq!(periods(Some("0"), None), None);
        assert_eq!(periods(None, Some("0")), None);
        assert_eq!(periods(Some("drie"), Some("-1")), Some((180, 60)));
    }

    #[test]
    fn texts_name_the_time_that_is_left() {
        assert!(notice_for(Locale::Nl, 60).ends_with("over een minuut."));
        assert!(notice_for(Locale::Nl, 120).ends_with("over 2 minuten."));
        assert!(notice_for(Locale::Nl, 45).ends_with("over 45 seconden."));
        assert!(countdown_for(Locale::Nl, Duration::from_millis(59_300)).ends_with("over 60 s"));
        assert!(countdown_for(Locale::Nl, Duration::ZERO).ends_with("over 0 s"));

        assert!(notice_for(Locale::En, 60).ends_with("in one minute."));
        assert!(notice_for(Locale::En, 120).ends_with("in 2 minutes."));
        assert!(notice_for(Locale::En, 45).ends_with("in 45 seconds."));
        assert_eq!(
            countdown_for(Locale::En, Duration::from_secs(18)),
            "Quiet · call ends in 18 s"
        );
    }
}
