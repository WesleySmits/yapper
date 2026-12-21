//! One-time transfer of the owner values that older Voice versions hardcoded
//! in `app/src/memory.rs` into the local profile (see `docs/profile.md`).
//!
//! The source is an old `memory.rs` (a file or stdin), never a network fetch.
//! Only the Notion page ID, its title from the doc comment and the project
//! alias table are read: no tokens and no memory content. The profile is
//! created exclusively (never overwritten) with mode 600 in a directory with
//! mode 700, then read back and compared. Output carries counts only.

use crate::profile::{AliasGroup, Profile, ProfileLoad, load_from};
use std::io::{Read as _, Write as _};
use std::path::Path;
use t3voice_core::{Locale, active_locale, t, tf};

const PAGE_ID_MARKER: &str = "DEFAULT_NOTION_PAGE_ID: &str = ";
const TITLE_PREFIX: &str = "/// Canonical `";
const TITLE_SUFFIX: &str = "` Notion page ID.";
const TABLE_MARKER: &str = "KNOWN_FOCUS_PROJECTS: &[ProjectAliases] = &[";
const GROUP_MARKER: &str = "ProjectAliases {";
const MAX_SOURCE_BYTES: usize = 1024 * 1024;

/// Why a migration stopped. Never carries a source or profile value.
#[derive(Debug, PartialEq, Eq)]
pub enum MigrationError {
    SourceUnreadable,
    SourceTooLarge,
    PageIdNotFound,
    TableNotFound,
    MalformedTable(&'static str),
    InvalidProfile(String),
    AlreadyExists,
    InsecureDirectory(u32),
    NotADirectory,
    Write(std::io::ErrorKind),
    VerifyFailed,
}

impl MigrationError {
    pub fn display_for(&self, locale: Locale) -> String {
        match self {
            Self::SourceUnreadable => t(locale, "migration.err.source_unreadable").into(),
            Self::SourceTooLarge => t(locale, "migration.err.source_too_large").into(),
            Self::PageIdNotFound => t(locale, "migration.err.page_id_not_found").into(),
            Self::TableNotFound => t(locale, "migration.err.table_not_found").into(),
            Self::MalformedTable(reason_key) => tf(
                locale,
                "migration.err.malformed_table",
                &[("reason", t(locale, reason_key))],
            ),
            Self::InvalidProfile(reason) => tf(
                locale,
                "migration.err.invalid_profile",
                &[("reason", reason)],
            ),
            Self::AlreadyExists => t(locale, "migration.err.already_exists").into(),
            Self::InsecureDirectory(mode) => {
                let mode_s = format!("{mode:o}");
                tf(locale, "migration.err.insecure_dir", &[("mode", &mode_s)])
            }
            Self::NotADirectory => t(locale, "migration.err.not_a_dir").into(),
            Self::Write(kind) => tf(
                locale,
                "migration.err.write_failed",
                &[("kind", &kind.to_string())],
            ),
            Self::VerifyFailed => t(locale, "migration.err.verify_failed").into(),
        }
    }
}

impl std::fmt::Display for MigrationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.display_for(active_locale()))
    }
}

/// Extracts the owner profile from the text of an old `app/src/memory.rs`.
pub fn extract_legacy_profile(source: &str) -> Result<Profile, MigrationError> {
    let page_id = source
        .lines()
        .find_map(|line| line.split_once(PAGE_ID_MARKER).map(|(_, rest)| rest))
        .and_then(|rest| single_literal(rest).ok())
        .ok_or(MigrationError::PageIdNotFound)?;
    let title = source.lines().find_map(|line| {
        line.trim()
            .strip_prefix(TITLE_PREFIX)?
            .strip_suffix(TITLE_SUFFIX)
            .map(str::to_owned)
    });
    let groups = parse_alias_table(source)?;
    Profile::from_parts(Some(page_id), title, groups)
        .map_err(|error| MigrationError::InvalidProfile(error.to_string()))
}

fn parse_alias_table(source: &str) -> Result<Vec<AliasGroup>, MigrationError> {
    let start = source
        .find(TABLE_MARKER)
        .ok_or(MigrationError::TableNotFound)?
        + TABLE_MARKER.len();
    let body = &source[start..];
    let end = body.find("\n];").ok_or(MigrationError::MalformedTable(
        "migration.err.table.missing_end",
    ))?;
    let body = &body[..end];
    let mut groups = Vec::new();
    for chunk in body.split(GROUP_MARKER).skip(1) {
        groups.push(AliasGroup {
            triggers: literal_list(chunk, "triggers:")?,
            names: literal_list(chunk, "names:")?,
        });
    }
    if groups.is_empty() {
        return Err(MigrationError::MalformedTable(
            "migration.err.table.no_groups",
        ));
    }
    Ok(groups)
}

