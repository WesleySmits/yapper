//! Diagnostic files that only their owner can read: the app log and the
//! optional audio dump. A file is created as `0600`, and an existing one is
//! checked through its open descriptor before anything is written or cut:
//! it must be a regular file of this user with a single name. Wider rights on
//! such a file are narrowed to `0600` first. A symlink, FIFO, device, folder,
//! hard-linked file or someone else's file is refused untouched.
//!
//! Only the last path component is protected against symlinks; the folders
//! above it are the user's own choice.

use crate::i18n::{active_locale, t, tf};
use std::fs::{File, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

/// Owner read and write, nobody else.
pub const PRIVATE_MODE: u32 = 0o600;

/// How an existing file is continued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    /// Keep what is there and write after it.
    Append,
    /// Empty the file once it has been checked.
    Truncate,
    /// Append, unless the file is larger than this many bytes: then empty it.
    AppendUpTo(u64),
}

/// Opens `path` for writing as a private file; see the module documentation.
/// The error never contains the path.
pub fn open_private(path: &Path, start: Start) -> io::Result<File> {
    let locale = active_locale();
    let file = OpenOptions::new()
        .write(true)
        .append(start != Start::Truncate)
        .create(true)
        .mode(PRIVATE_MODE)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|error| match error.raw_os_error() {
            Some(libc::ELOOP) => refused(t(locale, "core.private_file.symlink")),
            Some(libc::ENXIO) => refused(t(locale, "core.private_file.not_regular")),
            _ => io::Error::new(error.kind(), t(locale, "core.private_file.open_failed")),
        })?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(refused(t(locale, "core.private_file.not_regular")));
    }
    if metadata.nlink() != 1 {
        return Err(refused(t(locale, "core.private_file.hard_link")));
    }
    // SAFETY: geteuid has no preconditions and cannot fail.
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err(refused(t(locale, "core.private_file.other_user")));
    }
    if metadata.mode() & 0o777 != PRIVATE_MODE {
        file.set_permissions(Permissions::from_mode(PRIVATE_MODE))?;
    }
    let empty = match start {
        Start::Append => false,
        Start::Truncate => true,
        Start::AppendUpTo(limit) => metadata.len() > limit,
    };
    if empty {
        file.set_len(0)?;
    }
    Ok(file)
}

fn refused(why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        tf(
            active_locale(),
            "core.private_file.refused",
            &[("reason", why)],
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::path::PathBuf;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "t3voice-private-{label}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn mode(path: &Path) -> u32 {
        std::fs::symlink_metadata(path).unwrap().mode() & 0o777
    }

    fn widen(path: &Path) {
        std::fs::set_permissions(path, Permissions::from_mode(0o644)).unwrap();
    }

    #[test]
    fn a_new_file_is_private_from_creation() {
        let scratch = Scratch::new("new");
        let path = scratch.path("log");
        open_private(&path, Start::Append)
            .unwrap()
            .write_all(b"x")
            .unwrap();
        assert_eq!(mode(&path), 0o600);
    }

    #[test]
    fn an_existing_wide_file_is_narrowed_and_kept_when_appending() {
        let scratch = Scratch::new("wide-append");
        let path = scratch.path("log");
        std::fs::write(&path, b"before\n").unwrap();
        widen(&path);
        open_private(&path, Start::Append)
            .unwrap()
            .write_all(b"after\n")
            .unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(std::fs::read(&path).unwrap(), b"before\nafter\n");
    }

    #[test]
    fn rotation_narrows_then_empties_only_an_oversized_file() {
        let scratch = Scratch::new("rotate");
        let path = scratch.path("log");
        std::fs::write(&path, b"0123456789").unwrap();
        widen(&path);
        drop(open_private(&path, Start::AppendUpTo(10)).unwrap());
        assert_eq!(std::fs::read(&path).unwrap().len(), 10);
        std::fs::write(&path, b"0123456789!").unwrap();
        widen(&path);
        drop(open_private(&path, Start::AppendUpTo(10)).unwrap());
        assert_eq!(mode(&path), 0o600);
        assert!(std::fs::read(&path).unwrap().is_empty());
    }

    #[test]
    fn truncate_empties_after_the_check() {
        let scratch = Scratch::new("truncate");
        let path = scratch.path("dump");
        std::fs::write(&path, b"old").unwrap();
        drop(open_private(&path, Start::Truncate).unwrap());
        assert!(std::fs::read(&path).unwrap().is_empty());
    }

    #[test]
    fn a_symlink_is_refused_and_its_target_untouched() {
        let scratch = Scratch::new("symlink");
        let target = scratch.path("elsewhere");
        std::fs::write(&target, b"keep").unwrap();
        widen(&target);
        let link = scratch.path("log");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        for start in [Start::Append, Start::Truncate, Start::AppendUpTo(0)] {
            let error = open_private(&link, start).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
        assert_eq!(mode(&target), 0o644);
    }

    #[test]
    fn a_dangling_symlink_creates_nothing() {
        let scratch = Scratch::new("dangling");
        let target = scratch.path("missing");
        let link = scratch.path("log");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(open_private(&link, Start::Append).is_err());
        assert!(!target.exists());
    }

    #[test]
    fn a_hard_link_is_refused_and_untouched() {
        let scratch = Scratch::new("hardlink");
        let original = scratch.path("original");
        std::fs::write(&original, b"keep").unwrap();
        widen(&original);
        let second = scratch.path("log");
        std::fs::hard_link(&original, &second).unwrap();
        for start in [Start::Append, Start::Truncate, Start::AppendUpTo(0)] {
            assert!(open_private(&second, start).is_err());
        }
        assert_eq!(std::fs::read(&original).unwrap(), b"keep");
        assert_eq!(mode(&original), 0o644);
    }

    #[test]
    fn a_folder_and_a_fifo_are_refused() {
        let scratch = Scratch::new("special");
        let folder = scratch.path("folder");
        std::fs::create_dir(&folder).unwrap();
        assert!(open_private(&folder, Start::Append).is_err());
        let fifo = scratch.path("fifo");
        let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path in a scratch folder.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let error = open_private(&fifo, Start::Append).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn errors_do_not_name_the_path() {
        let scratch = Scratch::new("quiet");
        let link = scratch.path("private-name-xyz");
        std::os::unix::fs::symlink(scratch.path("t"), &link).unwrap();
        let error = open_private(&link, Start::Append).unwrap_err();
        assert!(!error.to_string().contains("private-name-xyz"));
        let missing = scratch.path("no-such-folder").join("private-name-xyz");
        let error = open_private(&missing, Start::Append).unwrap_err();
        assert!(!error.to_string().contains("private-name-xyz"));
    }
}
