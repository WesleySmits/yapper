//! The window: renders the engine's [`Snapshot`] and sends [`Command`]s.
//!
//! Uses bare GPUI and the system font. Nothing but window creation may run
//! before the first frame.

use gpui_kit::{prelude::FluentBuilder as _, *};

use crate::control::Control;
use crate::engine::{CallPhase, Command, EngineHandle, Snapshot, StatusKind};
use crate::menubar::{MenuBar, Request};
use t3voice_core::{Locale, Speaker, active_locale, t, tf};

actions!(t3_voice, [Quit, NextControl, PreviousControl]);

const TITLE: &str = "Yapper";
const WIDTH: f32 = 420.;
const HEIGHT: f32 = 252.;
/// Bound the text shaped on every transcript update.
const CAPTION_CHARS: usize = 80;
/// The menu bar item comes after the first frame, or after this when there is
/// no frame: macOS draws nothing while the screen is locked.
const MENU_BAR_WAIT: std::time::Duration = std::time::Duration::from_secs(1);
/// How long quitting waits for a running call to close.
const QUIT_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);

const BACKGROUND: u32 = 0x101012;
const TEXT: u32 = 0xffffff;
const MUTED: u32 = 0xb4b4bd;
const BLUE: u32 = 0x91b5ff;
const WARNING: u32 = 0xffc479;
const SURFACE: u32 = 0x29292f;
const SECONDARY: (u32, u32) = (SURFACE, 0x38383f);
const DIAL: &[u8] = include_bytes!("../../assets/dial.svg");
const MIC: &[u8] = include_bytes!("../../assets/mic.svg");
const MIC_OFF: &[u8] = include_bytes!("../../assets/muted.svg");
const INTERRUPT: &[u8] = include_bytes!("../../assets/interrupt.svg");
const END: &[u8] = include_bytes!("../../assets/end.svg");

#[derive(Clone, Copy)]
pub struct Startup {
    /// Print `startup_ms=` after the first frame.
    pub trace: bool,
    /// Quit right after that line.
    pub bench: bool,
    /// Walk through the menu bar item and the shortcuts, then quit.
    pub menubar_check: bool,
    /// Start in the menu bar without a window. The menu or the Dock opens it.
    pub background: bool,
}

pub fn run(engine: EngineHandle, control: Option<Control>, startup: Startup) {
    let (requests, mut requested) = tokio::sync::mpsc::unbounded_channel();
    let app = platform::application();
    // A click on the Dock icon while there is no visible window.
    app.on_reopen({
        let requests = requests.clone();
        move |_| {
            let _ = requests.send(Request::ShowWindow);
        }
    });
    app.run(move |cx| {
        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.bind_keys([
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("tab", NextControl, None),
            KeyBinding::new("shift-tab", PreviousControl, None),
        ]);
        // GPUI takes the native menu shortcuts from the current keymap.
        // AppKit can then handle Cmd-Q even when no GPUI window is open.
        cx.set_menus([
            Menu::new(TITLE).items([MenuItem::action(t(active_locale(), "ui.menu.quit"), Quit)])
        ]);
        // Closing the window does not quit: the app, and a running call, go on in
        // the menu bar. This runs for every way of quitting (Cmd-Q, the menu bar,
        // the Dock).
        cx.on_app_quit({
            let engine = engine.clone();
            move |_| {
                if let Some(control) = &control {
                    control.close();
                }
                engine.shutdown(QUIT_WAIT);
                async {}
            }
        })
        .detach();
        let (first_frame, drawn) = tokio::sync::watch::channel(false);
        if startup.background {
            // Nothing to draw, so nothing to wait for.
            let _ = first_frame.send(true);
        } else {
            cx.activate(true);
            open_window(engine.clone(), cx, |window| {
                // Runs at the start of the first platform frame, just before GPUI
                // presents it. The receiving tasks continue once it was submitted.
                window.on_next_frame(move |_, _| {
                    let _ = first_frame.send(true);
                });
            });
        }
        if !startup.bench {
            let engine = engine.clone();
            let mut index_drawn = drawn.clone();
            cx.spawn(async move |_| {
                // Gate the initial thread-index sync strictly on the actual
                // first frame (never on the 1-second menu bar timeout).
                if index_drawn.wait_for(|ready| *ready).await.is_ok() {
                    engine.send(Command::RefreshIndex);
                }
            })
            .detach();
        }
        cx.spawn({
            let engine = engine.clone();
            async move |cx| {
                after_first_frame(drawn, engine, requests, startup, cx).await;
            }
        })
        .detach();
        cx.spawn(async move |cx| {
            while let Some(request) = requested.recv().await {
                match request {
                    Request::ShowWindow => {
                        crate::macos::unminimize_windows();
                        cx.update(|cx| show_window(&engine, cx));
                    }
                    Request::Quit => cx.update(|cx| cx.quit()),
                }
            }
        })
        .detach();
    });
}

