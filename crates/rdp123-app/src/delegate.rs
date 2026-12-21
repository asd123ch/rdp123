//! The application delegate: menu-bar item, connection menu, connect flow, and
//! the bridge that delivers session events back onto the main thread.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dispatch2::{DispatchQueue, DispatchTime};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly, Message};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate, NSControlStateValueOn,
    NSMenu, NSMenuDelegate, NSMenuItem, NSSearchField, NSStatusBar, NSStatusItem,
    NSVariableStatusItemLength,
};
use objc2_app_kit::{NSControlTextEditingDelegate, NSSearchFieldDelegate, NSTextFieldDelegate};
use objc2_foundation::{ns_string, NSNotification, NSObject, NSObjectProtocol, NSString};

use rdp123_core::session::GatewayConfig;
use rdp123_core::{
    secrets, spawn_session, terminal, AuthenticationMode, Connection, ConnectionKind,
    GatewaySettings, PasswordPolicy, ProfileStore, SessionConfig, SessionEvent,
};

use crate::settings::SettingsController;
use crate::ui;
use crate::window::WindowController;
mod menu_search;
use menu_search::MenuSearch;

#[derive(Debug, PartialEq, Eq)]
enum TerminalSessionPresentation<'a> {
    CloseSilently,
    SheetAndClose {
        title: &'static str,
        message: &'a str,
    },
}

#[derive(Clone, Copy)]
enum TerminalSessionKind {
    Disconnected,
    ConnectionError,
    ReconnectFailed,
}

fn terminal_session_presentation(
    kind: TerminalSessionKind,
    reason: &str,
) -> TerminalSessionPresentation<'_> {
    if matches!(kind, TerminalSessionKind::Disconnected) && reason == rdp123_core::REMOTE_ENDED {
        TerminalSessionPresentation::CloseSilently
    } else {
        TerminalSessionPresentation::SheetAndClose {
            title: match kind {
                TerminalSessionKind::Disconnected => "Disconnected",
                TerminalSessionKind::ConnectionError => "Connection failed",
                TerminalSessionKind::ReconnectFailed => "Reconnect failed",
            },
            message: reason,
        }
    }
}

thread_local! {
    static DELEGATE: RefCell<Option<Retained<AppDelegate>>> = const { RefCell::new(None) };
}

pub fn session_open(id: &str) -> bool {
    DELEGATE.with(|d| {
        d.borrow().as_ref().is_some_and(|delegate| {
            delegate
                .ivars()
                .borrow()
                .windows
                .values()
                .any(|w| !w.has_ended() && w.connection_id() == id)
        })
    })
}

pub fn current_settings() -> Option<Retained<SettingsController>> {
    DELEGATE.with(|d| d.borrow().as_ref()?.ivars().borrow().settings.clone())
}

pub fn launch_desktop(launch: rdp123_core::avd::Launch) {
    let Some(delegate) = DELEGATE.with(|d| d.borrow().clone()) else {
        return;
    };
    let mut c = Connection::new(&launch.name, ConnectionKind::Rdp);
    c.rdp.remember_size = false;
    c.rdp.clipboard = rdp123_core::ClipboardMode::Disabled;
    c.rdp.audio = rdp123_core::AudioMode::Never;
    c.rdp.reconnect = false;
    delegate.start_rdp(c, String::new(), None, false, Some(Box::new(launch)));
}

/// Deliver a session event to its window. Called on the main thread.
pub fn deliver(window_id: u64, event: SessionEvent) {
    let delegate = DELEGATE.with(|d| d.borrow().clone());
    if let Some(delegate) = delegate {
        delegate.handle_session_event(window_id, event);
    }
}

/// Forget a closed window. Called from `windowWillClose:` on the main thread.
pub fn remove_window(window_id: u64) {
    DELEGATE.with(|d| {
        if let Some(delegate) = d.borrow().as_ref() {
            delegate.ivars().borrow_mut().windows.remove(&window_id);
            delegate.ivars().borrow_mut().quick.remove(&window_id);
            delegate.update_activation_policy();
        }
    });
}

/// Persist a session window's size for its connection. Called on close.
pub fn save_window_size(connection_id: &str, width: u16, height: u16) {
    DELEGATE.with(|d| {
        if let Some(delegate) = d.borrow().as_ref() {
            let store = delegate.ivars().borrow().store.clone();
            if let Err(e) = store.set_last_window_size(connection_id, (width, height)) {
                tracing::warn!("could not save window size: {e}");
            }
        }
    });
}

pub fn apply_input_settings(settings: &rdp123_core::Settings) {
    DELEGATE.with(|d| {
        if let Some(delegate) = d.borrow().as_ref() {
            for controller in delegate.ivars().borrow().windows.values() {
                controller.set_external_stt_paste_enabled(settings.external_stt_paste);
                controller.set_mac_shortcuts_enabled(settings.mac_shortcuts);
            }
        }
    });
}

