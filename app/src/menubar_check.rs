//! `--menubar-check`: walks the running app through its menu bar item and
//! shortcuts from inside the process, without touching mouse or keyboard. It
//! makes two calls, and `tools/mock_openai.py` serves one: restart the mock on
//! the same `--port` in a loop.

use crate::engine::{CallPhase, EngineHandle, Snapshot};
use crate::menubar::MenuBar;
use crate::shortcuts;
use gpui_kit::AsyncApp;
use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSEventModifierFlags};
use objc2_foundation::NSString;
use std::time::Duration;
use t3voice_core::{active_locale, t};

/// Long enough to look at the menu bar during each step.
const PAUSE: Duration = Duration::from_secs(2);
const STEP_LIMIT: Duration = Duration::from_secs(15);

/// Ends by quitting through the menu during a call, so a successful run exits by
/// itself with status 0.
pub async fn run(bar: &MenuBar, engine: &EngineHandle, cx: &mut AsyncApp) {
    if let Err(step) = steps(bar, engine, cx).await {
        println!("menubalk: MISLUKT · {step}");
        engine.shutdown(Duration::from_secs(2));
        std::process::exit(1);
    }
}

async fn steps(bar: &MenuBar, engine: &EngineHandle, cx: &mut AsyncApp) -> Result<(), String> {
    check_quit_item()?;
    let shortcuts: Vec<_> = bar.shortcuts.iter().map(|s| s.command.clone()).collect();
    println!("menubalk: geregistreerde sneltoetsen={shortcuts:?}");
    if shortcuts.len() != 2 {
        return Err("sneltoets al in gebruik".into());
    }
    report("start", bar, cx).await;

    press(shortcuts::CALL)?;
    wait(engine, cx, "gesprek actief", active).await?;
    report("sneltoets gesprek", bar, cx).await;

    close_windows(cx);
    report("venster gesloten", bar, cx).await;
    if !active(&engine.snapshots().borrow()) || windows(cx) != 0 {
        return Err("het gesprek hoort door te lopen zonder venster".into());
    }
    check_quit_item()?;

    let locale = active_locale();
    press(shortcuts::MUTE)?;
    wait(engine, cx, "gedempt", Snapshot::is_muted).await?;
    report("sneltoets microfoon", bar, cx).await;
    choose(bar, t(locale, "menubar.item.unmute"))?;
    wait(engine, cx, "niet gedempt", |s| !s.is_muted()).await?;
    report("menu microfoon", bar, cx).await;

    choose(bar, t(locale, "menubar.item.show_window"))?;
    report("menu venster", bar, cx).await;
    if windows(cx) != 1 {
        return Err("het venster kwam niet terug".into());
    }

    press(shortcuts::CALL)?;
    wait(engine, cx, "gesprek beëindigd", |s| {
        s.phase == CallPhase::Idle
    })
    .await?;
    report("sneltoets gesprek", bar, cx).await;

    choose(bar, t(locale, "ui.button.start_call"))?;
    wait(engine, cx, "gesprek actief", active).await?;
    report("menu gesprek", bar, cx).await;
    // Lets the mock finish its one task, so that its report stays clean.
    cx.background_executor().timer(PAUSE * 2).await;
    println!("menubalk: OK · stopt nu via het menu, tijdens een gesprek");
    choose(bar, t(locale, "menubar.item.quit"))?;
    cx.background_executor().timer(STEP_LIMIT).await;
    Err("de app stopte niet".into())
}

// A window key binding alone stops working once the last window closes.
fn check_quit_item() -> Result<(), String> {
    let mtm = MainThreadMarker::new().expect("menu check runs on the main thread");
    let menu = NSApplication::sharedApplication(mtm)
        .mainMenu()
        .filter(|bar| bar.numberOfItems() > 0)
        .and_then(|bar| bar.itemAtIndex(0))
        .and_then(|item| item.submenu())
        .ok_or("appmenu ontbreekt")?;
    menu.update();
    let quit_title = t(active_locale(), "ui.menu.quit");
    let quit = menu
        .itemWithTitle(&NSString::from_str(quit_title))
        .ok_or_else(|| format!("{quit_title} ontbreekt in het appmenu"))?;
    if !quit.isEnabled()
        || quit.keyEquivalent().to_string() != "q"
        || quit.keyEquivalentModifierMask() != NSEventModifierFlags::Command
    {
        return Err("Sluit Yapper is niet beschikbaar via ⌘Q".into());
    }
    Ok(())
}

fn active(snapshot: &Snapshot) -> bool {
    snapshot.phase == CallPhase::Active
}

fn press(shortcut: shortcuts::Shortcut) -> Result<(), String> {
    shortcuts::simulate(shortcut.clone())
        .then_some(())
        .ok_or_else(|| format!("sneltoets {:?} niet afgehandeld", shortcut.command))
}

fn choose(bar: &MenuBar, title: &str) -> Result<(), String> {
    bar.choose(title)
        .then_some(())
        .ok_or_else(|| format!("menu-item {title:?} ontbreekt"))
}

async fn wait(
    engine: &EngineHandle,
    cx: &AsyncApp,
    what: &str,
    reached: impl Fn(&Snapshot) -> bool,
) -> Result<(), String> {
    let deadline = std::time::Instant::now() + STEP_LIMIT;
    while !reached(&engine.snapshots().borrow()) {
        if std::time::Instant::now() > deadline {
            return Err(format!("niet bereikt: {what}"));
        }
        cx.background_executor()
            .timer(Duration::from_millis(50))
            .await;
    }
    Ok(())
}

async fn report(step: &str, bar: &MenuBar, cx: &AsyncApp) {
    cx.background_executor().timer(PAUSE).await;
    println!(
        "menubalk: {step} · {} vensters={}",
        bar.describe(),
        windows(cx)
    );
}

fn windows(cx: &AsyncApp) -> usize {
    cx.update(|cx| cx.windows().len())
}

fn close_windows(cx: &mut AsyncApp) {
    cx.update(|cx| {
        for window in cx.windows() {
            let _ = window.update(cx, |_, window, _| window.remove_window());
        }
    });
}
