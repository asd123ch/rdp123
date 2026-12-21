//! Connection profiles and their on-disk store.
//!
//! Profiles live in a single JSON file under the app's config directory.
//! Passwords are NEVER stored here — only in the macOS Keychain (see
//! [`crate::secrets`]). The file is safe to hand-edit.

use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::net::IpAddr;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const QUALIFIER: &str = "ch";
const ORG: &str = "asd123";
/// Organization used by builds before the bundle-identifier change; an
/// existing connections file there is moved over on first start.
const LEGACY_ORG: &str = "rdp123";
const APP: &str = "RDP123";
const DOCUMENT_VERSION: u32 = 1;
const MAX_RECONNECTS_PER_MINUTE: u32 = 60;
pub(crate) const MIN_REMOTE_DIMENSION: u16 = 200;
pub(crate) const MAX_REMOTE_DIMENSION: u16 = 8192;

pub(crate) fn valid_resolution((width, height): (u16, u16)) -> bool {
    let supported = MIN_REMOTE_DIMENSION..=MAX_REMOTE_DIMENSION;
    supported.contains(&width) && supported.contains(&height)
}

/// The kind of remote a profile connects to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionKind {
    Rdp,
    Ssh,
}

/// A single saved connection.
/// Colour depth of the remote session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ColorQuality {
    #[default]
    High32,
    Medium16,
}

impl ColorQuality {
    pub fn bits(self) -> u32 {
        match self {
            Self::High32 => 32,
            Self::Medium16 => 16,
        }
    }
}

/// Clipboard sharing direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ClipboardMode {
    #[default]
    Bidirectional,
    Disabled,
    LocalToRemote,
    RemoteToLocal,
}

impl ClipboardMode {
    pub fn enabled(self) -> bool {
        self != Self::Disabled
    }
    pub fn allow_remote_to_local(self) -> bool {
        matches!(self, Self::Bidirectional | Self::RemoteToLocal)
    }
    pub fn allow_local_to_remote(self) -> bool {
        matches!(self, Self::Bidirectional | Self::LocalToRemote)
    }
}

/// Where remote audio is played.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum AudioMode {
    /// Redirect to this Mac (RDPSND channel + local playback).
    #[default]
    ThisComputer,
    /// Tell the server to discard audio entirely.
    Never,
    /// Best effort: don't redirect and don't suppress. True console audio
    /// (INFO_REMOTECONSOLEAUDIO) is not exposed by IronRDP.
    RemoteComputer,
}

/// Which graphics pipeline to request from the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum GraphicsMode {
    /// RDP Graphics Pipeline (EGFX): H.264/AVC420/AVC444 and RemoteFX Progressive.
    /// Still experimental: rare compositing artifacts remain.
    Egfx,
    /// Legacy bitmap updates. Default until EGFX is artifact-free.
    #[default]
    Classic,
}

/// Desktop scaling (DPI) level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ScalingLevel {
    #[default]
    Auto,
    Percent100,
    Percent140,
    Percent180,
    Percent200,
}

impl ScalingLevel {
    /// Explicit percentage, or `None` to follow the display (Retina => 200).
    pub fn percent(self) -> Option<u32> {
        match self {
            Self::Auto => None,
            Self::Percent100 => Some(100),
            Self::Percent140 => Some(140),
            Self::Percent180 => Some(180),
            Self::Percent200 => Some(200),
        }
    }
}

/// How the remote resolution is chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ResolutionMode {
    #[default]
    FitToWindow,
    Fixed,
}

/// Password handling for a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum PasswordPolicy {
    #[default]
    Remember,
    AlwaysAsk,
}

/// Authentication protocol used for an RDP connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum AuthenticationMode {
    /// Network Level Authentication using the saved or prompted password.
    #[default]
    Password,
    /// Microsoft Entra web authentication (`enablerdsaadauth:i:1`).
    EntraWeb,
}

