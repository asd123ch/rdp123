use super::*;
use objc2_app_kit::NSComboBox;
use rdp123_core::rdp_file::{self, Import};
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

pub(super) fn read(path: &Path) -> Result<Import, String> {
    if !path.is_file() {
        return Err("Not a regular file.".into());
    }
    let file = std::fs::File::open(path).map_err(|_| "Cannot read file. Check permissions.")?;
    let mut imported = rdp_file::import(file).map_err(|err| err.to_string())?;
    if let Some(name) = path.file_stem().and_then(|s| s.to_str()).map(str::trim) {
        if !name.is_empty() && !name.chars().any(char::is_control) {
            imported.connection.name = name.to_owned();
        }
    }
    Ok(imported)
}

#[derive(PartialEq, Eq, Hash)]
struct Destination {
    host: String,
    port: u16,
    gateway: Option<String>,
    entra: bool,
    administrative_session: bool,
    account: String,
}

fn account(c: &Connection, shared: &str) -> String {
    if c.rdp.authentication == AuthenticationMode::Password && !shared.is_empty() {
        return shared.to_owned();
    }
    match &c.domain {
        Some(domain) if !domain.is_empty() => format!("{domain}\\{}", c.username),
        _ => c.username.clone(),
    }
}

impl Destination {
    fn new(c: &Connection, shared: &str) -> Self {
        Self {
            host: c.host.to_ascii_lowercase(),
            port: c.port,
            gateway: c
                .rdp
                .gateway
                .as_ref()
                .map(|g| g.server.to_ascii_lowercase()),
            entra: c.rdp.authentication == AuthenticationMode::EntraWeb,
            administrative_session: c.rdp.administrative_session,
            account: account(c, shared).to_lowercase(),
        }
    }
}

struct Choice {
    connection: Connection,
    check: Retained<NSButton>,
    manual: Cell<Option<bool>>,
}

struct Selection {
    existing: HashSet<Destination>,
    rows: Vec<Choice>,
    group: Retained<NSComboBox>,
    user: Retained<NSTextField>,
    password: Retained<NSSecureTextField>,
    gateway: Retained<NSTextField>,
    import: Retained<NSButton>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RDP123ImportSelection"]
    #[ivars = Selection]
    struct ImportSelection;

    unsafe impl NSObjectProtocol for ImportSelection {}
    unsafe impl NSTextFieldDelegate for ImportSelection {}
    unsafe impl NSControlTextEditingDelegate for ImportSelection {
        #[unsafe(method(controlTextDidChange:))]
        fn account_changed(&self, _n: &NSNotification) {
            self.refresh(false);
        }
    }

    impl ImportSelection {
        #[unsafe(method(toggleRow:))]
        fn toggle_row(&self, sender: &NSButton) {
            if let Some(row) = self.ivars().rows.get(sender.tag() as usize) {
                row.manual.set(Some(sender.state() == NSControlStateValueOn));
            }
            self.update_count();
        }

        #[unsafe(method(selectNew:))]
        fn select_new(&self, _sender: &NSButton) {
            self.refresh(true);
        }

        #[unsafe(method(clearSelection:))]
        fn clear_selection(&self, _sender: &NSButton) {
            for row in &self.ivars().rows {
                row.manual.set(Some(false));
                row.check.setState(NSControlStateValueOff);
            }
            self.update_count();
        }
    }
);

impl ImportSelection {
    fn refresh(&self, reset: bool) {
        let state = self.ivars();
        let shared = state.user.stringValue().to_string();
        let mut seen = HashSet::new();
        for row in &state.rows {
            let c = &row.connection;
            let key = Destination::new(c, shared.trim());
            let duplicate = state.existing.contains(&key) || !seen.insert(key);
            // Editing the shared username may create duplicates, but must never select a host.
            if reset {
                row.manual.set(None);
            }
            row.check
                .setState(if row.manual.get().unwrap_or(!duplicate) {
                    NSControlStateValueOn
                } else {
                    NSControlStateValueOff
                });
            let mut title = if c.host.contains(':') {
                format!("[{}]:{}", c.host, c.port)
            } else {
                format!("{}:{}", c.host, c.port)
            };
            if let Some(gw) = &c.rdp.gateway {
                title.push_str(&format!(" via {}", gw.server));
            }
            if c.rdp.administrative_session {
                title.push_str("   ·   Admin session");
            }
            let user = account(c, shared.trim());
            if !user.is_empty() {
                title.push_str(&format!("   ·   {user}"));
            }
            if duplicate {
                title.insert_str(0, "Duplicate   ·   ");
            }
            let text = NSString::from_str(&title);
            row.check.setTitle(&text);
            row.check.setToolTip(Some(&text));
        }
        self.update_count();
    }