fn open_window(engine: EngineHandle, cx: &mut App, opened: impl FnOnce(&Window)) {
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::centered(size(px(WIDTH), px(HEIGHT)), cx)),
        titlebar: Some(TitlebarOptions {
            title: Some(TITLE.into()),
            ..TitlebarOptions::default()
        }),
        is_resizable: false,
        ..WindowOptions::default()
    };
    cx.open_window(options, |window, cx| {
        opened(window);
        cx.new(|cx| VoiceWindow::new(engine, window, cx))
    })
    .expect("Yapper window");
}

fn show_window(engine: &EngineHandle, cx: &mut App) {
    cx.activate(true);
    match cx.windows().first() {
        Some(window) => {
            let _ = window.update(cx, |_, window, _| window.activate_window());
        }
        None => open_window(engine.clone(), cx, |_| {}),
    }
}

/// Reports the startup time, then adds the menu bar item and keeps it current.
async fn after_first_frame(
    mut drawn: tokio::sync::watch::Receiver<bool>,
    engine: EngineHandle,
    requests: tokio::sync::mpsc::UnboundedSender<Request>,
    startup: Startup,
    cx: &mut AsyncApp,
) {
    if startup.bench {
        let _ = drawn.wait_for(|ready| *ready).await;
    } else {
        let wait = cx.background_executor().timer(MENU_BAR_WAIT);
        tokio::select! {
            _ = drawn.wait_for(|ready| *ready) => {}
            () = wait => {}
        }
    }
    if startup.trace {
        match crate::macos::since_process_start() {
            Some(elapsed) => eprintln!("startup_ms={:.1}", elapsed.as_secs_f64() * 1000.),
            None => eprintln!("startup_ms=unknown"),
        }
    }
    if startup.bench {
        cx.update(|cx| cx.quit());
        return;
    }

    let started = std::time::Instant::now();
    let Some(bar) = MenuBar::install(engine.clone(), requests) else {
        return;
    };
    let mut snapshots = engine.snapshots();
    bar.update(&snapshots.borrow_and_update());
    if startup.trace {
        eprintln!("menubar_ms={:.1}", started.elapsed().as_secs_f64() * 1000.);
    }
    let bar = std::rc::Rc::new(bar);
    if startup.menubar_check {
        let bar = bar.clone();
        cx.spawn(async move |cx| crate::menubar_check::run(&bar, &engine, cx).await)
            .detach();
    }
    while snapshots.changed().await.is_ok() {
        bar.update(&snapshots.borrow_and_update());
    }
}

struct VoiceWindow {
    focus: FocusHandle,
    engine: EngineHandle,
    snapshot: Snapshot,
}