impl AuthenticationMode {
    /// Validate before connecting, not when loading incomplete saved profiles.
    pub fn validate_username(self, username: &str) -> Result<()> {
        if self == Self::Password && username.trim().is_empty() {
            bail!("Enter a username for this connection.");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GatewaySettings {
    pub server: String,
    pub use_pc_credentials: bool,
    pub username: String,
    pub password_policy: PasswordPolicy,
}

impl Default for GatewaySettings {
    fn default() -> Self {
        Self {
            server: String::new(),
            use_pc_credentials: false,
            username: String::new(),
            password_policy: PasswordPolicy::AlwaysAsk,
        }
    }
}

impl GatewaySettings {
    /// Bind saved credentials to their recipient, even if a profile is retargeted.
    pub fn keychain_account(&self, connection_id: &str) -> String {
        format!(
            "{}:{connection_id}:{}:{}:{}",
            connection_id.len(),
            self.server.len(),
            self.server,
            self.username
        )
    }

    fn validate(&self, auth: AuthenticationMode) -> Result<()> {
        parse_gateway_endpoint(&self.server)?;
        if self.use_pc_credentials {
            if auth != AuthenticationMode::Password {
                bail!(
                    "Use separate RD Gateway credentials with Microsoft Entra web authentication."
                );
            }
        } else {
            validate_label("RD Gateway username", &self.username)?;
        }
        Ok(())
    }
}

pub(crate) fn parse_gateway_endpoint(endpoint: &str) -> Result<(&str, u16)> {
    parse_endpoint(endpoint, 443)
}

pub(crate) fn parse_endpoint(endpoint: &str, default_port: u16) -> Result<(&str, u16)> {
    let invalid = || {
        anyhow::anyhow!(
            "Enter an RD Gateway hostname and optional port, for example gateway.example.com:443."
        )
    };
    let (host, port) = if let Some(v6) = endpoint.strip_prefix('[') {
        let (addr, rest) = v6.split_once(']').ok_or_else(invalid)?;
        addr.parse::<std::net::Ipv6Addr>().map_err(|_| invalid())?;
        (
            addr,
            if rest.is_empty() {
                None
            } else {
                Some(rest.strip_prefix(':').ok_or_else(invalid)?)
            },
        )
    } else {
        let (host, port) = endpoint
            .split_once(':')
            .map_or((endpoint, None), |(h, p)| (h, Some(p)));
        if host.len() > 253
            || !host.trim_end_matches('.').split('.').all(|s| {
                !s.is_empty()
                    && s.len() <= 63
                    && !s.starts_with('-')
                    && !s.ends_with('-')
                    && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
            || host.ends_with("..")
        {
            return Err(invalid());
        }
        (host, port)
    };
    let port = match port {
        None => default_port,
        Some(p) if p.bytes().all(|b| b.is_ascii_digit()) => p
            .parse::<u16>()
            .ok()
            .filter(|v| *v != 0)
            .ok_or_else(invalid)?,
        _ => return Err(invalid()),
    };
    Ok((host, port))
}

fn default_true() -> bool {
    true
}
fn default_reconnect_rate() -> u32 {
    6
}

/// RDP-specific options (ignored for SSH connections).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RdpOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<GatewaySettings>,
    /// Password/CredSSP or Microsoft Entra web authentication.
    #[serde(default)]
    pub authentication: AuthenticationMode,
    #[serde(default)]
    pub color_quality: ColorQuality,
    /// FastPath transport compression (RDP 6.1 XCRUSH), independent of the
    /// selected graphics codec.
    #[serde(default = "default_true")]
    pub compression: bool,
    #[serde(default)]
    pub clipboard: ClipboardMode,
    /// Where remote audio plays.
    #[serde(default)]
    pub audio: AudioMode,
    /// Graphics pipeline (EGFX or legacy bitmap updates).
    #[serde(default)]
    pub graphics: GraphicsMode,
    #[serde(default)]
    pub scaling: ScalingLevel,
    #[serde(default)]
    pub resolution_mode: ResolutionMode,
    /// For `ResolutionMode::Fixed`: (width, height) in logical pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<(u16, u16)>,
    #[serde(default)]
    pub fullscreen: bool,
    #[serde(default)]
    pub administrative_session: bool,
    #[serde(default)]
    pub reconnect: bool,
    #[serde(default = "default_reconnect_rate")]
    pub reconnect_per_minute: u32,
    #[serde(default)]
    pub password_policy: PasswordPolicy,
    /// Restore the last window size on the next connect (fit-to-window only).
    #[serde(default = "default_true")]
    pub remember_size: bool,
    /// Wake-on-LAN: MAC address of the host. When set, a magic packet is
    /// broadcast before connecting and the initial retry window is extended
    /// so the machine has time to wake up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_mac: Option<String>,
    /// Keep the remote session awake: while idle, tap an invisible F15 key so
    /// idle-disconnect policies and the remote lock screen never trigger. Off
    /// by default because it also prevents the host from auto-locking.
    #[serde(default)]
    pub keep_alive: bool,
    /// Last window content size in points, saved when a session closes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_window_size: Option<(u16, u16)>,
}

impl Default for RdpOptions {
    fn default() -> Self {
        Self {
            gateway: None,
            authentication: AuthenticationMode::default(),
            color_quality: ColorQuality::default(),
            compression: true,
            clipboard: ClipboardMode::default(),
            audio: AudioMode::default(),
            graphics: GraphicsMode::default(),
            scaling: ScalingLevel::default(),
            resolution_mode: ResolutionMode::default(),
            resolution: None,
            fullscreen: false,
            administrative_session: false,
            reconnect: false,
            reconnect_per_minute: default_reconnect_rate(),
            password_policy: PasswordPolicy::default(),
            remember_size: true,
            wake_mac: None,
            keep_alive: false,
            last_window_size: None,
        }
    }
}

/// A single saved connection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Connection {
    /// Stable identifier, also used as the Keychain account name.
    #[serde(default = "new_id")]
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub group: String,
    pub kind: ConnectionKind,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// RDP only: pinned SHA-256 of the server's public key (trust-on-first-use).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert_fingerprint: Option<String>,
    /// RDP-specific options.
    #[serde(default)]
    pub rdp: RdpOptions,
}

impl Connection {
    pub fn default_port(kind: ConnectionKind) -> u16 {
        match kind {
            ConnectionKind::Rdp => 3389,
            ConnectionKind::Ssh => 22,
        }
    }

    /// A fresh connection with a generated id and sensible defaults.
    pub fn new(name: impl Into<String>, kind: ConnectionKind) -> Self {
        Self {
            id: new_id(),
            name: name.into(),
            group: String::new(),
            kind,
            host: String::new(),
            port: Self::default_port(kind),
            username: String::new(),
            domain: None,
            cert_fingerprint: None,
            rdp: RdpOptions::default(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        validate_label("connection id", &self.id)?;
        validate_label("connection name", &self.name)?;
        if !self.group.is_empty() {
            validate_label("group name", &self.group)?;
        }
        validate_host(&self.host)?;
        if self.kind == ConnectionKind::Rdp {
            if let Some(gateway) = &self.rdp.gateway {
                gateway.validate(self.rdp.authentication)?;
            }
        }
        if self.port == 0 {
            bail!("port must be between 1 and 65535");
        }
        if self.username.chars().any(char::is_control) {
            bail!("username must not contain control characters");
        }
        if self
            .domain
            .as_deref()
            .is_some_and(|domain| domain.chars().any(char::is_control))
        {
            bail!("domain must not contain control characters");
        }
        if self.kind == ConnectionKind::Rdp
            && self.rdp.authentication == AuthenticationMode::EntraWeb
            && is_ip_address(&self.host)
        {
            bail!("Microsoft Entra web authentication requires a hostname, not an IP address");
        }
        if !(1..=MAX_RECONNECTS_PER_MINUTE).contains(&self.rdp.reconnect_per_minute) {
            bail!(
                "maximum reconnect attempts must be between 1 and {MAX_RECONNECTS_PER_MINUTE} per minute"
            );
        }
        if self.rdp.resolution_mode == ResolutionMode::Fixed {
            let (width, height) = self
                .rdp
                .resolution
                .context("fixed resolution requires a width and height")?;
            if !valid_resolution((width, height)) {
                bail!(
                    "fixed resolution must be between {MIN_REMOTE_DIMENSION} and \
                     {MAX_REMOTE_DIMENSION} pixels per dimension"
                );
            }
        }
        Ok(())
    }
}

fn is_ip_address(host: &str) -> bool {
    host.parse::<IpAddr>().is_ok()
        || host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .is_some_and(|host| host.parse::<IpAddr>().is_ok())
}

fn new_id() -> String {
    Uuid::new_v4().to_string()
}

fn validate_label(label: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        bail!("{label} must not be empty");
    }
    if value.chars().any(char::is_control) {
        bail!("{label} must not contain control characters");
    }
    Ok(())
}

fn validate_host(host: &str) -> Result<()> {
    validate_label("host", host)?;
    if host.starts_with('-') {
        bail!("host must not start with '-'");
    }
    if host.chars().any(char::is_whitespace) {
        bail!("host must not contain whitespace");
    }
    Ok(())
}

/// The terminal used to open SSH sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum TerminalKind {
    #[default]
    Kaku,
    Wezterm,
    Ghostty,
    Alacritty,
    Iterm,
    Terminal,
    Custom,
}

impl TerminalKind {
    /// All variants, in menu order.
    pub const ALL: [TerminalKind; 7] = [
        Self::Kaku,
        Self::Wezterm,
        Self::Ghostty,
        Self::Alacritty,
        Self::Iterm,
        Self::Terminal,
        Self::Custom,
    ];

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Kaku => "Kaku",
            Self::Wezterm => "WezTerm",
            Self::Ghostty => "Ghostty",
            Self::Alacritty => "Alacritty",
            Self::Iterm => "iTerm2",
            Self::Terminal => "Terminal",
            Self::Custom => "Custom command…",
        }
    }
}

/// Global settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub terminal: TerminalKind,
    /// Swap ⌘ and ⌥ inside RDP sessions: ⌘ sends Alt (PC key position next
    /// to the space bar) and ⌥ sends the Windows key. Off by default.
    #[serde(default)]
    pub swap_cmd_alt: bool,
    /// Translate common physical Command shortcuts to Control. Off by default.
    #[serde(default)]
    pub mac_shortcuts: bool,
    /// Support external speech-to-text tools that paste through macOS. When
    /// enabled, RDP123 synchronizes the clipboard before sending remote Ctrl+V.
    #[serde(default)]
    pub external_stt_paste: bool,
    #[serde(default = "default_true")]
    pub menu_search: bool,
    /// For `TerminalKind::Custom`: a shell command line where `{ssh}` is
    /// replaced by the `ssh …` invocation (also `{host}`, `{port}`, `{user}`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_terminal: Option<String>,
    /// Look for a newer release on GitHub once a day. On by default.
    #[serde(default = "default_true")]
    pub check_for_updates: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            terminal: TerminalKind::default(),
            swap_cmd_alt: false,
            mac_shortcuts: false,
            external_stt_paste: false,
            menu_search: true,
            custom_terminal: None,
            check_for_updates: true,
        }
    }
}

