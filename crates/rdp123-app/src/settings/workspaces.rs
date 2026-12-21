use super::*;
use crate::{delegate, web_auth::WebAuthController};
use dispatch2::DispatchQueue;
use objc2_app_kit::{NSMenu, NSMenuItem};
use rdp123_core::avd::{Account, Desktop, Launch, SignIn, WorkspaceListing};

const LOGIN: isize = -1;
const REFRESH: isize = -2;
const REMOVE: isize = -3;
const FILE: isize = -4;
const CONNECT: isize = -5;
const SHOW_LOGIN: isize = -6;
const SELECT_ACCOUNT: isize = -7;
const SIGN_IN: &str = "Add Account…";
const SHOW_SIGN_IN: &str = "Show Microsoft Sign-In";

struct WorkspaceAccount {
    account: Account,
    label: String,
    desktops: Vec<Desktop>,
    // None while startup discovery is pending.
    empty_message: Option<&'static str>,
    first_tag: usize,
}

pub(super) struct Pane {
    pub(super) view: Retained<NSView>,
    login: Retained<NSButton>,
    remember: Retained<NSButton>,
    refresh: Retained<NSButton>,
    remove: Retained<NSButton>,
    open: Retained<NSButton>,
    connect: Retained<NSButton>,
    picker: Retained<NSPopUpButton>,
    status: Retained<NSTextField>,
    account_picker: Retained<NSPopUpButton>,
    accounts: RefCell<Vec<WorkspaceAccount>>,
    next_tag: Cell<usize>,
    auth: RefCell<Option<Retained<WebAuthController>>>,
    busy: Cell<bool>,
    generation: Cell<u64>,
}

enum Outcome {
    Restored(Vec<Account>, bool),
    Removed(usize),
    SignedIn(Account),
    Listing(usize, WorkspaceListing),
    Connect(Box<Launch>),
}

impl SettingsController {
    pub(super) fn workspace_pane(&self) -> &Pane {
        self.ivars()
            .workspaces
            .get_or_init(|| self.build_workspaces(self.mtm()))
    }

    pub fn restore_workspaces(&self) {
        self.workspace_pane().work("Checking Keychain…", async {
            let Ok(results) = Account::remembered() else {
                return Ok(Outcome::Restored(Vec::new(), true));
            };
            let failed = results.iter().any(Result::is_err);
            Ok(Outcome::Restored(
                results.into_iter().flatten().collect(),
                failed,
            ))
        });
    }

    fn build_workspaces(&self, mtm: MainThreadMarker) -> Pane {
        let view = NSView::initWithFrame(NSView::alloc(mtm), rect(0., 0., W, CH));
        self.global_heading(mtm, &view, 656., "Azure Virtual Desktop (Experimental)");
        for (y, text) in [
            (623., "Add a Microsoft work account to browse desktops. Remove Account also deletes its saved sign-in."),
            (340., "Open a signed Azure .rdp file with the selected account."),
            (225., "This preview supports full desktops with Microsoft Entra sign-in in Azure Public Cloud."),
            (202., "RemoteApps, clipboard, file transfer, audio and automatic reconnect are not available here."),
        ] {
            self.muted(&self.label(mtm, &view, rect(44., y, W-88., 20.), text));
        }
        let button = |x, y, width, title: &str, tag| {
            let button = self.button_ret(
                mtm,
                &view,
                rect(x, y, width, 28.),
                title,
                sel!(workspaceAction:),
            );
            button.setTag(tag);
            button
        };
        let popup = |x, y, width| {
            let picker = NSPopUpButton::initWithFrame_pullsDown(
                NSPopUpButton::alloc(mtm),
                rect(x, y, width, 28.),
                false,
            );
            view.addSubview(&picker);
            picker
        };
        self.label(mtm, &view, rect(44., 580., 72., 20.), "Account:");
        let account_picker = popup(112., 576., 480.);
        account_picker.setTag(SELECT_ACCOUNT);
        unsafe {
            account_picker.setTarget(Some(self.any()));
            account_picker.setAction(Some(sel!(workspaceAction:)));
        }
        self.global_heading(mtm, &view, 459., "Workspace desktops");
        let picker = popup(42., 416., 572.);
        self.global_heading(mtm, &view, 370., "Connection file");
        let remember = unsafe {
            NSButton::checkboxWithTitle_target_action(
                &NSString::from_str("Remember new accounts in Keychain"),
                None,
                None,
                mtm,
            )
        };
        remember.setFrame(rect(492., 535., 278., 28.));
        remember.setState(NSControlStateValueOn);
        view.addSubview(&remember);
        let pane = Pane {
            remember,
            login: button(110., 535., 202., SIGN_IN, LOGIN),
            refresh: button(600., 576., 158., "Refresh", REFRESH),
            remove: button(320., 535., 162., "Remove Account", REMOVE),
            connect: button(624., 416., 132., "Connect", CONNECT),
            open: button(40., 297., 180., "Open Azure File…", FILE),
            status: self.label(mtm, &view, rect(44., 495., W - 88., 22.), ""),
            picker,
            view,
            account_picker,
            accounts: RefCell::default(),
            next_tag: Cell::new(0),
            auth: RefCell::default(),
            busy: Cell::new(false),
            generation: Cell::new(0),
        };
        pane.update(false, "Not signed in.");
        pane
    }

