//! The Settings window: manage connections and global settings.
//!
//! Layout: a segmented control switches panes. The
//! Connection pane has the connection list plus a grouped editor; the Global
//! pane has the shared SSH-terminal setting (entered once, used by every SSH
//! connection).
//!
//! Save model: editing a connection stages changes in the form and marks it
//! dirty; nothing is written until **Save** (or the confirm-on-switch dialog).
//! **Revert** re-loads from disk. Global settings are simple and auto-save.
//! Programmatic form population is guarded by `loading` so it never writes back
//! or marks dirty; `updating` guards a programmatic re-selection from recursing.

#![allow(clippy::too_many_arguments)]

use crate::groups::{self, Row};
mod import;
mod workspaces;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly, Message};
use objc2_app_kit::{
    NSAlert, NSApplication, NSAutoresizingMaskOptions, NSBackingStoreType, NSBorderType, NSBox,
    NSBoxType, NSButton, NSCellImagePosition, NSColor, NSControlStateValueOff,
    NSControlStateValueOn, NSControlTextEditingDelegate, NSDragOperation, NSDraggingInfo, NSFont,
    NSImage, NSImageView, NSMenu, NSMenuDelegate, NSMenuItem, NSModalResponseOK, NSOpenPanel,
    NSPasteboard, NSPasteboardItem, NSPasteboardTypeString, NSPasteboardWriting, NSPopUpButton,
    NSScrollView, NSSearchField, NSSecureTextField, NSSegmentSwitchTracking, NSSegmentedControl,
    NSTableColumn, NSTableView, NSTableViewDataSource, NSTableViewDelegate,
    NSTableViewDropOperation, NSTextAlignment, NSTextField, NSTextFieldDelegate,
    NSUserInterfaceItemIdentification, NSView, NSWindow, NSWindowDelegate, NSWindowStyleMask,
    NSWorkspace,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{
    NSArray, NSIndexSet, NSInteger, NSMutableIndexSet, NSNotification, NSObject, NSObjectProtocol,
    NSString, NSURL,
};

use rdp123_core::{
    secrets, AudioMode, AuthenticationMode, ClipboardMode, ColorQuality, Connection,
    ConnectionKind, Document, GatewaySettings, GraphicsMode, PasswordPolicy, ProfileStore,
    ResolutionMode, ScalingLevel, TerminalKind,
};

use crate::ui::{self, UnsavedChoice};

// Popup item orders (index <-> enum).
const COLOR: [ColorQuality; 2] = [ColorQuality::High32, ColorQuality::Medium16];
const CLIP: [ClipboardMode; 4] = [
    ClipboardMode::Bidirectional,
    ClipboardMode::Disabled,
    ClipboardMode::LocalToRemote,
    ClipboardMode::RemoteToLocal,
];
const SCALING: [ScalingLevel; 5] = [
    ScalingLevel::Auto,
    ScalingLevel::Percent100,
    ScalingLevel::Percent140,
    ScalingLevel::Percent180,
    ScalingLevel::Percent200,
];
const AUDIO: [AudioMode; 3] = [
    AudioMode::ThisComputer,
    AudioMode::Never,
    AudioMode::RemoteComputer,
];
const GRAPHICS: [GraphicsMode; 2] = [GraphicsMode::Egfx, GraphicsMode::Classic];
const RESMODE: [ResolutionMode; 2] = [ResolutionMode::FitToWindow, ResolutionMode::Fixed];
const PWPOLICY: [PasswordPolicy; 2] = [PasswordPolicy::Remember, PasswordPolicy::AlwaysAsk];
const AUTHENTICATION: [AuthenticationMode; 2] =
    [AuthenticationMode::Password, AuthenticationMode::EntraWeb];

// Window / layout geometry.
const W: f64 = 800.0;
const H: f64 = 760.0;
const CH: f64 = 716.0; // container height (below the segmented control)
const SEG_H: f64 = 24.0;
const FORM_H: f64 = 1040.0 + PITCH + CHECKBOX_PITCH;
const EDIT_TOP: f64 = FORM_H - 32.0;
const FORM_X: f64 = 16.0;
const LABEL_W: f64 = 144.0;
const FIELD_X: f64 = 172.0;
const LIST_W: f64 = 230.0;
const FORM_LEFT: f64 = LIST_W + 32.0;
const FORM_WIDTH: f64 = W - FORM_LEFT - 16.0;
const FIELD_W: f64 = FORM_WIDTH - FIELD_X - 40.0;
const ROW_H: f64 = 22.0;
const PITCH: f64 = 32.0;
const CHECKBOX_PITCH: f64 = 28.0;
const HDR_PITCH: f64 = 34.0;
const ABOUT_LIST_HEIGHT: f64 = 344.0;

fn about_library_row_y(row: usize) -> f64 {
    ABOUT_LIST_HEIGHT - 24.0 - row as f64 * 24.0
}

struct AboutLibrary<'a> {
    name: String,
    version: &'a str,
    crates: Vec<&'a str>,
}

fn about_libraries(metadata: &str) -> Vec<AboutLibrary<'_>> {
    let mut libraries = Vec::new();
    let mut frameworks: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for entry in metadata.split(';').filter(|entry| !entry.is_empty()) {
        let (name, version) = entry.split_once(' ').unwrap_or((entry, ""));
        if name.starts_with("objc2-") {
            frameworks.entry(version).or_default().push(name);
        } else {
            libraries.push(AboutLibrary {
                name: name.into(),
                version,
                crates: vec![name],
            });
        }
    }
    for (version, crates) in frameworks {
        libraries.push(AboutLibrary {
            name: if crates.len() > 1 {
                format!("objc2 frameworks ({})", crates.len())
            } else {
                crates[0].into()
            },
            version,
            crates,
        });
    }
    libraries.sort_by(|a, b| a.name.cmp(&b.name).then(a.version.cmp(b.version)));
    libraries
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> CGRect {
    CGRect::new(CGPoint::new(x, y), CGSize::new(w, h))
}

fn index_of<T: PartialEq>(items: &[T], value: &T) -> isize {
    items.iter().position(|v| v == value).unwrap_or(0) as isize
}

fn target_changed(before: &Connection, after: &Connection) -> bool {
    before.kind != after.kind
        || !before.host.eq_ignore_ascii_case(&after.host)
        || before.port != after.port
        || before.username != after.username
        || before.domain != after.domain
        || before.rdp.authentication != after.rdp.authentication
        || before.rdp.administrative_session != after.rdp.administrative_session
        || before.rdp.gateway != after.rdp.gateway
}

fn saved_gateway_account(connection: &Connection) -> Option<String> {
    connection
        .rdp
        .gateway
        .as_ref()
        .filter(|gw| !gw.use_pc_credentials && gw.password_policy == PasswordPolicy::Remember)
        .map(|gw| gw.keychain_account(&connection.id))
}

type Field = RefCell<Option<Retained<NSTextField>>>;
type Secure = RefCell<Option<Retained<NSSecureTextField>>>;
type Popup = RefCell<Option<Retained<NSPopUpButton>>>;
type Check = RefCell<Option<Retained<NSButton>>>;

fn drag_type() -> &'static NSString {
    objc2_foundation::ns_string!("ch.asd123.rdp123.profile-id")
}

#[derive(Default)]
pub struct SettingsIvars {
    store: RefCell<Option<ProfileStore>>,
    document: RefCell<Document>,
    search: RefCell<Option<Retained<NSSearchField>>>,
    visible: RefCell<Vec<Row>>,
    context_ids: RefCell<Vec<String>>,
    collapsed: RefCell<HashSet<String>>,
    draft: RefCell<Option<Connection>>,
    selected: Cell<isize>,
    loading: Cell<bool>,
    /// Guards a programmatic table re-selection from recursing into the handler.
    updating: Cell<bool>,
    /// The selected connection has unsaved edits in the form.
    dirty: Cell<bool>,
    built: Cell<bool>,
    window: RefCell<Option<Retained<NSWindow>>>,
    table: RefCell<Option<Retained<NSTableView>>>,
    segmented: RefCell<Option<Retained<NSSegmentedControl>>>,
    conn_pane: RefCell<Option<Retained<NSScrollView>>>,
    connection_form: RefCell<Option<Retained<NSView>>>,
    global_pane: RefCell<Option<Retained<NSScrollView>>>,
    about_pane: RefCell<Option<Retained<NSScrollView>>>,
    workspaces: std::cell::OnceCell<workspaces::Pane>,
    update_button: RefCell<Option<Retained<NSButton>>>,
    update_status: RefCell<Option<Retained<NSTextField>>>,
    save_button: Check,
    revert_button: Check,
    remove_button: Check,
    duplicate_button: Check,
    /// Shown in the editor area when no connection is selected.
    empty_label: RefCell<Option<Retained<NSTextField>>>,
    /// Editor controls shared by RDP and SSH (hidden when nothing is selected).
    common_group: RefCell<Vec<Retained<NSView>>>,

    // Common (RDP + SSH)
    name: Field,
    group: Popup,
    kind: Popup,
    host: Field,
    port: Field,
    user: Field,

    // RDP
    gateway_enabled: Check,
    gateway_server: Field,
    gateway_sign_in: Popup,
    gateway_user: Field,
    gateway_policy: Popup,
    gateway_password: Secure,
    gateway_header_count: Cell<usize>,
    gateway_options: RefCell<Vec<Retained<NSView>>>,
    gateway_separate: RefCell<Vec<Retained<NSView>>>,
    gateway_secret: RefCell<Vec<Retained<NSView>>>,
    authentication: Popup,
    password: Secure,
    pw_policy: Popup,
    domain: Field,
    color: Popup,
    clipboard: Popup,
    scaling: Popup,
    res_mode: Popup,
    res_w: Field,
    res_h: Field,
    rate: Field,
    wake_mac: Field,
    compression: Check,
    fullscreen: Check,
    administrative_session: Check,
    remember_size: Check,
    audio: Popup,
    graphics: Popup,
    reconnect: Check,
    keep_alive: Check,

    // Global
    terminal: Popup,
    custom: Field,
    swap_cmd_alt: Check,
    mac_shortcuts: Check,
    external_stt_paste: Check,
    menu_search: Check,
    check_for_updates: Check,
    /// Launch-at-login. Not persisted in the document: the checkbox mirrors
    /// the system's `SMAppService` status.
    launch_at_login: Check,

    rdp_group: RefCell<Vec<Retained<NSView>>>,
    password_auth_group: RefCell<Vec<Retained<NSView>>>,
    entra_auth_group: RefCell<Vec<Retained<NSView>>>,
    ssh_group: RefCell<Vec<Retained<NSView>>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RDP123SettingsController"]
    #[ivars = SettingsIvars]
    pub struct SettingsController;

    unsafe impl NSObjectProtocol for SettingsController {}

    unsafe impl NSTableViewDataSource for SettingsController {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn number_of_rows(&self, _t: &NSTableView) -> NSInteger {
            self.ivars().visible.borrow().len() as NSInteger
        }

        #[unsafe(method_id(tableView:objectValueForTableColumn:row:))]
        fn object_value(
            &self,
            _t: &NSTableView,
            _c: &NSTableColumn,
            row: NSInteger,
        ) -> Option<Retained<AnyObject>> {
            self.row_label_text(row as usize).map(|label| {
                let s = NSString::from_str(&label);
                let any: &AnyObject = &s;
                any.retain()
            })
        }

        #[unsafe(method_id(tableView:pasteboardWriterForRow:))]
        fn drag_row(
            &self,
            _table: &NSTableView,
            row: NSInteger,
        ) -> Option<Retained<ProtocolObject<dyn NSPasteboardWriting>>> {
            self.pasteboard_writer(row)
        }

        #[unsafe(method(tableView:validateDrop:proposedRow:proposedDropOperation:))]
        fn validate_drop(
            &self,
            table: &NSTableView,
            info: &ProtocolObject<dyn NSDraggingInfo>,
            row: NSInteger,
            op: NSTableViewDropOperation,
        ) -> NSDragOperation {
            let rows = self.ivars().visible.borrow();
            let header = matches!(rows.get(row as usize), Some(Row::Header(_)));
            let valid = (op == NSTableViewDropOperation::On && header)
                || (op == NSTableViewDropOperation::Above && !(row == 0 && header)
                    && (0..=rows.len() as isize).contains(&row));
            if self.can_move() && valid
                && info
                    .draggingSource()
                    .is_some_and(|source| std::ptr::eq(&*source, table as &AnyObject))
            {
                NSDragOperation::Move
            } else {
                NSDragOperation::empty()
            }
        }

        #[unsafe(method(tableView:acceptDrop:row:dropOperation:))]
        fn accept_drop(
            &self,
            table: &NSTableView,
            info: &ProtocolObject<dyn NSDraggingInfo>,
            row: NSInteger,
            op: NSTableViewDropOperation,
        ) -> bool {
            self.perform_drop(table, info, row, op)
        }
    }

    unsafe impl NSControlTextEditingDelegate for SettingsController {
        #[unsafe(method(controlTextDidEndEditing:))]
        fn text_end(&self, _n: &NSNotification) {
            // Global text saves when editing ends. Connection text is already
            // tracked by controlTextDidChange; marking it here would report a
            // false edit whenever focus moves to another connection.
            if self.pane() == 1 {
                self.save_global();
            }
        }

        // Mark dirty on every keystroke, not only on end-editing, so closing
        // the window mid-edit still triggers the save prompt.
        #[unsafe(method(controlTextDidChange:))]
        fn text_changed(&self, _n: &NSNotification) {
            if self.pane() == 0 {
                self.mark_dirty();
            }
        }
    }