/// The top-level document persisted to disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Document {
    pub version: u32,
    /// Explicitly created groups remain drop targets even without members.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub groups: BTreeSet<String>,
    #[serde(default)]
    pub connections: Vec<Connection>,
    #[serde(default)]
    pub settings: Settings,
}

impl Default for Document {
    fn default() -> Self {
        Self {
            version: DOCUMENT_VERSION,
            groups: BTreeSet::new(),
            connections: Vec::new(),
            settings: Settings::default(),
        }
    }
}

impl Document {
    pub fn add_group(&mut self, name: &str) -> Result<()> {
        let name = name.trim();
        validate_label("Group name", name)?;
        if name.eq_ignore_ascii_case("Ungrouped") {
            bail!("Ungrouped is reserved for connections without a group.");
        }
        if self.connections.iter().any(|c| c.group == name) || !self.groups.insert(name.into()) {
            bail!("A group with this name already exists.");
        }
        Ok(())
    }

    pub fn duplicate_connection(&mut self, id: &str) -> Option<usize> {
        let index = self
            .connections
            .iter()
            .position(|connection| connection.id == id)?;
        let mut copy = self.connections[index].clone();
        copy.id = new_id();
        let base_name = format!("{} Copy", copy.name);
        copy.name = base_name.clone();
        let mut suffix = 2;
        while self
            .connections
            .iter()
            .any(|connection| connection.name == copy.name)
        {
            copy.name = format!("{base_name} {suffix}");
            suffix += 1;
        }
        // A copy is often retargeted to another host; establish trust separately.
        copy.cert_fingerprint = None;
        self.connections.insert(index + 1, copy);
        Some(index + 1)
    }