    pub fn add_sign_in_menu(&self, menu: &NSMenu) {
        if self
            .ivars()
            .workspaces
            .get()
            .and_then(Pane::pending_auth)
            .is_some()
        {
            let item = self.list_action(menu, SHOW_SIGN_IN, sel!(workspaceAction:));
            item.setTag(SHOW_LOGIN);
        }
    }

    pub fn add_workspace_menu(&self, menu: &NSMenu) {
        let Some(pane) = self.ivars().workspaces.get() else {
            return;
        };
        let accounts = pane.accounts.borrow();
        if accounts.is_empty() {
            return;
        }
        let submenu = |parent: &NSMenu, label: &str| {
            let title = NSString::from_str(label);
            let sub = NSMenu::initWithTitle(NSMenu::alloc(self.mtm()), &title);
            let item = NSMenuItem::new(self.mtm());
            item.setTitle(&title);
            item.setSubmenu(Some(&sub));
            parent.addItem(&item);
            sub.setAutoenablesItems(false);
            sub
        };
        let azure = submenu(menu, "Azure Virtual Desktop");
        for entry in accounts.iter() {
            let account = submenu(&azure, &entry.label);
            if entry.desktops.is_empty() {
                let empty = NSMenuItem::new(self.mtm());
                empty.setTitle(&NSString::from_str(
                    entry.empty_message.unwrap_or("Loading workspaces…"),
                ));
                empty.setEnabled(false);
                account.addItem(&empty);
            }
            let mut tag = entry.first_tag;
            for group in entry.desktops.chunk_by(|a, b| a.workspace == b.workspace) {
                let workspace = submenu(&account, &group[0].workspace);
                for desktop in group {
                    let item = self.list_action(&workspace, &desktop.name, sel!(workspaceAction:));
                    item.setTag(tag as isize);
                    item.setEnabled(!pane.busy.get());
                    tag += 1;
                }
            }
        }
    }

    pub(super) fn handle_workspace_action(&self, tag: isize) {
        let Some(pane) = self.ivars().workspaces.get() else {
            return;
        };
        if tag == SHOW_LOGIN {
            if let Some(auth) = pane.pending_auth() {
                auth.bring_to_front();
            }
            return;
        }
        if pane.busy.get() {
            return;
        }
        let selected = pane.account_picker.indexOfSelectedItem();
        if tag == SELECT_ACCOUNT {
            pane.show_selected();
            return;
        }
        if tag == REMOVE {
            let Some(account) = pane
                .accounts
                .borrow()
                .get(selected as usize)
                .map(|a| a.account.clone())
            else {
                return;
            };
            pane.work("Removing account…", async move {
                account.forget().await.map_err(|e| e.to_string())?;
                Ok(Outcome::Removed(selected as usize))
            });
            return;
        }
        let mtm = self.mtm();
        NSApplication::sharedApplication(mtm).activate();
        if tag == LOGIN {
            let Ok((sign_in, url, redirect)) = SignIn::begin() else {
                pane.update(false, "Could not start Microsoft sign-in.");
                return;
            };
            let (tx, rx) = tokio::sync::oneshot::channel();
            let auth = WebAuthController::new(mtm, redirect, tx);
            if auth.show_workspace(mtm, &url).is_err() {
                pane.update(false, "Could not open Microsoft sign-in.");
                return;
            }
            pane.auth.replace(Some(auth));
            let remember = pane.remember.state() == NSControlStateValueOn;
            let generation = pane.generation.get();
            pane.work("Waiting for Microsoft sign-in…", async move {
                let result = tokio::time::timeout(std::time::Duration::from_secs(600), rx)
                    .await
                    .map_err(|_| "Sign-in timed out.")?
                    .map_err(|_| "Sign-in closed.")??;
                DispatchQueue::main().exec_async(move || {
                    let Some(settings) = delegate::current_settings() else {
                        return;
                    };
                    let Some(pane) = settings.ivars().workspaces.get() else {
                        return;
                    };
                    if pane.generation.get() == generation {
                        pane.update(true, "Completing Microsoft sign-in…");
                    }
                });
                sign_in
                    .finish(result, remember)
                    .await
                    .map(Outcome::SignedIn)
                    .map_err(|e| e.to_string())
            });
            return;
        }
        if tag == CONNECT || tag >= 0 {
            let Some(desktop) = pane.desktop(tag) else {
                return;
            };
            pane.work("Preparing desktop…", async move {
                desktop
                    .launch()
                    .await
                    .map(|l| Outcome::Connect(Box::new(l)))
                    .map_err(|e| e.to_string())
            });
            return;
        }
        let index = selected as usize;
        let Some(account) = pane.accounts.borrow().get(index).map(|a| a.account.clone()) else {
            return;
        };
        match tag {
            REFRESH => pane.work("Loading workspaces…", async move {
                account
                    .workspace_listing()
                    .await
                    .map(|listing| Outcome::Listing(index, listing))
                    .map_err(|e| e.to_string())
            }),
            FILE => {
                let panel = NSOpenPanel::openPanel(mtm);
                #[allow(deprecated)]
                panel.setAllowedFileTypes(Some(&NSArray::from_slice(&[
                    objc2_foundation::ns_string!("rdp"),
                ])));
                if panel.runModal() != NSModalResponseOK {
                    return;
                }
                let Some(path) = panel.URL().and_then(|url| url.to_file_path()) else {
                    return;
                };
                if !path.is_file() {
                    return;
                }
                pane.work("Checking desktop signature…", async move {
                    let file = std::fs::File::open(path)
                        .map_err(|_| "Cannot read Azure connection file.")?;
                    account
                        .open_file(file)
                        .map(|l| Outcome::Connect(Box::new(l)))
                        .map_err(|e| e.to_string())
                });
            }
            _ => {}
        }
    }

