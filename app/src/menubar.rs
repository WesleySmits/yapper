//! The menu bar item: shows the call state and sends the same [`Command`]s as
//! the window. GPUI has no API for status items, so this is plain AppKit.

use crate::engine::{CallPhase, Command, EngineHandle, Snapshot};
use crate::shortcuts::{self, Shortcut};
use crate::ui;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
};
use objc2_app_kit::{
    NSApplication, NSColor, NSEventModifierFlags, NSImage, NSImageSymbolConfiguration, NSMenu,
    NSMenuItem, NSStatusBar, NSStatusItem, NSVariableStatusItemLength,
};
use objc2_foundation::{NSArray, NSData, NSObject, NSSize, NSString, ns_string};
use std::cell::RefCell;
use t3voice_core::{Locale, active_locale, t};
use tokio::sync::mpsc::UnboundedSender;

/// What the menu asks of the GPUI side. Sent over a channel, so that AppKit
/// never calls into GPUI while GPUI is calling AppKit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    ShowWindow,
    Quit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Icon {
    Idle,
    InCall,
    Muted,
}

impl Icon {
    /// SF Symbol and its description for VoiceOver. The shapes differ too, so
    /// the state does not depend on seeing colours.
    fn symbol(self, locale: Locale) -> (&'static str, &'static str) {
        match self {
            Self::Idle => ("waveform", t(locale, "menubar.icon.idle")),
            Self::InCall => ("waveform.circle.fill", t(locale, "menubar.icon.in_call")),
            Self::Muted => ("mic.slash.circle.fill", t(locale, "menubar.icon.muted")),
        }
    }

    /// The badge on the Dock icon: a second sign of a call, because macOS hides
    /// menu bar items behind an overflow button when the bar is full.
    fn badge(self, locale: Locale) -> Option<&'static str> {
        match self {
            Self::Idle => None,
            Self::InCall => Some("●"),
            Self::Muted => Some(t(locale, "menubar.badge.muted")),
        }
    }

    fn image(self, locale: Locale) -> Option<Retained<NSImage>> {
        let (name, description) = self.symbol(locale);
        if self == Self::Idle {
            let data = NSData::with_bytes(include_bytes!("../../assets/YapperTemplate@2x.png"));
            if let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) {
                image.setSize(NSSize::new(20.0, 20.0));
                image.setTemplate(true);
                image.setAccessibilityDescription(Some(&NSString::from_str(description)));
                return Some(image);
            }
        }
        let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(
            &NSString::from_str(name),
            Some(&NSString::from_str(description)),
        )?;
        let color = match self {
            // A template image: macOS colours it to suit the menu bar.
            Self::Idle => return Some(image),
            Self::InCall => NSColor::systemRedColor(),
            Self::Muted => NSColor::systemOrangeColor(),
        };
        let colors = NSArray::from_retained_slice(&[NSColor::whiteColor(), color]);
        let image = image.imageWithSymbolConfiguration(
            &NSImageSymbolConfiguration::configurationWithPaletteColors(&colors),
        )?;
        image.setTemplate(false);
        Some(image)
    }
}

/// Everything the menu bar shows of a [`Snapshot`].
#[derive(Clone, Debug, PartialEq, Eq)]
struct View {
    locale: Locale,
    icon: Icon,
    status: String,
    connection: String,
    needs_login: bool,
    index: String,
    call: &'static str,
    call_enabled: bool,
    mute: &'static str,
    mute_enabled: bool,
    refresh_index_enabled: bool,
}

impl View {
    fn new(snapshot: &Snapshot) -> Self {
        let locale = snapshot.locale;
        let (call, _, command) = ui::primary_for(locale, snapshot.phase);
        let muted = snapshot.is_muted();
        Self {
            locale,
            icon: match snapshot.phase {
                CallPhase::Idle => Icon::Idle,
                _ if muted => Icon::Muted,
                _ => Icon::InCall,
            },
            status: snapshot.status_line(),
            connection: snapshot.t3.clone(),
            needs_login: snapshot.t3_needs_login,
            index: ui::index_line(snapshot),
            call,
            call_enabled: command.is_some(),
            mute: if muted {
                t(locale, "menubar.item.unmute")
            } else {
                t(locale, "menubar.item.mute")
            },
            mute_enabled: matches!(snapshot.phase, CallPhase::Connecting | CallPhase::Active),
            refresh_index_enabled: ui::refresh_index_command(snapshot).is_some(),
        }
    }
}

