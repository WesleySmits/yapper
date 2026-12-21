//! Read-only check of the T3 Code connection, and the OAuth login.
//!
//! `--check` uses the Keychain credential; `--login` (optionally with
//! `--no-browser`) runs the approval flow. Never prints the token.

use std::process::ExitCode;
use std::sync::Arc;
use t3voice_core::secrets::Keychain;
use t3voice_core::{Result, T3};
use t3voice_t3::{T3Client, T3Config};

async fn check(client: &T3Client) -> Result<()> {
    let info = client.connect().await?;
    println!("endpoint: {}", info.endpoint);
    println!("server: {} {}", info.server_name, info.server_version);
    println!("protocol: {}", info.protocol_version);
    println!("tools: {}", info.tool_names.len());
    println!("  {}", info.tool_names.join(", "));
    println!("projects: {}", client.list_projects().await?.len());
    let threads = client.list_threads(None, 100).await?;
    println!("threads (newest, at most 100): {}", threads.len());
    if let Some(thread) = threads.first() {
        let digest = client.read_thread(&thread.id).await?;
        println!(
            "newest thread: state={} working={} answer_chars={} pending={}",
            digest.thread.state.as_deref().unwrap_or("-"),
            digest.working,
            digest
                .latest_assistant_text
                .map_or(0, |t| t.chars().count()),
            digest.pending_question.is_some(),
        );
    }
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let client = T3Client::new(T3Config::default(), Arc::new(Keychain::new()));
    let result = match args.first().map(String::as_str) {
        Some("--check") => check(&client).await,
        Some("--login") => {
            let open = !args.iter().any(|a| a == "--no-browser");
            let result = client
                .login(open, &|url| println!("approve at: {url}"))
                .await;
            if result.is_ok() {
                println!("login complete, credential stored in the Keychain");
            }
            result
        }
        _ => {
            eprintln!("usage: t3_probe --check | --login [--no-browser]");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("failed: {error}");
            ExitCode::FAILURE
        }
    }
}
