//! Headless modes of the same binary (connection checks, credential setup).
//! Owned by the orchestrator.

use crate::engine::{
    CallPhase, Command, EngineHandle, Settings, StatusKind, openai_key, t3_client,
};
use std::io::Read as _;
use std::sync::Arc;
use std::time::Duration;
use t3voice_core::secrets::{KEY_NOTION, KEY_OPENAI, KEY_T3_CORE_CLIENT, Keychain, SecretStore};
use t3voice_core::{Answer, Decider, Question, T3, active_locale, t, tf};
use t3voice_live::OpenAiDecider;

/// Returns `Some(exit_code)` when `args` (without the program name) selected a
/// headless mode, `None` when the window should open. Must be called before
/// any GPUI initialisation and must cost nothing when it returns `None`.
pub fn run(args: &[String]) -> Option<i32> {
    let mode = args.first()?.as_str();
    let code = match mode {
        "--help" | "-h" => {
            print!("{}", t(active_locale(), "cli.help"));
            0
        }
        "--key-status" => key_status(),
        "--set-openai-key" => set_openai_key(),
        "--set-notion-token" => set_notion_token(),
        "--set-core-credential" => set_core_credential(),
        "--t3-check" => block_on(t3_check()),
        "--t3-login" => block_on(t3_login()),
        "--decisions-check" => block_on(decisions_check()),
        "--call-check" => call_check(args.get(1).and_then(|s| s.parse().ok()).unwrap_or(8)),
        "--profile-status" => profile_status(),
        "--migrate-profile" => migrate_profile(&args[1..]),
        _ => return None,
    };
    Some(code)
}

fn profile_status() -> i32 {
    use crate::profile::{ProfileLoad, load_from, resolve_profile_path};
    let locale = active_locale();
    let Some(path) = resolve_profile_path() else {
        println!("{}", t(locale, "cli.profile.no_path"));
        return 2;
    };
    match load_from(&path) {
        ProfileLoad::Missing => {
            println!("{}", t(locale, "cli.profile.missing"));
            1
        }
        ProfileLoad::Loaded(profile) => {
            let summary = crate::profile_migration::describe_for(locale, &profile);
            println!(
                "{}",
                tf(locale, "cli.profile.valid", &[("summary", &summary)])
            );
            0
        }
        ProfileLoad::Rejected(error) => {
            let err = error.display_for(locale);
            println!("{}", tf(locale, "cli.profile.invalid", &[("error", &err)]));
            2
        }
    }
}

fn migrate_profile(args: &[String]) -> i32 {
    use crate::profile_migration::{
        describe_for, extract_legacy_profile, read_source, write_new_profile,
    };
    let locale = active_locale();
    let (Some(source), dry_run) = (args.first(), args.get(1).is_some_and(|a| a == "--dry-run"))
    else {
        println!("{}", t(locale, "cli.migrate.usage"));
        return 2;
    };
    let text = if source == "-" {
        read_source(std::io::stdin().lock())
    } else {
        std::fs::File::open(source)
            .map_err(|_| crate::profile_migration::MigrationError::SourceUnreadable)
            .and_then(read_source)
    };
    let profile = match text.and_then(|text| extract_legacy_profile(&text)) {
        Ok(profile) => profile,
        Err(error) => {
            let err = error.display_for(locale);
            println!("{}", tf(locale, "cli.migrate.stopped", &[("error", &err)]));
            return 2;
        }
    };
    if dry_run {
        let summary = describe_for(locale, &profile);
        println!(
            "{}",
            tf(locale, "cli.migrate.dry_run", &[("summary", &summary)])
        );
        return 0;
    }
    let Some(path) = crate::profile::resolve_profile_path() else {
        println!("{}", t(locale, "cli.migrate.no_path"));
        return 2;
    };
    match write_new_profile(&path, &profile) {
        Ok(()) => {
            let summary = describe_for(locale, &profile);
            println!(
                "{}",
                tf(locale, "cli.migrate.created", &[("summary", &summary)])
            );
            0
        }
        Err(error) => {
            let err = error.display_for(locale);
            println!("{}", tf(locale, "cli.migrate.stopped", &[("error", &err)]));
            2
        }
    }
}

fn block_on(future: impl Future<Output = i32>) -> i32 {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime")
        .block_on(future)
}

fn key_status() -> i32 {
    let locale = active_locale();
    let keychain = Keychain::new();
    let service = match keychain.service() {
        Ok(service) => service,
        Err(error) => {
            println!("keychain-service: {}", error.display_for(locale));
            return 2;
        }
    };
    println!("keychain-service: {service}");
    match keychain.get(KEY_OPENAI) {
        Ok(Some(_)) => {
            println!("{}", t(locale, "cli.key.present"));
            0
        }
        Ok(None) => {
            println!("{}", t(locale, "cli.key.missing"));
            println!("{}", t(locale, "cli.key.earlier_hint"));
            1
        }
        Err(error) => {
            println!("openai-key: {}", error.display_for(locale));
            2
        }
    }
}