struct TargetState {
    engine: EngineHandle,
    requests: UnboundedSender<Request>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and there is no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "T3VoiceMenuTarget"]
    #[ivars = TargetState]
    struct Target;

    impl Target {
        #[unsafe(method(toggleCall:))]
        fn toggle_call(&self, _: Option<&AnyObject>) {
            self.ivars().engine.send(Command::ToggleCall);
        }

        #[unsafe(method(toggleMute:))]
        fn toggle_mute(&self, _: Option<&AnyObject>) {
            self.ivars().engine.send(Command::ToggleMute);
        }

        #[unsafe(method(loginT3:))]
        fn login_t3(&self, _: Option<&AnyObject>) {
            self.ivars().engine.send(Command::LoginT3);
        }

        #[unsafe(method(refreshIndex:))]
        fn refresh_index(&self, _: Option<&AnyObject>) {
            self.ivars().engine.send(Command::RefreshIndex);
        }

        #[unsafe(method(showWindow:))]
        fn show_window(&self, _: Option<&AnyObject>) {
            let _ = self.ivars().requests.send(Request::ShowWindow);
        }

        #[unsafe(method(quitApp:))]
        fn quit_app(&self, _: Option<&AnyObject>) {
            let _ = self.ivars().requests.send(Request::Quit);
        }
    }
);

pub struct MenuBar {
    mtm: MainThreadMarker,
    item: Retained<NSStatusItem>,
    menu: Retained<NSMenu>,
    status: Retained<NSMenuItem>,
    index: Retained<NSMenuItem>,
    call: Retained<NSMenuItem>,
    mute: Retained<NSMenuItem>,
    refresh_index: Retained<NSMenuItem>,
    connection: Retained<NSMenuItem>,
    login: Retained<NSMenuItem>,
    pub shortcuts: Vec<Shortcut>,
    shown: RefCell<Option<View>>,
    /// Menu items do not retain their target.
    _target: Retained<Target>,
}