    fn selected(&self) -> impl Iterator<Item = &Connection> {
        self.ivars()
            .rows
            .iter()
            .filter(|r| r.check.state() == NSControlStateValueOn)
            .map(|r| &r.connection)
    }

    fn update_count(&self) {
        let state = self.ivars();
        let count = self.selected().count();
        state
            .import
            .setTitle(&NSString::from_str(&format!("Import ({count})")));
        state.import.setEnabled(count > 0);
        state
            .gateway
            .setEnabled(self.selected().any(|c| c.rdp.gateway.is_some()));
        state.password.setEnabled(
            self.selected()
                .any(|c| c.rdp.authentication == AuthenticationMode::Password),
        );
    }
}

fn detail(import: &Import) -> String {
    let opts = &import.connection.rdp;
    let mut parts = Vec::new();
    if opts.authentication == AuthenticationMode::EntraWeb {
        parts.push("Microsoft Entra".into());
    }
    parts.push(
        match opts.clipboard {
            ClipboardMode::Disabled => "Clipboard off",
            ClipboardMode::Bidirectional => "Clipboard both ways",
            ClipboardMode::LocalToRemote => "Clipboard to PC",
            ClipboardMode::RemoteToLocal => "Clipboard to Mac",
        }
        .into(),
    );
    if import.size_fallback {
        parts.push("Invalid size: Fit to window".into());
    }
    if !import.ignored.is_empty() {
        parts.push(format!("Ignored: {}", import.ignored.join(", ")));
    }
    parts.join("   ·   ")
}