fn set_openai_key() -> i32 {
    set_secret_from_stdin(KEY_OPENAI, "openai-key")
}

fn set_notion_token() -> i32 {
    set_secret_from_stdin(KEY_NOTION, "notion-token")
}

fn set_core_credential() -> i32 {
    let locale = active_locale();
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_err() {
        println!("{}", t(locale, "cli.stdin.read_failed"));
        return 2;
    }
    if t3voice_t3::core_api::CoreCredential::parse(&input).is_none() {
        println!("{}", t(locale, "cli.stdin.invalid_core_cred"));
        return 2;
    }
    store_secret(KEY_T3_CORE_CLIENT, input.trim(), "core-credential")
}

fn set_secret_from_stdin(keychain_key: &str, label: &str) -> i32 {
    let locale = active_locale();
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_err() {
        println!("{}", t(locale, "cli.stdin.read_failed"));
        return 2;
    }
    let secret = input.trim();
    if secret.is_empty() || secret.chars().any(char::is_whitespace) {
        println!("{}", t(locale, "cli.stdin.invalid_key"));
        return 2;
    }
    store_secret(keychain_key, secret, label)
}

fn store_secret(keychain_key: &str, secret: &str, label: &str) -> i32 {
    let locale = active_locale();
    match Keychain::new().set(keychain_key, secret) {
        Ok(()) => {
            println!("{}", tf(locale, "cli.secret.saved", &[("label", label)]));
            0
        }
        Err(error) => {
            println!("{label}: {}", error.display_for(locale));
            2
        }
    }
}

async fn t3_check() -> i32 {
    let settings = Settings::from_env();
    let locale = settings.locale;
    let t3 = t3_client(&settings, Arc::new(Keychain::new()));
    let info = match t3.connect().await {
        Ok(info) => info,
        Err(error) => {
            let err = error.display_for(locale);
            println!("{}", tf(locale, "cli.t3.connect_error", &[("error", &err)]));
            return 1;
        }
    };
    let tools_s = info.tool_names.len().to_string();
    println!(
        "{}",
        tf(
            locale,
            "cli.t3.connected",
            &[
                ("endpoint", &info.endpoint),
                ("server", &info.server_name),
                ("version", &info.server_version),
                ("protocol", &info.protocol_version),
                ("tools", &tools_s),
            ],
        )
    );
    let wanted = [
        "t3_project_list",
        "t3_thread_list",
        "t3_thread_read",
        "t3_thread_launch",
        "t3_thread_send",
    ];
    let missing: Vec<_> = wanted
        .iter()
        .filter(|name| !info.tool_names.iter().any(|tool| tool == *name))
        .collect();
    let present_s = missing.is_empty().to_string();
    let missing_s = format!("{missing:?}");
    println!(
        "{}",
        tf(
            locale,
            "cli.t3.required_tools",
            &[("present", &present_s), ("missing", &missing_s)],
        )
    );
    let projects = match t3.list_projects().await {
        Ok(projects) => projects,
        Err(error) => {
            let err = error.display_for(locale);
            println!(
                "{}",
                tf(locale, "cli.t3.projects_error", &[("error", &err)])
            );
            return 1;
        }
    };
    let proj_s = projects.len().to_string();
    println!(
        "{}",
        tf(locale, "cli.t3.projects_count", &[("count", &proj_s)])
    );
    let threads = match t3.list_threads(None, 5).await {
        Ok(threads) => threads,
        Err(error) => {
            let err = error.display_for(locale);
            println!("{}", tf(locale, "cli.t3.threads_error", &[("error", &err)]));
            return 1;
        }
    };
    let thr_s = threads.len().to_string();
    println!(
        "{}",
        tf(locale, "cli.t3.threads_count", &[("count", &thr_s)])
    );
    if let Some(thread) = threads.first() {
        match t3.read_thread(&thread.id).await {
            Ok(digest) => {
                let working_s = digest.working.to_string();
                let chars_s = digest
                    .latest_assistant_text
                    .map_or(0, |text| text.chars().count())
                    .to_string();
                let waiting_s = digest.pending_question.is_some().to_string();
                println!(
                    "{}",
                    tf(
                        locale,
                        "cli.t3.thread_read",
                        &[
                            ("working", &working_s),
                            ("chars", &chars_s),
                            ("waiting", &waiting_s),
                        ],
                    )
                );
            }
            Err(error) => {
                let err = error.display_for(locale);
                println!("{}", tf(locale, "cli.t3.thread_error", &[("error", &err)]));
                return 1;
            }
        }
    }
    println!("{}", t(locale, "cli.t3.ok"));
    0
}