pub fn handle_menu_key(event: &objc2_app_kit::NSEvent) -> bool {
    use objc2_app_kit::NSEventModifierFlags as Flags;
    let command = match event.keyCode() {
        125 => sel!(moveDown:),
        126 => sel!(moveUp:),
        36 | 76 => sel!(insertNewline:),
        _ => return false,
    };
    if event
        .modifierFlags()
        .intersects(Flags::Command | Flags::Control | Flags::Option | Flags::Shift)
    {
        return false;
    }
    let Some(delegate) = DELEGATE.with(|d| d.borrow().clone()) else {
        return false;
    };
    if !delegate
        .ivars()
        .try_borrow()
        .is_ok_and(|state| state.search.as_ref().is_some_and(MenuSearch::is_editing))
    {
        return false;
    }
    delegate.handle_search_command(command)
}

pub struct AppState {
    store: ProfileStore,
    /// Snapshot backing the current menu; menu tags index into this.
    connections: Vec<Connection>,
    search: Option<MenuSearch>,
    status_item: Option<Retained<NSStatusItem>>,
    settings: Option<Retained<SettingsController>>,
    windows: HashMap<u64, Retained<WindowController>>,
    quick: HashMap<u64, Connection>,
    errors: Vec<RecentError>,
    next_id: u64,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RDP123AppDelegate"]
    #[ivars = RefCell<AppState>]
    pub struct AppDelegate;

    unsafe impl NSObjectProtocol for AppDelegate {}

    unsafe impl NSApplicationDelegate for AppDelegate {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, _notification: &NSNotification) {
            let mtm = self.mtm();
            DELEGATE.with(|d| *d.borrow_mut() = Some(self.retain()));

            // Key equivalents (⌘V, ⌘C, …) are dispatched through the main
            // menu; without one, text fields cannot paste. The menu is never
            // visible for a menu-bar app, but it must exist.
            install_main_menu(mtm);

            let menu = NSMenu::new(mtm);
            menu.setAutoenablesItems(false);
            let delegate: &ProtocolObject<dyn NSMenuDelegate> = ProtocolObject::from_ref(self);
            menu.setDelegate(Some(delegate));

            let status = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
            if let Some(button) = status.button(mtm) {
                match ui::menu_bar_icon() {
                    Some(icon) => button.setImage(Some(&icon)),
                    None => button.setTitle(&NSString::from_str("RDP")),
                }
            }
            status.setMenu(Some(&menu));
            self.rebuild_menu(&menu, mtm);
            self.ivars().borrow_mut().status_item = Some(status);

            let store = self.ivars().borrow().store.clone();
            let settings = SettingsController::new(mtm, store.clone());
            self.ivars().borrow_mut().settings = Some(settings.clone());
            settings.restore_workspaces();
            crate::updates::start(store);
        }

        /// Quitting does not close windows, so run their close-time work
        /// (saving the window size, ending the session) here.
        #[unsafe(method(applicationWillTerminate:))]
        fn will_terminate(&self, _notification: &NSNotification) {
            let controllers: Vec<_> = self.ivars().borrow().windows.values().cloned().collect();
            for controller in controllers {
                controller.close();
            }
        }

        /// Add every live RDP session to the Dock icon's context menu. macOS
        /// gives one Dock icon to the application process, so this is the
        /// native way to make its individual session windows directly
        /// addressable.
        #[unsafe(method_id(applicationDockMenu:))]
        fn application_dock_menu(&self, _sender: &NSApplication) -> Option<Retained<NSMenu>> {
            Some(self.build_dock_menu())
        }
    }

    unsafe impl NSMenuDelegate for AppDelegate {
        #[unsafe(method(menuDidClose:))]
        fn menu_did_close(&self, _menu: &NSMenu) {
            if let Some(search) = self.ivars().borrow_mut().search.as_mut() {
                search.closed();
            }
        }

        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, menu: &NSMenu) {
            let mtm = self.mtm();
            self.rebuild_menu(menu, mtm);
        }
    }

    unsafe impl NSTextFieldDelegate for AppDelegate {}
    unsafe impl NSSearchFieldDelegate for AppDelegate {}
    unsafe impl NSControlTextEditingDelegate for AppDelegate {
        #[unsafe(method(control:textView:doCommandBySelector:))]
        unsafe fn search_command(
            &self, _control: &objc2_app_kit::NSControl, _view: &objc2_app_kit::NSTextView,
            command: objc2::runtime::Sel,
        ) -> bool {
            self.handle_search_command(command)
        }

        #[unsafe(method(controlTextDidChange:))]
        fn filter_menu(&self, notification: &NSNotification) {
            let Some(field) = notification.object().and_then(|o| o.downcast::<NSSearchField>().ok()) else { return };
            let mut state = self.ivars().borrow_mut();
            let Some(menu) = state.status_item.as_ref().and_then(|item| item.menu(self.mtm())) else { return };
            if let Some(search) = &mut state.search {
                search.filter(&menu, &field.stringValue().to_string());
            }
        }
    }

    impl AppDelegate {
        #[unsafe(method(openSearchResult:))]
        fn open_search_result(&self, _sender: &objc2_app_kit::NSButton) {
            self.handle_search_command(sel!(insertNewline:));
        }

        #[unsafe(method(openConnection:))]
        fn open_connection(&self, sender: Option<&AnyObject>) {
            let Some(sender) = sender else { return };
            let tag: isize = unsafe { msg_send![sender, tag] };
            if tag >= 0 {
                self.open_index(tag as usize);
            }
        }

        #[unsafe(method(quickConnect:))]
        fn quick_connect(&self, _sender: Option<&AnyObject>) {
            NSApplication::sharedApplication(self.mtm()).activate();
            if let Some((mut connection, password)) = ui::quick_connect(self.mtm()) {
                connection.rdp.remember_size = false;
                self.start_rdp(connection, password, None, true, None);
            }
        }

        #[unsafe(method(saveQuick:))]
        fn save_quick(&self, sender: &NSMenuItem) {
            let profile = self
                .ivars()
                .borrow()
                .quick
                .get(&(sender.tag() as u64))
                .cloned();
            if let Some(mut c) = profile {
                c.rdp.remember_size = true;
                self.show_settings().review(c);
            }
        }

        #[unsafe(method(recentErrors:))]
        fn recent_errors(&self, _sender: Option<&AnyObject>) {
            let (display, details) = error_report(&self.ivars().borrow().errors);
            if ui::recent_errors(self.mtm(), &display, &details) {
                self.ivars().borrow_mut().errors.clear();
            }
        }

        #[unsafe(method(openSettings:))]
        fn open_settings(&self, _sender: Option<&AnyObject>) {
            self.show_settings();
        }

        #[unsafe(method(showUpdate:))]
        fn show_update(&self, _sender: Option<&AnyObject>) {
            if let Some(release) = crate::updates::available() {
                crate::updates::open_download_page(&release);
            }
        }

        #[unsafe(method(showSessionFromDock:))]
        fn show_session_from_dock(&self, sender: Option<&AnyObject>) {
            let Some(sender) = sender else { return };
            let tag: isize = unsafe { msg_send![sender, tag] };
            let Ok(window_id) = u64::try_from(tag) else {
                return;
            };
            self.show_session(window_id);
        }

        /// Quit via our own selector: macOS attaches an automatic icon to
        /// menu items wired to the well-known `terminate:` action, which
        /// breaks the menu's left alignment.
        #[unsafe(method(quitApp:))]
        fn quit_app(&self, _sender: Option<&AnyObject>) {
            NSApplication::sharedApplication(self.mtm()).terminate(None);
        }

    }
);

