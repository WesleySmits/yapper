pub mod contracts;
pub mod i18n;
pub mod owner_name;
#[cfg(unix)]
pub mod private_file;
pub mod redact;
pub mod secrets;

pub use contracts::*;
pub use i18n::{LOCALE_ENV, Locale, active_locale, set_active_locale, t, tf};
pub use owner_name::{NEUTRAL_OWNER_NAME, OwnerName};

/// Diagnostic line on stderr. Call sites must never pass secrets, tokens,
/// `Authorization` values, or audio payloads.
#[macro_export]
macro_rules! logln {
    ($($arg:tt)*) => {
        eprintln!("[t3-voice {}] {}", $crate::clock(), format_args!($($arg)*))
    };
}

/// Wall-clock time of day in UTC, `HH:MM:SS`, for diagnostic lines.
pub fn clock() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format!(
        "{:02}:{:02}:{:02}Z",
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60
    )
}