    fn completed(&self, generation: u64, result: Result<Outcome, String>) {
        let Some(pane) = self.ivars().workspaces.get() else {
            return;
        };
        if generation != pane.generation.get() {
            return;
        }
        if let Some(auth) = pane.auth.take() {
            auth.cancel();
        }
        match result {
            Ok(Outcome::Restored(accounts, failed)) => {
                for account in accounts {
                    pane.add_account(account.clone(), true);
                    pane.load_saved(account);
                }
                if pane.account_picker.numberOfItems() > 0 {
                    pane.account_picker.selectItemAtIndex(0);
                }
                pane.show_selected();
                if failed {
                    let warning = self.label(self.mtm(), &pane.view, rect(44., 258., W - 88., 22.),
                        "Some accounts could not be restored. Check Keychain access and restart RDP123.");
                    warning.setTextColor(Some(&NSColor::systemRedColor()));
                }
            }
            Ok(Outcome::Removed(index)) => {
                pane.generation.set(pane.generation.get() + 1);
                pane.accounts.borrow_mut().remove(index);
                pane.account_picker.removeItemAtIndex(index as isize);
                let count = pane.account_picker.numberOfItems();
                if count > 0 {
                    pane.account_picker
                        .selectItemAtIndex((index as isize).min(count - 1));
                }
                pane.show_selected();
            }
            Ok(Outcome::SignedIn(account)) => {
                pane.add_account(account, false);
                self.handle_workspace_action(REFRESH);
            }
            Ok(Outcome::Listing(index, listing)) => {
                pane.set_listing(index, Some(listing));
                pane.show_selected();
            }
            Ok(Outcome::Connect(launch)) => {
                pane.update(false, "Signed in.");
                delegate::launch_desktop(*launch);
            }
            Err(message) => {
                pane.show_selected();
                ui::show_error(self.mtm(), "Azure Virtual Desktop", &message);
            }
        }
    }
}

impl Pane {
    fn set_listing(&self, index: usize, listing: Option<WorkspaceListing>) {
        let (desktops, empty_message) = match listing {
            Some(WorkspaceListing::NoWorkspaces) => {
                (Vec::new(), "Signed in. No workspaces assigned.")
            }
            Some(WorkspaceListing::Desktops(items)) => (items, "Signed in. No desktops available."),
            None => (
                Vec::new(),
                "Could not load desktops. Use Refresh in Workspaces",
            ),
        };
        // Never reuse a menu tag after refresh or removal.
        let mut accounts = self.accounts.borrow_mut();
        let entry = &mut accounts[index];
        entry.first_tag = self.next_tag.get();
        self.next_tag.set(entry.first_tag + desktops.len());
        entry.desktops = desktops;
        entry.empty_message = Some(empty_message);
    }