    unsafe impl NSTextFieldDelegate for SettingsController {}

    unsafe impl NSMenuDelegate for SettingsController {
        #[unsafe(method(menuNeedsUpdate:))]
        fn update_connection_menu(&self, menu: &NSMenu) {
            menu.removeAllItems();
            let iv = self.ivars();
            let row = iv.table.borrow().as_ref().map_or(-1, |t| t.clickedRow());
            let doc = iv.document.borrow();
            let clicked = iv.visible.borrow().get(row as usize).cloned();
            let ids = groups::context_ids(&doc, &self.selected_profiles(), clicked.as_ref());
            match ids.len() {
                0 => {}
                1 => {
                    self.list_action(menu, "Duplicate", sel!(duplicateConnection:));
                    self.list_action(menu, "Delete…", sel!(removeConnection:));
                }
                n => {
                    self.list_action(menu, &format!("Delete {n} Connections…"), sel!(removeConnection:));
                }
            }
            if !ids.is_empty() {
                menu.addItem(&NSMenuItem::separatorItem(self.mtm()));
            }
            *iv.context_ids.borrow_mut() = ids;
            self.list_action(menu, "New Group…", sel!(newGroup:));
            if let Some(Row::Header(name)) = clicked {
                if doc.groups.contains(&name) && !doc.connections.iter().any(|c| c.group == name) {
                    let item = self.list_action(menu,"Delete Empty Group", sel!(deleteEmptyGroup:));
                    unsafe { item.setRepresentedObject(Some(&NSString::from_str(&name))) };
                }
            }
        }
    }

    unsafe impl NSTableViewDelegate for SettingsController {
        #[unsafe(method(tableView:shouldSelectRow:))]
        fn should_select_row(&self, _table: &NSTableView, row: NSInteger) -> bool {
            let header = matches!(self.ivars().visible.borrow().get(row as usize), Some(Row::Header(_)));
            !header || (self.query().is_empty() && NSApplication::sharedApplication(self.mtm())
                .currentEvent().is_none_or(|event| {
                    use objc2_app_kit::{NSEventModifierFlags as Flags, NSEventType};
                    event.r#type() != NSEventType::KeyDown &&
                        !event.modifierFlags().intersects(Flags::Shift | Flags::Command)
                }))
        }

        #[unsafe(method(tableViewSelectionDidChange:))]
        fn selection_changed(&self, _n: &NSNotification) {
            self.handle_selection_change();
        }
    }

    unsafe impl NSWindowDelegate for SettingsController {
        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, _n: &NSObject) -> bool {
            self.confirm_discard_ok()
        }
    }

    impl SettingsController {
        #[unsafe(method(newGroup:))]
        fn new_group(&self, _sender: &AnyObject) {
            let mtm = self.mtm();
            let alert = NSAlert::new(mtm);
            alert.setMessageText(&NSString::from_str("New Group"));
            alert.addButtonWithTitle(&NSString::from_str("Create"));
            alert.addButtonWithTitle(&NSString::from_str("Cancel"));
            let field = NSTextField::initWithFrame(NSTextField::alloc(mtm), rect(0., 0., 280., 24.));
            field.setPlaceholderString(Some(&NSString::from_str("Group name")));
            alert.setAccessoryView(Some(&field));
            alert.window().setInitialFirstResponder(Some(&field));
            while alert.runModal() == 1000 {
                let name = field.stringValue().to_string();
                let mut doc = self.ivars().document.borrow().clone();
                if let Err(error) = doc.add_group(&name) {
                    alert.setInformativeText(&NSString::from_str(&error.to_string()));
                    continue;
                }
                self.save_groups(doc, name.trim());
                break;
            }
        }

        #[unsafe(method(deleteEmptyGroup:))]
        fn delete_empty_group(&self, sender: &NSMenuItem) {
            let Some(name) = sender.representedObject().and_then(|o| o.downcast::<NSString>().ok()) else { return };
            let name = name.to_string();
            let mut doc = self.ivars().document.borrow().clone();
            if !doc.connections.iter().any(|c| c.group == name) && doc.groups.remove(&name) {
                self.save_groups(doc, &name);
            }
        }

        #[unsafe(method(filterConnections:))]
        fn filter_connections(&self, _s: Option<&AnyObject>) {
            if self.ivars().dirty.get() {
                return;
            }
            self.reload_table();
            self.select_visible(self.ivars().selected.get());
        }

        #[unsafe(method(importConnection:))]
        fn import_connection(&self, _s: Option<&AnyObject>) {
            self.choose_rdp_file();
        }

        #[unsafe(method(addConnection:))]
        fn add(&self, _s: Option<&AnyObject>) {
            if !self.confirm_discard_ok() {
                return;
            }
            let mut document = self.ivars().document.borrow().clone();
            let mut connection = Connection::new("New Connection", ConnectionKind::Rdp);
            connection.host = "localhost".to_string();
            document.connections.push(connection);
            let new_index = document.connections.len() as isize - 1;
            if !self.save_document(&mut document) {
                return;
            }
            *self.ivars().document.borrow_mut() = document;
            self.ivars().selected.set(-1);
            self.ivars().collapsed.borrow_mut().remove("");
            self.clear_search();
            self.select_row(new_index);
            // Put the cursor straight into the name so typing replaces the stub.
            if let (Some(w), Some(name)) = (
                self.ivars().window.borrow().as_ref(),
                self.ivars().name.borrow().as_ref(),
            ) {
                w.makeFirstResponder(Some(name));
            }
        }

        #[unsafe(method(duplicateConnection:))]
        fn duplicate(&self, sender: &AnyObject) {
            let ids = self.action_ids(sender);
            let [id] = ids.as_slice() else { return };
            if !self.confirm_discard_ok() {
                return;
            }
            let mut document = self.ivars().document.borrow().clone();
            let Some(original) = document.connections.iter().find(|c| c.id == *id).cloned() else {
                return;
            };
            let Some(index) = document.duplicate_connection(&original.id) else {
                return;
            };
            let copy_id = document.connections[index].id.clone();
            let copied_password = if original.kind == ConnectionKind::Rdp
                && original.rdp.authentication == AuthenticationMode::Password
                && original.rdp.password_policy == PasswordPolicy::Remember
            {
                match secrets::copy_password(&original.id, &copy_id) {
                    Ok(copied) => copied,
                    Err(error) => {
                        ui::show_error(self.mtm(), "Could not duplicate connection", &format!("{error:#}"));
                        return;
                    }
                }
            } else {
                false
            };
            if !self.save_document(&mut document) {
                if copied_password {
                    if let Err(error) = secrets::delete_password(&copy_id) {
                        ui::show_error(self.mtm(), "Could not remove copied password", &format!("{error:#}"));
                    }
                }
                return;
            }
            *self.ivars().document.borrow_mut() = document;
            self.ivars().selected.set(-1);
            self.ivars().collapsed.borrow_mut().remove(&original.group);
            self.clear_search();
            self.select_row(index as isize);
            if let (Some(window), Some(name)) = (
                self.ivars().window.borrow().as_ref(),
                self.ivars().name.borrow().as_ref(),
            ) {
                window.makeFirstResponder(Some(name));
            }
        }

        #[unsafe(method(removeConnection:))]
        fn remove(&self, sender: &AnyObject) {
            let ids: HashSet<_> = self.action_ids(sender).into_iter().collect();
            if ids.is_empty() || !self.confirm_discard_ok() {
                return;
            }
            let mut document = self.ivars().document.borrow().clone();
            let Some(row) = document.connections.iter().position(|c| ids.contains(&c.id)) else { return };
            let removed: Vec<_> = document.connections.extract_if(row.., |c| ids.contains(&c.id)).collect();
            if removed.len() != ids.len() || !ui::confirm_delete(self.mtm(), &removed) {
                return;
            }
            if !self.save_document(&mut document) {
                return;
            }
            *self.ivars().document.borrow_mut() = document;
            let mut errors = Vec::new();
            for connection in &removed {
                if let Err(error) = secrets::delete_password(&connection.id) {
                    errors.push(format!("{}: {error:#}", connection.name));
                }
                if let Some(account) = saved_gateway_account(connection) {
                    if let Err(error) = secrets::delete_gateway_password(&account) {
                        errors.push(format!("{} (gateway): {error:#}", connection.name));
                    }
                }
            }
            self.ivars().selected.set(-1);
            self.ivars().dirty.set(false);
            self.clear_search();
            let len = self.ivars().document.borrow().connections.len() as isize;
            self.select_visible((row as isize).min(len - 1));
            if !errors.is_empty() {
                ui::show_error(self.mtm(), "Could not remove saved passwords", &errors.join("\n"));
            }
        }

        #[unsafe(method(saveConnection:))]
        fn save(&self, _s: Option<&AnyObject>) {
            if self.commit_connection() {
                self.ivars().dirty.set(false);
                self.update_dirty_ui();
                self.reload_table();
                self.select_visible(self.ivars().selected.get());
            }
        }

        #[unsafe(method(revertConnection:))]
        fn revert(&self, _s: Option<&AnyObject>) {
            self.discard_edits();
        }

        #[unsafe(method(markDirty:))]
        fn mark_dirty_action(&self, _s: Option<&AnyObject>) {
            self.mark_dirty();
        }

        #[unsafe(method(resModeChanged:))]
        fn res_mode_changed(&self, _s: Option<&AnyObject>) {
            self.mark_dirty();
            self.update_fixed_enabled();
        }

        #[unsafe(method(authenticationChanged:))]
        fn authentication_changed(&self, _s: Option<&AnyObject>) {
            self.mark_dirty();
            self.update_visibility();
        }

        #[unsafe(method(typeChanged:))]
        fn type_changed(&self, _s: Option<&AnyObject>) {
            self.mark_dirty();
            self.sync_default_port();
            self.update_visibility();
        }

        #[unsafe(method(paneChanged:))]
        fn pane_changed(&self, _s: Option<&AnyObject>) {
            self.update_visibility();
        }

        #[unsafe(method(workspaceAction:))]
        fn workspace_action(&self, sender: &AnyObject) {
            let tag: isize = unsafe { msg_send![sender, tag] };
            self.handle_workspace_action(tag);
        }

        #[unsafe(method(globalChanged:))]
        fn global_changed(&self, _s: Option<&AnyObject>) {
            self.save_global();
        }

        #[unsafe(method(loginItemChanged:))]
        fn login_item_changed(&self, _s: Option<&AnyObject>) {
            let enable = self.check_on(&self.ivars().launch_at_login);
            if let Err(error) = crate::login_item::set_enabled(enable) {
                // Revert to the actual system state and surface the error.
                self.set_check(&self.ivars().launch_at_login, crate::login_item::is_enabled());
                ui::show_error(self.mtm(), "Could not update the login item", &error);
            }
        }

        #[unsafe(method(openLink:))]
        fn open_link(&self, sender: Option<&AnyObject>) {
            let Some(sender) = sender else { return };
            let url: Option<Retained<NSString>> = unsafe { msg_send![sender, identifier] };
            if let Some(url) = url.and_then(|url| NSURL::URLWithString(&url)) {
                NSWorkspace::sharedWorkspace().openURL(&url);
            }
        }

        #[unsafe(method(checkForUpdates:))]
        fn check_for_updates(&self, _s: Option<&AnyObject>) {
            if let Some(release) = crate::updates::available() {
                crate::updates::open_download_page(&release);
                return;
            }
            if let Some(button) = self.ivars().update_button.borrow().as_ref() {
                button.setEnabled(false);
            }
            self.set_update_status("Checking for updates…");
            let this = self.retain();
            crate::updates::check(Some(Box::new(move |outcome| {
                this.show_update_outcome(outcome);
            })));
        }

        #[unsafe(method(copyVersionInfo:))]
        fn copy_version_info(&self, _s: Option<&AnyObject>) {
            let info = format!(
                "RDP123 {} ({}), built {}",
                env!("CARGO_PKG_VERSION"),
                env!("RDP123_GIT"),
                env!("RDP123_BUILD_TIME"),
            );
            let pasteboard = NSPasteboard::generalPasteboard();
            pasteboard.clearContents();
            unsafe {
                pasteboard.setString_forType(&NSString::from_str(&info), NSPasteboardTypeString);
            }
        }
    }
);

impl SettingsController {
    pub fn new(mtm: MainThreadMarker, store: ProfileStore) -> Retained<Self> {
        let ivars = SettingsIvars::default();
        *ivars.store.borrow_mut() = Some(store);
        ivars.selected.set(-1);
        let this = Self::alloc(mtm).set_ivars(ivars);
        unsafe { msg_send![super(this), init] }
    }

    pub fn show(&self, mtm: MainThreadMarker) {
        if !self.ivars().built.get() {
            self.build(mtm);
            self.ivars().built.set(true);
        }
        // Already open: just bring it forward — a reload would silently discard
        // unsaved edits.
        if let Some(w) = self.ivars().window.borrow().as_ref() {
            if w.isVisible() {
                w.makeKeyAndOrderFront(None);
                return;
            }
        }
        if let Some(store) = self.ivars().store.borrow().as_ref() {
            match store.load_document() {
                Ok(document) => *self.ivars().document.borrow_mut() = document,
                Err(error) => {
                    ui::show_error(
                        mtm,
                        "Could not load connections",
                        &format!("{error:#}\n\nFix or restore:\n{}", store.path().display()),
                    );
                    return;
                }
            }
        }
        self.ivars().selected.set(-1);
        self.ivars().dirty.set(false);
        if let Some(seg) = self.ivars().segmented.borrow().as_ref() {
            seg.setSelectedSegment(0);
        }
        self.clear_search();
        self.select_visible(-1);
        self.update_visibility();
        if let Some(w) = self.ivars().window.borrow().as_ref() {
            w.center();
            w.makeKeyAndOrderFront(None);
        }
    }

