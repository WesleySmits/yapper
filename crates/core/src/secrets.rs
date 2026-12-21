//! Secrets live in the macOS login Keychain and nowhere else: not in the app
//! bundle, not in config files, not in logs, not in argv.
//!
//! Access goes through `/usr/bin/security` so that every binary of this project
//! (app, probes, tests) reads the same items without a per-binary Keychain
//! prompt. Writes go over stdin of `security -i`, so the value never appears in
//! a process list. Values are stored base64url-encoded, which keeps arbitrary
//! content (JSON credentials) safe for the `security` command tokenizer.
//!
//! All items of one installation live under one Keychain service, chosen by
//! [`choose_service`] (see `docs/identity.md`). A chosen service is used
//! exactly: an item that is missing, refused or deleted under it is never
//! looked up under another service.

use crate::contracts::{Error, Result};
use crate::i18n::{active_locale, t, tf};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

/// Names the Keychain service; read by every binary, set in the app bundle by
/// `scripts/build-app.sh`.
pub const SERVICE_ENV: &str = "T3VOICE_KEYCHAIN_SERVICE";
/// The service of a new installation that names none on a clean account.
pub const DEFAULT_SERVICE: &str = "local.t3-voice";
/// Folders under `$HOME` that any earlier T3 Voice run leaves behind (the
/// index cache and the log). Their presence means an installation may already
/// own Keychain items on this account.
pub const EARLIER_INSTALL_MARKERS: [&str; 2] = [
    "Library/Application Support/T3 Voice",
    "Library/Logs/T3 Voice",
];

const INVALID_SERVICE: &str = "core.secrets.invalid_service";
const UNDECIDED_SERVICE: &str = "core.secrets.undecided_service";
const UNKNOWN_HOME: &str = "core.secrets.unknown_home";