    fn load_saved(&self, account: Account) {
        std::thread::spawn(move || {
            let listing =
                run_worker(async { account.workspace_listing().await.map_err(|e| e.to_string()) })
                    .ok();
            DispatchQueue::main().exec_async(move || {
                let Some(settings) = delegate::current_settings() else {
                    return;
                };
                let pane = settings.workspace_pane();
                let index =
                    pane.accounts.borrow().iter().position(|a| {
                        a.account.same_session(&account) && a.empty_message.is_none()
                    });
                if let Some(index) = index {
                    pane.set_listing(index, listing);
                    if !pane.busy.get()
                        && pane.account_picker.indexOfSelectedItem() == index as isize
                    {
                        pane.show_selected();
                    }
                }
            });
        });
    }

    fn desktop(&self, tag: isize) -> Option<Desktop> {
        let accounts = self.accounts.borrow();
        if tag == CONNECT {
            let account = accounts.get(self.account_picker.indexOfSelectedItem() as usize)?;
            return account
                .desktops
                .get(self.picker.indexOfSelectedItem() as usize)
                .cloned();
        }
        accounts.iter().find_map(|a| {
            let index = (tag as usize).checked_sub(a.first_tag)?;
            a.desktops.get(index).cloned()
        })
    }

    fn pending_auth(&self) -> Option<Retained<WebAuthController>> {
        self.auth
            .borrow()
            .as_ref()
            .filter(|auth| auth.is_pending())
            .cloned()
    }

    fn update(&self, busy: bool, status: &str) {
        self.busy.set(busy);
        self.status.setStringValue(&NSString::from_str(status));
        let signed_in = self.account_picker.indexOfSelectedItem() >= 0;
        self.account_picker.setEnabled(signed_in && !busy);
        let pending = self.pending_auth().is_some();
        self.login.setTitle(&NSString::from_str(if pending {
            SHOW_SIGN_IN
        } else {
            SIGN_IN
        }));
        self.login.setTag(if pending { SHOW_LOGIN } else { LOGIN });
        self.login.setEnabled(pending || !busy);
        self.remember.setEnabled(!busy);
        self.remove.setEnabled(signed_in && !busy);
        let loading = self
            .accounts
            .borrow()
            .get(self.account_picker.indexOfSelectedItem() as usize)
            .is_some_and(|a| a.empty_message.is_none());
        self.refresh.setEnabled(signed_in && !busy && !loading);
        self.open.setEnabled(signed_in && !busy);
        let available = !busy && self.picker.indexOfSelectedItem() >= 0;
        self.picker.setEnabled(available);
        self.connect.setEnabled(available);
    }

    fn add_account(&self, account: Account, restoring: bool) {
        let mut accounts = self.accounts.borrow_mut();
        let base = account.label().unwrap_or("Microsoft account");
        let mut label = base.to_owned();
        let mut suffix = 2;
        while accounts.iter().any(|a| a.label == label) {
            label = format!("{base} ({suffix})");
            suffix += 1;
        }
        self.account_picker
            .addItemWithTitle(&NSString::from_str(&label));
        self.account_picker
            .selectItemAtIndex(accounts.len() as isize);
        accounts.push(WorkspaceAccount {
            account,
            label,
            desktops: Vec::new(),
            empty_message: (!restoring).then_some("Select Refresh to load workspaces."),
            first_tag: 0,
        });
        drop(accounts);
        self.show_selected();
    }

    fn show_selected(&self) {
        self.picker.removeAllItems();
        let accounts = self.accounts.borrow();
        let Some(entry) = accounts.get(self.account_picker.indexOfSelectedItem() as usize) else {
            self.update(false, "Not signed in.");
            return;
        };
        for desktop in &entry.desktops {
            // AppKit drops duplicate titles added through addItemWithTitle.
            let item = NSMenuItem::new(self.picker.mtm());
            item.setTitle(&NSString::from_str(&format!(
                "{} / {}",
                desktop.workspace, desktop.name
            )));
            self.picker.menu().unwrap().addItem(&item);
        }
        if entry.desktops.is_empty() {
            self.update(false, entry.empty_message.unwrap_or("Loading workspaces…"));
        } else {
            self.picker.selectItemAtIndex(0);
            self.update(
                false,
                &format!("Signed in. Available desktops: {}.", entry.desktops.len()),
            );
        }
    }

    fn work(
        &self,
        status: &str,
        future: impl std::future::Future<Output = Result<Outcome, String>> + Send + 'static,
    ) {
        self.update(true, status);
        let generation = self.generation.get();
        std::thread::spawn(move || {
            let result = run_worker(future);
            DispatchQueue::main().exec_async(move || {
                if let Some(settings) = delegate::current_settings() {
                    settings.completed(generation, result);
                }
            });
        });
    }
}

fn run_worker<T>(
    future: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "Cannot start the workspace worker.".to_owned())?
        .block_on(future)
}
