mod cli;
mod control;
mod core_shadow;
mod engine;
mod history;
mod idle;
mod index_sync;
mod macos;
mod memory;
mod menubar;
mod menubar_check;
mod profile;
mod profile_migration;
mod prompts;
mod shortcuts;
mod ui;

fn main() {
    let locale = profile::resolved_locale();
    t3voice_core::set_active_locale(locale);
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = cli::run(&args) {
        std::process::exit(code);
    }
    let menubar_check = args.iter().any(|arg| arg == "--menubar-check");
    if menubar_check && engine::Settings::from_env().sends_real_key() {
        eprintln!("{}", t3voice_core::t(locale, "cli.menubar_check_mock_only"));
        std::process::exit(2);
    }
    let bench = args.iter().any(|arg| arg == "--startup-bench");
    let trace = bench || std::env::var_os("T3VOICE_STARTUP_TRACE").is_some_and(|v| v == "1");
    // `scripts/measure-startup.sh` reads the trace through a pipe.
    if !trace {
        macos::log_to_file_unless_terminal();
    }
    let engine = engine::EngineHandle::spawn();
    let control = control::from_env(&engine);
    ui::run(
        engine,
        control,
        ui::Startup {
            trace,
            bench,
            menubar_check,
            background: args.iter().any(|arg| arg == "--background"),
        },
    );
}