/// Where the chosen service came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceSource {
    Configured,
    Default,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceChoice {
    Chosen {
        service: String,
        source: ServiceSource,
    },
    /// Nothing may be read or written until the owner names a service.
    Refused(&'static str),
}

/// Bundle-identifier syntax, restricted so the value is also safe inside the
/// quotes of a `security -i` line: two or more dot-separated parts of ASCII
/// letters, digits and inner dashes, at most 100 bytes.
pub fn is_valid_service(value: &str) -> bool {
    let parts: Vec<&str> = value.split('.').collect();
    value.len() <= 100
        && parts.len() >= 2
        && parts.iter().all(|part| {
            !part.is_empty()
                && !part.starts_with('-')
                && !part.ends_with('-')
                && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// The service for this run. A configured value is used exactly (also the
/// original one). Unset gives [`DEFAULT_SERVICE`] on a clean account only:
/// when an earlier T3 Voice left its folders, or that cannot be checked,
/// nothing is chosen until the owner names the service.
pub fn choose_service(configured: Option<&OsStr>, home: Option<&Path>) -> ServiceChoice {
    if let Some(value) = configured {
        return match value.to_str() {
            Some(service) if is_valid_service(service) => ServiceChoice::Chosen {
                service: service.to_owned(),
                source: ServiceSource::Configured,
            },
            _ => ServiceChoice::Refused(INVALID_SERVICE),
        };
    }
    let Some(home) = home else {
        return ServiceChoice::Refused(UNKNOWN_HOME);
    };
    for marker in EARLIER_INSTALL_MARKERS {
        match home.join(marker).try_exists() {
            Ok(false) => {}
            Ok(true) => return ServiceChoice::Refused(UNDECIDED_SERVICE),
            Err(_) => return ServiceChoice::Refused(UNKNOWN_HOME),
        }
    }
    ServiceChoice::Chosen {
        service: DEFAULT_SERVICE.to_owned(),
        source: ServiceSource::Default,
    }
}

/// [`choose_service`] from this process's environment.
pub fn service_from_environment() -> ServiceChoice {
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    choose_service(std::env::var_os(SERVICE_ENV).as_deref(), home.as_deref())
}

/// OpenAI project API key (GPT-Live + Decisions).
pub const KEY_OPENAI: &str = "openai-api-key";
/// JSON credential for the T3 Code MCP endpoint (owned by `t3voice-t3`).
pub const KEY_T3_CREDENTIAL: &str = "t3-mcp-credential";
/// Optional read-only Notion integration token for syncing `memory.md`.
pub const KEY_NOTION: &str = "notion-token";
/// Credential (`t3c.<clientId>.<secret>`, scope `read`) for T3 Core's local
/// API, used only by the optional shadow comparison. Its own item: never
/// shared with or derived from the T3 Code credential above.
pub const KEY_T3_CORE_CLIENT: &str = "t3-core-client-credential";

pub trait SecretStore: Send + Sync {
    fn get(&self, key: &str) -> Result<Option<String>>;
    fn set(&self, key: &str, value: &str) -> Result<()>;
    fn delete(&self, key: &str) -> Result<()>;
}

pub struct Keychain {
    service: std::result::Result<String, &'static str>,
    program: PathBuf,
}

impl Keychain {
    /// The service from [`service_from_environment`]. When none can be chosen,
    /// every operation fails with the reason and no process is started.
    pub fn new() -> Self {
        match service_from_environment() {
            ServiceChoice::Chosen { service, .. } => Self::with_service(service),
            ServiceChoice::Refused(reason) => Self {
                service: Err(reason),
                program: PathBuf::from(SECURITY),
            },
        }
    }

    pub fn with_service(service: impl Into<String>) -> Self {
        let service = service.into();
        Self {
            service: if is_valid_service(&service) {
                Ok(service)
            } else {
                Err(INVALID_SERVICE)
            },
            program: PathBuf::from(SECURITY),
        }
    }

    /// The service every operation uses, or why there is none.
    pub fn service(&self) -> Result<&str> {
        self.service
            .as_deref()
            .map_err(|reason_key| Error::Other(t(active_locale(), reason_key).into()))
    }

    fn checked(&self, key: &str) -> Result<&str> {
        let service = self.service()?;
        if !safe_token(key) {
            return Err(Error::Other(
                t(active_locale(), "core.secrets.invalid_key_name").into(),
            ));
        }
        Ok(service)
    }

    #[cfg(test)]
    fn with_program(service: &str, program: &Path) -> Self {
        Self {
            program: program.to_path_buf(),
            ..Self::with_service(service)
        }
    }
}

impl Default for Keychain {
    fn default() -> Self {
        Self::new()
    }
}

const SECURITY: &str = "/usr/bin/security";
const ITEM_NOT_FOUND: i32 = 44;

fn safe_token(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

impl SecretStore for Keychain {
    fn get(&self, key: &str) -> Result<Option<String>> {
        let service = self.checked(key)?;
        let locale = active_locale();
        let output = Command::new(&self.program)
            .args(["find-generic-password", "-s", service, "-a", key, "-w"])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| {
                Error::Other(tf(
                    locale,
                    "core.secrets.unreachable",
                    &[("error", &e.to_string())],
                ))
            })?;
        if !output.status.success() {
            return if output.status.code() == Some(ITEM_NOT_FOUND) {
                Ok(None)
            } else {
                Err(Error::Other(t(locale, "core.secrets.read_failed").into()))
            };
        }
        let encoded = String::from_utf8_lossy(&output.stdout);
        let bytes = URL_SAFE_NO_PAD
            .decode(encoded.trim())
            .map_err(|_| Error::Other(t(locale, "core.secrets.unknown_format").into()))?;
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| Error::Other(t(locale, "core.secrets.unknown_format").into()))
    }

    fn set(&self, key: &str, value: &str) -> Result<()> {
        let service = self.checked(key)?;
        let locale = active_locale();
        let encoded = URL_SAFE_NO_PAD.encode(value.as_bytes());
        let mut child = Command::new(&self.program)
            .arg("-i")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| {
                Error::Other(tf(
                    locale,
                    "core.secrets.unreachable",
                    &[("error", &e.to_string())],
                ))
            })?;
        let line =
            format!("add-generic-password -U -s \"{service}\" -a \"{key}\" -w \"{encoded}\"\n");
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(line.as_bytes())
            .map_err(|_| Error::Other(t(locale, "core.secrets.save_failed").into()))?;
        let status = child
            .wait()
            .map_err(|_| Error::Other(t(locale, "core.secrets.save_failed").into()))?;
        // `security -i` reports the last command's status; confirm by reading back.
        if !status.success() || self.get(key)?.as_deref() != Some(value) {
            return Err(Error::Other(t(locale, "core.secrets.save_failed").into()));
        }
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<()> {
        let service = self.checked(key)?;
        let locale = active_locale();
        let status = Command::new(&self.program)
            .args(["delete-generic-password", "-s", service, "-a", key])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| {
                Error::Other(tf(
                    locale,
                    "core.secrets.unreachable",
                    &[("error", &e.to_string())],
                ))
            })?;
        if status.success() || status.code() == Some(ITEM_NOT_FOUND) {
            Ok(())
        } else {
            Err(Error::Other(t(locale, "core.secrets.delete_failed").into()))
        }
    }
}

/// In-memory store for tests.
#[derive(Default)]
pub struct MemoryStore(Mutex<HashMap<String, String>>);

impl SecretStore for MemoryStore {
    fn get(&self, key: &str) -> Result<Option<String>> {
        Ok(self.0.lock().unwrap().get(key).cloned())
    }

    fn set(&self, key: &str, value: &str) -> Result<()> {
        self.0.lock().unwrap().insert(key.into(), value.into());
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<()> {
        self.0.lock().unwrap().remove(key);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A stand-in for `/usr/bin/security` that keeps items as files under its
    /// own temporary folder, logs every service it is asked about, and refuses
    /// (exit 51, as a denied prompt or a locked Keychain) any service with a
    /// `refuse-<service>` file. The real Keychain is never touched.
    const FAKE_SECURITY: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
if [ "$1" = "-i" ]; then IFS= read -r line; eval "set -- $line"; fi
verb="$1"; shift
svc=""; acct=""; val=""
while [ $# -gt 0 ]; do
  case "$1" in
    -s) svc="$2"; shift 2 ;;
    -a) acct="$2"; shift 2 ;;
    -w) if [ $# -ge 2 ]; then val="$2"; shift 2; else shift; fi ;;
    *) shift ;;
  esac
done
printf '%s\n' "$svc" >> "$dir/services.log"
[ -f "$dir/refuse-$svc" ] && exit 51
item="$dir/items/$svc/$acct"
case "$verb" in
  find-generic-password) [ -f "$item" ] || exit 44; cat "$item"; echo ;;
  add-generic-password) mkdir -p "$dir/items/$svc"; printf '%s' "$val" > "$item" ;;
  delete-generic-password) [ -f "$item" ] || exit 44; rm "$item" ;;
  *) exit 2 ;;