async fn t3_login() -> i32 {
    let settings = Settings::from_env();
    let locale = settings.locale;
    let t3 = t3_client(&settings, Arc::new(Keychain::new()));
    let shown = |url: &str| {
        println!("{}", tf(locale, "cli.t3.approve_browser", &[("url", url)]));
    };
    if let Err(error) = t3.login(true, &shown).await {
        let err = error.display_for(locale);
        println!("{}", tf(locale, "cli.t3.login_failed", &[("error", &err)]));
        return 1;
    }
    match t3.connect().await {
        Ok(info) => {
            let tools_s = info.tool_names.len().to_string();
            println!("{}", tf(locale, "cli.t3.login_ok", &[("tools", &tools_s)]));
            0
        }
        Err(error) => {
            let err = error.display_for(locale);
            println!(
                "{}",
                tf(locale, "cli.t3.login_connect_failed", &[("error", &err)])
            );
            1
        }
    }
}

async fn decisions_check() -> i32 {
    let settings = Settings::from_env();
    let locale = settings.locale;
    let secrets: Arc<dyn SecretStore> = Arc::new(Keychain::new());
    let key = match openai_key(&settings, secrets).await {
        Ok(key) => key,
        Err(error) => {
            println!("decisions: {error}");
            return 1;
        }
    };
    let decider = OpenAiDecider::new(key, settings.api_base.clone());
    let questions = [Question::Predicate {
        name: "compiled".into(),
        instructions: "Is the statement in the input true?".into(),
    }];
    match decider
        .decide("Rust is a compiled programming language.", &questions)
        .await
    {
        Ok(answers) => match answers.first() {
            Some(Answer::Predicate { probability, .. }) => {
                let prob_s = format!("{probability:.2}");
                println!("{}", tf(locale, "cli.decisions.ok", &[("prob", &prob_s)]));
                0
            }
            other => {
                let ans_s = format!("{other:?}");
                println!(
                    "{}",
                    tf(locale, "cli.decisions.unexpected", &[("answer", &ans_s)])
                );
                1
            }
        },
        Err(error) => {
            let err = error.display_for(locale);
            println!("{}", tf(locale, "cli.decisions.error", &[("error", &err)]));
            1
        }
    }
}

/// Drives the same engine as the window: start, observe, stop.
fn call_check(seconds: u64) -> i32 {
    let locale = active_locale();
    let engine = EngineHandle::spawn();
    let mut snapshots = engine.snapshots();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(async move {
        engine.send(Command::ToggleCall);
        let mut printed = snapshots.borrow().clone();
        let mut became_active = false;
        let mut stop_sent = false;
        let deadline = tokio::time::sleep(Duration::from_secs(seconds));
        let give_up = tokio::time::sleep(Duration::from_secs(seconds + 15));
        tokio::pin!(deadline, give_up);
        loop {
            tokio::select! {
                changed = snapshots.changed() => {
                    if changed.is_err() {
                        return 1;
                    }
                    let now = snapshots.borrow_and_update().clone();
                    if now.phase != printed.phase || now.status != printed.status || now.t3 != printed.t3 {
                        println!("call: phase={:?} status={:?} t3={:?} seconds={}", now.phase, now.status, now.t3, now.seconds);
                    }
                    if now.user_caption != printed.user_caption && !now.user_caption.is_empty() {
                        println!("call: user={:?}", now.user_caption);
                    }
                    if now.assistant_caption != printed.assistant_caption && !now.assistant_caption.is_empty() {
                        println!("call: assistant={:?}", now.assistant_caption);
                    }
                    became_active |= now.phase == CallPhase::Active;
                    let ended = now.phase == CallPhase::Idle && printed.phase != CallPhase::Idle;
                    printed = now;
                    if ended {
                        let clean = became_active
                            && ((stop_sent && printed.status_kind == StatusKind::Ended)
                                || printed.status_kind == StatusKind::EndedIdle);
                        println!(
                            "{}",
                            t(locale, if clean { "cli.call.ok" } else { "cli.call.not_clean" })
                        );
                        return if clean { 0 } else { 1 };
                    }
                }
                _ = &mut deadline, if !stop_sent => {
                    stop_sent = true;
                    engine.send(Command::ToggleCall);
                }
                _ = &mut give_up => {
                    println!("{}", t(locale, "cli.call.timeout"));
                    return 1;
                }
            }
        }
    })
}