impl MenuBar {
    /// Adds the menu bar item and registers the global shortcuts. `None` off the
    /// main thread.
    pub fn install(engine: EngineHandle, requests: UnboundedSender<Request>) -> Option<Self> {
        let mtm = MainThreadMarker::new()?;
        let shortcuts = shortcuts::register(engine.clone());
        let target = Target::alloc(mtm).set_ivars(TargetState { engine, requests });
        // SAFETY: plain NSObject initialiser.
        let target: Retained<Target> = unsafe { msg_send![super(target), init] };

        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);
        let add = |title: &str, action| {
            // SAFETY: every action is a method of `Target` taking the sender.
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &NSString::from_str(title),
                    action,
                    ns_string!(""),
                )
            };
            // SAFETY: `MenuBar` keeps the target alive as long as the menu.
            unsafe { item.setTarget(Some(&target)) };
            menu.addItem(&item);
            item
        };
        let separator = || menu.addItem(&NSMenuItem::separatorItem(mtm));

        let locale = active_locale();
        let status = add("", None);
        status.setEnabled(false);
        let connection = add("", None);
        connection.setEnabled(false);
        let index = add("", None);
        index.setEnabled(false);
        separator();
        let call = add("", Some(sel!(toggleCall:)));
        let mute = add("", Some(sel!(toggleMute:)));
        let login = add(t(locale, "menubar.item.login_t3"), Some(sel!(loginT3:)));
        let refresh_index = add(
            t(locale, "menubar.item.refresh_index"),
            Some(sel!(refreshIndex:)),
        );
        separator();
        add(
            t(locale, "menubar.item.show_window"),
            Some(sel!(showWindow:)),
        );
        separator();
        add(t(locale, "menubar.item.quit"), Some(sel!(quitApp:)));

        for (item, shortcut) in [(&call, shortcuts::CALL), (&mute, shortcuts::MUTE)] {
            // Shown only when it works.
            if shortcuts.contains(&shortcut) {
                item.setKeyEquivalent(&NSString::from_str(shortcut.key));
                item.setKeyEquivalentModifierMask(
                    NSEventModifierFlags::Control | NSEventModifierFlags::Option,
                );
            }
        }

        let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        item.setMenu(Some(&menu));
        Some(Self {
            mtm,
            item,
            menu,
            status,
            index,
            call,
            mute,
            refresh_index,
            connection,
            login,
            shortcuts,
            shown: RefCell::default(),
            _target: target,
        })
    }

    /// Snapshots also change with every few spoken words; AppKit is touched only
    /// when something visible differs.
    pub fn update(&self, snapshot: &Snapshot) {
        let view = View::new(snapshot);
        let mut shown = self.shown.borrow_mut();
        if shown.as_ref() == Some(&view) {
            return;
        }
        if shown.as_ref().map(|old| (old.icon, old.locale)) != Some((view.icon, view.locale)) {
            if let Some(button) = self.item.button(self.mtm) {
                button.setImage(view.icon.image(view.locale).as_deref());
                button.setToolTip(Some(&NSString::from_str(view.icon.symbol(view.locale).1)));
            }
            let badge = view.icon.badge(view.locale).map(NSString::from_str);
            NSApplication::sharedApplication(self.mtm)
                .dockTile()
                .setBadgeLabel(badge.as_deref());
        }
        self.status.setTitle(&NSString::from_str(&view.status));
        self.connection
            .setTitle(&NSString::from_str(&view.connection));
        self.login.setHidden(!view.needs_login);
        self.refresh_index.setHidden(view.needs_login);
        self.index.setTitle(&NSString::from_str(&view.index));
        self.call.setTitle(&NSString::from_str(view.call));
        self.call.setEnabled(view.call_enabled);
        self.mute.setTitle(&NSString::from_str(view.mute));
        self.mute.setEnabled(view.mute_enabled);
        self.refresh_index.setEnabled(view.refresh_index_enabled);
        *shown = Some(view);
    }

    /// Chooses the menu item with this title, as a click would. For
    /// `--menubar-check`.
    pub fn choose(&self, title: &str) -> bool {
        let index = self.menu.indexOfItemWithTitle(&NSString::from_str(title));
        if index >= 0 {
            self.menu.performActionForItemAtIndex(index);
        }
        index >= 0
    }

    /// What AppKit has in the menu bar now, for `--menubar-check`. It does not
    /// tell whether macOS hid the item for lack of room.
    pub fn describe(&self) -> String {
        let button = self.item.button(self.mtm);
        let image = button.as_ref().and_then(|button| button.image());
        let icon = image.and_then(|image| image.accessibilityDescription());
        let window = button.and_then(|button| button.window());
        let badge = NSApplication::sharedApplication(self.mtm)
            .dockTile()
            .badgeLabel();
        format!(
            "icoon={:?} x={:?} dock={:?} status={:?} menu=[{} | {}]",
            icon.map(|text| text.to_string()).unwrap_or_default(),
            window.map(|window| window.frame().origin.x),
            badge.map(|text| text.to_string()).unwrap_or_default(),
            self.status.title().to_string(),
            self.call.title(),
            self.mute.title(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::StatusKind;

    fn view(locale: Locale, phase: CallPhase, muted: bool) -> View {
        View::new(&Snapshot {
            locale,
            phase,
            muted,
            status_kind: StatusKind::Listening,
            status: t(locale, "status.listening").into(),
            ..Snapshot::default()
        })
    }

    #[test]
    fn every_phase_of_a_call_shows_in_the_icon() {
        assert_eq!(view(Locale::Nl, CallPhase::Idle, false).icon, Icon::Idle);
        for phase in [CallPhase::Connecting, CallPhase::Active, CallPhase::Ending] {
            assert_eq!(
                view(Locale::Nl, phase, false).icon,
                Icon::InCall,
                "{phase:?}"
            );
            assert_eq!(view(Locale::Nl, phase, true).icon, Icon::Muted, "{phase:?}");
        }
    }

    #[test]
    fn the_menu_follows_the_call() {
        let idle = view(Locale::Nl, CallPhase::Idle, true);
        assert_eq!(
            (idle.icon, idle.call, idle.mute_enabled),
            (Icon::Idle, "Start gesprek", false)
        );
        let muted = view(Locale::Nl, CallPhase::Active, true);
        assert_eq!(
            (muted.call, muted.mute, muted.status.as_str()),
            ("Beëindig gesprek", "Zet microfoon aan", "Microfoon uit")
        );
        assert!(!view(Locale::Nl, CallPhase::Ending, false).call_enabled);

        let en_muted = view(Locale::En, CallPhase::Active, true);
        assert_eq!(
            (en_muted.call, en_muted.mute, en_muted.status.as_str()),
            ("End call", "Unmute microphone", "Mic off")
        );
    }

    #[test]
    fn every_icon_exists_on_this_macos() {
        for icon in [Icon::Idle, Icon::InCall, Icon::Muted] {
            assert!(icon.image(Locale::En).is_some(), "{icon:?}");
        }
    }

    #[test]
    fn menu_view_shows_index_status_and_refresh_availability() {
        let syncing = View::new(&Snapshot {
            locale: Locale::Nl,
            index: "Index bijwerken…".into(),
            index_syncing: true,
            ..Snapshot::default()
        });
        assert_eq!(syncing.index, "Index bijwerken…");
        assert!(!syncing.refresh_index_enabled);

        let synced = View::new(&Snapshot {
            locale: Locale::Nl,
            index: "Index: 26 threads · zojuist bijgewerkt".into(),
            index_syncing: false,
            ..Snapshot::default()
        });
        assert_eq!(synced.index, "Index: 26 threads · zojuist bijgewerkt");
        assert!(synced.refresh_index_enabled);
        assert!(!synced.needs_login);

        let login = View::new(&Snapshot {
            locale: Locale::Nl,
            t3_needs_login: true,
            ..Snapshot::default()
        });
        assert_eq!(login.index, "Index: koppeling nodig");
        assert!(login.needs_login);
        assert!(!login.refresh_index_enabled);
    }
}