esac
"#;

    struct FakeSecurity {
        dir: PathBuf,
    }

    impl FakeSecurity {
        fn new(label: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "t3voice-fake-security-{}-{}-{label}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let program = dir.join("security");
            std::fs::write(&program, FAKE_SECURITY).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
            Self { dir }
        }

        fn store(&self, service: &str) -> Keychain {
            Keychain::with_program(service, &self.dir.join("security"))
        }

        fn refuse(&self, service: &str) {
            std::fs::write(self.dir.join(format!("refuse-{service}")), "").unwrap();
        }

        fn services(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.join("services.log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }

        fn forget_log(&self) {
            let _ = std::fs::remove_file(self.dir.join("services.log"));
        }
    }

    impl Drop for FakeSecurity {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn temp_home(label: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "t3voice-home-{}-{}-{label}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A synthetic service in the shape an earlier installation may have
    /// chosen; tests never name a real one.
    const EARLIER_SERVICE: &str = "nl.example.t3-voice";

    fn chosen(service: &str, source: ServiceSource) -> ServiceChoice {
        ServiceChoice::Chosen {
            service: service.into(),
            source,
        }
    }

    #[test]
    fn validates_services_like_bundle_identifiers() {
        for good in [
            DEFAULT_SERVICE,
            EARLIER_SERVICE,
            "org.example.T3Voice",
            "a.b",
        ] {
            assert!(is_valid_service(good), "{good}");
        }
        let too_long = format!("a.{}", "b".repeat(99));
        for bad in [
            "",
            "t3-voice",
            ".a.b",
            "a..b",
            "a.b.",
            "a.-b",
            "a.b-",
            "a.b c",
            "a.b\"c",
            "a.b/c",
            too_long.as_str(),
        ] {
            assert!(!is_valid_service(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_configured_service_is_used_exactly_even_after_an_earlier_install() {
        let home = temp_home("configured");
        std::fs::create_dir_all(home.join(EARLIER_INSTALL_MARKERS[0])).unwrap();
        for service in [EARLIER_SERVICE, "org.example.t3-voice"] {
            assert_eq!(
                choose_service(Some(OsStr::new(service)), Some(&home)),
                chosen(service, ServiceSource::Configured)
            );
        }
        assert_eq!(
            choose_service(Some(OsStr::new(DEFAULT_SERVICE)), None),
            chosen(DEFAULT_SERVICE, ServiceSource::Configured)
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn refuses_an_invalid_or_empty_configured_service_without_repeating_it() {
        for value in ["", "Synthetic Owner", "a.b\" -w x"] {
            match choose_service(Some(OsStr::new(value)), None) {
                ServiceChoice::Refused(reason) => {
                    assert!(value.is_empty() || !reason.contains(value));
                }
                other => panic!("{other:?}"),
            }
        }
        let not_unicode = <OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(b"a.\xff");
        assert!(matches!(
            choose_service(Some(not_unicode), None),
            ServiceChoice::Refused(_)
        ));
    }

    #[test]
    fn unset_gives_the_default_only_on_a_clean_account() {
        let home = temp_home("clean");
        assert_eq!(
            choose_service(None, Some(&home)),
            chosen(DEFAULT_SERVICE, ServiceSource::Default)
        );
        for marker in EARLIER_INSTALL_MARKERS {
            let home = temp_home("earlier");
            std::fs::create_dir_all(home.join(marker)).unwrap();
            assert_eq!(
                choose_service(None, Some(&home)),
                ServiceChoice::Refused(UNDECIDED_SERVICE)
            );
            std::fs::remove_dir_all(home).unwrap();
        }
        assert_eq!(
            choose_service(None, None),
            ServiceChoice::Refused(UNKNOWN_HOME)
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn an_unchosen_or_invalid_service_starts_no_process() {
        let fake = FakeSecurity::new("invalid");
        let invalid = fake.store("not a service");
        assert!(invalid.get(KEY_OPENAI).is_err());
        assert!(invalid.set(KEY_OPENAI, "synthetic").is_err());
        assert!(invalid.delete(KEY_OPENAI).is_err());
        let refused = Keychain {
            service: Err(UNDECIDED_SERVICE),
            program: fake.dir.join("security"),
        };
        assert!(
            refused
                .get(KEY_OPENAI)
                .unwrap_err()
                .to_string()
                .contains(SERVICE_ENV)
        );
        assert!(fake.services().is_empty());
    }

    #[test]
    fn round_trip_with_a_json_value_through_the_fake_tool() {
        let fake = FakeSecurity::new("round-trip");
        let store = fake.store(DEFAULT_SERVICE);
        let value = r#"{"access_token":"a b\"c","n":1}"#;
        store.set(KEY_T3_CREDENTIAL, value).unwrap();
        assert_eq!(
            store.get(KEY_T3_CREDENTIAL).unwrap().as_deref(),
            Some(value)
        );
        store.delete(KEY_T3_CREDENTIAL).unwrap();
        assert_eq!(store.get(KEY_T3_CREDENTIAL).unwrap(), None);
        store.delete(KEY_T3_CREDENTIAL).unwrap();
        assert!(store.set("bad\" -w x", "v").is_err());
    }

    #[test]
    fn only_old_items_stay_with_the_earlier_service_and_a_new_one_starts_empty() {
        let fake = FakeSecurity::new("only-old");
        let original = fake.store(EARLIER_SERVICE);
        for key in [
            KEY_OPENAI,
            KEY_T3_CREDENTIAL,
            KEY_NOTION,
            KEY_T3_CORE_CLIENT,
        ] {
            original.set(key, &format!("synthetic-{key}")).unwrap();
        }
        let upgraded = fake.store(EARLIER_SERVICE);
        assert_eq!(
            upgraded.get(KEY_OPENAI).unwrap().as_deref(),
            Some("synthetic-openai-api-key")
        );
        fake.forget_log();
        let fresh = fake.store(DEFAULT_SERVICE);
        for key in [
            KEY_OPENAI,
            KEY_T3_CREDENTIAL,
            KEY_NOTION,
            KEY_T3_CORE_CLIENT,
        ] {
            assert_eq!(fresh.get(key).unwrap(), None, "{key}");
        }
        assert!(fake.services().iter().all(|s| s == DEFAULT_SERVICE));
    }

    #[test]
    fn only_new_and_both_keep_each_service_to_its_own_items() {
        let fake = FakeSecurity::new("both");
        let fresh = fake.store(DEFAULT_SERVICE);
        fresh.set(KEY_OPENAI, "synthetic-new").unwrap();
        assert_eq!(fake.store(EARLIER_SERVICE).get(KEY_OPENAI).unwrap(), None);
        fake.store(EARLIER_SERVICE)
            .set(KEY_OPENAI, "synthetic-old")
            .unwrap();
        assert_eq!(
            fresh.get(KEY_OPENAI).unwrap().as_deref(),
            Some("synthetic-new")
        );
        assert_eq!(
            fake.store(EARLIER_SERVICE)
                .get(KEY_OPENAI)
                .unwrap()
                .as_deref(),
            Some("synthetic-old")
        );
    }

    #[test]
    fn a_refused_read_is_an_error_not_a_missing_item_and_never_falls_back() {
        let fake = FakeSecurity::new("refused");
        fake.store(EARLIER_SERVICE)
            .set(KEY_T3_CREDENTIAL, "synthetic-old")
            .unwrap();
        fake.refuse(DEFAULT_SERVICE);
        fake.forget_log();
        let fresh = fake.store(DEFAULT_SERVICE);
        assert!(fresh.get(KEY_T3_CREDENTIAL).is_err());
        assert!(fresh.set(KEY_T3_CREDENTIAL, "synthetic").is_err());
        assert!(fresh.delete(KEY_T3_CREDENTIAL).is_err());
        assert!(fake.services().iter().all(|s| s == DEFAULT_SERVICE));
    }

    #[test]
    fn a_deleted_credential_stays_gone_after_a_restart() {
        let fake = FakeSecurity::new("revoked");
        fake.store(EARLIER_SERVICE)
            .set(KEY_T3_CORE_CLIENT, "synthetic-old")
            .unwrap();
        let fresh = fake.store(DEFAULT_SERVICE);
        fresh.set(KEY_T3_CORE_CLIENT, "synthetic-new").unwrap();
        fresh.delete(KEY_T3_CORE_CLIENT).unwrap();
        drop(fresh);
        let restarted = fake.store(DEFAULT_SERVICE);
        assert_eq!(restarted.get(KEY_T3_CORE_CLIENT).unwrap(), None);
        assert_eq!(
            fake.store(EARLIER_SERVICE)
                .get(KEY_T3_CORE_CLIENT)
                .unwrap()
                .as_deref(),
            Some("synthetic-old")
        );
    }

    /// Touches the real login Keychain under a throwaway service, so it runs
    /// only on request: `cargo test -p t3voice-core -- --ignored real_keychain`.
    #[test]
    #[ignore = "uses the real login Keychain"]
    fn real_keychain_round_trip() {
        let store = Keychain::with_service("local.t3-voice.selftest");
        let value = r#"{"access_token":"a b\"c","n":1}"#;
        store.set("unit", value).unwrap();
        assert_eq!(store.get("unit").unwrap().as_deref(), Some(value));
        store.delete("unit").unwrap();
        assert_eq!(store.get("unit").unwrap(), None);
    }
}