    fn build(&self, mtm: MainThreadMarker) {
        // Fixed size: the panes are laid out with frame math for exactly this
        // content size, so resizing would only reveal dead space.
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable;
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                rect(0.0, 0.0, W, H),
                style,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        window.setTitle(&NSString::from_str("RDP123 Settings"));
        unsafe { window.setReleasedWhenClosed(false) };
        window.setDelegate(Some(ProtocolObject::from_ref(self)));
        let content = window.contentView().expect("content view");

        // ---- pane switch ----
        let labels = NSArray::from_retained_slice(&[
            NSString::from_str("Connections"),
            NSString::from_str("Global"),
            NSString::from_str("Workspaces"),
            NSString::from_str("About"),
        ]);
        let seg = unsafe {
            NSSegmentedControl::segmentedControlWithLabels_trackingMode_target_action(
                &labels,
                NSSegmentSwitchTracking::SelectOne,
                Some(self.any()),
                Some(sel!(paneChanged:)),
                mtm,
            )
        };
        seg.setFrame(rect((W - 496.0) / 2.0, H - 36.0, 496.0, SEG_H));
        seg.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewMinXMargin
                | NSAutoresizingMaskOptions::ViewMaxXMargin
                | NSAutoresizingMaskOptions::ViewMinYMargin,
        );
        seg.setSelectedSegment(0);
        content.addSubview(&seg);
        *self.ivars().segmented.borrow_mut() = Some(seg);

