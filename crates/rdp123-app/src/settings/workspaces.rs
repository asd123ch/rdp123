use super::*;
use crate::{delegate, web_auth::WebAuthController};
use dispatch2::DispatchQueue;
use objc2_app_kit::{NSMenu, NSMenuItem};
use rdp123_core::avd::{Account, Desktop, Launch, SignIn};

const LOGIN: isize = -1;
const REFRESH: isize = -2;
const REMOVE: isize = -3;
const FILE: isize = -4;
const CONNECT: isize = -5;

pub(super) struct Pane {
    pub(super) view: Retained<NSView>,
    login: Retained<NSButton>,
    refresh: Retained<NSButton>,
    remove: Retained<NSButton>,
    open: Retained<NSButton>,
    connect: Retained<NSButton>,
    picker: Retained<NSPopUpButton>,
    status: Retained<NSTextField>,
    account: RefCell<Option<Account>>,
    desktops: RefCell<Vec<Desktop>>,
    auth: RefCell<Option<Retained<WebAuthController>>>,
    busy: Cell<bool>,
    generation: Cell<u64>,
}

enum Outcome {
    SignedIn(Account),
    Desktops(Vec<Desktop>),
    Connect(Box<Launch>),
}

impl SettingsController {
    pub(super) fn build_workspaces(&self, mtm: MainThreadMarker, content: &NSView) -> Pane {
        let view = NSView::initWithFrame(NSView::alloc(mtm), rect(0., 0., W, CH));
        content.addSubview(&view);
        self.global_heading(mtm, &view, 656., "Azure Virtual Desktop (Experimental)");
        for (y, text) in [
            (627., "Sign in with your Microsoft work account to see your assigned desktops."),
            (604., "Your account is kept in memory until you remove it or quit RDP123."),
            (350., "Open a signed Azure .rdp file instead of choosing a desktop from the list."),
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
        self.global_heading(mtm, &view, 477., "Workspace desktops");
        let picker = NSPopUpButton::initWithFrame_pullsDown(
            NSPopUpButton::alloc(mtm),
            rect(42., 435., 572., 28.),
            false,
        );
        view.addSubview(&picker);
        self.global_heading(mtm, &view, 380., "Connection file");
        let pane = Pane {
            login: button(40., 556., 202., "Sign in with Microsoft…", LOGIN),
            refresh: button(250., 556., 110., "Refresh", REFRESH),
            remove: button(368., 556., 162., "Remove Account", REMOVE),
            connect: button(624., 435., 132., "Connect", CONNECT),
            open: button(40., 307., 180., "Open Azure File…", FILE),
            status: self.label(mtm, &view, rect(44., 517., W - 88., 22.), ""),
            picker,
            view,
            account: RefCell::default(),
            desktops: RefCell::default(),
            auth: RefCell::default(),
            busy: Cell::new(false),
            generation: Cell::new(0),
        };
        pane.update(false, "Not signed in.");
        pane
    }

    pub fn add_workspace_menu(&self, menu: &NSMenu) {
        let Some(pane) = self.ivars().workspaces.get() else {
            return;
        };
        let desktops = pane.desktops.borrow();
        let mut start = 0;
        for group in desktops.chunk_by(|a, b| a.workspace == b.workspace) {
            let title = NSString::from_str(&format!("Azure: {}", group[0].workspace));
            let sub = NSMenu::initWithTitle(NSMenu::alloc(self.mtm()), &title);
            let parent = NSMenuItem::new(self.mtm());
            parent.setTitle(&title);
            parent.setSubmenu(Some(&sub));
            menu.addItem(&parent);
            sub.setAutoenablesItems(false);
            for desktop in group {
                let item = NSMenuItem::new(self.mtm());
                item.setTitle(&NSString::from_str(&desktop.name));
                item.setTag(start);
                item.setEnabled(!pane.busy.get());
                unsafe {
                    item.setTarget(Some(self.any()));
                    item.setAction(Some(sel!(workspaceAction:)));
                }
                sub.addItem(&item);
                start += 1;
            }
        }
    }

    pub(super) fn handle_workspace_action(&self, tag: isize) {
        let Some(pane) = self.ivars().workspaces.get() else {
            return;
        };
        if tag == REMOVE {
            pane.generation.set(pane.generation.get() + 1);
            if let Some(auth) = pane.auth.take() {
                auth.cancel();
            }
            pane.account.take();
            pane.set_desktops(Vec::new());
            pane.update(false, "Not signed in.");
            return;
        }
        if pane.busy.get() {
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
            if auth.show(mtm, &url).is_err() {
                pane.update(false, "Could not open Microsoft sign-in.");
                return;
            }
            pane.auth.replace(Some(auth));
            pane.work("Waiting for Microsoft sign-in…", async move {
                let result = tokio::time::timeout(std::time::Duration::from_secs(600), rx)
                    .await
                    .map_err(|_| "Sign-in timed out.")?
                    .map_err(|_| "Sign-in closed.")??;
                sign_in
                    .finish(result)
                    .await
                    .map(Outcome::SignedIn)
                    .map_err(|e| e.to_string())
            });
            return;
        }
        let Some(account) = pane.account.borrow().clone() else {
            return;
        };
        match tag {
            REFRESH => pane.work("Loading workspaces…", async move {
                account
                    .desktops()
                    .await
                    .map(Outcome::Desktops)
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
            _ => {
                let index = if tag == CONNECT {
                    pane.picker.indexOfSelectedItem()
                } else {
                    tag
                };
                let Some(desktop) = pane.desktops.borrow().get(index as usize).cloned() else {
                    return;
                };
                pane.work("Preparing desktop…", async move {
                    account
                        .launch(desktop)
                        .await
                        .map(|l| Outcome::Connect(Box::new(l)))
                        .map_err(|e| e.to_string())
                });
            }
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
            Ok(Outcome::SignedIn(account)) => {
                pane.account.replace(Some(account));
                pane.update(false, "Signed in.");
                self.handle_workspace_action(REFRESH);
            }
            Ok(Outcome::Desktops(desktops)) => {
                let count = desktops.len();
                pane.set_desktops(desktops);
                pane.update(false, &format!("Signed in. Available desktops: {count}."));
            }
            Ok(Outcome::Connect(launch)) => {
                pane.update(false, "Signed in.");
                delegate::launch_desktop(*launch);
            }
            Err(message) => {
                pane.update(false, "Could not complete the last request.");
                ui::show_error(self.mtm(), "Azure Virtual Desktop", &message);
            }
        }
    }
}

impl Pane {
    fn update(&self, busy: bool, status: &str) {
        self.busy.set(busy);
        self.status.setStringValue(&NSString::from_str(status));
        let signed_in = self.account.borrow().is_some();
        self.login.setEnabled(!busy && !signed_in);
        self.remove.setEnabled(signed_in);
        self.refresh.setEnabled(signed_in && !busy);
        self.open.setEnabled(signed_in && !busy);
        let available = !busy && !self.desktops.borrow().is_empty();
        self.picker.setEnabled(available);
        self.connect.setEnabled(available);
    }

    fn set_desktops(&self, desktops: Vec<Desktop>) {
        self.picker.removeAllItems();
        for desktop in &desktops {
            // AppKit drops duplicate titles added through addItemWithTitle.
            let item = NSMenuItem::new(self.picker.mtm());
            item.setTitle(&NSString::from_str(&format!(
                "{} / {}",
                desktop.workspace, desktop.name
            )));
            self.picker.menu().unwrap().addItem(&item);
        }
        if !desktops.is_empty() {
            self.picker.selectItemAtIndex(0);
        }
        self.desktops.replace(desktops);
    }

    fn work(
        &self,
        status: &str,
        future: impl std::future::Future<Output = Result<Outcome, String>> + Send + 'static,
    ) {
        self.update(true, status);
        let generation = self.generation.get();
        std::thread::spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| "Cannot start the workspace worker.".to_owned())
                .and_then(|runtime| runtime.block_on(future));
            DispatchQueue::main().exec_async(move || {
                if let Some(settings) = delegate::current_settings() {
                    settings.completed(generation, result);
                }
            });
        });
    }
}