impl AppDelegate {
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let store = ProfileStore::open_default().expect("resolve config directory");
        let state = AppState {
            store,
            connections: Vec::new(),
            search: None,
            status_item: None,
            settings: None,
            windows: HashMap::new(),
            quick: HashMap::new(),
            errors: Vec::new(),
            next_id: 1,
        };
        let this = Self::alloc(mtm).set_ivars(RefCell::new(state));
        unsafe { msg_send![super(this), init] }
    }

    fn rebuild_menu(&self, menu: &NSMenu, mtm: MainThreadMarker) {
        menu.removeAllItems();
        let store = self.ivars().borrow().store.clone();
        let update = crate::updates::available()
            .filter(|_| crate::updates::automatic_checks_enabled(&store));
        if let Some(release) = update {
            let item = menu_item(
                mtm,
                &format!("Update to RDP123 {}…", release.version),
                sel!(showUpdate:),
                "",
            );
            let target: &AnyObject = self;
            unsafe { item.setTarget(Some(target)) };
            menu.addItem(&item);
            menu.addItem(&NSMenuItem::separatorItem(mtm));
        }

        let (connections, search_enabled, load_failed) = match store.load_document() {
            Ok(doc) => (doc.connections, doc.settings.menu_search, false),
            Err(error) => {
                tracing::error!("could not load connections: {error:#}");
                let item = unsafe {
                    NSMenuItem::initWithTitle_action_keyEquivalent(
                        NSMenuItem::alloc(mtm),
                        &NSString::from_str("Connections file is invalid — open Settings"),
                        None,
                        ns_string!(""),
                    )
                };
                item.setEnabled(false);
                menu.addItem(&item);
                (Vec::new(), false, true)
            }
        };

        if let Some(settings) = self.ivars().borrow().settings.as_ref() {
            settings.add_sign_in_menu(menu);
        }
        let first = menu.numberOfItems();
        for (group, indices) in crate::groups::sections(&connections, []) {
            let submenu = if group.is_empty() {
                None
            } else {
                let title = NSString::from_str(group);
                let submenu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &title);
                let item = NSMenuItem::new(mtm);
                item.setTitle(&title);
                item.setSubmenu(Some(&submenu));
                menu.addItem(&item);
                Some(submenu)
            };
            let destination = submenu.as_deref().unwrap_or(menu);
            for index in indices {
                let connection = &connections[index];
                let label = match connection.kind {
                    ConnectionKind::Rdp => connection.name.clone(),
                    ConnectionKind::Ssh => format!("{} (SSH)", connection.name),
                };
                let item = menu_item(mtm, &label, sel!(openConnection:), "");
                item.setTag(index as isize);
                if connection.kind == ConnectionKind::Rdp && session_open(&connection.id) {
                    mark_session(&item, "Open session");
                }
                let target: &AnyObject = self;
                unsafe { item.setTarget(Some(target)) };
                destination.addItem(&item);
            }
        }

        if let Some(settings) = self.ivars().borrow().settings.as_ref() {
            settings.add_workspace_menu(menu);
        }
        if menu.numberOfItems() == first && !load_failed {
            let empty = NSMenuItem::new(mtm);
            empty.setTitle(ns_string!("No connections — edit to add"));
            empty.setEnabled(false);
            menu.addItem(&empty);
        }
        let previous = self.ivars().borrow_mut().search.take();
        let mut search = MenuSearch::prepare(menu, first, &connections, search_enabled, self);
        if let (Some(search), Some(previous)) = (&mut search, previous) {
            search.restore(menu, &previous);
        }
        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let action = |title: &str, selector, tag| {
            let item = menu_item(mtm, title, selector, "");
            item.setTag(tag);
            unsafe {
                item.setTarget(Some(self));
            }
            menu.addItem(&item);
        };
        action("Quick Connect…", sel!(quickConnect:), 0);
        {
            let state = self.ivars().borrow();
            let mut quick: Vec<_> = state.quick.iter().collect();
            quick.sort_by_key(|(id, _)| **id);
            for (&id, c) in quick {
                if !connections.iter().any(|saved| saved.id == c.id)
                    && state.windows.get(&id).is_some_and(|w| !w.has_ended())
                {
                    action(
                        &format!("Save Quick Connection: {}…", c.name),
                        sel!(saveQuick:),
                        id as isize,
                    );
                }
            }
            if !state.errors.is_empty() {
                action("Recent Connection Errors…", sel!(recentErrors:), 0);
            }
        }
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        let settings = menu_item(mtm, "Settings…", sel!(openSettings:), ",");
        let target: &AnyObject = self;
        unsafe { settings.setTarget(Some(target)) };
        menu.addItem(&settings);

        let quit = menu_item(mtm, "Quit RDP123", sel!(quitApp:), "q");
        let target: &AnyObject = self;
        unsafe { quit.setTarget(Some(target)) };
        menu.addItem(&quit);

        let mut state = self.ivars().borrow_mut();
        state.connections = connections;
        state.search = search;
    }

    fn handle_search_command(&self, command: objc2::runtime::Sel) -> bool {
        let (menu, target) = {
            let mut state = self.ivars().borrow_mut();
            let Some(menu) = state
                .status_item
                .as_ref()
                .and_then(|item| item.menu(self.mtm()))
            else {
                return false;
            };
            let Some(search) = state.search.as_mut() else {
                return false;
            };
            if command == sel!(moveUp:) || command == sel!(moveDown:) {
                return search.move_selection(&menu, command == sel!(moveDown:));
            }
            let target = if command == sel!(cancelOperation:) {
                if search.clear(&menu) {
                    return true;
                }
                None
            } else if command == sel!(insertNewline:) {
                let Some(index) = search.return_target(&menu) else {
                    return true;
                };
                Some(index)
            } else {
                return false;
            };
            (menu, target)
        };
        if let Some(item) = target.and_then(|index| menu.itemAtIndex(index)) {
            // A password prompt must not start inside the menu's event loop.
            let tracked = menu.clone();
            let open = block2::RcBlock::new(move || {
                let index = tracked.indexOfItem(&item);
                if index >= 0 && item.isEnabled() {
                    tracked.performActionForItemAtIndex(index);
                }
            });
            // Both the menu and the block stay on the main thread.
            unsafe { objc2_foundation::NSRunLoop::mainRunLoop().performBlock(&open) };
        }
        menu.cancelTrackingWithoutAnimation();
        true
    }

    fn open_index(&self, index: usize) {
        let connection = self.ivars().borrow().connections.get(index).cloned();
        let Some(connection) = connection else { return };
        match connection.kind {
            ConnectionKind::Rdp => self.open_rdp(connection),
            ConnectionKind::Ssh => self.open_ssh(&connection),
        }
    }

    fn build_dock_menu(&self) -> Retained<NSMenu> {
        let mtm = self.mtm();
        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);

        let mut sessions: Vec<_> = self
            .ivars()
            .borrow()
            .windows
            .iter()
            .filter_map(|(&window_id, controller)| {
                let tag = isize::try_from(window_id).ok()?;
                Some((tag, controller.title(), controller.is_key_window()))
            })
            .collect();
        sessions.sort_by(|a, b| {
            a.1.to_lowercase()
                .cmp(&b.1.to_lowercase())
                .then_with(|| a.0.cmp(&b.0))
        });

        for (tag, title, is_key_window) in sessions {
            let item = menu_item(mtm, &title, sel!(showSessionFromDock:), "");
            item.setTag(tag);
            if is_key_window {
                mark_session(&item, "Active window");
            }
            let target: &AnyObject = self;
            unsafe { item.setTarget(Some(target)) };
            menu.addItem(&item);
        }

        menu
    }

    fn show_session(&self, window_id: u64) {
        let controller = self.ivars().borrow().windows.get(&window_id).cloned();
        let Some(controller) = controller else { return };

        let app = NSApplication::sharedApplication(self.mtm());
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        controller.bring_to_front();
    }

    fn open_ssh(&self, connection: &Connection) {
        let store = self.ivars().borrow().store.clone();
        let settings = match store.load_document() {
            Ok(document) => document.settings,
            Err(error) => {
                ui::show_error(self.mtm(), "Could not load settings", &format!("{error:#}"));
                return;
            }
        };
        if let Err(e) = terminal::launch_ssh(&settings, connection) {
            ui::show_error(self.mtm(), "Could not start SSH session", &e.to_string());
        }
    }

    /// Obtain the password: use the saved Keychain entry silently when present,
    /// otherwise prompt. The prompt offers a "remember" checkbox that saves the
    /// password and stops asking on future connects.
    fn resolve_password(&self, mtm: MainThreadMarker, connection: &Connection) -> Option<String> {
        let remember = connection.rdp.password_policy == PasswordPolicy::Remember;
        if remember {
            match secrets::load_password(&connection.id) {
                Ok(Some(p)) => return Some(p),
                Ok(None) => {}
                Err(e) => ui::show_error(mtm, "Keychain error", &format!("{e:#}")),
            }
        }

        // Default the checkbox to on for "remember" connections.
        let (password, save) = ui::prompt_password(
            mtm,
            &connection.name,
            "Enter the password for this connection.",
            Some(remember),
        )?;
        if save {
            if let Err(e) = secrets::store_password(&connection.id, &password) {
                ui::show_error(mtm, "Could not save password", &format!("{e:#}"));
            } else if !remember {
                // The user chose to remember: persist the switch so we stop asking.
                let store = self.ivars().borrow().store.clone();
                if let Err(e) = store.set_password_policy(&connection.id, PasswordPolicy::Remember)
                {
                    tracing::warn!("could not update password policy: {e}");
                }
            }
        }
        Some(password)
    }

    fn resolve_gateway(
        &self,
        mtm: MainThreadMarker,
        connection: &Connection,
        gateway: &GatewaySettings,
        pc_password: &str,
    ) -> Option<GatewayConfig> {
        let (username, password) = if gateway.use_pc_credentials {
            if connection.rdp.authentication != AuthenticationMode::Password
                || connection.username.trim().is_empty()
            {
                ui::show_error(mtm, "RD Gateway sign-in", "Enter a PC username and use password authentication, or select separate gateway credentials.");
                return None;
            }
            (
                gateway_pc_username(&connection.username, connection.domain.as_deref()),
                pc_password.to_owned(),
            )
        } else {
            let remember = gateway.password_policy == PasswordPolicy::Remember;
            let account = gateway.keychain_account(&connection.id);
            let saved = if remember {
                match secrets::load_gateway_password(&account) {
                    Ok(saved) => saved,
                    Err(e) => {
                        ui::show_error(mtm, "Could not read gateway password", &format!("{e:#}"));
                        None
                    }
                }
            } else {
                None
            };
            let password = match saved {
                Some(password) => password,
                None => {
                    let mut message = format!(
                        "Enter the gateway password for {} at {}.",
                        gateway.username, gateway.server
                    );
                    if remember {
                        message.push_str(" It will be saved in Keychain.");
                    }
                    let (password, _) =
                        ui::prompt_password(mtm, "RD Gateway sign-in", &message, None)?;
                    if remember {
                        if let Err(e) = secrets::store_gateway_password(&account, &password) {
                            ui::show_error(
                                mtm,
                                "Could not save gateway password",
                                &format!("{e:#}"),
                            );
                        }
                    }
                    password
                }
            };
            (gateway.username.clone(), password)
        };
        Some(GatewayConfig {
            endpoint: gateway.server.clone(),
            username,
            password,
        })
    }

    fn open_rdp(&self, connection: Connection) {
        let existing_window = self
            .ivars()
            .borrow()
            .windows
            .iter()
            .find_map(|(&id, controller)| {
                (controller.connection_id() == connection.id).then(|| (id, controller.clone()))
            });
        if let Some((id, controller)) = existing_window {
            if !controller.has_ended() {
                self.show_session(id);
                return;
            }
            // A failed session's window only shows why it ended; replace it.
            controller.close();
        }
        let mtm = self.mtm();

        let password = match connection.rdp.authentication {
            AuthenticationMode::Password
                if connection
                    .rdp
                    .authentication
                    .validate_username(&connection.username)
                    .is_ok() =>
            {
                match self.resolve_password(mtm, &connection) {
                    Some(password) => password,
                    None => return,
                }
            }
            // Session preflight reports missing usernames through the non-blocking error sheet.
            AuthenticationMode::Password | AuthenticationMode::EntraWeb => String::new(),
        };

        let gateway = match &connection.rdp.gateway {
            Some(gateway) => Some(
                match self.resolve_gateway(mtm, &connection, gateway, &password) {
                    Some(config) => config,
                    None => return,
                },
            ),
            None => None,
        };

        self.start_rdp(connection, password, gateway, false, None);
    }

    fn start_rdp(
        &self,
        connection: Connection,
        password: String,
        gateway: Option<GatewayConfig>,
        quick: bool,
        avd: Option<Box<rdp123_core::avd::Launch>>,
    ) {
        let mtm = self.mtm();
        let window_id = {
            let mut state = self.ivars().borrow_mut();
            let id = state.next_id;
            state.next_id += 1;
            id
        };

        let controller = WindowController::new(mtm);
        let global_settings = {
            let store = self.ivars().borrow().store.clone();
            store
                .load_document()
                .map(|document| document.settings)
                .unwrap_or_default()
        };
        controller.setup(
            mtm,
            window_id,
            &connection.id,
            &connection.name,
            &connection.rdp,
            global_settings.external_stt_paste,
        );
        controller.set_mac_shortcuts_enabled(global_settings.mac_shortcuts);

        let (width, height, scale) = controller.current_size();
        let opts = &connection.rdp;
        let config = SessionConfig {
            avd,
            host: connection.host.clone(),
            gateway,
            port: connection.port,
            username: connection.username.clone(),
            password,
            domain: connection.domain.clone(),
            authentication: opts.authentication,
            width,
            height,
            scale,
            expected_fingerprint: connection.cert_fingerprint.clone(),
            color_depth: opts.color_quality.bits(),
            compression: opts.compression,
            clipboard: opts.clipboard,
            audio: opts.audio,
            graphics: opts.graphics,
            dynamic_resolution: controller.dynamic_resolution(),
            administrative_session: opts.administrative_session,
            reconnect: opts.reconnect,
            reconnect_per_minute: opts.reconnect_per_minute,
            swap_cmd_alt: global_settings.swap_cmd_alt,
            wake_mac: opts.wake_mac.clone(),
            keep_alive: opts.keep_alive,
        };

        let frame_pending = Arc::new(AtomicBool::new(false));
        let frame_dirty = Arc::new(AtomicBool::new(false));
        let event_cb: Box<dyn Fn(SessionEvent) + Send> = Box::new(move |event| {
            if matches!(
                event,
                SessionEvent::FrameUpdated { .. } | SessionEvent::Resized { .. }
            ) {
                if frame_pending
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    // Coalesced into the open window; the trailing repaint
                    // will show these pixels.
                    frame_dirty.store(true, Ordering::Release);
                    return;
                }
                let frame_pending = frame_pending.clone();
                let frame_dirty = frame_dirty.clone();
                // Leading paint: repaint immediately so a lone update (typing,
                // cursor feedback) carries no added latency.
                DispatchQueue::main().exec_async(move || deliver(window_id, event));
                // Trailing paint: only when updates were coalesced while the
                // window was open (up to ~120 fps under a sustained stream —
                // ProMotion-friendly — no redundant repaint for a lone update).
                let when = DispatchTime::try_from(Duration::from_millis(8))
                    .expect("8 ms fits in dispatch time");
                let _ = DispatchQueue::main().after(when, move || {
                    frame_pending.store(false, Ordering::Release);
                    if frame_dirty.swap(false, Ordering::AcqRel) {
                        deliver(
                            window_id,
                            SessionEvent::FrameUpdated {
                                x: 0,
                                y: 0,
                                width: 0,
                                height: 0,
                            },
                        );
                    }
                });
            } else {
                DispatchQueue::main().exec_async(move || deliver(window_id, event));
            }
        });
        let handle = spawn_session(config, event_cb);
        controller.attach_session(handle);

        self.ivars()
            .borrow_mut()
            .windows
            .insert(window_id, controller.clone());
        if quick {
            self.ivars()
                .borrow_mut()
                .quick
                .insert(window_id, connection);
        }
        // A session window should appear in the Dock and ⌘-Tab so it can be
        // raised again; the app drops back to menu-bar-only when none are open.
        self.update_activation_policy();
        let app = NSApplication::sharedApplication(mtm);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        controller.bring_to_front();
    }

    /// Show a Dock icon / ⌘-Tab entry while any session window is open, and
    /// revert to an accessory (menu-bar-only) app when the last one closes.
    fn update_activation_policy(&self) {
        let mtm = self.mtm();
        let has_windows = !self.ivars().borrow().windows.is_empty();
        let policy = if has_windows {
            NSApplicationActivationPolicy::Regular
        } else {
            NSApplicationActivationPolicy::Accessory
        };
        NSApplication::sharedApplication(mtm).setActivationPolicy(policy);
    }

    fn show_settings(&self) -> Retained<SettingsController> {
        let mtm = self.mtm();
        let controller = current_settings().expect("settings initialised on launch");
        controller.show(mtm);
        NSApplication::sharedApplication(mtm).activate();
        controller
    }

    fn handle_session_event(&self, window_id: u64, event: SessionEvent) {
        let mtm = self.mtm();
        let controller = self.ivars().borrow().windows.get(&window_id).cloned();
        let Some(controller) = controller else { return };

        match event {
            SessionEvent::Connected { .. } => {
                controller.end_entra_sign_in();
                controller.set_connected();
                controller.refresh();
            }
            SessionEvent::FrameUpdated { .. } | SessionEvent::Resized { .. } => {
                controller.refresh()
            }
            SessionEvent::PointerBitmap {
                width,
                height,
                hotspot_x,
                hotspot_y,
                rgba,
            } => controller.set_pointer_bitmap(rgba, width, height, hotspot_x, hotspot_y),
            SessionEvent::PointerDefault => controller.set_pointer_default(),
            SessionEvent::PointerHidden => controller.set_pointer_hidden(),
            SessionEvent::Reconnecting {
                attempt,
                max_attempts,
            } => controller.set_reconnecting(attempt, max_attempts),
            SessionEvent::ClipboardRequested => controller.clipboard_requested(),
            SessionEvent::ClipboardText(text) => controller.set_clipboard(&text),
            SessionEvent::ClipboardFilesOffered(offer) => controller.offer_remote_files(offer),
            SessionEvent::ClipboardFilesFailed(message) => {
                controller.remote_file_preparation_failed(&message)
            }
            SessionEvent::GatewayConsent { message, reply } => {
                controller.request_gateway_consent(mtm, &message, reply);
            }
            SessionEvent::CertificateApproval {
                host,
                port,
                fingerprint,
                is_change,
                reply,
            } => {
                let endpoint = if host.contains(':') {
                    format!("[{host}]:{port}")
                } else {
                    format!("{host}:{port}")
                };
                let ok = ui::prompt_certificate(
                    mtm,
                    &controller.title(),
                    &endpoint,
                    &fingerprint,
                    is_change,
                );
                let _ = reply.send(ok);
            }
            SessionEvent::EntraSignIn {
                authorization_url,
                redirect_uri,
                reply,
            } => controller.begin_entra_sign_in(mtm, &authorization_url, redirect_uri, reply),
            SessionEvent::CertTrusted { fingerprint } => {
                if let Some(c) = self.ivars().borrow_mut().quick.get_mut(&window_id) {
                    c.cert_fingerprint = Some(fingerprint);
                    return;
                }
                let store = self.ivars().borrow().store.clone();
                if let Err(e) = store.set_fingerprint(&controller.connection_id(), &fingerprint) {
                    ui::show_error(mtm, "Could not save server key", &format!("{e:#}"));
                }
            }
            SessionEvent::Disconnected { reason } => self.end_session(
                window_id,
                &controller,
                TerminalSessionKind::Disconnected,
                &reason,
            ),
            SessionEvent::ReconnectFailed { reason } => self.end_session(
                window_id,
                &controller,
                TerminalSessionKind::ReconnectFailed,
                &reason,
            ),
            SessionEvent::Error(message) => self.end_session(
                window_id,
                &controller,
                TerminalSessionKind::ConnectionError,
                &message,
            ),
        }
    }

    fn end_session(
        &self,
        id: u64,
        controller: &WindowController,
        kind: TerminalSessionKind,
        reason: &str,
    ) {
        controller.end_entra_sign_in();
        match terminal_session_presentation(kind, reason) {
            TerminalSessionPresentation::CloseSilently => controller.close(),
            TerminalSessionPresentation::SheetAndClose { title, message } => {
                use objc2_foundation::{NSDate, NSDateFormatter, NSDateFormatterStyle};
                let time = NSDateFormatter::localizedStringFromDate_dateStyle_timeStyle(
                    &NSDate::date(),
                    NSDateFormatterStyle::ShortStyle,
                    NSDateFormatterStyle::MediumStyle,
                );
                let name = if self.ivars().borrow_mut().quick.remove(&id).is_some() {
                    "Quick Connect".into()
                } else {
                    controller.title()
                };
                {
                    let mut state = self.ivars().borrow_mut();
                    state.errors.insert(
                        0,
                        RecentError {
                            name,
                            details: format!("{time} · {title}: {}", safe_reason(message)),
                        },
                    );
                    state.errors.truncate(10);
                }
                controller.show_terminal_sheet(self.mtm(), title, message);
            }
        }
    }
}