    pub fn validate(&self) -> Result<()> {
        if self.version != DOCUMENT_VERSION {
            bail!(
                "unsupported connections file version {} (expected {DOCUMENT_VERSION})",
                self.version
            );
        }
        for group in &self.groups {
            validate_label("group name", group)?;
        }
        let mut ids = HashSet::with_capacity(self.connections.len());
        for connection in &self.connections {
            connection
                .validate()
                .with_context(|| format!("invalid connection {:?}", connection.name))?;
            if !ids.insert(connection.id.as_str()) {
                bail!("duplicate connection id {:?}", connection.id);
            }
        }
        Ok(())
    }
}

/// Keychain writes happen off the UI thread. Append to the latest document
/// on the main thread, alongside the other profile writers.
pub struct PendingImport {
    store: ProfileStore,
    connections: Vec<Connection>,
    written: Vec<String>,
}

impl PendingImport {
    pub fn commit(mut self) -> Result<Document> {
        let result = (|| {
            let mut doc = self.store.load_document()?;
            doc.connections.append(&mut self.connections);
            self.store.save_document(&doc)?;
            self.written.clear();
            Ok(doc)
        })();
        result.map_err(|error| self.rollback(error))
    }

    fn rollback(&mut self, error: anyhow::Error) -> anyhow::Error {
        let failures = self
            .written
            .drain(..)
            .filter(|id| crate::secrets::delete_password(id).is_err())
            .count();
        if failures == 0 {
            error
        } else {
            error.context(format!("Could not remove {failures} new Keychain entries"))
        }
    }
}

impl Drop for PendingImport {
    fn drop(&mut self) {
        for id in self.written.drain(..) {
            if let Err(error) = crate::secrets::delete_password(&id) {
                tracing::warn!("could not clean up an unfinished import: {error}");
            }
        }
    }
}

/// Reads and writes the persisted document.
#[derive(Debug, Clone)]
pub struct ProfileStore {
    path: PathBuf,
}

impl ProfileStore {
    /// Open the store at the default per-user config location.
    pub fn open_default() -> Result<Self> {
        let dirs = ProjectDirs::from(QUALIFIER, ORG, APP)
            .context("could not resolve a config directory")?;
        let dir = dirs.config_dir().to_path_buf();
        fs::create_dir_all(&dir)
            .with_context(|| format!("creating config dir {}", dir.display()))?;
        #[cfg(unix)]
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("securing config dir {}", dir.display()))?;
        let path = dir.join("connections.json");

        // One-time migration from the pre-bundle-id-change location.
        if !path.exists() {
            if let Some(legacy) = ProjectDirs::from(QUALIFIER, LEGACY_ORG, APP) {
                let legacy_path = legacy.config_dir().join("connections.json");
                if legacy_path.exists() {
                    fs::rename(&legacy_path, &path).with_context(|| {
                        format!("migrating {} to {}", legacy_path.display(), path.display())
                    })?;
                }
            }
        }

