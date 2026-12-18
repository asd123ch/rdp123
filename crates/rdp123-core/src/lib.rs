//! Core, UI-independent building blocks for the RDP123 client.
//!
//! Everything here is testable without AppKit: profile storage, Keychain
//! access, the RDP session engine, input mapping and the shared framebuffer.
//! The `rdp123-app` crate provides the macOS front-end on top.

pub mod audio;
pub mod avd;
pub mod framebuffer;
pub mod gfx;
pub mod keymap;
pub mod profile;
pub mod rdp_file;
mod rdsaad;
pub mod secrets;
pub mod session;
pub mod terminal;
mod tls;
pub mod update;
#[cfg(target_os = "macos")]
mod videotoolbox;
pub mod wol;

const BETA_DIAGNOSTICS: bool = !env!("CARGO_PKG_VERSION_PRE").is_empty();

pub use framebuffer::SharedFramebuffer;
pub use profile::{
    AudioMode, AuthenticationMode, ClipboardMode, ColorQuality, Connection, ConnectionKind,
    Document, GatewaySettings, GraphicsMode, PasswordPolicy, ProfileStore, RdpOptions,
    ResolutionMode, ScalingLevel, Settings, TerminalKind,
};
pub use rdsaad::known_entra_reason;
pub use session::{
    spawn as spawn_session, InputEvent, PointerButton, SessionCommand, SessionConfig, SessionEvent,
    SessionHandle, REMOTE_ENDED,
};