        // ---- panes ----
        let conn_scroll =
            NSScrollView::initWithFrame(NSScrollView::alloc(mtm), rect(0.0, 0.0, W, CH));
        conn_scroll.setBorderType(NSBorderType::NoBorder);
        conn_scroll.setHasVerticalScroller(false);
        conn_scroll.setHasHorizontalScroller(false);
        conn_scroll.setAutohidesScrollers(true);
        conn_scroll.setDrawsBackground(false);
        conn_scroll.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        let global_scroll =
            NSScrollView::initWithFrame(NSScrollView::alloc(mtm), rect(0.0, 0.0, W, CH));
        global_scroll.setBorderType(NSBorderType::NoBorder);
        global_scroll.setHasVerticalScroller(true);
        global_scroll.setHasHorizontalScroller(false);
        global_scroll.setAutohidesScrollers(true);
        global_scroll.setDrawsBackground(false);
        global_scroll.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );

        let about_scroll =
            NSScrollView::initWithFrame(NSScrollView::alloc(mtm), rect(0.0, 0.0, W, CH));
        about_scroll.setBorderType(NSBorderType::NoBorder);
        about_scroll.setHasVerticalScroller(false);
        about_scroll.setAutohidesScrollers(true);
        about_scroll.setDrawsBackground(false);
        about_scroll.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );

        let conn = NSView::initWithFrame(NSView::alloc(mtm), rect(0.0, 0.0, W, CH));
        let global = NSView::initWithFrame(NSView::alloc(mtm), rect(0.0, 0.0, W, CH));
        let about = NSView::initWithFrame(NSView::alloc(mtm), rect(0.0, 0.0, W, CH));
        self.build_connection_pane(mtm, &conn);
        self.build_global_pane(mtm, &global);
        self.build_about_pane(mtm, &about);
        conn_scroll.setDocumentView(Some(&conn));
        global_scroll.setDocumentView(Some(&global));
        about_scroll.setDocumentView(Some(&about));
        content.addSubview(&conn_scroll);
        content.addSubview(&global_scroll);
        content.addSubview(&about_scroll);
        content.addSubview(&self.workspace_pane().view);

        *self.ivars().conn_pane.borrow_mut() = Some(conn_scroll);
        *self.ivars().global_pane.borrow_mut() = Some(global_scroll);
        *self.ivars().about_pane.borrow_mut() = Some(about_scroll);
        *self.ivars().window.borrow_mut() = Some(window);
    }

    fn set_update_status(&self, text: &str) {
        if let Some(status) = self.ivars().update_status.borrow().as_ref() {
            status.setStringValue(&NSString::from_str(text));
        }
    }

    fn show_update_outcome(&self, outcome: &crate::updates::Outcome) {
        use crate::updates::Outcome;
        let (status, button) = match outcome {
            Outcome::UpToDate => ("RDP123 is up to date.".to_string(), "Check for Updates"),
            Outcome::Available(release) => (
                format!(
                    "Version {} is available. With Homebrew: brew upgrade --cask rdp123",
                    release.version
                ),
                "Open Download Page",
            ),
            Outcome::Failed(error) => (
                format!("Could not check for updates: {error}"),
                "Check for Updates",
            ),
        };
        self.set_update_status(&status);
        if let Some(b) = self.ivars().update_button.borrow().as_ref() {
            b.setTitle(&NSString::from_str(button));
            b.setEnabled(true);
        }
    }

    /// A centered label helper for the About pane.
    fn centered(
        &self,
        mtm: MainThreadMarker,
        parent: &NSView,
        y: f64,
        h: f64,
        text: &str,
    ) -> Retained<NSTextField> {
        let l = self.label(mtm, parent, rect(60.0, y, W - 120.0, h), text);
        l.setAlignment(NSTextAlignment::Center);
        l
    }

    /// Standard macOS "About" layout: icon, name, version, then the libraries.
    fn build_about_pane(&self, mtm: MainThreadMarker, parent: &NSView) {
        // App icon, centered.
        if let Some(icon) = NSApplication::sharedApplication(mtm).applicationIconImage() {
            let view = NSImageView::imageViewWithImage(&icon, mtm);
            view.setFrame(rect((W - 48.0) / 2.0, 648.0, 48.0, 48.0));
            parent.addSubview(&view);
        }

        // Name + version identity block.
        let title = self.centered(mtm, parent, 610.0, 28.0, "RDP123");
        title.setFont(Some(&NSFont::boldSystemFontOfSize(24.0)));

        let website = self.url_button(
            mtm,
            parent,
            rect(W / 2.0 - 100.0, 584.0, 200.0, 22.0),
            "by asd123.ai",
            "https://asd123.ai",
        );
        website.setAlignment(NSTextAlignment::Center);
        website.setFont(Some(&NSFont::systemFontOfSize(12.0)));

        let version = self.centered(
            mtm,
            parent,
            558.0,
            18.0,
            &format!(
                "Version {} ({})",
                env!("CARGO_PKG_VERSION"),
                env!("RDP123_GIT")
            ),
        );
        self.muted(&version);
        version.setSelectable(true);

        let built = self.centered(
            mtm,
            parent,
            538.0,
            16.0,
            &format!("Built {}", env!("RDP123_BUILD_TIME")),
        );
        built.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        built.setTextColor(Some(&NSColor::tertiaryLabelColor()));
        built.setSelectable(true);

        self.button_ret(
            mtm,
            parent,
            rect(W / 2.0 - 250.0, 498.0, 150.0, 28.0),
            "Copy Version Info",
            sel!(copyVersionInfo:),
        );
        let update_button = self.button_ret(
            mtm,
            parent,
            rect(W / 2.0 - 92.0, 498.0, 170.0, 28.0),
            "Check for Updates",
            sel!(checkForUpdates:),
        );
        *self.ivars().update_button.borrow_mut() = Some(update_button);
        let github = self.url_button(
            mtm,
            parent,
            rect(W / 2.0 + 86.0, 498.0, 170.0, 28.0),
            "Source on GitHub",
            "https://github.com/asd123ch/rdp123",
        );
        github.setBordered(true);
        github.setContentTintColor(None);
        github.setAlignment(NSTextAlignment::Center);
        github.setFont(Some(&NSFont::systemFontOfSize(13.0)));
        if let Some(icon) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
            &NSString::from_str("chevron.left.forwardslash.chevron.right"),
            None,
        ) {
            github.setImage(Some(&icon));
            github.setImagePosition(NSCellImagePosition::ImageLeading);
        }

        let status = self.centered(mtm, parent, 472.0, 18.0, "");
        status.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        status.setSelectable(true);
        self.muted(&status);
        *self.ivars().update_status.borrow_mut() = Some(status);
        if let Some(release) = crate::updates::available() {
            self.show_update_outcome(&crate::updates::Outcome::Available(release));
        }

        // Separator line.
        let separator = NSBox::initWithFrame(NSBox::alloc(mtm), rect(120.0, 462.0, W - 240.0, 1.0));
        separator.setBoxType(NSBoxType::Separator);
        parent.addSubview(&separator);

        let header = self.centered(mtm, parent, 436.0, 18.0, "Open Source Libraries");
        header.setFont(Some(&NSFont::boldSystemFontOfSize(13.0)));
        let note = self.centered(
            mtm,
            parent,
            414.0,
            15.0,
            "Direct dependencies. Click for details; hover over a group to see its libraries.",
        );
        note.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        self.muted(&note);

        let libs = about_libraries(env!("RDP123_LIBS"));
        let rows = libs.len().div_ceil(3);
        let list = NSView::initWithFrame(
            NSView::alloc(mtm),
            rect(28.0, 64.0, W - 56.0, ABOUT_LIST_HEIGHT),
        );
        for (i, library) in libs.iter().enumerate() {
            let col_x = (i / rows) as f64 * ((W - 56.0) / 3.0);
            let y = about_library_row_y(i % rows);
            self.link_button(mtm, &list, rect(col_x, y, 160.0, 20.0), library);
            let ver = self.label(
                mtm,
                &list,
                rect(col_x + 164.0, y, 50.0, 20.0),
                library.version,
            );
            ver.setFont(Some(&NSFont::systemFontOfSize(11.0)));
            self.muted(&ver);
        }
        parent.addSubview(&list);

        // License line pinned to the bottom.
        let license = self.centered(mtm, parent, 28.0, 15.0, "Open source under GNU AGPL v3.0");
        license.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        license.setTextColor(Some(&NSColor::tertiaryLabelColor()));
    }

    fn build_connection_pane(&self, mtm: MainThreadMarker, parent: &NSView) {
        let search = NSSearchField::initWithFrame(
            NSSearchField::alloc(mtm),
            rect(16., CH - 34., LIST_W, 24.),
        );
        search.setPlaceholderString(Some(objc2_foundation::ns_string!("Name, group or host")));
        search.setSendsSearchStringImmediately(true);
        unsafe {
            search.setTarget(Some(self.any()));
            search.setAction(Some(sel!(filterConnections:)));
        }
        parent.addSubview(&search);
        *self.ivars().search.borrow_mut() = Some(search);
        let button_width = (LIST_W - 6.) / 2.;
        self.button_ret(
            mtm,
            parent,
            rect(16., 50., button_width, 26.),
            "Import .rdp",
            sel!(importConnection:),
        )
        .setToolTip(Some(&NSString::from_str("Import one or more .rdp files")));
        self.button_ret(
            mtm,
            parent,
            rect(22. + button_width, 50., button_width, 26.),
            "Add Group",
            sel!(newGroup:),
        );
        let scroll = NSScrollView::initWithFrame(
            NSScrollView::alloc(mtm),
            rect(16.0, 84.0, LIST_W, CH - 126.0),
        );
        scroll.setHasVerticalScroller(true);
        scroll.setBorderType(NSBorderType::BezelBorder);
        let table = NSTableView::initWithFrame(
            NSTableView::alloc(mtm),
            rect(0.0, 0.0, LIST_W - 2., CH - 128.0),
        );
        let column = NSTableColumn::initWithIdentifier(
            NSTableColumn::alloc(mtm),
            &NSString::from_str("name"),
        );
        table.registerForDraggedTypes(&NSArray::from_slice(&[drag_type()]));
        table.setDraggingSourceOperationMask_forLocal(NSDragOperation::Move, true);
        table.setDraggingSourceOperationMask_forLocal(NSDragOperation::empty(), false);
        table.setToolTip(Some(objc2_foundation::ns_string!(
            "Clear the search and save or revert edits to drag connections into order."
        )));
        column.setWidth(LIST_W - 6.);
        column.setEditable(false);
        let menu = NSMenu::new(mtm);
        table.setAllowsMultipleSelection(true);
        self.list_action(&menu, "New Group…", sel!(newGroup:));
        menu.setDelegate(Some(ProtocolObject::from_ref(self)));
        unsafe {
            table.setMenu(Some(&menu));
            table.addTableColumn(&column);
            table.setHeaderView(None);
            table.setRowHeight(20.0);
            table.setUsesAlternatingRowBackgroundColors(true);
            table.setDataSource(Some(ProtocolObject::from_ref(self)));
            table.setDelegate(Some(ProtocolObject::from_ref(self)));
        }
        scroll.setDocumentView(Some(&table));
        parent.addSubview(&scroll);
        *self.ivars().table.borrow_mut() = Some(table);

        // Small square +/− directly under the list (macOS source-list idiom).
        let _ = self.button_ret(
            mtm,
            parent,
            rect(16.0, 16.0, 36.0, 26.0),
            "+",
            sel!(addConnection:),
        );
        let remove = self.button_ret(
            mtm,
            parent,
            rect(56.0, 16.0, 36.0, 26.0),
            "−",
            sel!(removeConnection:),
        );
        remove.setEnabled(false);
        *self.ivars().remove_button.borrow_mut() = Some(remove);

        let duplicate = self.button_ret(
            mtm,
            parent,
            rect(96.0, 16.0, LIST_W - 80., 26.0),
            "Duplicate",
            sel!(duplicateConnection:),
        );
        duplicate.setEnabled(false);
        *self.ivars().duplicate_button.borrow_mut() = Some(duplicate);

        let save = self.button_ret(
            mtm,
            parent,
            rect(W - 124.0, 16.0, 108.0, 30.0),
            "Save",
            sel!(saveConnection:),
        );
        // Return key triggers Save (standard default-button behavior).
        save.setKeyEquivalent(&NSString::from_str("\r"));
        let revert = self.button_ret(
            mtm,
            parent,
            rect(W - 240.0, 16.0, 108.0, 30.0),
            "Revert",
            sel!(revertConnection:),
        );
        save.setEnabled(false);
        revert.setEnabled(false);
        *self.ivars().save_button.borrow_mut() = Some(save);
        *self.ivars().revert_button.borrow_mut() = Some(revert);

        let dirty = sel!(markDirty:);

        // Shown when the list is empty / nothing is selected.
        let empty = self.label(
            mtm,
            parent,
            rect(FORM_LEFT + FORM_X, CH / 2.0, FORM_WIDTH - FORM_X, ROW_H),
            "No connection selected — click + to add one.",
        );
        empty.setAlignment(NSTextAlignment::Center);
        self.muted(&empty);
        *self.ivars().empty_label.borrow_mut() = Some(empty);

        let form_scroll = NSScrollView::initWithFrame(
            NSScrollView::alloc(mtm),
            rect(FORM_LEFT, 56.0, FORM_WIDTH, CH - 64.0),
        );
        form_scroll.setBorderType(NSBorderType::NoBorder);
        form_scroll.setHasVerticalScroller(true);
        form_scroll.setAutohidesScrollers(true);
        form_scroll.setDrawsBackground(false);
        let form = NSView::initWithFrame(NSView::alloc(mtm), rect(0.0, 0.0, FORM_WIDTH, FORM_H));
        form_scroll.setDocumentView(Some(&form));
        parent.addSubview(&form_scroll);
        form.scrollPoint(CGPoint::new(0.0, FORM_H - (CH - 64.0)));
        *self.ivars().connection_form.borrow_mut() = Some(form.clone());
        let parent = &*form;

        // ---- common fields (hidden while nothing is selected) ----
        let mut common = Vec::new();
        let mut y = EDIT_TOP;
        self.header_g(mtm, parent, &mut y, "Connection", &mut common);
        let name = self.text_row_g(mtm, parent, &mut y, "Name:", &mut common);
        name.setPlaceholderString(Some(&NSString::from_str("Office PC")));
        *self.ivars().name.borrow_mut() = Some(name);
        *self.ivars().group.borrow_mut() =
            Some(self.popup_row_g(mtm, parent, &mut y, "Group:", &[], dirty, &mut common));
        *self.ivars().kind.borrow_mut() = Some(self.popup_row_g(
            mtm,
            parent,
            &mut y,
            "Type:",
            &["RDP", "SSH"],
            sel!(typeChanged:),
            &mut common,
        ));
        let host = self.text_row_g(mtm, parent, &mut y, "Host:", &mut common);
        host.setPlaceholderString(Some(&NSString::from_str("hostname or IP address")));
        *self.ivars().host.borrow_mut() = Some(host);
        let port = self.text_row_g(mtm, parent, &mut y, "Port:", &mut common);
        port.setPlaceholderString(Some(&NSString::from_str("3389")));
        *self.ivars().port.borrow_mut() = Some(port);

        // RDP and SSH groups share the region below the common fields.
        let group_top = y;
        self.ivars().gateway_header_count.set(common.len());
        self.build_gateway_rows(mtm, parent, group_top);

        // ---- RDP group ----
        let mut rdp = Vec::new();
        let mut yr = group_top;

        self.header_g(mtm, parent, &mut yr, "Authentication", &mut rdp);
        let authentication = self.popup_row_g(
            mtm,
            parent,
            &mut yr,
            "Method:",
            &["Password (NLA)", "Microsoft Entra web"],
            sel!(authenticationChanged:),
            &mut rdp,
        );
        *self.ivars().authentication.borrow_mut() = Some(authentication);
        // The username applies to RDP and SSH alike, and both layouts have a
        // row at this position (under "Authentication" and under "SSH"), so
        // the field lives in the common group at shared coordinates.
        let user = self.text_row_g(mtm, parent, &mut yr, "Username:", &mut common);
        user.setPlaceholderString(Some(&NSString::from_str("user or user@company.com")));
        *self.ivars().user.borrow_mut() = Some(user);
        let password_start = rdp.len();
        let password_top = yr;
        *self.ivars().domain.borrow_mut() =
            Some(self.text_row_g(mtm, parent, &mut yr, "Domain:", &mut rdp));
        let pw = self.secure_row_g(mtm, parent, &mut yr, "Password:", &mut rdp);
        pw.setPlaceholderString(Some(&NSString::from_str("(unchanged)")));
        *self.ivars().password.borrow_mut() = Some(pw);
        *self.ivars().pw_policy.borrow_mut() = Some(self.popup_row_g(
            mtm,
            parent,
            &mut yr,
            "Password handling:",
            &["Remember (Keychain)", "Always ask"],
            dirty,
            &mut rdp,
        ));
        *self.ivars().password_auth_group.borrow_mut() = rdp[password_start..].to_vec();

        let entra_start = rdp.len();
        for (offset, text) in [
            (0.0, "Sign in with your Microsoft account."),
            (PITCH, "Use a hostname, not an IP address."),
            (2.0 * PITCH, "No RDP password or domain is stored or sent."),
        ] {
            let label = self.label(
                mtm,
                parent,
                rect(FIELD_X, password_top - offset, FIELD_W, ROW_H),
                text,
            );
            self.muted(&label);
            rdp.push(unsafe { Retained::cast_unchecked(label) });
        }
        *self.ivars().entra_auth_group.borrow_mut() = rdp[entra_start..].to_vec();

        self.header_g(mtm, parent, &mut yr, "Display", &mut rdp);
        *self.ivars().res_mode.borrow_mut() = Some(self.popup_row_g(
            mtm,
            parent,
            &mut yr,
            "Resolution:",
            &["Fit to window", "Fixed"],
            sel!(resModeChanged:),
            &mut rdp,
        ));
        {
            let label = self.row_label(mtm, parent, yr, "Fixed size:");
            rdp.push(unsafe { Retained::cast_unchecked(label) });
            let w = self.plain_text(mtm, parent, rect(FIELD_X, yr, 70.0, ROW_H));
            w.setPlaceholderString(Some(&NSString::from_str("1920")));
            let x = self.label(mtm, parent, rect(FIELD_X + 76.0, yr, 16.0, ROW_H), "×");
            let h = self.plain_text(mtm, parent, rect(FIELD_X + 96.0, yr, 70.0, ROW_H));
            h.setPlaceholderString(Some(&NSString::from_str("1080")));
            rdp.push(unsafe { Retained::cast_unchecked(w.clone()) });
            rdp.push(unsafe { Retained::cast_unchecked(x) });
            rdp.push(unsafe { Retained::cast_unchecked(h.clone()) });
            *self.ivars().res_w.borrow_mut() = Some(w);
            *self.ivars().res_h.borrow_mut() = Some(h);
            yr -= PITCH;
        }
        *self.ivars().scaling.borrow_mut() = Some(self.popup_row_g(
            mtm,
            parent,
            &mut yr,
            "Scaling:",
            &["Auto", "100%", "140%", "180%", "200%"],
            dirty,
            &mut rdp,
        ));
        *self.ivars().color.borrow_mut() = Some(self.popup_row_g(
            mtm,
            parent,
            &mut yr,
            "Color quality:",
            &["High (32-bit)", "Medium (16-bit)"],
            dirty,
            &mut rdp,
        ));
        *self.ivars().graphics.borrow_mut() = Some(self.popup_row_g(
            mtm,
            parent,
            &mut yr,
            "Graphics:",
            &["RDP 8.0 (Experimental)", "RDP 6.1 (Classic bitmaps)"],
            dirty,
            &mut rdp,
        ));
        // This controls the outer FastPath/XCRUSH transport layer in either
        // graphics mode. EGFX additionally manages ZGFX and codec compression.
        let comp = self.checkbox_fit(
            mtm,
            parent,
            FIELD_X,
            yr,
            "Transport compression (recommended)",
            dirty,
        );
        rdp.push(unsafe { Retained::cast_unchecked(comp.clone()) });
        *self.ivars().compression.borrow_mut() = Some(comp);
        yr -= CHECKBOX_PITCH;
        let fs = self.checkbox_fit(mtm, parent, FIELD_X, yr, "Start in full screen", dirty);
        rdp.push(unsafe { Retained::cast_unchecked(fs.clone()) });
        *self.ivars().fullscreen.borrow_mut() = Some(fs);
        yr -= CHECKBOX_PITCH;
        let rs = self.checkbox_fit(mtm, parent, FIELD_X, yr, "Remember window size", dirty);
        rdp.push(unsafe { Retained::cast_unchecked(rs.clone()) });
        *self.ivars().remember_size.borrow_mut() = Some(rs);
        yr -= CHECKBOX_PITCH;

        self.header_g(mtm, parent, &mut yr, "Clipboard & sound", &mut rdp);
        *self.ivars().clipboard.borrow_mut() = Some(self.popup_row_g(
            mtm,
            parent,
            &mut yr,
            "Clipboard:",
            &[
                "Bidirectional",
                "Disabled",
                "Local → Remote",
                "Remote → Local",
            ],
            dirty,
            &mut rdp,
        ));
        *self.ivars().audio.borrow_mut() = Some(self.popup_row_g(
            mtm,
            parent,
            &mut yr,
            "Play sound:",
            &["On this computer", "Never", "On the remote computer"],
            dirty,
            &mut rdp,
        ));
        self.header_g(mtm, parent, &mut yr, "Session", &mut rdp);
        let admin = self.checkbox_fit(mtm, parent, FIELD_X, yr, "Connect to admin session", dirty);
        admin.setToolTip(Some(&NSString::from_str(
            "Request a Windows Server administration session (mstsc /admin). This does not grant administrator rights.",
        )));
        rdp.push(unsafe { Retained::cast_unchecked(admin.clone()) });
        *self.ivars().administrative_session.borrow_mut() = Some(admin);
        yr -= CHECKBOX_PITCH;
        let re = self.checkbox_fit(mtm, parent, FIELD_X, yr, "Reconnect automatically", dirty);
        rdp.push(unsafe { Retained::cast_unchecked(re.clone()) });
        *self.ivars().reconnect.borrow_mut() = Some(re);
        yr -= CHECKBOX_PITCH;
        {
            let label = self.row_label(mtm, parent, yr, "Retries per minute:");
            rdp.push(unsafe { Retained::cast_unchecked(label) });
            let rate = self.plain_text(mtm, parent, rect(FIELD_X, yr, 60.0, ROW_H));
            rdp.push(unsafe { Retained::cast_unchecked(rate.clone()) });
            *self.ivars().rate.borrow_mut() = Some(rate);
            yr -= PITCH;
        }
        let ka = self.checkbox_fit(mtm, parent, FIELD_X, yr, "Keep session awake", dirty);
        ka.setToolTip(Some(&NSString::from_str(
            "While idle, taps an invisible key so the remote session is not \
             disconnected or locked. Also keeps the host from auto-locking.",
        )));
        rdp.push(unsafe { Retained::cast_unchecked(ka.clone()) });
        *self.ivars().keep_alive.borrow_mut() = Some(ka);
        yr -= CHECKBOX_PITCH;
        let wake = self.text_row_g(mtm, parent, &mut yr, "Wake on LAN (MAC):", &mut rdp);
        wake.setPlaceholderString(Some(&NSString::from_str("AA:BB:CC:DD:EE:FF (optional)")));
        *self.ivars().wake_mac.borrow_mut() = Some(wake);

        // ---- SSH group ----
        let mut ssh = Vec::new();
        let mut ys = group_top - PITCH;
        self.header_g(mtm, parent, &mut ys, "SSH", &mut ssh);
        // The shared Username row (common group) occupies this first slot.
        ys -= PITCH;
        let l1 = self.label(
            mtm,
            parent,
            rect(FORM_X, ys, FIELD_W + LABEL_W, ROW_H),
            "Opens in the terminal chosen under the “Global” tab.",
        );
        self.muted(&l1);
        ssh.push(unsafe { Retained::cast_unchecked(l1) });
        ys -= PITCH;
        let l2 = self.label(
            mtm,
            parent,
            rect(FORM_X, ys, FIELD_W + LABEL_W, ROW_H),
            "Authenticates with your SSH keys — no password is handled here.",
        );
        self.muted(&l2);
        ssh.push(unsafe { Retained::cast_unchecked(l2) });

        *self.ivars().common_group.borrow_mut() = common;
        *self.ivars().rdp_group.borrow_mut() = rdp;
        *self.ivars().ssh_group.borrow_mut() = ssh;
    }

    fn build_gateway_rows(&self, mtm: MainThreadMarker, parent: &NSView, mut y: f64) {
        let iv = self.ivars();
        let changed = sel!(authenticationChanged:);
        let enabled = self.checkbox_fit(mtm, parent, FIELD_X, y, "Use RD Gateway", changed);
        enabled.setToolTip(Some(&NSString::from_str(
            "Connect to the remote PC through an HTTPS Remote Desktop Gateway.",
        )));
        *iv.gateway_enabled.borrow_mut() = Some(enabled);
        y -= CHECKBOX_PITCH;
        let mut options = iv.gateway_options.borrow_mut();
        let server = self.text_row_g(mtm, parent, &mut y, "Gateway server:", &mut options);
        server.setPlaceholderString(Some(&NSString::from_str("gateway.example.com[:port]")));
        *iv.gateway_server.borrow_mut() = Some(server);
        *iv.gateway_sign_in.borrow_mut() = Some(self.popup_row_g(
            mtm,
            parent,
            &mut y,
            "Gateway sign-in:",
            &["Separate credentials", "Use remote PC credentials"],
            changed,
            &mut options,
        ));
        let mut separate = iv.gateway_separate.borrow_mut();
        let user = self.text_row_g(mtm, parent, &mut y, "Gateway username:", &mut separate);
        user.setPlaceholderString(Some(&NSString::from_str(
            r"DOMAIN\user or user@example.com",
        )));
        *iv.gateway_user.borrow_mut() = Some(user);
        *iv.gateway_policy.borrow_mut() = Some(self.popup_row_g(
            mtm,
            parent,
            &mut y,
            "Gateway password:",
            &["Always ask", "Remember (Keychain)"],
            changed,
            &mut separate,
        ));
        let pass = self.secure_row_g(
            mtm,
            parent,
            &mut y,
            "Saved password:",
            &mut iv.gateway_secret.borrow_mut(),
        );
        pass.setPlaceholderString(Some(&NSString::from_str(
            "Leave blank to keep the saved password",
        )));
        *iv.gateway_password.borrow_mut() = Some(pass);
    }

    fn build_global_pane(&self, mtm: MainThreadMarker, parent: &NSView) {
        let gx = 44.0;
        let gfield = 216.0;
        let field_width = W - gfield - gx;
        self.global_heading(mtm, parent, 686.0, "SSH connections");
        let terminal_label = self.label(mtm, parent, rect(gx, 650.0, 156.0, ROW_H), "Terminal:");
        terminal_label.setAlignment(NSTextAlignment::Right);
        let terms: Vec<&str> = TerminalKind::ALL.iter().map(|k| k.display_name()).collect();
        let term = self.popup(
            mtm,
            parent,
            rect(gfield, 650.0, field_width, ROW_H + 2.0),
            &terms,
            sel!(globalChanged:),
        );
        term.setToolTip(Some(&NSString::from_str("Used by all SSH connections.")));
        *self.ivars().terminal.borrow_mut() = Some(term);
        let custom_label = self.label(
            mtm,
            parent,
            rect(gx, 614.0, 156.0, ROW_H),
            "Custom command:",
        );
        custom_label.setAlignment(NSTextAlignment::Right);
        let custom = self.plain_text(mtm, parent, rect(gfield, 614.0, field_width, ROW_H + 2.0));
        custom.setPlaceholderString(Some(&NSString::from_str("e.g. wezterm start -- {ssh}")));
        *self.ivars().custom.borrow_mut() = Some(custom);
        let ssh_help = rect(gfield, 570.0, field_width, 34.0);
        self.help_text(mtm, parent, ssh_help,
            "Custom terminal only. Use {ssh} for the full SSH command,\nor {host}, {port} and {user} for individual values.");

        // Start each section below the last visible row, including its help text.
        let section = |bottom: f64, title: &str| {
            let y = bottom - 38.0;
            self.global_heading(mtm, parent, y, title);
            y - PITCH
        };
        let help = |row: f64, text: &str| {
            let height = 16.0 * text.lines().count() as f64;
            let bottom = row - 6.0 - height;
            self.help_text(
                mtm,
                parent,
                rect(gfield + 20.0, bottom, field_width - 20.0, height),
                text,
            );
            bottom
        };

        let y = section(ssh_help.origin.y, "RDP keyboard");
        let swap = self.checkbox_fit(
            mtm,
            parent,
            gfield,
            y,
            "Swap Command (⌘) and Option (⌥)",
            sel!(globalChanged:),
        );
        *self.ivars().swap_cmd_alt.borrow_mut() = Some(swap);
        let bottom = help(y, "⌘ sends Alt; ⌥ sends the Windows key.\nPlaces Alt next to the space bar, as on a PC keyboard.");

        let y = bottom - PITCH;
        let mac_shortcuts = self.checkbox_fit(
            mtm,
            parent,
            gfield,
            y,
            "Use ⌘ instead of Ctrl for common shortcuts",
            sel!(globalChanged:),
        );
        *self.ivars().mac_shortcuts.borrow_mut() = Some(mac_shortcuts);
        let bottom = help(y, "Use ⌘C / ⌘V to copy and paste remotely, like on your Mac.\nAlso translates ⌘X, ⌘A, ⌘Z, ⌘F and ⌘W, including Shift.\nOther shortcuts and Hyper keep their normal mapping.");

        let y = section(bottom, "Speech to text");
        let external_stt_paste = self.checkbox_fit(
            mtm,
            parent,
            gfield,
            y,
            "Allow pasting from speech-to-text apps",
            sel!(globalChanged:),
        );
        *self.ivars().external_stt_paste.borrow_mut() = Some(external_stt_paste);
        let bottom = help(y, "Transfers dictated text from the Mac clipboard into the active remote app.\nRequires clipboard access from Mac to remote.");

        let y = section(bottom, "Startup");
        let login = self.checkbox_fit(
            mtm,
            parent,
            gfield,
            y,
            "Open RDP123 at login",
            sel!(loginItemChanged:),
        );
        login.setEnabled(crate::login_item::is_supported());
        *self.ivars().launch_at_login.borrow_mut() = Some(login);

        let y = y - PITCH;
        let updates = self.checkbox_fit(
            mtm,
            parent,
            gfield,
            y,
            "Check for updates automatically",
            sel!(globalChanged:),
        );
        *self.ivars().check_for_updates.borrow_mut() = Some(updates);
        let bottom = help(y, "Asks GitHub once a day whether a newer version exists.\nNothing about you or your connections is sent.");

        let y = section(bottom, "Menu bar");
        let search = self.checkbox_fit(
            mtm,
            parent,
            gfield,
            y,
            "Show search when there are more than 10 connections",
            sel!(globalChanged:),
        );
        *self.ivars().menu_search.borrow_mut() = Some(search);
    }

    // ---------- small control builders ----------

    fn label(
        &self,
        mtm: MainThreadMarker,
        parent: &NSView,
        f: CGRect,
        text: &str,
    ) -> Retained<NSTextField> {
        let l = NSTextField::labelWithString(&NSString::from_str(text), mtm);
        l.setFrame(f);
        parent.addSubview(&l);
        l
    }

    fn global_heading(&self, mtm: MainThreadMarker, parent: &NSView, y: f64, text: &str) {
        let l = self.label(mtm, parent, rect(44.0, y, W - 88.0, 20.0), text);
        l.setFont(Some(&NSFont::boldSystemFontOfSize(13.0)));
        let line = NSBox::initWithFrame(NSBox::alloc(mtm), rect(44.0, y - 6.0, W - 88.0, 1.0));
        line.setBoxType(NSBoxType::Separator);
        parent.addSubview(&line);
    }

    fn help_text(&self, mtm: MainThreadMarker, parent: &NSView, frame: CGRect, text: &str) {
        let label = NSTextField::wrappingLabelWithString(&NSString::from_str(text), mtm);
        label.setFrame(frame);
        label.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        self.muted(&label);
        parent.addSubview(&label);
    }

    /// A right-aligned label for the form's label column (macOS convention).
    fn row_label(
        &self,
        mtm: MainThreadMarker,
        parent: &NSView,
        y: f64,
        text: &str,
    ) -> Retained<NSTextField> {
        let l = self.label(mtm, parent, rect(FORM_X, y, LABEL_W, ROW_H), text);
        l.setAlignment(NSTextAlignment::Right);
        l
    }

    /// Colour a label as secondary/muted text.
    fn muted(&self, label: &NSTextField) {
        label.setTextColor(Some(&NSColor::secondaryLabelColor()));
    }

    fn link_button(
        &self,
        mtm: MainThreadMarker,
        parent: &NSView,
        f: CGRect,
        library: &AboutLibrary<'_>,
    ) {
        let url = if library.crates.len() > 1 {
            "https://github.com/madsmtm/objc2/tree/main/framework-crates".into()
        } else {
            format!("https://crates.io/crates/{}", library.crates[0])
        };
        let b = self.url_button(mtm, parent, f, &library.name, &url);
        b.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        b.setToolTip(Some(&NSString::from_str(&library.crates.join("\n"))));
    }

    fn url_button(
        &self,
        mtm: MainThreadMarker,
        parent: &NSView,
        frame: CGRect,
        title: &str,
        url: &str,
    ) -> Retained<NSButton> {
        let button = self.button_ret(mtm, parent, frame, title, sel!(openLink:));
        button.setBordered(false);
        button.setAlignment(NSTextAlignment::Left);
        button.setContentTintColor(Some(&NSColor::linkColor()));
        button.setIdentifier(Some(&NSString::from_str(url)));
        button.setToolTip(Some(&NSString::from_str(url)));
        button
    }

    fn header_g(
        &self,
        mtm: MainThreadMarker,
        parent: &NSView,
        y: &mut f64,
        text: &str,
        group: &mut Vec<Retained<NSView>>,
    ) {
        *y -= 12.0;
        let l = self.label(mtm, parent, rect(FORM_X, *y, 460.0, 20.0), text);
        l.setFont(Some(&NSFont::boldSystemFontOfSize(13.0)));
        group.push(unsafe { Retained::cast_unchecked(l) });
        *y -= HDR_PITCH;
    }

    fn plain_text(
        &self,
        mtm: MainThreadMarker,
        parent: &NSView,
        f: CGRect,
    ) -> Retained<NSTextField> {
        let t = NSTextField::initWithFrame(NSTextField::alloc(mtm), f);
        unsafe { t.setDelegate(Some(ProtocolObject::from_ref(self))) };
        parent.addSubview(&t);
        t
    }

    fn button_ret(
        &self,
        mtm: MainThreadMarker,
        parent: &NSView,
        f: CGRect,
        title: &str,
        action: Sel,
    ) -> Retained<NSButton> {
        let b = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str(title),
                Some(self.any()),
                Some(action),
                mtm,
            )
        };
        b.setFrame(f);
        parent.addSubview(&b);
        b
    }

    /// A checkbox sized to its title so the label never truncates.
    fn checkbox_fit(
        &self,
        mtm: MainThreadMarker,
        parent: &NSView,
        x: f64,
        y: f64,
        title: &str,
        action: Sel,
    ) -> Retained<NSButton> {
        let b = unsafe {
            NSButton::checkboxWithTitle_target_action(
                &NSString::from_str(title),
                Some(self.any()),
                Some(action),
                mtm,
            )
        };
        b.setFrame(rect(x, y, 240.0, ROW_H));
        b.sizeToFit();
        parent.addSubview(&b);
        b
    }

    fn text_row_g(
        &self,
        mtm: MainThreadMarker,
        parent: &NSView,
        y: &mut f64,
        label: &str,
        group: &mut Vec<Retained<NSView>>,
    ) -> Retained<NSTextField> {
        let l = self.row_label(mtm, parent, *y, label);
        let t = self.plain_text(mtm, parent, rect(FIELD_X, *y, FIELD_W, ROW_H));
        group.push(unsafe { Retained::cast_unchecked(l) });
        group.push(unsafe { Retained::cast_unchecked(t.clone()) });
        *y -= PITCH;
        t
    }

    fn secure_row_g(
        &self,
        mtm: MainThreadMarker,
        parent: &NSView,
        y: &mut f64,
        label: &str,
        group: &mut Vec<Retained<NSView>>,
    ) -> Retained<NSSecureTextField> {
        let l = self.row_label(mtm, parent, *y, label);
        let t = NSSecureTextField::initWithFrame(
            NSSecureTextField::alloc(mtm),
            rect(FIELD_X, *y, FIELD_W, ROW_H),
        );
        unsafe { t.setDelegate(Some(ProtocolObject::from_ref(self))) };
        parent.addSubview(&t);
        group.push(unsafe { Retained::cast_unchecked(l) });
        group.push(unsafe { Retained::cast_unchecked(t.clone()) });
        *y -= PITCH;
        t
    }

    fn popup_row_g(
        &self,
        mtm: MainThreadMarker,
        parent: &NSView,
        y: &mut f64,
        label: &str,
        items: &[&str],
        action: Sel,
        group: &mut Vec<Retained<NSView>>,
    ) -> Retained<NSPopUpButton> {
        let l = self.row_label(mtm, parent, *y, label);
        let p = self.popup(
            mtm,
            parent,
            rect(FIELD_X, *y, FIELD_W, ROW_H + 2.0),
            items,
            action,
        );
        group.push(unsafe { Retained::cast_unchecked(l) });
        group.push(unsafe { Retained::cast_unchecked(p.clone()) });
        *y -= PITCH;
        p
    }

    fn popup(
        &self,
        mtm: MainThreadMarker,
        parent: &NSView,
        f: CGRect,
        items: &[&str],
        action: Sel,
    ) -> Retained<NSPopUpButton> {
        let p = NSPopUpButton::initWithFrame_pullsDown(NSPopUpButton::alloc(mtm), f, false);
        for it in items {
            p.addItemWithTitle(&NSString::from_str(it));
        }
        unsafe {
            p.setTarget(Some(self.any()));
            p.setAction(Some(action));
        }
        parent.addSubview(&p);
        p
    }

    fn any(&self) -> &AnyObject {
        self
    }

    // ---------- data flow ----------

    fn pane(&self) -> isize {
        self.ivars()
            .segmented
            .borrow()
            .as_ref()
            .map(|s| s.selectedSegment())
            .unwrap_or(0)
    }

    fn list_action(&self, menu: &NSMenu, label: &str, action: Sel) -> Retained<NSMenuItem> {
        let item = NSMenuItem::new(self.mtm());
        item.setTitle(&NSString::from_str(label));
        unsafe {
            item.setTarget(Some(self.any()));
            item.setAction(Some(action));
        }
        menu.addItem(&item);
        item
    }

    fn selected_group(&self) -> String {
        self.ivars()
            .group
            .borrow()
            .as_ref()
            .filter(|p| p.indexOfSelectedItem() > 0)
            .and_then(|p| p.titleOfSelectedItem())
            .map(|title| title.to_string())
            .unwrap_or_default()
    }

    fn update_groups(&self, selected: &str) {
        let iv = self.ivars();
        let popup = iv.group.borrow();
        let Some(popup) = popup.as_ref() else { return };
        let doc = iv.document.borrow();
        popup.removeAllItems();
        popup.addItemWithTitle(&NSString::from_str("Ungrouped"));
        for (name, _) in groups::sections(&doc.connections, doc.groups.iter().map(String::as_str)) {
            if !name.is_empty() {
                popup.addItemWithTitle(&NSString::from_str(name));
            }
        }
        popup.selectItemAtIndex(0);
        if !selected.is_empty() {
            popup.selectItemWithTitle(&NSString::from_str(selected));
        }
        popup.setEnabled(popup.numberOfItems() > 1);
    }

    fn save_groups(&self, mut doc: Document, name: &str) {
        if !self.save_document(&mut doc) {
            return;
        }
        let iv = self.ivars();
        *iv.document.borrow_mut() = doc;
        iv.collapsed.borrow_mut().remove(name);
        self.update_groups(&self.selected_group());
        self.clear_search();
        // Do not repopulate the editor: the selected profile may have unsaved changes.
        if iv.selected.get() < 0 {
            self.select_row(-1);
        } else {
            self.restore_selection(iv.selected.get());
        }
        if let Some(table) = iv.table.borrow().as_ref() {
            if let Some(row) = iv
                .visible
                .borrow()
                .iter()
                .position(|r| matches!(r, Row::Header(g) if g == name))
            {
                table.scrollRowToVisible(row as isize);
            }
        }
    }

    fn save_document(&self, document: &mut Document) -> bool {
        self.save_with_passwords(document, None, None)
    }

    fn save_with_passwords(
        &self,
        document: &mut Document,
        pc: Option<(&str, &str)>,
        gateway: Option<(&str, &str)>,
    ) -> bool {
        let Some(store) = self.ivars().store.borrow().as_ref().cloned() else {
            ui::show_error(
                self.mtm(),
                "Could not save settings",
                "The profile store is unavailable.",
            );
            return false;
        };
        let result = secrets::save_with_credentials(pc, gateway, || {
            store.save_settings_document(&self.ivars().document.borrow(), document)
        });
        match result {
            Ok(merged) => {
                let original = self.ivars().document.borrow();
                if let Some(before) = original
                    .connections
                    .get(self.ivars().selected.get() as usize)
                {
                    if self.popup_index(&self.ivars().pw_policy)
                        == index_of(&PWPOLICY, &before.rdp.password_policy)
                    {
                        if let Some(saved) = merged.connections.iter().find(|c| c.id == before.id) {
                            self.set_popup(
                                &self.ivars().pw_policy,
                                index_of(&PWPOLICY, &saved.rdp.password_policy),
                            );
                        }
                    }
                }
                *document = merged;
                true
            }
            Err(error) => {
                ui::show_error(self.mtm(), "Could not save settings", &format!("{error:#}"));
                false
            }
        }
    }

    fn connection(&self, index: usize) -> Option<Connection> {
        let doc = self.ivars().document.borrow();
        if index == doc.connections.len() {
            self.ivars().draft.borrow().clone()
        } else {
            doc.connections.get(index).cloned()
        }
    }

    fn choose_rdp_file(&self) {
        let panel = NSOpenPanel::openPanel(self.mtm());
        panel.setAllowsMultipleSelection(true);
        #[allow(deprecated)]
        panel.setAllowedFileTypes(Some(&NSArray::from_slice(&[objc2_foundation::ns_string!(
            "rdp"
        )])));
        if panel.runModal() != NSModalResponseOK {
            return;
        }
        let paths: Vec<_> = panel
            .URLs()
            .iter()
            .filter_map(|url| url.to_file_path())
            .collect();
        let path = match paths.as_slice() {
            [] => return,
            [path] => path,
            _ => {
                if self.confirm_discard_ok() {
                    self.import_batch(paths);
                }
                return;
            }
        };
        let imported = match import::read(path) {
            Ok(i) => i,
            Err(err) => {
                ui::show_error(self.mtm(), "Cannot import RDP file", &err);
                return;
            }
        };
        let mut message = String::from(
            "Verify the host and clipboard settings before saving. Passwords are never imported. File signatures are not verified.",
        );
        if imported.size_fallback {
            message.push_str("\n\nThe desktop size is invalid or incomplete. Resolution was set to Fit to window.");
        }
        if imported.connection.rdp.administrative_session {
            message.push_str("\n\nThis connection requests an admin session.");
        }
        if imported.connection.rdp.gateway.is_some() {
            message.push_str(
                "\n\nVerify the RD Gateway and enter its username in the gateway section.",
            );
        }
        if !imported.ignored.is_empty() {
            message.push_str("\n\nSettings not imported:");
        }
        let alert = NSAlert::new(self.mtm());
        alert.setMessageText(objc2_foundation::ns_string!("Review imported connection"));
        alert.setInformativeText(&NSString::from_str(&message));
        if !imported.ignored.is_empty() {
            ui::show_details(self.mtm(), &alert, &imported.ignored.join("\n"));
        }
        alert.addButtonWithTitle(objc2_foundation::ns_string!("Review"));
        alert.addButtonWithTitle(objc2_foundation::ns_string!("Cancel"));
        if alert.runModal() == 1000 {
            self.review(imported.connection);
        }
    }

    pub fn review(&self, connection: Connection) {
        if self
            .ivars()
            .window
            .borrow()
            .as_ref()
            .is_some_and(|w| w.attachedSheet().is_some())
        {
            ui::show_error(
                self.mtm(),
                "Import in progress",
                "Finish the current import before opening another file.",
            );
            return;
        }
        if self
            .ivars()
            .draft
            .borrow()
            .as_ref()
            .is_some_and(|d| d.id == connection.id)
        {
            return;
        }
        if !self
            .ivars()
            .window
            .borrow()
            .as_ref()
            .is_some_and(|w| w.isVisible())
            || !self.confirm_discard_ok()
        {
            return;
        }
        let iv = self.ivars();
        if let Some(seg) = iv.segmented.borrow().as_ref() {
            seg.setSelectedSegment(0);
        }
        *iv.draft.borrow_mut() = Some(connection);
        self.clear_search();
        self.select_row(iv.document.borrow().connections.len() as isize);
        self.mark_dirty();
    }

    fn row_label_text(&self, row: usize) -> Option<String> {
        let iv = self.ivars();
        let rows = iv.visible.borrow();
        let label = match rows.get(row)? {
            Row::Header(group) => {
                let folded = iv.collapsed.borrow().contains(group) && self.query().is_empty();
                let arrow = if folded { "▶︎" } else { "▼︎" };
                let title = if group.is_empty() { "Ungrouped" } else { group };
                format!("{arrow}  {title}")
            }
            Row::Profile(i) => {
                let doc = iv.document.borrow();
                let draft = iv.draft.borrow();
                let c = doc.connections.get(*i).or(draft.as_ref())?;
                let indent = if matches!(rows.first(), Some(Row::Header(_))) {
                    "    "
                } else {
                    ""
                };
                let suffix = if c.kind == ConnectionKind::Ssh {
                    " (SSH)"
                } else {
                    ""
                };
                format!("{indent}{}{suffix}", c.name)
            }
        };
        Some(label)
    }

    fn perform_drop(
        &self,
        table: &NSTableView,
        info: &ProtocolObject<dyn NSDraggingInfo>,
        row: NSInteger,
        op: NSTableViewDropOperation,
    ) -> bool {
        if self
            .tableView_validateDrop_proposedRow_proposedDropOperation(table, info, row, op)
            .is_empty()
        {
            return false;
        }
        let Some(id) = info.draggingPasteboard().stringForType(drag_type()) else {
            return false;
        };
        let mut doc = self.ivars().document.borrow().clone();
        let Some(index) = groups::move_profile(
            &mut doc.connections,
            &id.to_string(),
            &self.ivars().visible.borrow(),
            row as usize,
            op == NSTableViewDropOperation::On,
        ) else {
            return false;
        };
        if !self.save_document(&mut doc) {
            return false;
        }
        self.ivars()
            .collapsed
            .borrow_mut()
            .remove(&doc.connections[index].group);
        *self.ivars().document.borrow_mut() = doc;
        self.reload_table();
        self.select_row(index as isize);
        true
    }

    fn pasteboard_writer(
        &self,
        row: NSInteger,
    ) -> Option<Retained<ProtocolObject<dyn NSPasteboardWriting>>> {
        if !self.can_move() {
            return None;
        }
        let item = NSPasteboardItem::new();
        let doc = self.ivars().document.borrow();
        let index = self.ivars().visible.borrow().get(row as usize)?.index()?;
        let id = &doc.connections.get(index)?.id;
        item.setString_forType(&NSString::from_str(id), drag_type());
        Some(ProtocolObject::from_retained(item))
    }

    fn can_move(&self) -> bool {
        !self.ivars().dirty.get()
            && self
                .ivars()
                .table
                .borrow()
                .as_ref()
                .is_some_and(|t| t.numberOfSelectedRows() <= 1)
            && self
                .ivars()
                .search
                .borrow()
                .as_ref()
                .is_some_and(|s| s.stringValue().is_empty())
    }

    fn clear_search(&self) {
        if let Some(search) = self.ivars().search.borrow().as_ref() {
            search.setStringValue(objc2_foundation::ns_string!(""));
        }
        self.reload_table();
    }

    fn query(&self) -> String {
        self.ivars()
            .search
            .borrow()
            .as_ref()
            .map(|s| s.stringValue().to_string().trim().to_owned())
            .unwrap_or_default()
    }

    fn reload_table(&self) {
        let iv = self.ivars();
        let mut rows = groups::rows(&iv.document.borrow(), &self.query(), &iv.collapsed.borrow());
        if iv.draft.borrow().is_some() {
            rows.push(Row::Profile(iv.document.borrow().connections.len()));
        }
        *iv.visible.borrow_mut() = rows;
        if let Some(t) = iv.table.borrow().as_ref() {
            iv.updating.set(true);
            t.reloadData();
            iv.updating.set(false);
        }
    }

    fn discard_edits(&self) {
        if self.ivars().draft.take().is_some() {
            self.reload_table();
            self.select_visible(-1);
        } else {
            self.populate(self.ivars().selected.get());
        }
    }

    fn select_visible(&self, preferred: isize) {
        let rows = self.ivars().visible.borrow();
        let row = if rows.contains(&Row::Profile(preferred as usize)) {
            preferred
        } else {
            rows.iter().find_map(Row::index).map_or(-1, |i| i as isize)
        };
        drop(rows);
        self.select_row(row);
    }

    fn select_row(&self, row: isize) {
        let pos = self
            .ivars()
            .visible
            .borrow()
            .iter()
            .position(|i| i.index() == Some(row as usize));
        if let Some(table) = self.ivars().table.borrow().as_ref() {
            self.ivars().updating.set(true);
            if let Some(index) = pos {
                table.selectRowIndexes_byExtendingSelection(
                    &NSIndexSet::indexSetWithIndex(index),
                    false,
                );
                table.scrollRowToVisible(index as isize);
            } else {
                unsafe { table.deselectAll(None) };
            }
            self.ivars().updating.set(false);
        }
        self.populate(if pos.is_some() { row } else { -1 });
    }

    fn selected_profiles(&self) -> Vec<usize> {
        let iv = self.ivars();
        let Some(table) = iv.table.borrow().as_ref().cloned() else {
            return Vec::new();
        };
        let selection = table.selectedRowIndexes();
        iv.visible
            .borrow()
            .iter()
            .enumerate()
            .filter(|(pos, _)| selection.containsIndex(*pos))
            .filter_map(|(_, row)| row.index())
            .collect()
    }

    fn action_ids(&self, sender: &AnyObject) -> Vec<String> {
        let iv = self.ivars();
        if sender.downcast_ref::<NSMenuItem>().is_some() {
            return iv.context_ids.borrow().clone();
        }
        let doc = iv.document.borrow();
        self.selected_profiles()
            .into_iter()
            .filter_map(|i| doc.connections.get(i).map(|c| c.id.clone()))
            .collect()
    }

    fn handle_selection_change(&self) {
        let iv = self.ivars();
        if iv.updating.get() {
            return;
        }
        let Some(table) = iv.table.borrow().as_ref().cloned() else {
            return;
        };
        let pos = table.selectedRow();
        let prev = iv.selected.get();
        let mut profiles = self.selected_profiles();
        let selected = iv.visible.borrow().get(pos as usize).cloned();
        if profiles.is_empty() {
            if let Some(Row::Header(group)) = selected {
                if !self.query().is_empty() || !self.confirm_discard_ok() {
                    self.restore_selection(prev);
                    return;
                }
                let mut collapsed = iv.collapsed.borrow_mut();
                if !collapsed.remove(&group) {
                    collapsed.insert(group);
                }
                drop(collapsed);
                self.reload_table();
                if iv.visible.borrow().contains(&Row::Profile(prev as usize)) {
                    self.restore_selection(prev);
                } else {
                    self.select_visible(-1);
                }
                table.scrollRowToVisible(pos);
                return;
            }
        }
        let includes_headers = table.numberOfSelectedRows() as usize != profiles.len();
        if profiles == [prev as usize] && !includes_headers {
            return;
        }
        let dirty = iv.dirty.get();
        if !self.confirm_discard_ok() {
            self.restore_selection(prev);
            return;
        }
        if dirty || includes_headers {
            self.restore_profiles(&profiles);
            profiles = self.selected_profiles();
        }
        self.populate(match profiles.as_slice() {
            [i] => *i as isize,
            _ => -1,
        });
    }

    /// Returns true if it is OK to proceed (discard/save handled), false to abort.
    fn confirm_discard_ok(&self) -> bool {
        if !self.ivars().dirty.get() || self.ivars().selected.get() < 0 {
            return true;
        }
        let name = self
            .connection(self.ivars().selected.get() as usize)
            .map(|c| c.name.clone())
            .unwrap_or_default();
        match ui::confirm_unsaved(self.mtm(), &name) {
            UnsavedChoice::Save => {
                if self.commit_connection() {
                    self.ivars().dirty.set(false);
                    self.update_dirty_ui();
                    self.reload_table();
                    self.select_visible(self.ivars().selected.get());
                    true
                } else {
                    false
                }
            }
            UnsavedChoice::Discard => {
                self.discard_edits();
                true
            }
            UnsavedChoice::Cancel => false,
        }
    }

    fn mark_dirty(&self) {
        // Nothing selected means nothing to stage — don't arm a Save that would
        // silently no-op.
        if self.ivars().loading.get() || self.pane() != 0 || self.ivars().selected.get() < 0 {
            return;
        }
        self.ivars().dirty.set(true);
        self.update_dirty_ui();
    }

    fn update_dirty_ui(&self) {
        let dirty = self.ivars().dirty.get();
        if let Some(s) = self.ivars().search.borrow().as_ref() {
            s.setEnabled(!dirty);
        }
        if let Some(b) = self.ivars().save_button.borrow().as_ref() {
            b.setEnabled(dirty);
        }
        if let Some(b) = self.ivars().revert_button.borrow().as_ref() {
            b.setEnabled(dirty);
        }
    }

    fn update_visibility(&self) {
        let pane = self.pane();
        if let Some(c) = self.ivars().conn_pane.borrow().as_ref() {
            c.setHidden(pane != 0);
        }
        if let Some(g) = self.ivars().global_pane.borrow().as_ref() {
            g.setHidden(pane != 1);
        }
        if let Some(a) = self.ivars().about_pane.borrow().as_ref() {
            a.setHidden(pane != 3);
        }
        if let Some(w) = self.ivars().workspaces.get() {
            w.view.setHidden(pane != 2);
        }
        let has_selection = self.ivars().selected.get() >= 0;
        let is_ssh = self
            .ivars()
            .kind
            .borrow()
            .as_ref()
            .map(|k| k.indexOfSelectedItem() == 1)
            .unwrap_or(false);
        for v in self.ivars().common_group.borrow().iter() {
            v.setHidden(!has_selection);
        }
        for v in self.ivars().rdp_group.borrow().iter() {
            v.setHidden(!has_selection || is_ssh);
        }
        for v in self.ivars().ssh_group.borrow().iter() {
            v.setHidden(!has_selection || !is_ssh);
        }
        let count = self
            .ivars()
            .table
            .borrow()
            .as_ref()
            .map_or(0, |t| t.numberOfSelectedRows());
        if let Some(e) = self.ivars().empty_label.borrow().as_ref() {
            if !has_selection {
                let text = if count > 1 {
                    format!("{count} connections selected")
                } else {
                    "No connection selected — click + to add one.".into()
                };
                e.setStringValue(&NSString::from_str(&text));
            }
            e.setHidden(has_selection);
        }
        if let Some(b) = self.ivars().remove_button.borrow().as_ref() {
            b.setEnabled((has_selection || count > 1) && self.ivars().draft.borrow().is_none());
        }
        if let Some(b) = self.ivars().duplicate_button.borrow().as_ref() {
            b.setEnabled(has_selection && self.ivars().draft.borrow().is_none());
        }
        let entra = self.popup_index(&self.ivars().authentication) == 1;
        self.layout_gateway(has_selection && !is_ssh, entra);
        for v in self.ivars().password_auth_group.borrow().iter() {
            v.setHidden(!has_selection || is_ssh || entra);
        }
        for v in self.ivars().entra_auth_group.borrow().iter() {
            v.setHidden(!has_selection || is_ssh || !entra);
        }
    }

    fn layout_gateway(&self, rdp: bool, entra: bool) {
        let iv = self.ivars();
        let enabled = rdp && self.check_on(&iv.gateway_enabled);
        if let Some(sign_in) = iv.gateway_sign_in.borrow().as_ref() {
            if entra {
                sign_in.selectItemAtIndex(0);
            }
            sign_in.setEnabled(!entra);
        }
        let separate = enabled && self.popup_index(&iv.gateway_sign_in) == 0;
        let remember = separate && self.popup_index(&iv.gateway_policy) == 1;
        let sections = [
            (&iv.gateway_options, enabled, 2),
            (&iv.gateway_separate, separate, 2),
            (&iv.gateway_secret, remember, 1),
        ];
        let Some(form) = iv.connection_form.borrow().as_ref().cloned() else {
            return;
        };
        let rows: u8 = sections
            .iter()
            .filter(|(_, visible, _)| *visible)
            .map(|(_, _, rows)| rows)
            .sum();
        let height = FORM_H + if rdp { CHECKBOX_PITCH } else { 0.0 } + f64::from(rows) * PITCH;
        let diff = height - form.frame().size.height;
        let scroll = form.visibleRect().origin;
        let shift = |v: &NSView| {
            if diff != 0.0 {
                let pos = v.frame().origin;
                v.setFrameOrigin(CGPoint::new(pos.x, pos.y + diff));
            }
        };
        // Grow above Authentication so the remaining RDP and SSH rows retain
        // their shared coordinates. Keep the same offset from the document top.
        if diff != 0.0 {
            form.setFrameSize(CGSize::new(form.frame().size.width, height));
            for view in iv
                .common_group
                .borrow()
                .iter()
                .take(iv.gateway_header_count.get())
            {
                shift(view);
            }
        }
        if let Some(button) = iv.gateway_enabled.borrow().as_ref() {
            button.setHidden(!rdp);
            shift(button);
        }
        for (group, visible, _) in sections {
            for view in group.borrow().iter() {
                view.setHidden(!visible);
                shift(view);
            }
        }
        if diff != 0.0 {
            form.scrollPoint(CGPoint::new(scroll.x, (scroll.y + diff).max(0.0)));
        }
    }

    fn update_fixed_enabled(&self) {
        let fixed = self.popup_index(&self.ivars().res_mode) == 1;
        if let Some(f) = self.ivars().res_w.borrow().as_ref() {
            f.setEnabled(fixed);
        }
        if let Some(f) = self.ivars().res_h.borrow().as_ref() {
            f.setEnabled(fixed);
        }
    }

    fn sync_default_port(&self) {
        let is_ssh = self.popup_index(&self.ivars().kind) == 1;
        let port = self.read_field(&self.ivars().port);
        if let Ok(p) = port.trim().parse::<u16>() {
            if is_ssh && p == 3389 {
                self.set_field(&self.ivars().port, "22");
            } else if !is_ssh && p == 22 {
                self.set_field(&self.ivars().port, "3389");
            }
        }
    }

    fn set_field(&self, field: &Field, value: &str) {
        if let Some(f) = field.borrow().as_ref() {
            f.setStringValue(&NSString::from_str(value));
        }
    }

    fn read_field(&self, field: &Field) -> String {
        field
            .borrow()
            .as_ref()
            .map(|f| f.stringValue().to_string())
            .unwrap_or_default()
    }

    fn read_number<T: std::str::FromStr>(&self, field: &Field, label: &str) -> Option<T> {
        match self.read_field(field).trim().parse() {
            Ok(value) => Some(value),
            Err(_) => {
                ui::show_error(
                    self.mtm(),
                    "Invalid connection",
                    &format!("{label} must be a valid number."),
                );
                None
            }
        }
    }

    fn selected_option<T: Copy>(&self, popup: &Popup, items: &[T]) -> T {
        items[self.popup_index(popup).clamp(0, items.len() as isize - 1) as usize]
    }

    fn set_popup(&self, popup: &Popup, index: isize) {
        if let Some(p) = popup.borrow().as_ref() {
            p.selectItemAtIndex(index);
        }
    }

    fn popup_index(&self, popup: &Popup) -> isize {
        popup
            .borrow()
            .as_ref()
            .map(|p| p.indexOfSelectedItem())
            .unwrap_or(0)
    }

    fn set_check(&self, check: &Check, on: bool) {
        if let Some(c) = check.borrow().as_ref() {
            c.setState(if on {
                NSControlStateValueOn
            } else {
                NSControlStateValueOff
            });
        }
    }

    fn check_on(&self, check: &Check) -> bool {
        check
            .borrow()
            .as_ref()
            .map(|c| c.state() == NSControlStateValueOn)
            .unwrap_or(false)
    }

    fn read_secure(&self, field: &Secure) -> String {
        field
            .borrow()
            .as_ref()
            .map(|f| f.stringValue().to_string())
            .unwrap_or_default()
    }

    fn set_secure(&self, field: &Secure, value: &str) {
        if let Some(f) = field.borrow().as_ref() {
            f.setStringValue(&NSString::from_str(value));
        }
    }

    fn populate(&self, row: isize) {
        self.ivars().loading.set(true);
        let iv = self.ivars();
        if iv.selected.get() != row {
            if let Some(form) = iv.connection_form.borrow().as_ref() {
                form.scrollPoint(CGPoint::new(0.0, form.frame().size.height - (CH - 64.0)));
            }
        }

        // Global settings.
        let settings = iv.document.borrow().settings.clone();
        self.set_popup(
            &iv.terminal,
            index_of(&TerminalKind::ALL, &settings.terminal),
        );
        self.set_field(
            &iv.custom,
            settings.custom_terminal.as_deref().unwrap_or_default(),
        );
        if let Some(field) = iv.custom.borrow().as_ref() {
            field.setEnabled(settings.terminal == TerminalKind::Custom);
        }
        self.set_check(&iv.swap_cmd_alt, settings.swap_cmd_alt);
        self.set_check(&iv.mac_shortcuts, settings.mac_shortcuts);
        self.set_check(&iv.external_stt_paste, settings.external_stt_paste);
        self.set_check(&iv.menu_search, settings.menu_search);
        self.set_check(&iv.check_for_updates, settings.check_for_updates);
        // Reflect the system's login-item state, not a stored flag.
        self.set_check(&iv.launch_at_login, crate::login_item::is_enabled());

        let conn = if row >= 0 {
            self.connection(row as usize)
        } else {
            None
        };

        let gateway = conn.as_ref().and_then(|c| c.rdp.gateway.as_ref());
        self.set_check(&iv.gateway_enabled, gateway.is_some());
        self.set_field(&iv.gateway_server, gateway.map_or("", |g| &g.server));
        self.set_popup(
            &iv.gateway_sign_in,
            isize::from(gateway.is_some_and(|g| g.use_pc_credentials)),
        );
        self.set_field(&iv.gateway_user, gateway.map_or("", |g| &g.username));
        self.set_popup(
            &iv.gateway_policy,
            isize::from(gateway.is_some_and(|g| g.password_policy == PasswordPolicy::Remember)),
        );
        self.set_secure(&iv.gateway_password, "");
        if let Some(c) = conn {
            self.set_field(&iv.name, &c.name);
            self.update_groups(&c.group);
            self.set_field(&iv.host, &c.host);
            self.set_field(&iv.port, &c.port.to_string());
            self.set_field(&iv.user, &c.username);
            self.set_popup(
                &iv.kind,
                match c.kind {
                    ConnectionKind::Rdp => 0,
                    ConnectionKind::Ssh => 1,
                },
            );
            self.set_secure(&iv.password, "");
            self.set_popup(
                &iv.authentication,
                index_of(&AUTHENTICATION, &c.rdp.authentication),
            );
            self.set_popup(&iv.pw_policy, index_of(&PWPOLICY, &c.rdp.password_policy));
            self.set_field(&iv.domain, c.domain.as_deref().unwrap_or(""));
            self.set_popup(&iv.color, index_of(&COLOR, &c.rdp.color_quality));
            self.set_popup(&iv.clipboard, index_of(&CLIP, &c.rdp.clipboard));
            self.set_popup(&iv.scaling, index_of(&SCALING, &c.rdp.scaling));
            self.set_popup(&iv.res_mode, index_of(&RESMODE, &c.rdp.resolution_mode));
            let (rw, rh) = c.rdp.resolution.unwrap_or((1920, 1080));
            self.set_field(&iv.res_w, &rw.to_string());
            self.set_field(&iv.res_h, &rh.to_string());
            self.set_field(&iv.rate, &c.rdp.reconnect_per_minute.to_string());
            self.set_field(&iv.wake_mac, c.rdp.wake_mac.as_deref().unwrap_or(""));
            self.set_check(&iv.compression, c.rdp.compression);
            self.set_check(&iv.fullscreen, c.rdp.fullscreen);
            self.set_check(&iv.administrative_session, c.rdp.administrative_session);
            self.set_check(&iv.remember_size, c.rdp.remember_size);
            self.set_popup(&iv.audio, index_of(&AUDIO, &c.rdp.audio));
            self.set_popup(&iv.graphics, index_of(&GRAPHICS, &c.rdp.graphics));
            self.set_check(&iv.reconnect, c.rdp.reconnect);
            self.set_check(&iv.keep_alive, c.rdp.keep_alive);
        } else {
            for f in [&iv.name, &iv.host, &iv.port, &iv.user, &iv.domain] {
                self.set_field(f, "");
            }
            self.set_secure(&iv.password, "");
        }

        iv.selected.set(row);
        iv.dirty.set(false);
        iv.loading.set(false);
        self.update_dirty_ui();
        self.update_visibility();
        self.update_fixed_enabled();
    }

    /// Write the form into the selected connection and persist (called on Save).
    fn commit_connection(&self) -> bool {
        let row = self.ivars().selected.get();
        if row < 0 {
            return false;
        }
        let iv = self.ivars();
        let Some(port) = self.read_number::<u16>(&iv.port, "Port") else {
            return false;
        };
        if port == 0 {
            ui::show_error(
                self.mtm(),
                "Invalid connection",
                "Port must be between 1 and 65535.",
            );
            return false;
        }
        let Some(rate) = self.read_number(&iv.rate, "Maximum attempts per minute") else {
            return false;
        };
        let wake_mac = {
            let raw = self.read_field(&iv.wake_mac).trim().to_string();
            if raw.is_empty() {
                None
            } else if rdp123_core::wol::parse_mac(&raw).is_some() {
                Some(raw)
            } else {
                ui::show_error(
                    self.mtm(),
                    "Invalid connection",
                    "The Wake-on-LAN MAC address must look like AA:BB:CC:DD:EE:FF.",
                );
                return false;
            }
        };
        let kind = if self.popup_index(&iv.kind) == 1 {
            ConnectionKind::Ssh
        } else {
            ConnectionKind::Rdp
        };
        let authentication = self.selected_option(&iv.authentication, &AUTHENTICATION);

        let mut document = iv.document.borrow().clone();
        let new_profile = iv.draft.borrow().is_some();
        if let Some(draft) = iv.draft.borrow().as_ref() {
            document.connections.push(draft.clone());
        }
        let Some(connection) = document.connections.get_mut(row as usize) else {
            ui::show_error(
                self.mtm(),
                "Could not save connection",
                "The selected connection no longer exists.",
            );
            return false;
        };
        let previous_gateway_account = saved_gateway_account(connection);
        connection.rdp.gateway = (kind == ConnectionKind::Rdp
            && self.check_on(&iv.gateway_enabled))
        .then(|| {
            let use_pc_credentials = authentication == AuthenticationMode::Password
                && self.popup_index(&iv.gateway_sign_in) == 1;
            GatewaySettings {
                server: self.read_field(&iv.gateway_server).trim().to_owned(),
                use_pc_credentials,
                username: if use_pc_credentials {
                    String::new()
                } else {
                    self.read_field(&iv.gateway_user).trim().to_owned()
                },
                password_policy: if !use_pc_credentials && self.popup_index(&iv.gateway_policy) == 1
                {
                    PasswordPolicy::Remember
                } else {
                    PasswordPolicy::AlwaysAsk
                },
            }
        });
        connection.name = self.read_field(&iv.name).trim().to_string();
        connection.group = self.selected_group();
        connection.kind = kind;
        connection.host = self.read_field(&iv.host).trim().to_string();
        connection.port = port;
        connection.username = self.read_field(&iv.user).trim().to_string();
        let domain = self.read_field(&iv.domain).trim().to_string();
        connection.domain = if authentication == AuthenticationMode::EntraWeb || domain.is_empty() {
            None
        } else {
            Some(domain)
        };
        let rdp = &mut connection.rdp;
        rdp.color_quality = self.selected_option(&iv.color, &COLOR);
        rdp.authentication = authentication;
        rdp.clipboard = self.selected_option(&iv.clipboard, &CLIP);
        rdp.scaling = self.selected_option(&iv.scaling, &SCALING);
        rdp.resolution_mode = self.selected_option(&iv.res_mode, &RESMODE);
        rdp.resolution = if rdp.resolution_mode == ResolutionMode::Fixed {
            let Some(width) = self.read_number(&iv.res_w, "Fixed width") else {
                return false;
            };
            let Some(height) = self.read_number(&iv.res_h, "Fixed height") else {
                return false;
            };
            Some((width, height))
        } else {
            None
        };
        rdp.reconnect_per_minute = rate;
        rdp.wake_mac = wake_mac;
        rdp.compression = self.check_on(&iv.compression);
        rdp.fullscreen = self.check_on(&iv.fullscreen);
        rdp.administrative_session =
            kind == ConnectionKind::Rdp && self.check_on(&iv.administrative_session);
        rdp.remember_size = self.check_on(&iv.remember_size);
        rdp.audio = self.selected_option(&iv.audio, &AUDIO);
        rdp.graphics = self.selected_option(&iv.graphics, &GRAPHICS);
        rdp.reconnect = self.check_on(&iv.reconnect);
        rdp.keep_alive = self.check_on(&iv.keep_alive);
        rdp.password_policy = self.selected_option(&iv.pw_policy, &PWPOLICY);
        if let Err(error) = connection.validate() {
            ui::show_error(self.mtm(), "Invalid connection", &format!("{error:#}"));
            return false;
        }
        if !new_profile
            && crate::delegate::session_open(&connection.id)
            && target_changed(&iv.document.borrow().connections[row as usize], connection)
        {
            ui::show_error(self.mtm(), "Connection in use",
                "Close the remote session before changing its server, account, gateway or sign-in mode.");
            return false;
        }
        let connection_id = connection.id.clone();
        let gateway_account = saved_gateway_account(connection);
        let saved_group = connection.group.clone();
        let password = zeroize::Zeroizing::new(self.read_secure(&iv.password));
        let gateway_password = zeroize::Zeroizing::new(self.read_secure(&iv.gateway_password));
        let pc = (connection.rdp.authentication == AuthenticationMode::Password
            && connection.rdp.password_policy == PasswordPolicy::Remember)
            .then_some((connection_id.as_str(), password.as_str()));
        let gateway = gateway_account
            .as_deref()
            .map(|account| (account, gateway_password.as_str()));
        if !self.save_with_passwords(&mut document, pc, gateway) {
            return false;
        }
        let saved = &document.connections[row as usize];
        let remember_password = saved.rdp.authentication == AuthenticationMode::Password
            && saved.rdp.password_policy == PasswordPolicy::Remember;
        *iv.document.borrow_mut() = document;
        iv.draft.take();
        iv.collapsed.borrow_mut().remove(&saved_group);
        self.update_visibility();
        self.set_secure(&iv.gateway_password, "");
        self.set_secure(&iv.password, "");

        let mut errors = Vec::new();
        if previous_gateway_account != gateway_account {
            if let Some(old) = previous_gateway_account {
                if let Err(error) = secrets::delete_gateway_password(&old) {
                    errors.push(format!("RD Gateway: {error:#}"));
                }
            }
        }
        if !remember_password && !new_profile {
            if let Err(error) = secrets::delete_password(&connection_id) {
                errors.push(format!("PC: {error:#}"));
            }
        }
        if !errors.is_empty() {
            ui::show_error(
                self.mtm(),
                "Connection saved, but old passwords could not be removed",
                &errors.join("\n"),
            );
        }
        true
    }

    /// Global settings are simple and auto-save on change.
    fn save_global(&self) {
        let iv = self.ivars();
        if iv.loading.get() {
            return;
        }
        let mut document = iv.document.borrow().clone();
        let settings = &mut document.settings;
        let ti = self.popup_index(&iv.terminal).max(0) as usize;
        settings.terminal = TerminalKind::ALL.get(ti).copied().unwrap_or_default();
        let custom = self.read_field(&iv.custom);
        settings.custom_terminal = (!custom.trim().is_empty()).then_some(custom);
        settings.swap_cmd_alt = self.check_on(&iv.swap_cmd_alt);
        settings.mac_shortcuts = self.check_on(&iv.mac_shortcuts);
        settings.external_stt_paste = self.check_on(&iv.external_stt_paste);
        settings.menu_search = self.check_on(&iv.menu_search);
        settings.check_for_updates = self.check_on(&iv.check_for_updates);
        if self.save_document(&mut document) {
            if let Some(field) = iv.custom.borrow().as_ref() {
                field.setEnabled(document.settings.terminal == TerminalKind::Custom);
            }
            crate::delegate::apply_input_settings(&document.settings);
            *iv.document.borrow_mut() = document;
        }
    }

    fn restore_selection(&self, row: isize) {
        self.restore_profiles(&[row as usize]);
    }

    fn restore_profiles(&self, profiles: &[usize]) {
        let iv = self.ivars();
        let indexes = NSMutableIndexSet::new();
        for (pos, row) in iv.visible.borrow().iter().enumerate() {
            if row.index().is_some_and(|i| profiles.contains(&i)) {
                indexes.addIndex(pos);
            }
        }
        if let Some(table) = iv.table.borrow().as_ref() {
            iv.updating.set(true);
            table.selectRowIndexes_byExtendingSelection(&indexes, false);
            iv.updating.set(false);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn active_session_allows_renaming_but_not_retargeting() {
        use super::{target_changed, Connection, ConnectionKind};
        let original = Connection::new("Server", ConnectionKind::Rdp);
        let mut edited = original.clone();
        edited.name = "Renamed".into();
        edited.group = "Team".into();
        assert!(!target_changed(&original, &edited));
        edited.host = "different.example".into();
        assert!(target_changed(&original, &edited));
        edited = original.clone();
        edited.username = "another".into();
        assert!(target_changed(&original, &edited));
        edited = original.clone();
        edited.rdp.administrative_session = true;
        assert!(target_changed(&original, &edited));
    }

    #[test]
    fn filtering_and_reordering_preserve_profile_identity() {
        use super::*;
        let mut doc = Document::default();
        for host in ["one", "server.example", "192.0.2.1"] {
            let mut c = Connection::new("Office", ConnectionKind::Rdp);
            c.host = host.into();
            doc.connections.push(c);
        }
        let filtered_rows = |doc: &Document, query: &str| {
            groups::rows(doc, query, &HashSet::new())
                .iter()
                .filter_map(Row::index)
                .collect::<Vec<_>>()
        };
        assert_eq!(filtered_rows(&doc, "OFFICE"), [0, 1, 2]);
        assert_eq!(filtered_rows(&doc, " Example "), [1]);
        assert_eq!(filtered_rows(&doc, ".0.2."), [2]);
        assert!(filtered_rows(&doc, "missing").is_empty());
        let id = doc.connections[1].id.clone();
        let move_profile = |d: &mut Document, id: &str, pos| {
            let rows = groups::rows(d, "", &HashSet::new());
            groups::move_profile(&mut d.connections, id, &rows, pos, false)
        };
        assert_eq!(move_profile(&mut doc, &id, 3), Some(2));
        assert_eq!(doc.connections[2].host, "server.example");
        assert_eq!(move_profile(&mut doc, &id, 0), Some(0));
        assert_eq!(move_profile(&mut doc, &id, 1), Some(0));
        assert_eq!(move_profile(&mut doc, &id, 4), None);
        assert_eq!(move_profile(&mut doc, "missing", 2), None);
        assert_eq!(doc.connections[0].id, id);
    }
    use super::about_libraries;

    #[test]
    fn thirteen_library_rows_fit_without_scrolling() {
        for row in 0..13 {
            let y = super::about_library_row_y(row);
            assert!(
                y >= 0.0 && y + 20.0 <= super::ABOUT_LIST_HEIGHT,
                "library row {row} is outside the About pane"
            );
        }
    }
    #[test]
    fn groups_frameworks_without_losing_names_or_versions() {
        let libraries =
            about_libraries("objc2 0.6.5;objc2-app-kit 0.3.2;objc2-foundation 0.3.2;tokio 1.54.1");
        assert_eq!(libraries.len(), 3);
        assert_eq!(libraries[0].name, "objc2");
        assert_eq!(libraries[0].version, "0.6.5");
        assert_eq!(libraries[1].name, "objc2 frameworks (2)");
        assert_eq!(libraries[1].version, "0.3.2");
        assert_eq!(libraries[1].crates, ["objc2-app-kit", "objc2-foundation"]);
        assert_eq!(libraries[2].name, "tokio");
    }

    #[test]
    fn keeps_frameworks_with_different_versions_separate() {
        let libraries = about_libraries("objc2-app-kit 0.3.2;objc2-foundation 0.4.0");
        assert_eq!(libraries.len(), 2);
        assert_eq!(libraries[0].name, "objc2-app-kit");
        assert_eq!(libraries[0].version, "0.3.2");
        assert_eq!(libraries[1].name, "objc2-foundation");
        assert_eq!(libraries[1].version, "0.4.0");
        assert!(about_libraries("").is_empty());
    }
}