impl SettingsController {
    fn import_task<T: Send + 'static>(
        &self,
        title: &str,
        work: impl FnOnce() -> T + Send + 'static,
        done: impl FnOnce(&Self, T) + 'static,
    ) {
        let mtm = self.mtm();
        let Some(window) = self.ivars().window.borrow().clone() else {
            return;
        };
        let progress = NSAlert::new(mtm);
        progress.setMessageText(&NSString::from_str(title));
        progress
            .addButtonWithTitle(&NSString::from_str("Please wait"))
            .setEnabled(false);
        progress.beginSheetModalForWindow_completionHandler(&window, None);
        let ui = dispatch2::MainThreadBound::new((self.retain(), window, progress, done), mtm);
        std::thread::spawn(move || {
            let result = work();
            dispatch2::DispatchQueue::main().exec_async(move || {
                let mtm = MainThreadMarker::new().unwrap();
                let (settings, window, progress, done) = ui.into_inner(mtm);
                window.endSheet(&progress.window());
                done(&settings, result);
            });
        });
    }

    pub(super) fn import_batch(&self, paths: Vec<PathBuf>) {
        self.import_task(
            "Reading RDP files…",
            move || {
                let mut files: Vec<_> = paths
                    .iter()
                    .map(|path| {
                        let name = path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned();
                        (name, read(path))
                    })
                    .collect();
                files.sort_by_key(|(_, file)| file.is_ok());
                files
            },
            Self::review_batch,
        );
    }

    fn review_batch(&self, files: Vec<(String, Result<Import, String>)>) {
        let mtm = self.mtm();
        let Some(store) = self.ivars().store.borrow().clone() else {
            ui::show_error(
                mtm,
                "Cannot import connections",
                "The profile store is unavailable.",
            );
            return;
        };
        let failed = files.iter().filter(|(_, file)| file.is_err()).count();
        let has_gateway = files.iter().any(|(_, file)| {
            file.as_ref()
                .is_ok_and(|i| i.connection.rdp.gateway.is_some())
        });

        let alert = NSAlert::new(mtm);
        let width = 540.;
        let available = files.len() - failed;
        let list_y = if available == 0 {
            0.
        } else if has_gateway {
            164.
        } else {
            134.
        };
        let height = (files.len() as f64 * 44.).clamp(88., 220.);
        let view = NSView::initWithFrame(
            NSView::alloc(mtm),
            rect(0., 0., width, list_y + height + 36.),
        );
        let scroll =
            NSScrollView::initWithFrame(NSScrollView::alloc(mtm), rect(0., list_y, width, height));
        scroll.setHasVerticalScroller(true);
        scroll.setBorderType(NSBorderType::BezelBorder);
        let rows = self.import_rows(&scroll, files);
        if rows.is_empty() {
            alert.setMessageText(&NSString::from_str("No connections to import"));
            alert.setInformativeText(&NSString::from_str("None of the selected files could be imported. Check the reasons below. Nothing was saved."));
            alert.setAccessoryView(Some(&scroll));
            alert
                .addButtonWithTitle(&NSString::from_str("Close"))
                .setKeyEquivalent(&NSString::from_str("\u{1b}"));
            alert.runModal();
            return;
        }
        alert.setMessageText(&NSString::from_str(&format!(
            "Review {available} available connections"
        )));
        alert.setInformativeText(&NSString::from_str(
            "Only checked connections will be imported. Verify the destinations. File signatures are not verified. Passwords in files are never imported."
        ));
        let import = alert.addButtonWithTitle(&NSString::from_str("Import Selected"));
        alert
            .addButtonWithTitle(&NSString::from_str("Cancel"))
            .setKeyEquivalent(&NSString::from_str("\u{1b}"));
        view.addSubview(&scroll);

        let fields = self.import_fields(&view, list_y, has_gateway, rows, import);
        let selection = ImportSelection::alloc(mtm).set_ivars(fields);
        let selection: Retained<ImportSelection> = unsafe { msg_send![super(selection), init] };
        let state = selection.ivars();
        for row in &state.rows {
            unsafe {
                row.check.setTarget(Some(&selection));
                row.check.setAction(Some(sel!(toggleRow:)));
            }
        }
        unsafe {
            state
                .user
                .setDelegate(Some(ProtocolObject::from_ref(&*selection)))
        };
        for (x, title, action) in [
            (0., "Select New", sel!(selectNew:)),
            (110., "Clear", sel!(clearSelection:)),
        ] {
            let button = unsafe {
                NSButton::buttonWithTitle_target_action(
                    &NSString::from_str(title),
                    Some(&selection),
                    Some(action),
                    mtm,
                )
            };
            button.setFrame(rect(x, list_y + height + 5., 104., 26.));
            view.addSubview(&button);
        }
        self.label(
            mtm,
            &view,
            rect(224., list_y + height + 5., width - 224., 22.),
            &format!("{failed} skipped   ·   Duplicates unchecked by default"),
        );
        selection.refresh(true);
        alert.setAccessoryView(Some(&view));
        self.confirm_batch(store, alert, selection);
    }

    fn confirm_batch(
        &self,
        store: ProfileStore,
        alert: Retained<NSAlert>,
        selection: Retained<ImportSelection>,
    ) {
        let state = selection.ivars();
        if alert.runModal() == 1000 {
            let selected: Vec<_> = selection.selected().cloned().collect();
            let count = selected.len();
            if count == 0 {
                return;
            }
            let password = Zeroizing::new(if state.password.isEnabled() {
                state.password.stringValue().to_string()
            } else {
                String::new()
            });
            let group = state.group.stringValue().to_string();
            let user = state.user.stringValue().to_string();
            let gateway = state.gateway.stringValue().to_string();
            let worker = store.clone();
            self.import_task(
                "Importing connections…",
                move || worker.prepare_import(selected, &group, &user, &password, &gateway),
                move |settings, batch| match batch.and_then(|batch| batch.commit()) {
                    Ok(document) => {
                        selection
                            .ivars()
                            .password
                            .setStringValue(&NSString::from_str(""));
                        let first = document.connections.len() - count;
                        let iv = settings.ivars();
                        iv.collapsed
                            .borrow_mut()
                            .remove(&document.connections[first].group);
                        *iv.document.borrow_mut() = document;
                        settings.clear_search();
                        settings.select_row(first as isize);
                    }
                    Err(error) => {
                        ui::show_error(
                            settings.mtm(),
                            "Cannot import connections",
                            &format!("{error:#}"),
                        );
                        settings.confirm_batch(store, alert, selection);
                    }
                },
            );
        } else {
            state.password.setStringValue(&NSString::from_str(""));
        }
    }

    fn import_rows(
        &self,
        scroll: &NSScrollView,
        files: Vec<(String, Result<Import, String>)>,
    ) -> Vec<Choice> {
        let mtm = self.mtm();
        let width = scroll.frame().size.width;
        let list_height = files.len() as f64 * 44.;
        let list =
            NSView::initWithFrame(NSView::alloc(mtm), rect(0., 0., width - 20., list_height));
        let mut rows = Vec::new();
        for (n, (name, file)) in files.into_iter().enumerate() {
            let y = list_height - 44. * (n + 1) as f64;
            let info = self.label(mtm, &list, rect(28., y + 2., width - 52., 18.), "");
            info.setFont(Some(&NSFont::systemFontOfSize(11.)));
            self.muted(&info);
            let description = match file {
                Ok(item) => {
                    let check = unsafe {
                        NSButton::checkboxWithTitle_target_action(
                            &NSString::from_str(""),
                            None,
                            None,
                            mtm,
                        )
                    };
                    check.setFrame(rect(8., y + 20., width - 34., 22.));
                    list.addSubview(&check);
                    let description = format!("{name}   ·   {}", detail(&item));
                    check.setTag(rows.len() as isize);
                    rows.push(Choice {
                        manual: Cell::new(None),
                        connection: item.connection,
                        check,
                    });
                    description
                }
                Err(err) => {
                    let label = self.label(
                        mtm,
                        &list,
                        rect(8., y + 20., width - 34., 22.),
                        &format!("Skipped: {name}"),
                    );
                    label.setTextColor(Some(&NSColor::systemRedColor()));
                    err
                }
            };
            let text = NSString::from_str(&description);
            info.setStringValue(&text);
            info.setToolTip(Some(&text));
        }
        scroll.setDocumentView(Some(&list));
        list.scrollPoint(CGPoint::new(0., list_height - scroll.contentSize().height));

        rows
    }

    fn import_fields(
        &self,
        view: &NSView,
        list_y: f64,
        has_gateway: bool,
        rows: Vec<Choice>,
        import: Retained<NSButton>,
    ) -> Selection {
        let mtm = self.mtm();
        let width = view.frame().size.width;
        let field = |y, title: &str| {
            let label = self.label(mtm, view, rect(0., y - 2., 124., 22.), title);
            label.setAlignment(NSTextAlignment::Right);
            rect(134., y, width - 134., 24.)
        };
        let group =
            NSComboBox::initWithFrame(NSComboBox::alloc(mtm), field(list_y - 36., "Group:"));
        group.setPlaceholderString(Some(&NSString::from_str(
            "Choose or type a group (optional)",
        )));
        let doc = self.ivars().document.borrow();
        for (name, _) in groups::sections(&doc.connections, doc.groups.iter().map(String::as_str)) {
            if !name.is_empty() {
                unsafe { group.addItemWithObjectValue(&NSString::from_str(name)) };
            }
        }
        view.addSubview(&group);
        let user = NSTextField::initWithFrame(
            NSTextField::alloc(mtm),
            field(list_y - 66., "PC username:"),
        );
        user.setPlaceholderString(Some(&NSString::from_str(
            "Keep file accounts or enter DOMAIN\\user",
        )));
        view.addSubview(&user);
        let password = NSSecureTextField::initWithFrame(
            NSSecureTextField::alloc(mtm),
            field(list_y - 96., "PC password:"),
        );
        password.setPlaceholderString(Some(&NSString::from_str(
            "Optional · Requires a PC username · Saved in Keychain",
        )));
        view.addSubview(&password);
        let gateway = NSTextField::initWithFrame(NSTextField::alloc(mtm), rect(0., 0., 0., 0.));
        if has_gateway {
            gateway.setFrame(field(38., "Gateway user:"));
            gateway.setPlaceholderString(Some(&NSString::from_str(
                "Required for selected RD Gateway connections",
            )));
            view.addSubview(&gateway);
        }
        self.help_text(mtm, view, rect(0., 0., width, 32.),
            "PC credentials replace the account on checked password connections only. They never apply to Microsoft Entra or RD Gateway sign-in.");
        let existing = doc
            .connections
            .iter()
            .filter(|c| c.kind == ConnectionKind::Rdp)
            .map(|c| Destination::new(c, ""))
            .collect();
        Selection {
            existing,
            rows,
            group,
            user,
            password,
            gateway,
            import,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filename_names_the_profile_without_changing_the_target() {
        use std::io::Write;
        let name = format!("Customer {} AS 6.2", std::process::id());
        let path = std::env::temp_dir().join(format!("{name}.rdp"));
        std::fs::File::create_new(&path)
            .unwrap()
            .write_all(b"full address:s:pc.example:3390")
            .unwrap();
        let c = read(&path).unwrap().connection;
        std::fs::remove_file(&path).unwrap();
        assert_eq!(c.name, name);
        assert_eq!((c.host.as_str(), c.port), ("pc.example", 3390));
    }

    #[test]
    fn duplicates_follow_the_effective_account_and_route() {
        let mut existing = rdp_file::new_rdp("PC.example", "alice").unwrap();
        existing.domain = Some("TEAM".into());
        let mut file = rdp_file::new_rdp("pc.example", "bob").unwrap();
        let known = HashSet::from([Destination::new(&existing, "")]);
        let duplicate = |c: &Connection| known.contains(&Destination::new(c, r"team\ALICE"));
        assert!(!known.contains(&Destination::new(&file, "")));
        assert!(duplicate(&file));
        file.rdp.administrative_session = true;
        assert!(!duplicate(&file));
        file.rdp.administrative_session = false;
        file.port = 3390;
        assert!(!duplicate(&file));
        file.port = 3389;
        file.rdp.gateway = Some(GatewaySettings {
            server: "gw.example".into(),
            ..Default::default()
        });
        assert!(!duplicate(&file));
        file.rdp.gateway = None;
        file.rdp.authentication = AuthenticationMode::EntraWeb;
        assert!(!duplicate(&file));
        assert_eq!(account(&file, "alice"), "bob");
    }
}
