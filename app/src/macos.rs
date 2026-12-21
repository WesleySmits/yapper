//! Small macOS queries and window glue.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Time since the kernel created this process. Unlike a clock started in
/// `main`, it includes dyld, code-signature checks and static initialisers.
pub fn since_process_start() -> Option<Duration> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: the buffer is exactly `size` bytes and is read only when the
    // kernel reports that it filled all of it.
    let info = unsafe {
        let written = libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        );
        if written != size {
            return None;
        }
        info.assume_init()
    };
    let started = UNIX_EPOCH
        + Duration::from_secs(info.pbi_start_tvsec)
        + Duration::from_micros(info.pbi_start_tvusec);
    SystemTime::now().duration_since(started).ok()
}

/// Brings this app's windows back from the Dock; activating one does not.
/// Not from within a GPUI update: AppKit calls back into the window.
pub fn unminimize_windows() {
    let Some(mtm) = objc2::MainThreadMarker::new() else {
        return;
    };
    for window in objc2_app_kit::NSApplication::sharedApplication(mtm).windows() {
        if window.isMiniaturized() {
            window.deminiaturize(None);
        }
    }
}

/// Where the windowed app writes its diagnostics: event types, tool names and
/// error messages. Never keys, audio, transcript text or tool results. The
/// file is private to its owner (`0600`) and is emptied once it passes
/// [`LOG_LIMIT`] bytes at launch.
pub const LOG_FILE: &str = "Library/Logs/T3 Voice/t3-voice.log";
const LOG_LIMIT: u64 = 2 * 1024 * 1024;

/// Launched from Finder, stderr leads nowhere. Send it to [`LOG_FILE`] then, so
/// that a call that went wrong can be read back afterwards. In a terminal
/// stderr stays where it is. A log path that is not a private regular file of
/// this user is left alone, and stderr then stays where it was.
pub fn log_to_file_unless_terminal() {
    use std::os::fd::AsRawFd;
    // SAFETY: plain queries and a dup2 on this process's own descriptors.
    if unsafe { libc::isatty(libc::STDERR_FILENO) } == 1 {
        return;
    }
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    if let Ok(file) = open_log(&std::path::Path::new(&home).join(LOG_FILE)) {
        // SAFETY: both descriptors are open; the duplicate outlives `file`.
        unsafe { libc::dup2(file.as_raw_fd(), libc::STDERR_FILENO) };
    }
}

/// Creates a missing log folder as `0700`; an existing one keeps its rights.
fn open_log(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::DirBuilderExt as _;
    use t3voice_core::private_file::{Start, open_private};
    if let Some(folder) = path.parent()
        && !folder.exists()
    {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)?;
    }
    open_private(path, Start::AppendUpTo(LOG_LIMIT))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    use std::path::PathBuf;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("t3voice-log-{label}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn mode(path: &std::path::Path) -> u32 {
        std::fs::symlink_metadata(path).unwrap().mode() & 0o777
    }

    #[test]
    fn a_fresh_log_and_its_new_folders_are_private() {
        let scratch = Scratch::new("fresh");
        let path = scratch.0.join("home").join(LOG_FILE);
        drop(open_log(&path).unwrap());
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
    }

    #[test]
    fn an_existing_folder_keeps_its_rights() {
        let scratch = Scratch::new("folder");
        std::fs::set_permissions(&scratch.0, std::fs::Permissions::from_mode(0o755)).unwrap();
        drop(open_log(&scratch.0.join("t3-voice.log")).unwrap());
        assert_eq!(mode(&scratch.0), 0o755);
    }

    #[test]
    fn a_wide_log_is_narrowed_and_rotated_past_the_limit() {
        let scratch = Scratch::new("rotate");
        let path = scratch.0.join("t3-voice.log");
        std::fs::write(&path, b"earlier line\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        drop(open_log(&path).unwrap());
        assert_eq!(mode(&path), 0o600);
        assert_eq!(std::fs::read(&path).unwrap(), b"earlier line\n");
        let oversized = usize::try_from(LOG_LIMIT).unwrap() + 1;
        std::fs::write(&path, vec![b'x'; oversized]).unwrap();
        drop(open_log(&path).unwrap());
        assert!(std::fs::read(&path).unwrap().is_empty());
    }

    #[test]
    fn a_symlinked_log_is_refused() {
        let scratch = Scratch::new("symlink");
        let target = scratch.0.join("elsewhere");
        std::fs::write(&target, b"keep").unwrap();
        let path = scratch.0.join("t3-voice.log");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(open_log(&path).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
    }
}