fn literal_list(chunk: &str, field: &str) -> Result<Vec<String>, MigrationError> {
    let after = chunk
        .split_once(field)
        .ok_or(MigrationError::MalformedTable(
            "migration.err.table.missing_field",
        ))?
        .1
        .trim_start();
    let inner = after
        .strip_prefix("&[")
        .and_then(|rest| rest.split_once(']'))
        .ok_or(MigrationError::MalformedTable(
            "migration.err.table.unclosed_list",
        ))?
        .0;
    let mut out = Vec::new();
    let mut rest = inner;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
        if rest.is_empty() {
            break;
        }
        let (value, tail) = literal_prefix(rest)?;
        out.push(value);
        rest = tail;
    }
    Ok(out)
}

fn single_literal(rest: &str) -> Result<String, MigrationError> {
    literal_prefix(rest.trim_start()).map(|(value, _)| value)
}

fn literal_prefix(text: &str) -> Result<(String, &str), MigrationError> {
    let body = text
        .strip_prefix('"')
        .ok_or(MigrationError::MalformedTable(
            "migration.err.table.missing_string",
        ))?;
    let close = body.find('"').ok_or(MigrationError::MalformedTable(
        "migration.err.table.unclosed_string",
    ))?;
    let value = &body[..close];
    if value.contains('\\') {
        return Err(MigrationError::MalformedTable(
            "migration.err.table.unsupported_escape",
        ));
    }
    Ok((value.to_owned(), &body[close + 1..]))
}

/// Creates `path` exclusively with mode 600 (directory 700 when created),
/// then reads it back and checks it equals `profile`.
pub fn write_new_profile(path: &Path, profile: &Profile) -> Result<(), MigrationError> {
    ensure_private_dir(path.parent())?;
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::AlreadyExists => MigrationError::AlreadyExists,
        kind => MigrationError::Write(kind),
    })?;
    let written = file
        .write_all(profile.to_json().as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = written {
        let _ = std::fs::remove_file(path);
        return Err(MigrationError::Write(error.kind()));
    }
    match load_from(path) {
        ProfileLoad::Loaded(read_back) if read_back == *profile => Ok(()),
        _ => Err(MigrationError::VerifyFailed),
    }
}

fn ensure_private_dir(parent: Option<&Path>) -> Result<(), MigrationError> {
    let Some(dir) = parent.filter(|dir| !dir.as_os_str().is_empty()) else {
        return Ok(());
    };
    match std::fs::metadata(dir) {
        Ok(metadata) if !metadata.is_dir() => Err(MigrationError::NotADirectory),
        Ok(metadata) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = metadata.permissions().mode() & 0o777;
                if mode & 0o077 != 0 {
                    return Err(MigrationError::InsecureDirectory(mode));
                }
            }
            let _ = metadata;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                builder.mode(0o700);
            }
            builder
                .create(dir)
                .map_err(|error| MigrationError::Write(error.kind()))
        }
        Err(error) => Err(MigrationError::Write(error.kind())),
    }
}

/// Reads at most [`MAX_SOURCE_BYTES`] from `reader`.
pub fn read_source(reader: impl std::io::Read) -> Result<String, MigrationError> {
    let mut buf = Vec::new();
    reader
        .take(MAX_SOURCE_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|_| MigrationError::SourceUnreadable)?;
    if buf.len() > MAX_SOURCE_BYTES {
        return Err(MigrationError::SourceTooLarge);
    }
    String::from_utf8(buf).map_err(|_| MigrationError::SourceUnreadable)
}