struct RecentError {
    name: String,
    details: String,
}

fn error_report(errors: &[RecentError]) -> (String, String) {
    let mut display = String::new();
    let mut copy = format!("RDP123 {}\n", env!("CARGO_PKG_VERSION"));
    for e in errors {
        display.push_str(&format!("{}\n{}\n\n", e.name, e.details));
        copy.push_str(&e.details);
        copy.push('\n');
    }
    (display, copy)
}

// Server and operating system errors may contain addresses, paths or sign-in data.
fn safe_reason(message: &str) -> &'static str {
    if let Some(reason) = rdp123_core::known_entra_reason(message) {
        return reason;
    }
    let m = message.to_lowercase();
    for (needle, reason) in [
        ("idle time", "The gateway idle time limit was reached."),
        ("certificate", "The server certificate was not trusted."),
        ("server key", "The server key could not be verified."),
        (
            "redirection policy",
            "The gateway requires an unsupported redirection policy.",
        ),
        (
            "device health",
            "The gateway requires a device health check.",
        ),
        (
            "rd gateway",
            "Check the gateway address, credentials and access policy.",
        ),
        ("entra", "Microsoft Entra sign-in failed."),
        (
            "username",
            "Check the username, password and account permissions.",
        ),
        ("sign-in", "The remote computer rejected the sign-in."),
        ("authentication", "Authentication failed."),
        ("lookup", "The host name could not be resolved."),
        ("refused", "The remote computer refused the connection."),
        ("timed out", "The connection timed out."),
        ("in time", "The server did not respond in time."),
        ("reach", "The remote computer could not be reached."),
        ("closed", "The remote computer closed the connection."),
    ] {
        if m.contains(needle) {
            return reason;
        }
    }
    "The session could not continue. Check the network and remote computer."
}