        Ok(Self { path })
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Load the whole document. A missing file yields defaults.
    pub fn load_document(&self) -> Result<Document> {
        match fs::read(&self.path) {
            Ok(bytes) => {
                let document: Document = serde_json::from_slice(&bytes)
                    .with_context(|| format!("parsing {}", self.path.display()))?;
                document
                    .validate()
                    .with_context(|| format!("validating {}", self.path.display()))?;
                Ok(document)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Document::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", self.path.display())),
        }
    }

    /// Persist the whole document (pretty-printed, atomic replace).
    pub fn save_document(&self, document: &Document) -> Result<()> {
        document.validate()?;
        let json = serde_json::to_vec_pretty(document)?;
        let tmp = self
            .path
            .with_extension(format!("json.{}.tmp", Uuid::new_v4()));
        let result = (|| -> Result<()> {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            options.mode(0o600);
            let mut file = options
                .open(&tmp)
                .with_context(|| format!("creating {}", tmp.display()))?;
            file.write_all(&json)
                .with_context(|| format!("writing {}", tmp.display()))?;
            file.sync_all()
                .with_context(|| format!("syncing {}", tmp.display()))?;
            fs::rename(&tmp, &self.path)
                .with_context(|| format!("replacing {}", self.path.display()))?;
            if let Some(parent) = self.path.parent() {
                // Rename has committed the new file. Do not roll back its
                // credentials if the subsequent directory sync fails.
                if let Err(error) = File::open(parent).and_then(|dir| dir.sync_all()) {
                    tracing::warn!("profile directory sync failed: {error}");
                }
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result?;
        Ok(())
    }

    /// Preserve fields updated by live sessions while Settings was open.
    pub fn save_settings_document(
        &self,
        original: &Document,
        edited: &Document,
    ) -> Result<Document> {
        let current = self.load_document()?;
        let mut merged = edited.clone();
        for connection in &mut merged.connections {
            let Some(before) = original.connections.iter().find(|c| c.id == connection.id) else {
                continue;
            };
            let latest = current
                .connections
                .iter()
                .find(|c| c.id == connection.id)
                .context("connection was removed while Settings was open; reopen Settings")?;
            connection.cert_fingerprint = if latest.host.eq_ignore_ascii_case(&connection.host)
                && latest.port == connection.port
                && latest.kind == connection.kind
            {
                latest.cert_fingerprint.clone()
            } else {
                None
            };
            connection.rdp.last_window_size = latest.rdp.last_window_size;
            if connection.rdp.password_policy == before.rdp.password_policy {
                connection.rdp.password_policy = latest.rdp.password_policy;
            }
        }
        self.save_document(&merged)?;
        Ok(merged)
    }

    /// Validate the batch before staging any shared credentials.
    pub fn prepare_import(
        &self,
        mut incoming: Vec<Connection>,
        group: &str,
        username: &str,
        password: &str,
        gateway_user: &str,
    ) -> Result<PendingImport> {
        let group = group.trim();
        if group.eq_ignore_ascii_case("Ungrouped") {
            bail!("Leave Group empty for ungrouped connections.");
        }
        let username = username.trim();
        let mut doc = self.load_document()?;
        let mut remember = Vec::new();
        for c in &mut incoming {
            if c.kind != ConnectionKind::Rdp {
                bail!("Only RDP profiles can be imported.");
            }
            c.group = group.to_owned();
            if let Some(gw) = &mut c.rdp.gateway {
                validate_label("RD Gateway username", gateway_user.trim())?;
                gw.username = gateway_user.trim().into();
                gw.use_pc_credentials = false;
                gw.password_policy = PasswordPolicy::AlwaysAsk;
            }
            c.rdp.password_policy = PasswordPolicy::AlwaysAsk;
            if c.rdp.authentication == AuthenticationMode::Password {
                if !username.is_empty() {
                    let (domain, user) = match username.split_once('\\') {
                        Some((domain, user)) => {
                            validate_label("Domain", domain)?;
                            validate_label("Username", user)?;
                            (Some(domain.into()), user)
                        }
                        None => (None, username),
                    };
                    c.domain = domain;
                    c.username = user.into();
                }
                if !password.is_empty() {
                    validate_label("Shared PC username", username)?;
                    c.rdp.password_policy = PasswordPolicy::Remember;
                    remember.push(c.id.clone());
                }
            }
        }
        if incoming.is_empty() {
            bail!("Select at least one connection.");
        }
        if remember.is_empty() && !password.is_empty() {
            bail!("Microsoft Entra connections do not use a saved PC password.");
        }
        let first = doc.connections.len();
        doc.connections.append(&mut incoming);
        doc.validate()?;
        let mut batch = PendingImport {
            store: self.clone(),
            connections: doc.connections.split_off(first),
            written: Vec::new(),
        };
        for id in remember {
            if let Err(error) = crate::secrets::store_password(&id, password) {
                return Err(batch.rollback(error));
            }
            batch.written.push(id);
        }
        Ok(batch)
    }

    /// Update just the pinned fingerprint for one connection and persist.
    pub fn set_fingerprint(&self, id: &str, fingerprint: &str) -> Result<()> {
        let mut doc = self.load_document()?;
        let connection = doc
            .connections
            .iter_mut()
            .find(|connection| connection.id == id)
            .with_context(|| format!("connection id {id:?} no longer exists"))?;
        connection.cert_fingerprint = Some(fingerprint.to_string());
        self.save_document(&doc)?;
        Ok(())
    }

    /// Save the last window size for one connection (best-effort, ignores a
    /// missing connection). Called when a session window closes.
    pub fn set_last_window_size(&self, id: &str, size: (u16, u16)) -> Result<()> {
        let mut doc = self.load_document()?;
        if let Some(c) = doc.connections.iter_mut().find(|c| c.id == id) {
            c.rdp.last_window_size = Some(size);
            self.save_document(&doc)?;
        }
        Ok(())
    }

    /// Update the password policy for one connection and persist.
    pub fn set_password_policy(&self, id: &str, policy: PasswordPolicy) -> Result<()> {
        let mut doc = self.load_document()?;
        if let Some(c) = doc.connections.iter_mut().find(|c| c.id == id) {
            c.rdp.password_policy = policy;
            self.save_document(&doc)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_profiles_remain_direct_and_gateway_settings_round_trip() {
        let mut c = Connection::new("Desk", ConnectionKind::Rdp);
        c.host = "private.internal".into();
        let legacy = serde_json::to_value(&c).unwrap();
        assert!(legacy["rdp"].get("gateway").is_none());
        assert!(serde_json::from_value::<Connection>(legacy)
            .unwrap()
            .rdp
            .gateway
            .is_none());
        let gw = GatewaySettings {
            server: "rdg.example.test:443".into(),
            username: "alice@example.test".into(),
            ..Default::default()
        };
        assert_eq!(gw.password_policy, PasswordPolicy::AlwaysAsk);
        c.rdp.gateway = Some(gw.clone());
        c.validate().unwrap();
        let encoded = serde_json::to_value(&c).unwrap();
        assert!(encoded["rdp"]["gateway"].get("password").is_none());
        assert_eq!(
            serde_json::from_value::<Connection>(encoded)
                .unwrap()
                .rdp
                .gateway,
            Some(gw)
        );
    }

    #[test]
    fn gateway_endpoint_and_credentials_are_validated_independently() {
        let mut gw = GatewaySettings {
            username: "user".into(),
            ..Default::default()
        };
        for server in [
            "gateway",
            "rdg.example.test:8443",
            "[2001:db8::1]:443",
            "192.0.2.12",
        ] {
            gw.server = server.into();
            gw.validate(AuthenticationMode::EntraWeb).unwrap();
        }
        for bad in [
            "",
            "https://gw",
            "gw/path",
            "user@gateway",
            "gw:0",
            "gw:65536",
            "gw:",
            "gw?x",
            "gw\\evil",
            "[::1]:443/path",
            "gw\nname",
        ] {
            gw.server = bad.into();
            assert!(
                gw.validate(AuthenticationMode::Password).is_err(),
                "{bad:?}"
            );
        }
        gw.server = "rdg.example.test".into();
        let account = gw.keychain_account("profile1");
        assert_ne!(account, gw.keychain_account("profile2"));
        gw.username = "other".into();
        assert_ne!(account, gw.keychain_account("profile1"));
        gw.username = "user".into();
        gw.server = "other.example.test".into();
        assert_ne!(account, gw.keychain_account("profile1"));
        gw.use_pc_credentials = true;
        assert!(gw.validate(AuthenticationMode::EntraWeb).is_err());
        gw.validate(AuthenticationMode::Password).unwrap();
    }

    #[test]
    fn remembered_password_survives_settings_saves_until_explicitly_changed() {
        let (store, dir) = test_store();
        let mut original = Document::default();
        let mut connection = Connection::new("Example", ConnectionKind::Rdp);
        connection.host = "example.test".into();
        connection.rdp.password_policy = PasswordPolicy::AlwaysAsk;
        let id = connection.id.clone();
        original.connections.push(connection);
        store.save_document(&original).unwrap();
        store
            .set_password_policy(&id, PasswordPolicy::Remember)
            .unwrap();

        let mut edited = original.clone();
        edited.settings.mac_shortcuts = true;
        let saved = store.save_settings_document(&original, &edited).unwrap();
        assert_eq!(
            saved.connections[0].rdp.password_policy,
            PasswordPolicy::Remember
        );
        let mut renamed = saved.clone();
        renamed.connections[0].name = "Renamed".into();
        let saved = store.save_settings_document(&saved, &renamed).unwrap();
        assert_eq!(
            saved.connections[0].rdp.password_policy,
            PasswordPolicy::Remember
        );

        let mut explicit = saved.clone();
        explicit.connections[0].rdp.password_policy = PasswordPolicy::AlwaysAsk;
        let saved = store.save_settings_document(&saved, &explicit).unwrap();
        assert_eq!(
            saved.connections[0].rdp.password_policy,
            PasswordPolicy::AlwaysAsk
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn settings_edits_preserve_session_metadata() {
        let (store, dir) = test_store();
        let mut original = Document::default();
        let mut connection = Connection::new("Example", ConnectionKind::Rdp);
        connection.host = "example.test".into();
        let id = connection.id.clone();
        original.connections.push(connection);
        store.save_document(&original).unwrap();
        store.set_fingerprint(&id, "trusted-key").unwrap();
        store.set_last_window_size(&id, (1400, 900)).unwrap();
        store
            .set_password_policy(&id, PasswordPolicy::AlwaysAsk)
            .unwrap();
        let mut edited = original.clone();
        edited.settings.mac_shortcuts = true;
        edited.connections[0].name = "Renamed".into();
        let saved = store.save_settings_document(&original, &edited).unwrap();
        assert_eq!(
            saved.connections[0].cert_fingerprint.as_deref(),
            Some("trusted-key")
        );
        assert_eq!(saved.connections[0].rdp.last_window_size, Some((1400, 900)));
        assert_eq!(
            saved.connections[0].rdp.password_policy,
            PasswordPolicy::AlwaysAsk
        );
        assert_eq!(saved.connections[0].name, "Renamed");
        assert!(saved.settings.mac_shortcuts);
        let mut retargeted = saved.clone();
        retargeted.connections[0].host = "other.example".into();
        let updated = store.save_settings_document(&saved, &retargeted).unwrap();
        assert_eq!(updated.connections[0].cert_fingerprint, None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn username_preflight_only_requires_a_name_for_password_authentication() {
        for username in ["", "   ", "\t\n", "\u{2003}"] {
            assert_eq!(
                AuthenticationMode::Password
                    .validate_username(username)
                    .unwrap_err()
                    .to_string(),
                "Enter a username for this connection."
            );
            assert!(AuthenticationMode::EntraWeb
                .validate_username(username)
                .is_ok());
        }
        for username in ["user", "DOMAIN\\user", "user@example.com", " user "] {
            assert!(AuthenticationMode::Password
                .validate_username(username)
                .is_ok());
        }
    }

    #[test]
    fn blank_usernames_remain_loadable_for_rdp_and_ssh_profiles() {
        let (store, dir) = test_store();
        let mut document = Document::default();
        for kind in [ConnectionKind::Rdp, ConnectionKind::Ssh] {
            let mut connection = Connection::new("Incomplete", kind);
            connection.host = "server.example".into();
            document.connections.push(connection);
        }
        store.save_document(&document).unwrap();
        let loaded = store.load_document().unwrap();
        assert_eq!(loaded.connections.len(), 2);
        assert!(loaded
            .connections
            .iter()
            .all(|connection| connection.username.is_empty()));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn duplicate_connection_preserves_settings_with_a_new_identity() {
        for kind in [ConnectionKind::Rdp, ConnectionKind::Ssh] {
            let mut original = Connection::new("Office", kind);
            original.host = "server.example".into();
            original.group = "Office".into();
            original.username = "user".into();
            original.domain = Some("example".into());
            original.cert_fingerprint = Some("trusted-key".into());
            original.rdp.reconnect = true;
            original.rdp.reconnect_per_minute = 12;
            let mut document = Document::default();
            document.connections.push(original.clone());

            let index = document.duplicate_connection(&original.id).unwrap();
            assert_eq!(index, 1);
            let copy = &document.connections[index];
            assert_ne!(copy.id, original.id);
            assert!(Uuid::parse_str(&copy.id).is_ok());
            let mut expected = original.clone();
            expected.id = copy.id.clone();
            expected.name = "Office Copy".into();
            expected.cert_fingerprint = None;
            assert_eq!(
                serde_json::to_value(copy).unwrap(),
                serde_json::to_value(expected).unwrap()
            );

            document.connections[index].host = "other.example".into();
            assert_eq!(
                serde_json::to_value(&document.connections[0]).unwrap(),
                serde_json::to_value(original).unwrap()
            );
            document.validate().unwrap();
            let (store, dir) = test_store();
            store.save_document(&document).unwrap();
            assert_eq!(store.load_document().unwrap().connections.len(), 2);
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn duplicate_connection_uses_unique_names_and_requires_an_existing_id() {
        let mut original = Connection::new("Office", ConnectionKind::Rdp);
        original.host = "server.example".into();
        let mut document = Document::default();
        document.connections.push(original.clone());
        for name in ["Office Copy", "Office Copy 2", "Office Copy 3"] {
            let index = document.duplicate_connection(&original.id).unwrap();
            assert_eq!(document.connections[index].name, name);
        }
        assert_eq!(document.duplicate_connection("missing"), None);
        assert_eq!(document.connections.len(), 4);
        document.validate().unwrap();
    }

    fn test_store() -> (ProfileStore, PathBuf) {
        let dir = std::env::temp_dir().join(format!("rdp123-profile-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        (
            ProfileStore {
                path: dir.join("connections.json"),
            },
            dir,
        )
    }

    #[test]
    fn bulk_import_preserves_existing_profiles_and_separates_gateway_accounts() {
        use crate::rdp_file::{import, new_rdp};
        let (store, dir) = test_store();
        let mut original = new_rdp("existing.example", "user").unwrap();
        store
            .save_document(&Document {
                connections: vec![original.clone()],
                ..Default::default()
            })
            .unwrap();
        let mut profiles = (0..226)
            .map(|i| new_rdp(&format!("pc{i}.example"), "old").unwrap())
            .collect::<Vec<_>>();
        let file =
            b"full address:s:pc.example\ngatewayhostname:s:gw.example\ngatewayusagemethod:i:1";
        profiles.push(import(&file[..]).unwrap().connection);
        assert!(store
            .prepare_import(profiles.clone(), "Lab", "user", "", "")
            .and_then(PendingImport::commit)
            .is_err());
        assert_eq!(store.load_document().unwrap().connections.len(), 1);
        let pending = store
            .prepare_import(profiles, " Lab ", r"TEAM\alice", "", "gateway-user")
            .unwrap();
        store
            .set_last_window_size(&original.id, (1200, 800))
            .unwrap();
        original.rdp.last_window_size = Some((1200, 800));
        pending.commit().unwrap();
        let saved = store.load_document().unwrap().connections;
        assert_eq!(saved.len(), 228);
        assert_eq!(serde_json::json!(saved[0]), serde_json::json!(original));
        assert!(saved[1..].iter().all(|c| c.group == "Lab"
            && c.username == "alice"
            && c.domain.as_deref() == Some("TEAM")
            && c.rdp.password_policy == PasswordPolicy::AlwaysAsk));
        let gw = saved.last().unwrap().rdp.gateway.as_ref().unwrap();
        assert_eq!(gw.username, "gateway-user");
        assert!(!gw.use_pc_credentials);
        assert_eq!(gw.password_policy, PasswordPolicy::AlwaysAsk);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "Uses temporary macOS Keychain entries"]
    fn bulk_import_keychain_and_rollback() {
        use crate::{rdp_file::new_rdp, secrets};
        let (store, dir) = test_store();
        let first = new_rdp("one.example", "").unwrap();
        let second = new_rdp("two.example", "").unwrap();
        let mut entra = new_rdp("cloud.example", "user@example.com").unwrap();
        entra.rdp.authentication = AuthenticationMode::EntraWeb;
        let password = new_id();
        let profiles = vec![first.clone(), second.clone(), entra.clone()];
        let save = |store: &ProfileStore| {
            store
                .prepare_import(profiles.clone(), "", "alice", &password, "")
                .and_then(PendingImport::commit)
        };
        let broken = ProfileStore {
            path: dir.join("missing/connections.json"),
        };
        assert!(save(&broken).is_err());
        for c in &profiles {
            assert!(secrets::load_password(&c.id).unwrap().is_none());
        }
        let saved = save(&store).unwrap();
        let loaded = profiles
            .iter()
            .map(|c| secrets::load_password(&c.id))
            .collect::<Vec<_>>();
        for c in [&first, &second] {
            secrets::delete_password(&c.id).unwrap();
        }
        assert!(!fs::read_to_string(store.path())
            .unwrap()
            .contains(&password));
        assert_eq!(
            serde_json::json!(saved.connections[2]),
            serde_json::json!(entra)
        );
        for (index, result) in loaded.into_iter().enumerate() {
            if index < 2 {
                assert!(result.unwrap().as_ref() == Some(&password));
                assert_eq!(
                    saved.connections[index].rdp.password_policy,
                    PasswordPolicy::Remember
                );
            } else {
                assert!(result.unwrap().is_none());
            }
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn independent_groups_persist_without_creating_profiles() {
        let (store, dir) = test_store();
        let mut doc: Document = serde_json::from_str(r#"{"version":1,"connections":[]}"#).unwrap();
        assert!(doc.groups.is_empty());
        doc.add_group("  Lab  ").unwrap();
        for invalid in ["", " ", "Lab", "Ungrouped", "Bad\nName"] {
            assert!(doc.add_group(invalid).is_err());
        }
        store.save_document(&doc).unwrap();
        let saved = store.load_document().unwrap();
        assert_eq!(saved.groups, BTreeSet::from(["Lab".to_string()]));
        assert!(saved.connections.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_invalid_and_duplicate_connections() {
        let mut document = Document::default();
        let mut connection = Connection::new("Office", ConnectionKind::Rdp);
        connection.host = "server.example".to_string();
        document.connections.push(connection.clone());
        document.connections.push(connection);
        assert!(document
            .validate()
            .unwrap_err()
            .to_string()
            .contains("duplicate"));

        document.connections.truncate(1);
        document.connections[0].host = "-oProxyCommand=evil".to_string();
        assert!(format!("{:#}", document.validate().unwrap_err()).contains("must not start"));
    }

    #[test]
    fn entra_web_auth_rejects_ip_addresses() {
        let mut connection = Connection::new("Entra PC", ConnectionKind::Rdp);
        connection.host = "192.0.2.10".to_string();
        connection.rdp.authentication = AuthenticationMode::EntraWeb;
        assert!(connection
            .validate()
            .unwrap_err()
            .to_string()
            .contains("hostname"));

        connection.host = "entra-pc.example.com".to_string();
        assert!(connection.validate().is_ok());
    }

    #[test]
    fn missing_authentication_mode_defaults_to_password() {
        let json = r#"{
            "version": 1,
            "connections": [{
                "id": "legacy-profile",
                "name": "Legacy",
                "kind": "rdp",
                "host": "legacy.example.com",
                "port": 3389,
                "rdp": {}
            }]
        }"#;
        let document: Document = serde_json::from_str(json).unwrap();
        assert_eq!(
            document.connections[0].rdp.authentication,
            AuthenticationMode::Password
        );
    }

    #[test]
    fn menu_search_defaults_on_and_can_be_disabled() {
        let mut settings: Settings = serde_json::from_str("{}").unwrap();
        assert!(settings.menu_search && Settings::default().menu_search);
        settings.menu_search = false;
        let saved = serde_json::to_string(&settings).unwrap();
        assert!(
            !serde_json::from_str::<Settings>(&saved)
                .unwrap()
                .menu_search
        );
    }

    #[test]
    fn missing_external_stt_paste_setting_defaults_off() {
        let document: Document =
            serde_json::from_str(r#"{"version":1,"connections":[],"settings":{}}"#).unwrap();

        assert!(!document.settings.external_stt_paste);
    }

    #[test]
    fn external_stt_paste_setting_round_trips() {
        let mut document = Document::default();
        document.settings.external_stt_paste = true;

        let json = serde_json::to_string(&document).unwrap();
        let restored: Document = serde_json::from_str(&json).unwrap();

        assert!(restored.settings.external_stt_paste);
    }

    #[test]
    fn mac_shortcuts_default_off_and_round_trip_when_enabled() {
        let mut document: Document =
            serde_json::from_str(r#"{"version":1,"connections":[],"settings":{}}"#).unwrap();
        assert!(!document.settings.mac_shortcuts);
        assert!(!Document::default().settings.mac_shortcuts);

        document.settings.mac_shortcuts = true;
        let restored: Document =
            serde_json::from_str(&serde_json::to_string(&document).unwrap()).unwrap();
        assert!(restored.settings.mac_shortcuts);
    }

    #[test]
    fn saves_and_loads_valid_document_atomically() {
        let (store, dir) = test_store();
        let mut document = Document::default();
        let mut connection = Connection::new("Office", ConnectionKind::Rdp);
        connection.host = "server.example".to_string();
        document.connections.push(connection);

        store.save_document(&document).unwrap();
        let loaded = store.load_document().unwrap();
        assert_eq!(loaded.connections.len(), 1);
        assert_eq!(loaded.connections[0].host, "server.example");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejected_save_keeps_the_last_valid_document() {
        let (store, dir) = test_store();
        let mut document = Document::default();
        let mut connection = Connection::new("Office", ConnectionKind::Rdp);
        connection.host = "server.example".to_string();
        document.connections.push(connection);
        store.save_document(&document).unwrap();

        document.connections[0].host.clear();
        assert!(store.save_document(&document).is_err());
        assert_eq!(
            store.load_document().unwrap().connections[0].host,
            "server.example"
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn malformed_document_is_reported_instead_of_replaced_with_defaults() {
        let (store, dir) = test_store();
        fs::write(store.path(), b"{ definitely not json").unwrap();
        assert!(store.load_document().is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_unknown_document_version() {
        let document = Document {
            version: DOCUMENT_VERSION + 1,
            ..Document::default()
        };
        assert!(document
            .validate()
            .unwrap_err()
            .to_string()
            .contains("unsupported"));
    }
}
