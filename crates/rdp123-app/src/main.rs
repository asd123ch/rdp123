//! RDP123 — a minimal menu-bar RDP client for macOS.

mod delegate;
mod file_pasteboard;
mod groups;
mod login_item;
mod settings;
mod ui;
mod updates;
mod view;
mod web_auth;
mod window;

use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, rc::Retained, ClassType, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate, NSEvent, NSEventMask,
    NSEventTrackingRunLoopMode, NSEventType,
};
use objc2_foundation::{NSDate, NSRunLoopMode};

use delegate::AppDelegate;

define_class!(
    #[unsafe(super(NSApplication))]
    #[thread_kind = MainThreadOnly]
    #[name = "RDP123Application"]
    struct Application;

    impl Application {
        // NSMenu tracks keys before the field editor, bypassing local event monitors.
        // Never let both the menu and the search field advance the selection.
        #[unsafe(method_id(nextEventMatchingMask:untilDate:inMode:dequeue:))]
        fn next_event(
            &self, mask: NSEventMask, until: Option<&NSDate>, mode: &NSRunLoopMode, dequeue: bool,
        ) -> Option<Retained<NSEvent>> {
            let event: Option<Retained<NSEvent>> = unsafe {
                msg_send![super(self), nextEventMatchingMask: mask, untilDate: until, inMode: mode, dequeue: dequeue]
            };
            event.filter(|e| {
                !(dequeue && e.r#type() == NSEventType::KeyDown
                    && mode == unsafe { NSEventTrackingRunLoopMode }
                    && delegate::handle_menu_key(e))
            })
        }
    }
);

fn main() {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some(file_pasteboard::FLAG) {
        file_pasteboard::serve(args);
        return;
    }
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let mtm = MainThreadMarker::new().expect("main() must run on the main thread");
    let app: Retained<NSApplication> =
        unsafe { msg_send![Application::class(), sharedApplication] };
    // Menu-bar resident: no Dock icon, no main menu bar.
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let delegate = AppDelegate::new(mtm);
    let proto: &ProtocolObject<dyn NSApplicationDelegate> = ProtocolObject::from_ref(&*delegate);
    app.setDelegate(Some(proto));

    app.run();
    drop(delegate);
}