impl VoiceWindow {
    fn new(engine: EngineHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        // Keep Tab working when the focused control disappears or is disabled.
        cx.on_focus_lost(window, |view, window, cx| window.focus(&view.focus, cx))
            .detach();
        let mut snapshots = engine.snapshots();
        let snapshot = snapshots.borrow_and_update().clone();
        cx.spawn(async move |this, cx| {
            while snapshots.changed().await.is_ok() {
                let snapshot = snapshots.borrow_and_update().clone();
                let updated = this.update(cx, |view, cx| {
                    view.snapshot = snapshot;
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();
        Self {
            engine,
            snapshot,
            focus,
        }
    }

    /// A button that sends `command`, or a disabled one without a command.
    fn button(
        &self,
        id: &'static str,
        label: &'static str,
        (color, hover): (u32, u32),
        command: Option<Command>,
        icon: Option<&[u8]>,
    ) -> Stateful<Div> {
        let engine = self.engine.clone();
        div()
            .id(id)
            .role(Role::Button)
            .aria_label(label)
            .flex()
            .items_center()
            .justify_center()
            .gap(px(6.))
            .h(px(40.))
            .rounded(px(9.))
            .text_size(px(13.))
            .font_weight(FontWeight::SEMIBOLD)
            .bg(rgb(color))
            .when_some(icon, |button, bytes| {
                button.child(svg().data(bytes).size(px(18.)).text_color(rgb(TEXT)))
            })
            .when(!label.is_empty(), |button| button.child(label))
            .map(|button| match command {
                Some(command) => button
                    .focusable()
                    .tab_stop(true)
                    .focus_visible(|style| style.border_2().border_color(rgb(TEXT)))
                    .cursor_pointer()
                    .hover(move |style| style.bg(rgb(hover)))
                    .active(|style| style.opacity(0.8))
                    .on_click(move |_, _, _| engine.send(command.clone())),
                None => button.opacity(0.5),
            })
    }

    fn call_button(&self) -> Stateful<Div> {
        let locale = self.snapshot.locale;
        let phase = self.snapshot.phase;
        let (label, colors, command) = primary_for(locale, phase);
        let label = match phase {
            CallPhase::Connecting => t(locale, "ui.button.cancel"),
            CallPhase::Active => t(locale, "ui.button.hang_up"),
            _ => label,
        };
        let icon = (phase == CallPhase::Active).then_some(END);
        // A second Enter after hanging up must not start another call.
        let id = if phase == CallPhase::Idle {
            "start-call"
        } else {
            "call"
        };
        self.button(id, label, colors, command, icon)
            .when(phase == CallPhase::Idle, |button| {
                button.text_color(rgb(BACKGROUND))
            })
    }

    fn controls(&self) -> Div {
        let locale = self.snapshot.locale;
        let (label, icon, colors) = if self.snapshot.is_muted() {
            (t(locale, "ui.button.unmute"), MIC_OFF, (0x67401a, 0x805223))
        } else {
            (t(locale, "ui.button.mute"), MIC, SECONDARY)
        };
        let interrupt = if self.snapshot.idle_warning {
            t(locale, "ui.button.continue")
        } else {
            t(locale, "ui.button.interrupt")
        };
        div()
            .flex()
            .gap(px(8.))
            .child(
                self.button("mute", label, colors, Some(Command::ToggleMute), Some(icon))
                    .w(px(100.)),
            )
            .child(
                self.button(
                    "interrupt",
                    interrupt,
                    SECONDARY,
                    Some(Command::Interrupt),
                    Some(INTERRUPT),
                )
                .flex_1(),
            )
            .child(self.call_button().w(px(132.)))
    }

    fn standby(&self) -> Div {
        let s = &self.snapshot;
        let ready = s.phase == CallPhase::Idle && s.status_kind == StatusKind::Ready;
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(12.))
            .when(!ready, |col| {
                col.child(
                    div()
                        .w_full()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(16.))
                        .line_height(px(20.))
                        .line_clamp(4)
                        .child(s.status_line()),
                )
            })
            .when(s.phase != CallPhase::Ending, |col| {
                col.child(self.call_button().px(px(18.)))
            })
    }
}

impl Render for VoiceWindow {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let s = &self.snapshot;
        let active = s.phase == CallPhase::Active;
        let has_captions = !s.user_caption.is_empty() || !s.assistant_caption.is_empty();
        let show_captions = active || (has_captions && s.phase != CallPhase::Connecting);
        let panel = div()
            .flex_1()
            .flex()
            .items_center()
            .gap(px(18.))
            .child(dial(s, show_captions))
            .map(|panel| {
                if show_captions {
                    panel.child(captions(s))
                } else {
                    panel.child(self.standby())
                }
            });

        div()
            .id("voice")
            .track_focus(&self.focus)
            .on_action(|_: &NextControl, window, cx| window.focus_next(cx))
            .on_action(|_: &PreviousControl, window, cx| window.focus_prev(cx))
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(BACKGROUND))
            .text_color(rgb(TEXT))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .px(px(18.))
                    .child(panel)
                    .when(show_captions, |body| {
                        body.pb(px(16.)).child(if active {
                            self.controls()
                        } else {
                            div()
                                .flex()
                                .justify_end()
                                .h(px(40.))
                                .when(s.phase == CallPhase::Idle, |row| {
                                    row.child(self.call_button().px(px(18.)))
                                })
                        })
                    }),
            )
    }
}