fn gateway_pc_username(username: &str, domain: Option<&str>) -> String {
    match domain.filter(|value| !value.is_empty()) {
        Some(domain) if !username.contains(['\\', '@']) => format!("{domain}\\{username}"),
        _ => username.to_owned(),
    }
}

fn mark_session(item: &NSMenuItem, description: &str) {
    if let Some(dot) = objc2_app_kit::NSImage::imageWithSystemSymbolName_accessibilityDescription(
        ns_string!("circle.fill"),
        Some(&NSString::from_str(description)),
    ) {
        let small =
            objc2_app_kit::NSImageSymbolConfiguration::configurationWithPointSize_weight(8., 0.);
        let dot = dot.imageWithSymbolConfiguration(&small).unwrap_or(dot);
        unsafe { item.setOnStateImage(Some(&dot)) };
    }
    item.setState(NSControlStateValueOn);
}

fn menu_item(
    mtm: MainThreadMarker,
    title: &str,
    action: objc2::runtime::Sel,
    key: &str,
) -> Retained<NSMenuItem> {
    unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            Some(action),
            &NSString::from_str(key),
        )
    }
}

/// Install the (invisible) main menu so standard editing key equivalents
/// reach text fields. Items target the first responder (nil target).
fn install_main_menu(mtm: MainThreadMarker) {
    let main_menu = NSMenu::new(mtm);

    // App menu (first slot): Quit with ⌘Q.
    let app_slot = NSMenuItem::new(mtm);
    let app_menu = NSMenu::new(mtm);
    app_menu.addItem(&menu_item(mtm, "Quit RDP123", sel!(terminate:), "q"));
    app_slot.setSubmenu(Some(&app_menu));
    main_menu.addItem(&app_slot);

    // Edit menu: the standard first-responder actions.
    let edit_slot = NSMenuItem::new(mtm);
    let edit_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Edit"));
    edit_menu.addItem(&menu_item(mtm, "Undo", sel!(undo:), "z"));
    edit_menu.addItem(&menu_item(mtm, "Redo", sel!(redo:), "Z"));
    edit_menu.addItem(&NSMenuItem::separatorItem(mtm));
    edit_menu.addItem(&menu_item(mtm, "Cut", sel!(cut:), "x"));
    edit_menu.addItem(&menu_item(mtm, "Copy", sel!(copy:), "c"));
    edit_menu.addItem(&menu_item(mtm, "Paste", sel!(paste:), "v"));
    edit_menu.addItem(&NSMenuItem::separatorItem(mtm));
    edit_menu.addItem(&menu_item(mtm, "Select All", sel!(selectAll:), "a"));
    edit_slot.setSubmenu(Some(&edit_menu));
    main_menu.addItem(&edit_slot);

    NSApplication::sharedApplication(mtm).setMainMenu(Some(&main_menu));
}