/// Counts-only summary of a profile in `locale`, safe to print.
pub fn describe_for(locale: Locale, profile: &Profile) -> String {
    let yes_no = |present: bool| {
        if present {
            t(locale, "migration.yes")
        } else {
            t(locale, "migration.no")
        }
    };
    let groups = profile.focus_aliases.groups().len().to_string();
    let triggers = profile.focus_aliases.trigger_count().to_string();
    let names = profile.focus_aliases.name_count().to_string();
    tf(
        locale,
        "migration.describe",
        &[
            ("page", yes_no(profile.notion_memory_page_id.is_some())),
            ("title", yes_no(profile.notion_memory_page_title.is_some())),
            ("groups", &groups),
            ("triggers", &triggers),
            ("names", &names),
            ("owner", yes_no(!profile.owner_name.is_neutral())),
            ("locale", yes_no(profile.locale.is_some())),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::tests::{EXAMPLE_PAGE_ID, temp_dir};

    fn legacy_source() -> String {
        format!(
            r#"pub const NOTION_PAGE_ID_ENV: &str = "T3VOICE_NOTION_MEMORY_PAGE_ID";
/// Canonical `Example Owner | AI Memory` Notion page ID.
pub const DEFAULT_NOTION_PAGE_ID: &str = "{EXAMPLE_PAGE_ID}";

struct ProjectAliases {{
    triggers: &'static [&'static str],
    names: &'static [&'static str],
}}

const KNOWN_FOCUS_PROJECTS: &[ProjectAliases] = &[
    ProjectAliases {{
        triggers: &[
            "acme",
            "acme shop",
        ],
        names: &[
            "Acme",
            "Acme Shop",
        ],
    }},
    ProjectAliases {{
        triggers: &["harbor"],
        names: &["Harbor CRM", "harbor-crm"],
    }},
];

const OTHER: &str = "not part of the profile";
"#
        )
    }

    #[test]
    fn extracts_page_title_and_every_alias_group_in_order() {
        let profile = extract_legacy_profile(&legacy_source()).unwrap();
        assert_eq!(
            profile.notion_memory_page_id.as_deref(),
            Some(EXAMPLE_PAGE_ID)
        );
        assert_eq!(
            profile.notion_memory_page_title.as_deref(),
            Some("Example Owner | AI Memory")
        );
        let groups = profile.focus_aliases.groups();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].triggers, vec!["acme", "acme shop"]);
        assert_eq!(groups[0].names, vec!["Acme", "Acme Shop"]);
        assert_eq!(groups[1].triggers, vec!["harbor"]);
        assert_eq!(groups[1].names, vec!["Harbor CRM", "harbor-crm"]);
        assert_eq!(
            describe_for(Locale::Nl, &profile),
            "Notion-pagina: ja, titel: ja, 2 aliasgroepen, 3 triggers, 4 namen, aanspreeknaam: nee, taal: nee"
        );
        assert_eq!(
            describe_for(Locale::En, &profile),
            "Notion page: yes, title: yes, 2 alias groups, 3 triggers, 4 names, owner name: no, locale: no"
        );
    }

    #[test]
    fn source_without_owner_values_is_refused() {
        assert_eq!(
            extract_legacy_profile("fn main() {}"),
            Err(MigrationError::PageIdNotFound)
        );
        let no_table = format!(r#"pub const DEFAULT_NOTION_PAGE_ID: &str = "{EXAMPLE_PAGE_ID}";"#);
        assert_eq!(
            extract_legacy_profile(&no_table),
            Err(MigrationError::TableNotFound)
        );
        let escaped = legacy_source().replace("\"harbor\"", "\"har\\\"bor\"");
        assert!(matches!(
            extract_legacy_profile(&escaped),
            Err(MigrationError::MalformedTable(_))
        ));
        let bad_id = legacy_source().replace(EXAMPLE_PAGE_ID, "not-a-page-id");
        assert!(matches!(
            extract_legacy_profile(&bad_id),
            Err(MigrationError::InvalidProfile(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn writes_exclusively_with_private_modes_and_never_overwrites() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = temp_dir("migrate").join("t3-voice");
        let path = dir.join("profile.json");
        let profile = extract_legacy_profile(&legacy_source()).unwrap();

        write_new_profile(&path, &profile).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&path), 0o600);
        assert_eq!(load_from(&path), ProfileLoad::Loaded(profile.clone()));

        let before = std::fs::read(&path).unwrap();
        let other = Profile::default();
        assert_eq!(
            write_new_profile(&path, &other),
            Err(MigrationError::AlreadyExists)
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_profile_directory_readable_by_others() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = temp_dir("opendir");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = dir.join("profile.json");
        assert_eq!(
            write_new_profile(&path, &Profile::default()),
            Err(MigrationError::InsecureDirectory(0o755))
        );
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn errors_never_echo_source_values() {
        let marker = "do-not-echo-this-value";
        let source = legacy_source().replace("\"harbor\"", &format!("\"{marker}\\n\""));
        let error = extract_legacy_profile(&source).unwrap_err();
        assert!(!error.to_string().contains(marker));
        assert!(!format!("{error:?}").contains(marker));
    }

    #[test]
    fn oversized_source_is_refused() {
        let big = vec![b'a'; MAX_SOURCE_BYTES + 1];
        assert_eq!(read_source(&big[..]), Err(MigrationError::SourceTooLarge));
    }
}