fn dial(s: &Snapshot, show_status: bool) -> Div {
    let accent = if s.idle_warning || s.is_muted() {
        WARNING
    } else {
        BLUE
    };
    let time = duration(s.seconds);
    let status = dial_status(s);
    div()
        .relative()
        .flex_none()
        .size(px(148.))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(4.))
        .child(
            svg()
                .absolute()
                .inset_0()
                .size_full()
                .data(DIAL)
                .text_color(rgb(accent))
                .opacity(if s.phase == CallPhase::Active {
                    1.
                } else {
                    0.65
                }),
        )
        .child(
            div()
                .text_size(px(if time.len() <= 5 { 32. } else { 24. }))
                .line_height(px(36.))
                .font_weight(FontWeight::MEDIUM)
                .child(time),
        )
        .when(show_status, |dial| {
            dial.child(
                div()
                    .w(px(98.))
                    .text_center()
                    .text_color(rgb(accent))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(12.))
                    .line_height(px(15.))
                    .line_clamp(2)
                    .child(status),
            )
        })
}

fn dial_status(s: &Snapshot) -> String {
    let locale = s.locale;
    if let StatusKind::IdleCountdown { seconds } = s.status_kind {
        let seconds_s = seconds.to_string();
        let left = tf(locale, "idle.countdown_short", &[("seconds", &seconds_s)]);
        return tf(locale, "ui.dial.stops_in", &[("left", &left)]);
    }
    if s.phase == CallPhase::Idle {
        return t(locale, "ui.dial.ended").into();
    }
    let status = match s.status_kind {
        StatusKind::Working => t(locale, "ui.dial.working"),
        StatusKind::Formulating => t(locale, "ui.dial.thinking"),
        StatusKind::Tool => "T3 Code",
        _ => s.status.as_str(),
    };
    match (s.phase, s.is_muted(), s.status_kind) {
        (CallPhase::Active, true, StatusKind::Listening | StatusKind::Tool) => {
            t(locale, "ui.dial.mic_off").into()
        }
        (CallPhase::Active, true, _) => tf(locale, "ui.dial.mic_off_with", &[("status", status)]),
        _ => status.into(),
    }
}