#[cfg(test)]
mod tests {
    use super::{terminal_session_presentation, TerminalSessionKind, TerminalSessionPresentation};

    #[test]
    fn copied_diagnostics_exclude_profile_and_untrusted_message() {
        use super::*;
        let raw = "RD Gateway internal.example token=secret clipboard private";
        let errors = [RecentError {
            name: "alice@pc".into(),
            details: safe_reason(raw).into(),
        }];
        let (display, copy) = error_report(&errors);
        assert!(display.contains("alice@pc"));
        assert!(copy.contains("gateway"));
        for value in ["alice", "internal", "secret", "clipboard", "private"] {
            assert!(!copy.contains(value));
        }
        assert!(!safe_reason("secret").contains("secret"));
        let reason = "Your account is disabled. Contact your administrator.";
        assert_eq!(
            safe_reason(&format!("Microsoft Entra RDP authentication: {reason}")),
            reason
        );
    }

    #[test]
    fn gateway_reuse_preserves_explicit_account_domains() {
        use super::gateway_pc_username;
        assert_eq!(gateway_pc_username("alice", Some("ACME")), r"ACME\alice");
        assert_eq!(
            gateway_pc_username(r"LAB\alice", Some("ACME")),
            r"LAB\alice"
        );
        assert_eq!(
            gateway_pc_username("alice@example.test", Some("ACME")),
            "alice@example.test"
        );
        assert_eq!(gateway_pc_username("alice", None), "alice");
    }

    #[test]
    fn terminal_failures_do_not_leave_a_frozen_session_inline() {
        assert_eq!(
            terminal_session_presentation(TerminalSessionKind::Disconnected, "network dropped"),
            TerminalSessionPresentation::SheetAndClose {
                title: "Disconnected",
                message: "network dropped",
            }
        );
        assert_eq!(
            terminal_session_presentation(TerminalSessionKind::ConnectionError, "host unavailable"),
            TerminalSessionPresentation::SheetAndClose {
                title: "Connection failed",
                message: "host unavailable",
            }
        );
        assert_eq!(
            terminal_session_presentation(TerminalSessionKind::ReconnectFailed, "host unavailable"),
            TerminalSessionPresentation::SheetAndClose {
                title: "Reconnect failed",
                message: "host unavailable",
            }
        );
    }

    #[test]
    fn normal_remote_logoff_closes_without_an_error() {
        assert_eq!(
            terminal_session_presentation(
                TerminalSessionKind::Disconnected,
                rdp123_core::REMOTE_ENDED
            ),
            TerminalSessionPresentation::CloseSilently
        );
    }
}