fn captions(s: &Snapshot) -> Div {
    let locale = s.locale;
    let detail = s.status_kind == StatusKind::Tool
        || (s.phase == CallPhase::Idle && s.status_kind != StatusKind::Ended);
    let lines = if detail { 2 } else { 3 };
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(12.))
        .when(detail, |col| {
            col.child(
                div()
                    .w_full()
                    .text_size(px(13.))
                    .line_height(px(16.))
                    .line_clamp(3)
                    .text_color(rgb(if s.phase == CallPhase::Idle {
                        WARNING
                    } else {
                        BLUE
                    }))
                    .child(s.status.clone()),
            )
        })
        .when(
            !s.is_muted()
                && s.status_kind == StatusKind::Listening
                && s.user_caption.is_empty()
                && s.assistant_caption.is_empty(),
            |col| {
                col.child(
                    div()
                        .text_size(px(18.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(t(locale, "ui.prompt.ask_question")),
                )
            },
        )
        .children(caption(
            locale,
            Speaker::User,
            &s.user_caption,
            MUTED,
            lines,
        ))
        .children(caption(
            locale,
            Speaker::Assistant,
            &s.assistant_caption,
            BLUE,
            lines,
        ))
}

pub type Primary = (&'static str, (u32, u32), Option<Command>);

pub fn primary_for(locale: Locale, phase: CallPhase) -> Primary {
    let toggle = Some(Command::ToggleCall);
    match phase {
        CallPhase::Idle => (t(locale, "ui.button.start_call"), (BLUE, 0xb0cbff), toggle),
        CallPhase::Connecting => (t(locale, "ui.button.connecting_cancel"), SECONDARY, toggle),
        CallPhase::Active => (
            t(locale, "ui.button.end_call"),
            (0xca3630, 0xe3433d),
            toggle,
        ),
        CallPhase::Ending => (t(locale, "ui.button.ending"), (SURFACE, SURFACE), None),
    }
}

/// Short localized index status shown in the menu bar.
pub fn index_line(snapshot: &Snapshot) -> String {
    if !snapshot.index.is_empty() {
        snapshot.index.clone()
    } else if snapshot.t3_needs_login {
        t(snapshot.locale, "ui.index.login_needed").into()
    } else {
        t(snapshot.locale, "ui.index.not_updated").into()
    }
}

/// Returns `Some(Command::RefreshIndex)` when manual refresh is available.
pub fn refresh_index_command(snapshot: &Snapshot) -> Option<Command> {
    (!snapshot.index_syncing && !snapshot.t3_needs_login).then_some(Command::RefreshIndex)
}

fn caption(locale: Locale, speaker: Speaker, text: &str, color: u32, lines: usize) -> Option<Div> {
    let text = last_words(text, CAPTION_CHARS);
    let label = match speaker {
        Speaker::User => t(locale, "ui.speaker.you"),
        Speaker::Assistant => t(locale, "ui.speaker.assistant"),
    };
    (!text.is_empty()).then(|| {
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .text_size(px(12.))
                    .line_height(px(15.))
                    .text_color(rgb(color))
                    .font_weight(FontWeight::MEDIUM)
                    .child(label),
            )
            // Clip the oldest lines, keeping the latest words in view.
            .child(
                div()
                    .max_h(px(18. * lines as f32))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .justify_end()
                    .child(
                        div()
                            .flex_none()
                            .w_full()
                            .text_color(rgb(if speaker == Speaker::User {
                                MUTED
                            } else {
                                TEXT
                            }))
                            .text_size(px(14.))
                            .line_height(px(18.))
                            .child(text),
                    ),
            )
    })
}

/// The end of `text` in at most about `max` characters, cut at a word.
fn last_words(text: &str, max: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let length = text.chars().count();
    if length <= max {
        return text;
    }
    let tail: String = text.chars().skip(length - max).collect();
    let tail = tail.split_once(' ').map_or(tail.as_str(), |(_, rest)| rest);
    format!("…{tail}")
}

fn duration(seconds: u64) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

#[cfg(test)]
mod tests {
    use super::{dial_status, duration, index_line, last_words, refresh_index_command};
    use crate::engine::{CallPhase, Command, Snapshot, StatusKind};
    use t3voice_core::Locale;

    #[test]
    fn dial_keeps_the_countdown_visible_while_muted() {
        let mut s = Snapshot {
            locale: Locale::Nl,
            phase: CallPhase::Active,
            muted: true,
            status_kind: StatusKind::Listening,
            status: "Luistert".into(),
            ..Snapshot::default()
        };
        assert_eq!(dial_status(&s), "Microfoon uit");
        s.status_kind = StatusKind::Speaking;
        s.status = "Spreekt".into();
        assert_eq!(dial_status(&s), "Microfoon uit\nSpreekt");
        s.idle_warning = true;
        s.status_kind = StatusKind::IdleCountdown { seconds: 18 };
        s.status = crate::idle::countdown_for(Locale::Nl, std::time::Duration::from_secs(18));
        assert_eq!(dial_status(&s), "Stopt over 18 s");

        s.locale = Locale::En;
        assert_eq!(dial_status(&s), "Stops in 18 s");
    }

    #[test]
    fn captions_keep_the_last_whole_words() {
        assert_eq!(last_words("  hallo\n daar ", 20), "hallo daar");
        assert_eq!(last_words("één twee drie vier", 11), "…drie vier");
        assert_eq!(last_words("aaaaaaaaaa", 4), "…aaaa");
    }

    #[test]
    fn duration_is_minutes_and_seconds() {
        assert_eq!(duration(5), "0:05");
        assert_eq!(duration(605), "10:05");
    }

    #[test]
    fn index_line_and_refresh_command_reflect_snapshot_state() {
        let idle = Snapshot {
            locale: Locale::Nl,
            ..Snapshot::default()
        };
        assert_eq!(index_line(&idle), "Index: nog niet bijgewerkt");
        assert_eq!(refresh_index_command(&idle), Some(Command::RefreshIndex));

        let idle_en = Snapshot {
            locale: Locale::En,
            ..Snapshot::default()
        };
        assert_eq!(index_line(&idle_en), "Index: not updated yet");

        let login = Snapshot {
            locale: Locale::Nl,
            t3_needs_login: true,
            ..Snapshot::default()
        };
        assert_eq!(index_line(&login), "Index: koppeling nodig");
        assert_eq!(refresh_index_command(&login), None);

        let syncing = Snapshot {
            locale: Locale::Nl,
            index: "Index bijwerken…".into(),
            index_syncing: true,
            ..Snapshot::default()
        };
        assert_eq!(index_line(&syncing), "Index bijwerken…");
        assert_eq!(refresh_index_command(&syncing), None);

        let synced = Snapshot {
            locale: Locale::Nl,
            index: "Index: 26 threads · zojuist bijgewerkt".into(),
            index_syncing: false,
            ..Snapshot::default()
        };
        assert_eq!(
            index_line(&synced),
            "Index: 26 threads · zojuist bijgewerkt"
        );
        assert_eq!(refresh_index_command(&synced), Some(Command::RefreshIndex));
    }
}
