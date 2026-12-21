//! The RDP session engine.
//!
//! A session runs on its own OS thread with a single-threaded Tokio runtime.
//! It drives the IronRDP connect sequence, then an active loop that decodes
//! server graphics into the shared framebuffer and forwards input, resize and
//! clipboard traffic. It talks to the UI through a command channel (in) and an
//! event callback (out); it never touches AppKit.

#![allow(clippy::too_many_arguments)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;
use std::{
    io,
    net::{IpAddr, SocketAddr},
};

use anyhow::{anyhow, Context, Result};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio::sync::mpsc::{channel, Receiver, Sender};
use tokio::sync::oneshot;
use zeroize::Zeroize;

use ironrdp_cliprdr::backend::CliprdrBackend;
use ironrdp_cliprdr::pdu::{
    ClipboardFileAttributes, ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags,
    FileContentsFlags, FileContentsRequest, FileContentsResponse, FileDescriptor,
    FormatDataRequest, FormatDataResponse, LockDataId, OwnedFormatDataResponse,
};
use ironrdp_cliprdr::{Client, CliprdrClient, CliprdrSvcMessages};
use ironrdp_connector::connection_activation::{
    ConnectionActivationFactory, ConnectionActivationSequence, ConnectionActivationState,
};
use ironrdp_connector::sspi::{generator::NetworkRequest, ErrorKind as SspiErrorKind};
use ironrdp_connector::{
    BitmapConfig, ClientConnector, Config, ConnectionResult, ConnectorError, ConnectorErrorExt,
    ConnectorErrorKind, ConnectorResult, Credentials, DesktopSize, ServerName,
};
use ironrdp_core::WriteBuf;
use ironrdp_displaycontrol::client::DisplayControlClient;
use ironrdp_displaycontrol::pdu::MonitorLayoutEntry;
use ironrdp_dvc::DrdynvcClient;
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_input::{
    synchronize_event, Database, MouseButton, MousePosition, Operation, Scancode, WheelRotations,
};
use ironrdp_pdu::gcc::KeyboardType;
use ironrdp_pdu::geometry::Rectangle as _;
use ironrdp_pdu::input::fast_path::FastPathInputEvent;
use ironrdp_pdu::rdp::capability_sets::{client_codecs_capabilities, MajorPlatformType};
use ironrdp_pdu::rdp::client_info::{CompressionType, PerformanceFlags, TimezoneInfo};
use ironrdp_pdu::PduResult;
use ironrdp_rdpdr::{NoopRdpdrBackend, Rdpdr};
use ironrdp_rdpsnd::client::Rdpsnd;
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput};
use ironrdp_tokio::{
    connect_begin, connect_finalize, mark_as_upgraded, single_sequence_step_read,
    split_tokio_framed, FramedWrite as _, NetworkClient, TokioFramed,
};

use crate::framebuffer::SharedFramebuffer;
use crate::keymap;
use crate::profile::{AudioMode, AuthenticationMode, ClipboardMode, GraphicsMode};
use crate::rdsaad::RdsAadClient;

mod azure;
mod gateway;
pub use gateway::GatewayConfig;

/// The pixel format shared by the decoded image, the framebuffer and CoreGraphics.
const PIXEL_FORMAT: PixelFormat = PixelFormat::BgrX32;

/// How long to let the writer flush a graceful shutdown before giving up.
const SHUTDOWN_FLUSH: std::time::Duration = std::time::Duration::from_millis(500);

/// `Disconnected` reason for a normal server-side session end (logoff). The UI
/// treats this as expected and shows no error dialog.
pub const REMOTE_ENDED: &str = "the remote session ended";

trait RdpTransport: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + Sync {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + Sync> RdpTransport for T {}
type TlsStream = tokio_rustls::client::TlsStream<Box<dyn RdpTransport>>;
type SessionFramed = TokioFramed<TlsStream>;
type SessionReader = TokioFramed<tokio::io::ReadHalf<TlsStream>>;
type SessionWriter = TokioFramed<tokio::io::WriteHalf<TlsStream>>;
type OutSender = Sender<Vec<u8>>;
type EventCb = Box<dyn Fn(SessionEvent) + Send>;
const COMMAND_QUEUE_CAPACITY: usize = 256;
const CLIPBOARD_QUEUE_CAPACITY: usize = 32;
const OUTPUT_QUEUE_CAPACITY: usize = 64;
const MAX_CLIPBOARD_TEXT_BYTES: usize = 16 * 1024 * 1024;
const MAX_STATIC_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
// A 4096x4096 graphics frame plus protocol overhead exceeds the 64 MiB DVC default.
const MAX_DYNAMIC_MESSAGE_BYTES: usize = 128 * 1024 * 1024;
const CLIPBOARD_RETRY_DELAYS: [Duration; 6] = [
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
];
/// IronRDP requires callers to drive CLIPRDR lock and request timeouts.
const CLIPBOARD_TIMEOUT_TICK: Duration = Duration::from_secs(5);
/// Stop reserving the dictated clipboard if the remote application never
/// requests its data after the injected Ctrl+V.
const EXTERNAL_PASTE_DATA_TIMEOUT: Duration = Duration::from_secs(10);
/// Cap on the number of files offered to the remote clipboard in one copy
/// (folders are walked recursively; oversized selections are rejected).
const MAX_CLIPBOARD_FILES: usize = 4096;
/// Cap on a single FileContents chunk we are willing to serve.
const MAX_FILE_CHUNK_BYTES: u32 = 16 * 1024 * 1024;
/// Keep local file reads off the RDP decode loop while bounding disk work
/// across all open sessions. Responses wait for queue capacity instead of
/// being dropped when Windows pipelines multiple requests.
static LOCAL_FILE_READ_PERMITS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
static LOCAL_FILE_REQUEST_PERMITS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(128);
/// Idle keep-alive: how long a session must be free of real user input before
/// an invisible F15 tap is injected. 30 s sits well under the one-minute
/// minimum of a Windows idle-session policy, so the keep-alive always wins the
/// race against the timeout (and the remote lock screen).
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(30);
/// Set-1 scancode for F15 (not extended). No mainstream application reacts to
/// it, so the injected tap resets the remote idle timer with no visible effect.
const KEEP_ALIVE_SCANCODE: u8 = 0x66;
/// Set-1 scancodes used to insert clipboard text into Windows after CLIPRDR
/// confirms that the remote side accepted the matching clipboard generation.
const LEFT_CTRL_SCANCODE: u8 = 0x1d;
const V_SCANCODE: u8 = 0x2f;

/// What the local (macOS) clipboard currently offers to the remote session.
#[derive(Debug, Default)]
enum LocalClip {
    #[default]
    Empty,
    Text(String),
    Files(Vec<LocalClipFile>),
    PendingFiles {
        id: uuid::Uuid,
        paths: Vec<std::path::PathBuf>,
    },
}

#[derive(Debug)]
enum LocalClipboardOffer {
    Text(Vec<ClipboardFormat>),
    Files(Vec<FileDescriptor>),
}

/// Clipboard contents plus the acknowledgement state for the current CLIPRDR
/// connection. Windows may transiently reject a FormatList, so an offer is not
/// considered delivered until its matching response is `Ok`.
#[derive(Debug, Default)]
struct LocalClipboardState {
    rejected_file_requests: Vec<u32>,
    remote_file_response_lost: bool,
    clip: LocalClip,
    /// Latest ordinary macOS clipboard update observed while a confirmed STT
    /// paste still needs the dictated text to remain active remotely.
    deferred_clip: Option<LocalClip>,
    generation: u64,
    /// CLIPRDR FormatListResponse carries no correlation id. Track only the
    /// newest offer: Windows can omit the initialization response and reply
    /// only after a later format list replaces it.
    in_flight: Option<u64>,
    /// File offers require a ready CLIPRDR channel, while IronRDP requires the
    /// first (initialization) offer to use `initiate_copy`. Keep those phases
    /// separate so a file already on the macOS clipboard cannot abort setup.
    ready: bool,
    bootstrap_in_flight: bool,
    accepted_generation: Option<u64>,
    retry_attempts: usize,
    pending_paste_generation: Option<u64>,
    serving_paste_generation: Option<u64>,
    requested_paste_generation: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalClipboardOfferResult {
    None,
    Retry { generation: u64, delay: Duration },
    RetryInitialization { delay: Duration },
    PasteReady { generation: u64 },
    AdvertiseCurrent { generation: u64 },
}

impl LocalClipboardState {
    fn replace_text(&mut self, text: String) -> u64 {
        self.replace(
            if text.is_empty() || text.len() > MAX_CLIPBOARD_TEXT_BYTES {
                LocalClip::Empty
            } else {
                LocalClip::Text(text)
            },
        )
    }

    fn replace(&mut self, clip: LocalClip) -> u64 {
        if self.protects_current_paste() {
            self.deferred_clip = Some(clip);
            return self.generation;
        }
        self.deferred_clip = None;
        self.replace_now(clip)
    }

    fn replace_now(&mut self, clip: LocalClip) -> u64 {
        self.clip = clip;
        self.generation = self.generation.wrapping_add(1);
        self.accepted_generation = None;
        self.retry_attempts = 0;
        self.pending_paste_generation = None;
        self.serving_paste_generation = None;
        self.requested_paste_generation = None;
        self.generation
    }

    fn replace_for_paste(&mut self, text: String) -> u64 {
        // An explicit Paste action must remain repeatable even when the new STT
        // result is byte-for-byte identical to the previous one.
        let generation = self.replace_now(LocalClip::Text(text));
        self.pending_paste_generation = Some(generation);
        generation
    }

    fn reset_connection(&mut self) {
        self.rejected_file_requests.clear();
        self.remote_file_response_lost = false;
        self.in_flight = None;
        self.ready = false;
        self.bootstrap_in_flight = false;
        self.accepted_generation = None;
        self.retry_attempts = 0;
        self.pending_paste_generation = None;
        self.serving_paste_generation = None;
        self.requested_paste_generation = None;
        if let Some(clip) = self.deferred_clip.take() {
            self.replace_now(clip);
        }
    }

    /// Build the mandatory first FormatList. Text can be tracked as the real
    /// clipboard offer immediately; files need a harmless text bootstrap and
    /// are advertised only after IronRDP reports the channel ready.
    fn begin_initial_offer(&mut self) -> Option<Vec<ClipboardFormat>> {
        if self.ready || self.bootstrap_in_flight || self.in_flight.is_some() {
            return None;
        }
        if matches!(
            self.clip,
            LocalClip::Files(_) | LocalClip::PendingFiles { .. }
        ) {
            self.bootstrap_in_flight = true;
        } else {
            self.in_flight = Some(self.generation);
        }
        Some(if matches!(self.clip, LocalClip::Empty) {
            Vec::new()
        } else {
            vec![ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)]
        })
    }

    fn mark_ready(&mut self) {
        self.ready = true;
    }

    fn is_ready(&self) -> bool {
        self.ready
    }

    fn begin_offer(&mut self, generation: u64) -> Option<LocalClipboardOffer> {
        if generation != self.generation
            || self.accepted_generation == Some(generation)
            || self.in_flight == Some(generation)
        {
            return None;
        }
        let offer = match &self.clip {
            LocalClip::PendingFiles { .. } => return None,
            LocalClip::Files(files) => LocalClipboardOffer::Files(to_file_descriptors(files)),
            LocalClip::Empty => LocalClipboardOffer::Text(Vec::new()),
            LocalClip::Text(_) => LocalClipboardOffer::Text(vec![ClipboardFormat::new(
                ClipboardFormatId::CF_UNICODETEXT,
            )]),
        };
        self.in_flight = Some(generation);
        Some(offer)
    }

    fn complete_offer(&mut self, ok: bool) -> LocalClipboardOfferResult {
        if self.bootstrap_in_flight {
            self.bootstrap_in_flight = false;
            if ok {
                self.retry_attempts = 0;
                return LocalClipboardOfferResult::AdvertiseCurrent {
                    generation: self.generation,
                };
            }
            let Some(delay) = CLIPBOARD_RETRY_DELAYS.get(self.retry_attempts).copied() else {
                tracing::warn!(
                    "clipboard: Windows repeatedly rejected CLIPRDR initialization; \
                     clipboard redirection is unavailable for this connection"
                );
                return LocalClipboardOfferResult::None;
            };
            self.retry_attempts += 1;
            return LocalClipboardOfferResult::RetryInitialization { delay };
        }
        let Some(generation) = self.in_flight.take() else {
            tracing::warn!("clipboard: received a FormatList response with no offer in flight");
            return LocalClipboardOfferResult::None;
        };
        if generation != self.generation {
            return LocalClipboardOfferResult::AdvertiseCurrent {
                generation: self.generation,
            };
        }
        if ok {
            self.accepted_generation = Some(generation);
            self.retry_attempts = 0;
            if self.pending_paste_generation == Some(generation) {
                return LocalClipboardOfferResult::PasteReady { generation };
            }
            return LocalClipboardOfferResult::None;
        }
        let Some(delay) = CLIPBOARD_RETRY_DELAYS.get(self.retry_attempts).copied() else {
            tracing::warn!(
                "clipboard: Windows repeatedly rejected the current clipboard offer; \
                 waiting for the next local clipboard change"
            );
            self.pending_paste_generation = None;
            if let Some(generation) = self.apply_deferred_clip() {
                return LocalClipboardOfferResult::AdvertiseCurrent { generation };
            }
            return LocalClipboardOfferResult::None;
        };
        self.retry_attempts += 1;
        LocalClipboardOfferResult::Retry { generation, delay }
    }

    fn consume_confirmed_paste(&mut self, generation: u64) -> bool {
        let confirmed = self.generation == generation
            && self.accepted_generation == Some(generation)
            && self.pending_paste_generation == Some(generation);
        if confirmed {
            self.pending_paste_generation = None;
            self.serving_paste_generation = Some(generation);
            self.requested_paste_generation = None;
        }
        confirmed
    }

    fn protects_current_paste(&self) -> bool {
        let current = Some(self.generation);
        self.pending_paste_generation == current || self.serving_paste_generation == current
    }

    fn begin_paste_data_response(&mut self) -> Option<u64> {
        let generation =
            (self.serving_paste_generation == Some(self.generation)).then_some(self.generation)?;
        self.requested_paste_generation = Some(generation);
        Some(generation)
    }

    fn finish_serving_paste(&mut self, generation: u64) -> Option<u64> {
        if self.serving_paste_generation != Some(generation) || self.generation != generation {
            return None;
        }
        self.serving_paste_generation = None;
        self.requested_paste_generation = None;
        self.apply_deferred_clip()
    }

    fn expire_unrequested_paste(&mut self, generation: u64) -> Option<u64> {
        if self.requested_paste_generation == Some(generation) {
            return None;
        }
        self.finish_serving_paste(generation)
    }

    fn apply_deferred_clip(&mut self) -> Option<u64> {
        let clip = self.deferred_clip.take()?;
        Some(self.replace_now(clip))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct FileIdentity {
    device: u64,
    inode: u64,
    modified: Option<std::time::SystemTime>,
}

impl FileIdentity {
    fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            modified: metadata.modified().ok(),
        }
    }
}

#[derive(Debug, Clone)]
struct LocalClipFile {
    identity: FileIdentity,
    /// Absolute path on disk.
    path: std::path::PathBuf,
    /// Wire name relative to the copied selection, `\`-separated.
    wire_name: String,
    size: u64,
    is_dir: bool,
}

type LocalClipState = Arc<Mutex<LocalClipboardState>>;

/// Walk the copied selection into the flat, relative-path list the Windows
/// clipboard expects. Reject incomplete selections rather than losing files.
fn collect_clipboard_files(roots: &[std::path::PathBuf]) -> Result<Vec<LocalClipFile>> {
    fn visit(
        path: &std::path::Path,
        wire_name: String,
        out: &mut Vec<LocalClipFile>,
    ) -> Result<()> {
        if out.len() >= MAX_CLIPBOARD_FILES {
            anyhow::bail!("The selection contains more than {MAX_CLIPBOARD_FILES} entries. Copy it in smaller groups.");
        }
        let metadata = std::fs::symlink_metadata(path).context("Cannot read a selected file")?;
        anyhow::ensure!(
            !metadata.is_symlink(),
            "The selection contains a symbolic link. Copy its target instead."
        );
        anyhow::ensure!(
            metadata.is_dir() || metadata.is_file(),
            "The selection contains an unsupported file type."
        );
        anyhow::ensure!(
            wire_name.encode_utf16().count() < 260,
            "A selected path is too long for the remote clipboard."
        );
        if metadata.is_dir() {
            out.push(LocalClipFile {
                identity: FileIdentity::from_metadata(&metadata),
                path: path.to_path_buf(),
                wire_name: wire_name.clone(),
                size: 0,
                is_dir: true,
            });
            for entry in std::fs::read_dir(path).context("Cannot read a selected folder")? {
                let child = entry.context("Cannot read a selected folder entry")?.path();
                let name = clipboard_file_name(&child)?;
                visit(&child, format!("{wire_name}\\{name}"), out)?;
            }
        } else if metadata.is_file() {
            out.push(LocalClipFile {
                identity: FileIdentity::from_metadata(&metadata),
                path: path.to_path_buf(),
                wire_name,
                size: metadata.len(),
                is_dir: false,
            });
        }
        Ok(())
    }

    let mut out = Vec::new();
    for root in roots {
        visit(root, clipboard_file_name(root)?.to_owned(), &mut out)?;
    }
    Ok(out)
}

fn clipboard_file_name(path: &std::path::Path) -> Result<&str> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("A selected file name is not valid Unicode.")?;
    anyhow::ensure!(
        !name.contains(['\\', ':', '*', '?', '"', '<', '>', '|']),
        "A selected file name is not supported on Windows."
    );
    Ok(name)
}

/// Build the CLIPRDR descriptors for the offered files (wire name is split
/// into `relative_path` + `name` as the encoder expects).
fn to_file_descriptors(files: &[LocalClipFile]) -> Vec<FileDescriptor> {
    files
        .iter()
        .map(|file| {
            let (relative_path, name) = match file.wire_name.rsplit_once('\\') {
                Some((path, name)) => (Some(path), name),
                None => (None, file.wire_name.as_str()),
            };
            let mut descriptor = FileDescriptor::new(name);
            if let Some(path) = relative_path {
                descriptor = descriptor.with_relative_path(path);
            }
            if file.is_dir {
                descriptor = descriptor.with_attributes(ClipboardFileAttributes::DIRECTORY);
            } else {
                descriptor = descriptor
                    .with_attributes(ClipboardFileAttributes::NORMAL)
                    .with_file_size(file.size);
            }
            descriptor
        })
        .collect()
}

/// Chunk size for pulling remote files (one outstanding request at a time).
const FETCH_CHUNK_BYTES: u32 = 1024 * 1024;

/// A file entry on the remote clipboard (from `FileGroupDescriptorW`).
#[derive(Debug, Clone)]
struct RemoteFileEntry {
    /// `\`-separated name relative to the copied selection.
    wire_name: String,
    size: Option<u64>,
    is_dir: bool,
}

#[derive(Debug)]
struct PlannedEntry {
    /// Index into the remote file list (CLIPRDR `lindex`).
    index: i32,
    dest: std::path::PathBuf,
    size: Option<u64>,
    is_dir: bool,
}

#[derive(Debug)]
struct CurrentFetchFile {
    file: std::fs::File,
    index: i32,
    /// Total size; not yet known while a SIZE request is outstanding.
    size: u64,
    needs_size: bool,
    offset: u64,
}

/// One remote clipboard offer being materialized for Finder.
#[derive(Debug)]
struct FetchJob {
    queue: std::collections::VecDeque<PlannedEntry>,
    current: Option<CurrentFetchFile>,
    cache_dir: std::path::PathBuf,
    cache_lease: Option<std::fs::File>,
    top_level_path: std::path::PathBuf,
    keep_cache: bool,
    reply: Option<std::sync::mpsc::Sender<FetchedFile>>,
}

impl Drop for FetchJob {
    fn drop(&mut self) {
        if !self.keep_cache {
            let _ = std::fs::remove_dir_all(&self.cache_dir);
        }
    }
}

/// State of the remote clipboard's file offer and the fetch pipeline.
#[derive(Debug)]
struct RemoteClipboard {
    generation: u64,
    files: Vec<RemoteFileEntry>,
    data_id: Option<u32>,
    job: Option<FetchJob>,
    next_stream_id: u32,
    /// Outstanding request: (stream id, was a SIZE request, requested bytes).
    outstanding: Option<(u32, bool, u32)>,
}

impl RemoteClipboard {
    fn offer(
        &mut self,
        files: Vec<RemoteFileEntry>,
        data_id: Option<u32>,
        tx: Sender<ClipSignal>,
    ) -> RemoteFileOffer {
        self.invalidate();
        self.files = files;
        self.data_id = data_id;
        let names = self
            .files
            .iter()
            .filter(|entry| !entry.wire_name.contains('\\'))
            .map(|entry| entry.wire_name.clone())
            .collect();
        RemoteFileOffer {
            names,
            generation: self.generation,
            tx,
            leases: Mutex::new(Vec::new()),
        }
    }

    fn request(
        &mut self,
        generation: u64,
        name: String,
        reply: std::sync::mpsc::Sender<FetchedFile>,
    ) -> Result<bool, String> {
        if generation != self.generation || self.job.is_some() {
            return Ok(false);
        }
        let dir = create_remote_clipboard_cache_dir()?;
        let mut job = plan_remote_clipboard_cache(self, &name, dir)?;
        job.reply = Some(reply);
        self.job = Some(job);
        Ok(true)
    }

    fn invalidate(&mut self) {
        self.job = None;
        self.outstanding = None;
        self.files.clear();
        self.data_id = None;
        self.generation = self.generation.wrapping_add(1);
    }
}

impl Default for RemoteClipboard {
    fn default() -> Self {
        Self {
            files: Vec::new(),
            data_id: None,
            job: None,
            // Some Windows clipboard owners treat zero as an uninitialized
            // correlation ID even though the field is formally an unsigned
            // integer. Start at one and skip zero after wrapping.
            generation: 0,
            next_stream_id: 1,
            outstanding: None,
        }
    }
}

#[derive(Debug)]
enum RemoteFetchAction {
    Idle,
    Request(FileContentsRequest),
    Ready,
}

/// Reject a server response that exceeds either the requested range or the
/// remaining size advertised for the remote file.
fn validate_remote_file_range(
    requested_size: u32,
    remaining_size: u64,
    response_len: usize,
) -> Result<(), String> {
    let response_len = u64::try_from(response_len)
        .map_err(|_| "remote file response length does not fit in u64".to_string())?;
    if response_len > u64::from(requested_size) {
        return Err(format!(
            "remote returned {response_len} bytes for a {requested_size}-byte request"
        ));
    }
    if response_len > remaining_size {
        return Err(format!(
            "remote returned {response_len} bytes with only {remaining_size} bytes remaining"
        ));
    }
    Ok(())
}

/// Plan one top-level item and its descendants into the local cache. Wire
/// names containing `..` components are rejected so a hostile server cannot
/// escape the cache directory.
fn plan_fetch_entries(
    remote: &RemoteClipboard,
    name: &str,
    dest: &std::path::Path,
) -> Result<std::collections::VecDeque<PlannedEntry>, String> {
    let prefix = format!("{name}\\");
    let mut queue = std::collections::VecDeque::new();
    let mut found_root = false;
    for (index, entry) in remote.files.iter().enumerate() {
        let relative: Option<std::path::PathBuf> = if entry.wire_name == name {
            found_root = true;
            Some(std::path::PathBuf::new())
        } else {
            entry
                .wire_name
                .strip_prefix(&prefix)
                .map(|sub| sub.split('\\').collect::<std::path::PathBuf>())
        };
        let Some(relative) = relative else { continue };
        if relative
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
            && !relative.as_os_str().is_empty()
        {
            return Err("The remote folder contains an invalid path.".into());
        }
        let dest_path = if relative.as_os_str().is_empty() {
            dest.to_path_buf()
        } else {
            dest.join(relative)
        };
        queue.push_back(PlannedEntry {
            index: i32::try_from(index).unwrap_or(i32::MAX),
            dest: dest_path,
            size: entry.size,
            is_dir: entry.is_dir,
        });
    }
    if !found_root {
        return Err(format!("'{name}' is no longer on the remote clipboard"));
    }
    Ok(queue)
}

fn create_remote_clipboard_cache_dir() -> Result<std::path::PathBuf, String> {
    #[cfg(not(test))]
    let root = std::env::temp_dir().join("RDP123").join("Clipboard");
    #[cfg(test)]
    let root = std::env::temp_dir().join(format!("rdp123-test-cache-{}", std::process::id()));
    std::fs::create_dir_all(&root).map_err(|error| format!("creating clipboard cache: {error}"))?;
    static CLEANER: Once = Once::new();
    CLEANER.call_once(|| {
        let root = root.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("rdp-cache-cleanup".into())
            .spawn(move || loop {
                cleanup_clipboard_caches(
                    &root,
                    std::time::SystemTime::now(),
                    Duration::from_secs(24 * 60 * 60),
                );
                std::thread::park_timeout(Duration::from_secs(60 * 60));
            })
        {
            tracing::warn!("clipboard cache cleanup could not start: {error}");
        }
    });
    let cache_dir = root.join(format!("transfer-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&cache_dir)
        .map_err(|error| format!("creating clipboard cache: {error}"))?;
    Ok(cache_dir)
}

/// Locks protect downloads and current pasteboard offers; the grace period
/// also protects Finder copies still running after the clipboard changes.
fn cleanup_clipboard_caches(
    root: &std::path::Path,
    now: std::time::SystemTime,
    retention: Duration,
) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let lease = if name.starts_with("owner-") || name.starts_with("transfer-") {
            let Ok(lease) = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path.join(".lease"))
            else {
                continue;
            };
            if lease.try_lock().is_err() {
                continue;
            }
            Some(lease)
        } else if uuid::Uuid::parse_str(&name).is_ok() {
            None
        } else {
            continue;
        };
        let old = lease
            .as_ref()
            .map_or_else(|| entry.metadata(), |file| file.metadata())
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > retention);
        if old {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

fn remote_top_level_destination(
    cache_dir: &std::path::Path,
    name: &str,
) -> Result<std::path::PathBuf, String> {
    let path = std::path::Path::new(name);
    let mut components = path.components();
    let is_single_normal_component = matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(_)), None)
    );
    if !is_single_normal_component {
        return Err(format!("invalid remote clipboard file name: '{name}'"));
    }
    Ok(cache_dir.join(path))
}

/// Publish a requested file or folder only after all its contents are downloaded.
fn plan_remote_clipboard_cache(
    remote: &RemoteClipboard,
    name: &str,
    cache_dir: std::path::PathBuf,
) -> Result<FetchJob, String> {
    let plan = (|| {
        let dest = remote_top_level_destination(&cache_dir.join("files"), name)?;
        let entries = plan_fetch_entries(remote, name, &dest)?;
        let lease = std::fs::File::create_new(cache_dir.join(".lease"))
            .map_err(|error| error.to_string())?;
        lease.lock().map_err(|error| error.to_string())?;
        Ok((dest, entries, lease))
    })();
    let (top_level_path, queue, lease) = plan.inspect_err(|_: &String| {
        let _ = std::fs::remove_dir_all(&cache_dir);
    })?;
    Ok(FetchJob {
        queue,
        current: None,
        cache_dir,
        cache_lease: Some(lease),
        top_level_path,
        keep_cache: false,
        reply: None,
    })
}

/// One bounded disk queue per connection. No filesystem call runs on the RDP loop.
struct ClipboardFileWorker {
    queue: Arc<FileWorkQueue>,
    stopped: Arc<AtomicBool>,
    generation: u64,
}

#[derive(Default)]
struct FileWorkQueue {
    items: Mutex<std::collections::VecDeque<(u64, ClipSignal)>>,
    ready: std::sync::Condvar,
}

impl ClipboardFileWorker {
    fn start(output: Sender<ClipSignal>) -> Self {
        let queue = Arc::new(FileWorkQueue::default());
        let worker_queue = queue.clone();
        let stopped = Arc::new(AtomicBool::new(false));
        let thread_stopped = stopped.clone();
        let result = std::thread::Builder::new()
            .name("rdp-clipboard-files".into())
            .spawn(move || {
                let mut remote = RemoteClipboard::default();
                loop {
                    let (generation, signal) = {
                        let mut items = worker_queue.items.lock().unwrap();
                        loop {
                            if thread_stopped.load(Ordering::Acquire) || output.is_closed() {
                                return;
                            }
                            if let Some(work) = items.pop_front() {
                                break work;
                            }
                            items = worker_queue.ready.wait(items).unwrap();
                        }
                    };
                    let result = match signal {
                        ClipSignal::CollectLocalFiles { id, paths } => {
                            let result = collect_clipboard_files(&paths)
                                .map_err(|error| format!("{error:#}"));
                            if output
                                .blocking_send(ClipSignal::CollectedLocalFiles { id, result })
                                .is_err()
                            {
                                break;
                            }
                            continue;
                        }
                        ClipSignal::RemoteFileList { files, data_id, tx } => {
                            let offer = remote.offer(files, data_id, tx);
                            if output
                                .blocking_send(ClipSignal::FileWorkResult {
                                    generation,
                                    signal: Box::new(ClipSignal::PreparedRemoteOffer(offer)),
                                })
                                .is_err()
                            {
                                break;
                            }
                            continue;
                        }
                        ClipSignal::InvalidateRemoteFiles => {
                            remote.invalidate();
                            continue;
                        }
                        ClipSignal::FetchFile {
                            generation,
                            name,
                            reply,
                        } => remote.request(generation, name, reply).map(|_| ()),
                        ClipSignal::RemoteFileContents { stream_id, data } => {
                            apply_remote_file_contents(&mut remote, stream_id, data)
                        }
                        _ => unreachable!("only disk work belongs on the file queue"),
                    };
                    let result = result.and_then(|()| loop {
                        if thread_stopped.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        match next_remote_fetch_action(&mut remote)? {
                            RemoteFetchAction::Idle => return Ok(()),
                            RemoteFetchAction::Ready => {
                                tracing::debug!("clipboard file request complete")
                            }
                            RemoteFetchAction::Request(request) => {
                                return output
                                    .blocking_send(ClipSignal::FileWorkResult {
                                        generation,
                                        signal: Box::new(ClipSignal::RequestRemoteFile(request)),
                                    })
                                    .map_err(|_| "session ended".into())
                            }
                        }
                    });
                    if let Err(reason) = result {
                        remote.outstanding = None;
                        remote.job = None;
                        if output
                            .blocking_send(ClipSignal::FileWorkResult {
                                generation,
                                signal: Box::new(ClipSignal::FileTransferFailed(reason)),
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            });
        if result.is_err() {
            stopped.store(true, Ordering::Release);
        }
        Self {
            queue,
            stopped,
            generation: 0,
        }
    }

    fn submit(&mut self, signal: ClipSignal) -> Result<()> {
        let mut items = self.queue.items.lock().unwrap();
        if self.stopped.load(Ordering::Acquire) {
            anyhow::bail!("The file clipboard worker is unavailable.");
        }
        if matches!(
            signal,
            ClipSignal::RemoteFileList { .. } | ClipSignal::InvalidateRemoteFiles
        ) {
            self.generation = self.generation.wrapping_add(1);
            // An obsolete selection must not delay the newest one or retain
            // Finder requests for files that are no longer on the clipboard.
            items.clear();
        }
        if items.len() >= 16 {
            anyhow::bail!("The file transfer is busy. Please retry copying the file.");
        }
        items.push_back((self.generation, signal));
        self.queue.ready.notify_one();
        Ok(())
    }

    fn current_result(&self, signal: ClipSignal) -> Option<ClipSignal> {
        match signal {
            ClipSignal::FileWorkResult { generation, signal } => {
                (generation == self.generation).then_some(*signal)
            }
            signal => Some(signal),
        }
    }
}

impl Drop for ClipboardFileWorker {
    fn drop(&mut self) {
        let mut items = self.queue.items.lock().unwrap();
        self.stopped.store(true, Ordering::Release);
        items.clear();
        self.queue.ready.notify_one();
    }
}

/// Advance local cache preparation until network input is needed. Keeping the
/// state transition separate from the RDP transport makes the full file
/// download path deterministic and testable.
fn next_remote_fetch_action(remote: &mut RemoteClipboard) -> Result<RemoteFetchAction, String> {
    loop {
        if remote.outstanding.is_some() {
            return Ok(RemoteFetchAction::Idle);
        }
        let data_id = remote.data_id;
        let Some(job) = remote.job.as_mut() else {
            return Ok(RemoteFetchAction::Idle);
        };

        if let Some(current) = &job.current {
            let (flags, requested, was_size) = if current.needs_size {
                (FileContentsFlags::SIZE, 8, true)
            } else {
                let remaining = current.size.saturating_sub(current.offset);
                let chunk = u32::try_from(remaining.min(u64::from(FETCH_CHUNK_BYTES)))
                    .unwrap_or(FETCH_CHUNK_BYTES);
                (FileContentsFlags::RANGE, chunk, false)
            };
            let stream_id = remote.next_stream_id.max(1);
            remote.next_stream_id = stream_id.wrapping_add(1).max(1);
            let request = FileContentsRequest {
                stream_id,
                index: current.index,
                flags,
                position: current.offset,
                requested_size: requested,
                data_id,
            };
            remote.outstanding = Some((stream_id, was_size, requested));
            return Ok(RemoteFetchAction::Request(request));
        }

        match job.queue.pop_front() {
            Some(entry) if entry.is_dir => {
                std::fs::create_dir_all(&entry.dest)
                    .map_err(|e| format!("creating {}: {e}", entry.dest.display()))?;
            }
            Some(entry) => {
                if let Some(parent) = entry.dest.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("creating {}: {e}", parent.display()))?;
                }
                let file = std::fs::File::create_new(&entry.dest).map_err(|error| {
                    if error.kind() == std::io::ErrorKind::AlreadyExists {
                        "Two remote files have the same name on this Mac. Copy them separately."
                            .to_owned()
                    } else {
                        format!("creating {}: {error}", entry.dest.display())
                    }
                })?;
                if entry.size == Some(0) {
                    continue; // empty file, nothing to fetch
                }
                job.current = Some(CurrentFetchFile {
                    file,
                    index: entry.index,
                    size: entry.size.unwrap_or(0),
                    needs_size: entry.size.is_none(),
                    offset: 0,
                });
            }
            None => {
                let Some(mut job) = remote.job.take() else {
                    return Ok(RemoteFetchAction::Idle);
                };
                let lease = job.cache_lease.take().ok_or("missing file cache lease")?;
                lease
                    .set_times(std::fs::FileTimes::new().set_modified(std::time::SystemTime::now()))
                    .map_err(|error| error.to_string())?;
                job.keep_cache = job
                    .reply
                    .take()
                    .is_some_and(|reply| reply.send((job.top_level_path.clone(), lease)).is_ok());
                return Ok(RemoteFetchAction::Ready);
            }
        }
    }
}

fn apply_remote_file_contents(
    remote: &mut RemoteClipboard,
    stream_id: u32,
    data: Option<Vec<u8>>,
) -> Result<(), String> {
    use std::io::Write as _;

    let Some((expected_id, was_size, requested_size)) = remote.outstanding else {
        return Ok(()); // stale response after a failed/cancelled job
    };
    if stream_id != expected_id {
        return Ok(());
    }
    remote.outstanding = None;

    let bytes = data.ok_or("the remote refused the transfer")?;
    let job = remote.job.as_mut().ok_or("no active transfer")?;
    let current = job.current.as_mut().ok_or("no file in progress")?;
    if was_size {
        let size: [u8; 8] = bytes
            .get(..8)
            .and_then(|b| b.try_into().ok())
            .ok_or("malformed size response")?;
        current.size = u64::from_le_bytes(size);
        current.needs_size = false;
        if current.size == 0 {
            job.current = None;
        }
    } else {
        if bytes.is_empty() {
            return Err("transfer ended early".to_string());
        }
        validate_remote_file_range(
            requested_size,
            current.size.saturating_sub(current.offset),
            bytes.len(),
        )?;
        current
            .file
            .write_all(&bytes)
            .map_err(|e| format!("writing file: {e}"))?;
        current.offset += bytes.len() as u64;
        if current.offset >= current.size {
            job.current = None;
        }
    }
    Ok(())
}

/// A logical mouse button.
#[derive(Debug, Clone, Copy)]
pub enum PointerButton {
    Left,
    Right,
    Middle,
}

/// UI-originated input, already translated into remote pixel coordinates.
#[derive(Debug, Clone)]
pub enum InputEvent {
    Key {
        keycode: u16,
        down: bool,
    },
    MouseMove {
        x: u16,
        y: u16,
    },
    MouseButton {
        button: PointerButton,
        down: bool,
        x: u16,
        y: u16,
    },
    Wheel {
        delta: i16,
        horizontal: bool,
    },
}

/// Commands the UI sends into a running session.
#[derive(Debug)]
pub enum SessionCommand {
    Input(Vec<InputEvent>),
    Resize {
        width: u16,
        height: u16,
        scale: Option<u32>,
    },
    /// Empty text withdraws the previous clipboard offer.
    LocalClipboard(String),
    /// Synchronize text from an external macOS STT tool, then paste it at the
    /// active remote Windows caret once CLIPRDR acknowledges the offer.
    PasteLocalClipboard(String),
    /// The user copied files in Finder; offer them to the remote clipboard.
    LocalClipboardFiles(Vec<std::path::PathBuf>),
    ReleaseAllKeys,
    Shutdown,
}

/// Events the session emits back to the UI. Delivered on the session thread —
/// the UI callback is responsible for hopping to the main thread.
pub enum SessionEvent {
    Connected {
        width: u16,
        height: u16,
    },
    FrameUpdated {
        x: u16,
        y: u16,
        width: u16,
        height: u16,
    },
    Resized {
        width: u16,
        height: u16,
    },
    /// A new pointer shape from the server, decoded to straight-alpha RGBA.
    /// Coordinates are in remote pixels.
    PointerBitmap {
        width: u16,
        height: u16,
        hotspot_x: u16,
        hotspot_y: u16,
        rgba: Vec<u8>,
    },
    /// The server asks for the default (arrow) pointer.
    PointerDefault,
    /// The server hides the pointer (e.g. touch input or full-screen video).
    PointerHidden,
    ClipboardRequested,
    ClipboardText(String),
    ClipboardFilesOffered(RemoteFileOffer),
    /// Preparing the remote clipboard files failed; no partial selection is
    /// published to Finder.
    ClipboardFilesFailed(String),
    /// Ask the user to trust a server key fingerprint. `is_change` is true when
    /// a *different* key was previously pinned. Reply true to proceed.
    CertificateApproval {
        host: String,
        port: u16,
        fingerprint: String,
        is_change: bool,
        reply: oneshot::Sender<bool>,
    },
    GatewayConsent {
        message: String,
        reply: std::sync::mpsc::Sender<bool>,
    },
    /// Open the Microsoft login page and return its final OAuth redirect URL.
    EntraSignIn {
        authorization_url: String,
        redirect_uri: String,
        reply: oneshot::Sender<std::result::Result<String, String>>,
    },
    /// The user accepted `fingerprint`; the app should persist it.
    CertTrusted {
        fingerprint: String,
    },
    /// The connection dropped and another reconnect attempt is scheduled.
    Reconnecting {
        attempt: u32,
        max_attempts: u32,
    },
    /// Automatic reconnect was enabled, but all attempts have failed.
    ReconnectFailed {
        reason: String,
    },
    Disconnected {
        reason: String,
    },
    Error(String),
}

/// Everything needed to open a connection. The password is held only for the
/// duration of the connect; callers should source it from the Keychain.
pub struct SessionConfig {
    pub avd: Option<Box<crate::avd::Launch>>,
    pub host: String,
    pub port: u16,
    pub gateway: Option<GatewayConfig>,
    pub username: String,
    pub password: String,
    pub domain: Option<String>,
    pub authentication: AuthenticationMode,
    pub width: u16,
    pub height: u16,
    pub scale: Option<u32>,
    pub expected_fingerprint: Option<String>,
    // --- RDP options ---
    pub color_depth: u32,
    /// FastPath transport compression (RDP 6.1 XCRUSH). EGFX/ZGFX and graphics
    /// codec compression remain protocol-managed independently.
    pub compression: bool,
    pub clipboard: ClipboardMode,
    /// Where remote audio plays (local playback, discarded, or left remote).
    pub audio: AudioMode,
    /// Graphics pipeline: EGFX (H.264/RemoteFX Progressive) or legacy bitmaps.
    pub graphics: GraphicsMode,
    /// When false, the remote stays at a fixed resolution (window resizes just scale it).
    pub dynamic_resolution: bool,
    pub administrative_session: bool,
    pub reconnect: bool,
    pub reconnect_per_minute: u32,
    /// Global setting: ⌘ sends Alt and ⌥ sends the Windows key.
    pub swap_cmd_alt: bool,
    /// Wake-on-LAN MAC address; a magic packet is broadcast before connecting.
    pub wake_mac: Option<String>,
    /// Keep the remote session awake: while the user is idle, tap an invisible
    /// F15 every [`KEEP_ALIVE_INTERVAL`] so idle-disconnect policies and the
    /// remote lock screen never trigger.
    pub keep_alive: bool,
}

impl Drop for SessionConfig {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

/// Handle to a running session held by the UI.
#[derive(Clone)]
pub struct SessionHandle {
    command_tx: Sender<SessionCommand>,
    framebuffer: Arc<SharedFramebuffer>,
    pending: Arc<PendingCommands>,
}

#[derive(Debug, Default)]
struct PendingValue<T> {
    value: Option<T>,
    queued: bool,
}

#[derive(Debug, Default)]
struct PendingCommands {
    mouse_move: Mutex<PendingValue<(u16, u16)>>,
    resize: Mutex<PendingValue<ResizeRequest>>,
    shutdown: AtomicBool,
    shutdown_notify: tokio::sync::Notify,
}

impl SessionHandle {
    /// Send a command; ignored if the session has already ended.
    pub fn command(&self, cmd: SessionCommand) {
        let _ = self.try_command(cmd);
    }

    /// Try to queue a command. Clipboard polling uses the return value to keep
    /// an unsent pasteboard change pending instead of silently losing it.
    pub fn try_command(&self, cmd: SessionCommand) -> bool {
        if let SessionCommand::Input(events) = &cmd {
            if let [InputEvent::MouseMove { x, y }] = events.as_slice() {
                return self.queue_latest(&self.pending.mouse_move, (*x, *y), cmd);
            }
        }
        match cmd {
            SessionCommand::Resize {
                width,
                height,
                scale,
            } => self.queue_latest(&self.pending.resize, (width, height, scale), cmd),
            SessionCommand::Shutdown => {
                self.pending.shutdown.store(true, Ordering::Release);
                self.pending.shutdown_notify.notify_one();
                let _ = self.command_tx.try_send(SessionCommand::Shutdown);
                true
            }
            command => self.enqueue(command),
        }
    }

    // Reserve the last slot for a release, behind all earlier key presses.
    fn enqueue(&self, command: SessionCommand) -> bool {
        let Ok(slot) = self.command_tx.try_reserve() else {
            return false;
        };
        if self.command_tx.capacity() == 0 && !matches!(command, SessionCommand::ReleaseAllKeys) {
            if matches!(command, SessionCommand::Input(ref events) if events.iter().any(|event|
                matches!(event, InputEvent::Key { down: false, .. } | InputEvent::MouseButton { down: false, .. })))
            {
                slot.send(SessionCommand::ReleaseAllKeys);
            }
            return false;
        }
        slot.send(command);
        true
    }

    pub fn framebuffer(&self) -> Arc<SharedFramebuffer> {
        self.framebuffer.clone()
    }

    // One queued marker per slot; the receiver takes the most recent value.
    fn queue_latest<T>(
        &self,
        slot: &Mutex<PendingValue<T>>,
        value: T,
        marker: SessionCommand,
    ) -> bool {
        {
            let mut pending = slot.lock().unwrap();
            pending.value = Some(value);
            if pending.queued {
                return true;
            }
            pending.queued = true;
        }
        let queued = self.enqueue(marker);
        if !queued {
            slot.lock().unwrap().queued = false;
        }
        queued
    }
}

/// Start a session on a dedicated thread and return a handle immediately.
pub fn spawn(config: SessionConfig, event_cb: EventCb) -> SessionHandle {
    let framebuffer = SharedFramebuffer::new();
    let (command_tx, command_rx) = channel(COMMAND_QUEUE_CAPACITY);
    let fb = framebuffer.clone();
    let pending = Arc::new(PendingCommands::default());
    let thread_pending = pending.clone();

    std::thread::Builder::new()
        .name("rdp-session".to_string())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    event_cb(SessionEvent::Error(format!("runtime: {e}")));
                    return;
                }
            };
            rt.block_on(run(config, fb, command_rx, thread_pending, event_cb));
        })
        .expect("spawn session thread");

    SessionHandle {
        command_tx,
        framebuffer,
        pending,
    }
}

type FetchedFile = (std::path::PathBuf, std::fs::File);

pub struct RemoteFileOffer {
    names: Vec<String>,
    generation: u64,
    tx: Sender<ClipSignal>,
    leases: Mutex<Vec<std::fs::File>>,
}

impl Drop for RemoteFileOffer {
    fn drop(&mut self) {
        for lease in self.leases.get_mut().unwrap() {
            let _ = lease
                .set_times(std::fs::FileTimes::new().set_modified(std::time::SystemTime::now()));
        }
    }
}

impl RemoteFileOffer {
    pub fn len(&self) -> usize {
        self.names.len()
    }
    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// Called on the pasteboard worker, never on the AppKit or RDP thread.
    pub fn fetch(&self, index: usize) -> Option<std::path::PathBuf> {
        let name = self.names.get(index)?.clone();
        let (reply, result) = std::sync::mpsc::channel();
        self.tx
            .blocking_send(ClipSignal::FetchFile {
                generation: self.generation,
                name,
                reply,
            })
            .ok()?;
        let (path, lease) = result.recv().ok()?;
        self.leases.lock().unwrap().push(lease);
        Some(path)
    }
}

enum ClipSignal {
    FileWorkResult {
        generation: u64,
        signal: Box<ClipSignal>,
    },
    CollectLocalFiles {
        id: uuid::Uuid,
        paths: Vec<std::path::PathBuf>,
    },
    CollectedLocalFiles {
        id: uuid::Uuid,
        result: Result<Vec<LocalClipFile>, String>,
    },
    PreparedRemoteOffer(RemoteFileOffer),
    RequestRemoteFile(FileContentsRequest),
    FileTransferFailed(String),
    FetchFile {
        generation: u64,
        name: String,
        reply: std::sync::mpsc::Sender<FetchedFile>,
    },
    /// Send the mandatory non-file FormatList that completes CLIPRDR setup.
    InitializeClipboard,
    /// Advertise the current local clipboard generation. Stale retries are
    /// ignored when a newer macOS copy has already replaced it.
    AdvertiseLocal {
        generation: u64,
    },
    /// Windows accepted the clipboard text prepared for an external STT
    /// insertion, so it is now safe to inject remote Ctrl+V.
    PasteAccepted {
        generation: u64,
    },
    /// Windows did not request the dictated clipboard data after Ctrl+V.
    PasteDataTimedOut {
        generation: u64,
    },
    /// Serve one FileContents chunk or size to the remote.
    SubmitFileContents(FileContentsResponse<'static>),
    /// The remote clipboard's file list arrived (parsed FileGroupDescriptorW).
    RemoteFileList {
        tx: Sender<ClipSignal>,
        files: Vec<RemoteFileEntry>,
        data_id: Option<u32>,
    },
    /// One FileContents response for our fetch pipeline (`None` = error).
    RemoteFileContents {
        stream_id: u32,
        data: Option<Vec<u8>>,
    },
    InitiatePaste(ClipboardFormatId),
    InvalidateRemoteFiles,
    SubmitData {
        response: OwnedFormatDataResponse,
        paste_generation: Option<u64>,
    },
    RemoteText(String),
}

/// Give up after this many consecutive failed reconnect attempts.
const MAX_RECONNECT_FAILURES: u32 = 20;
/// Attempts for the very first connect. A few retries let a just-granted macOS
/// Local Network permission (or a transient blip) succeed instead of failing.
const MAX_INITIAL_FAILURES: u32 = 4;
/// Initial attempts when Wake-on-LAN is configured: the host may need to boot
/// or resume, which takes far longer than a permission blip.
const MAX_INITIAL_FAILURES_WOL: u32 = 20;
/// Delay between initial-connect retries.
const INITIAL_RETRY_DELAY: Duration = Duration::from_secs(2);
/// Bound the TCP connect so a Local-Network-blocked LAN connect fails fast with
/// a clear message rather than hanging on the long OS default.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
/// Start an alternative without cancelling a slower, potentially working
/// connection. The outer CONNECT_TIMEOUT bounds all attempts, including DNS.
const ADDRESS_CONNECT_DELAY: Duration = Duration::from_millis(250);
/// TCP keepalive probes notice a dead peer after sleep, a Wi-Fi or VPN change,
/// or a host that lost power. Without them an idle session waits forever on a
/// read and never reconnects.
const TCP_KEEPALIVE: socket2::TcpKeepalive = socket2::TcpKeepalive::new()
    .with_time(Duration::from_secs(15))
    .with_interval(Duration::from_secs(5))
    .with_retries(3);
const PROTOCOL_TIMEOUT: Duration = Duration::from_secs(30);

/// Why a single session attempt ended.
enum SessionEnd {
    /// User closed the window (or dropped the handle) — do not reconnect.
    UserQuit,
    GatewayIdleTimeout,
    /// Connection dropped — reconnect if enabled.
    Disconnected(String),
}

/// What the reconnect loop should do after one attempt.
enum Outcome {
    Stop,
    Fail {
        reason: String,
        event: TerminalEvent,
    },
    /// Wait `delay`, then try again. A reconnect attempt is announced when
    /// `reconnect_attempt` is present; initial-connect retries stay silent.
    Retry {
        delay: Duration,
        reconnect_attempt: Option<u32>,
    },
}

#[derive(Clone, Copy)]
enum TerminalEvent {
    Error,
    Disconnected,
    ReconnectFailed,
}

enum ConnectFailure {
    Retryable(anyhow::Error),
    Fatal(anyhow::Error),
}

impl ConnectFailure {
    fn retryable(error: impl Into<anyhow::Error>) -> Self {
        Self::Retryable(error.into())
    }

    fn fatal(error: impl Into<anyhow::Error>) -> Self {
        Self::Fatal(error.into())
    }

    fn into_parts(self) -> (anyhow::Error, bool) {
        match self {
            Self::Retryable(error) => (error, true),
            Self::Fatal(error) => (error, false),
        }
    }
}

/// Delay between reconnect attempts, derived from the per-minute cap.
fn reconnect_delay(config: &SessionConfig) -> Duration {
    Duration::from_millis(60_000u64.div_ceil(u64::from(config.reconnect_per_minute.clamp(1, 60))))
}

fn after_active_session(
    end: SessionEnd,
    config: &SessionConfig,
    gateway_ended: bool,
    idle_enforced: bool,
) -> Outcome {
    use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
    let reason = match end {
        SessionEnd::UserQuit => return Outcome::Stop,
        // Read and write can report different errors for the same revoked tunnel.
        // Use the gateway worker's decision before considering a reconnect.
        _ if gateway_ended => gateway::AUTHORIZATION_ENDED.into(),
        SessionEnd::GatewayIdleTimeout => "The RD Gateway idle time limit was reached.".into(),
        SessionEnd::Disconnected(reason) => {
            let idle_expired = idle_enforced
                && reason
                    == ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::IdleTimeout)
                        .description();
            if config.reconnect && !ends_for_good(&reason) && !idle_expired {
                return Outcome::Retry {
                    delay: reconnect_delay(config),
                    reconnect_attempt: Some(1),
                };
            }
            reason
        }
    };
    Outcome::Fail {
        reason,
        event: TerminalEvent::Disconnected,
    }
}

async fn run(
    mut config: SessionConfig,
    framebuffer: Arc<SharedFramebuffer>,
    mut command_rx: Receiver<SessionCommand>,
    pending: Arc<PendingCommands>,
    mut event_cb: EventCb,
) {
    if let Some(launch) = config.avd.take() {
        ensure_crypto_provider();
        let result = cancel_on_shutdown(
            &pending,
            azure::run(
                *launch,
                &config,
                &framebuffer,
                command_rx,
                &pending,
                &event_cb,
            ),
        )
        .await;
        if let Some(Err(error)) = result {
            event_cb(SessionEvent::Error(error.to_string()));
        }
        return;
    }
    if let Err(error) = config.authentication.validate_username(&config.username) {
        event_cb(SessionEvent::Error(error.to_string()));
        return;
    }
    ensure_crypto_provider();
    let mut rdsaad_client = if config.authentication == AuthenticationMode::EntraWeb {
        match RdsAadClient::new(&config.host) {
            Ok(client) => Some(client),
            Err(error) => {
                event_cb(SessionEvent::Error(format!("{error:#}")));
                return;
            }
        }
    } else {
        None
    };
    let local_clip: LocalClipState = Arc::new(Mutex::new(LocalClipboardState::default()));
    // One audio player for the whole session (reconnects reuse it). Missing
    // audio is never fatal — the session simply runs silent.
    let audio = if config.audio == AudioMode::ThisComputer {
        match crate::audio::AudioPlayer::start() {
            Ok(player) => Some(player),
            Err(e) => {
                tracing::warn!("audio playback unavailable: {e:#}");
                None
            }
        }
    } else {
        None
    };
    // Keys trusted during this session so retries never re-prompt for the cert.
    let mut session_trusted: Option<String> = config.expected_fingerprint.clone();
    let mut connected_once = false;
    let mut failures: u32 = 0;
    // Wake-on-LAN: parsed once; a packet goes out before every initial attempt
    // (a machine that is already awake simply ignores it).
    let wake_mac = if config.gateway.is_none() {
        config.wake_mac.as_deref().and_then(crate::wol::parse_mac)
    } else {
        None
    };
    let max_initial_failures = if wake_mac.is_some() {
        MAX_INITIAL_FAILURES_WOL
    } else {
        MAX_INITIAL_FAILURES
    };

    loop {
        if !connected_once {
            if let Some(mac) = wake_mac {
                match crate::wol::send_magic_packet(mac) {
                    Ok(()) => {
                        if failures == 0 {
                            tracing::info!("wol: magic packet sent");
                        }
                    }
                    Err(e) => tracing::warn!("wol: sending the magic packet failed: {e}"),
                }
            }
        }
        let (clip_tx, clip_rx) = channel::<ClipSignal>(CLIPBOARD_QUEUE_CAPACITY);
        let Some(connection) = cancel_on_shutdown(
            &pending,
            connect(
                &config,
                &mut rdsaad_client,
                &mut session_trusted,
                local_clip.clone(),
                clip_tx.clone(),
                audio.as_ref(),
                &pending.shutdown,
                &mut event_cb,
            ),
        )
        .await
        else {
            break;
        };
        let outcome = match connection {
            Ok((connection_result, framed, policy)) => {
                connected_once = true;
                failures = 0;
                if audio.is_some() && policy.audio {
                    // Joined channel = the host accepted audio redirection; a
                    // missing join means it is disabled server-side (GPO or a
                    // stopped Windows Audio service), not a client problem.
                    match connection_result
                        .static_channels
                        .get_channel_id_by_type::<Rdpsnd>()
                    {
                        Some(id) => tracing::info!("rdpsnd: channel joined (id {id})"),
                        None => tracing::warn!(
                            "rdpsnd: the server did not join the audio channel — audio \
                             redirection is disabled on the host"
                        ),
                    }
                }
                if !config.reconnect {
                    config.password.zeroize();
                    if let Some(gateway) = &mut config.gateway {
                        gateway.password.zeroize();
                    }
                }
                let end = run_session(
                    connection_result,
                    framed,
                    &policy,
                    &mut config,
                    &framebuffer,
                    &mut command_rx,
                    &pending,
                    clip_rx,
                    clip_tx,
                    &local_clip,
                    &event_cb,
                )
                .await;
                after_active_session(
                    end,
                    &config,
                    policy.authorization_ended(),
                    policy.idle_timeout.is_some(),
                )
            }
            Err(failure) => {
                let (error, retryable) = failure.into_parts();
                // `{error:#}` keeps the underlying io/TLS/auth cause.
                let reason = format!("{error:#}");
                if !connected_once && retryable {
                    // Transport and incomplete handshakes can recover while Windows starts.
                    failures += 1;
                    if failures >= max_initial_failures {
                        Outcome::Fail {
                            reason,
                            event: TerminalEvent::Error,
                        }
                    } else {
                        Outcome::Retry {
                            delay: INITIAL_RETRY_DELAY,
                            reconnect_attempt: None,
                        }
                    }
                } else if !connected_once {
                    Outcome::Fail {
                        reason,
                        event: TerminalEvent::Error,
                    }
                } else if !config.reconnect {
                    Outcome::Fail {
                        reason,
                        event: TerminalEvent::Disconnected,
                    }
                } else if !retryable {
                    Outcome::Fail {
                        reason,
                        event: TerminalEvent::ReconnectFailed,
                    }
                } else {
                    failures += 1;
                    if failures >= MAX_RECONNECT_FAILURES {
                        Outcome::Fail {
                            reason,
                            event: TerminalEvent::ReconnectFailed,
                        }
                    } else {
                        Outcome::Retry {
                            delay: reconnect_delay(&config),
                            reconnect_attempt: Some(failures + 1),
                        }
                    }
                }
            }
        };

        match outcome {
            Outcome::Stop => break,
            Outcome::Fail { reason, event } => {
                let reason = user_facing_disconnect_reason(&reason);
                match event {
                    TerminalEvent::Error => event_cb(SessionEvent::Error(reason)),
                    TerminalEvent::Disconnected => event_cb(SessionEvent::Disconnected { reason }),
                    TerminalEvent::ReconnectFailed => {
                        event_cb(SessionEvent::ReconnectFailed { reason })
                    }
                }
                break;
            }
            Outcome::Retry {
                delay,
                reconnect_attempt,
            } => {
                if drain_should_stop(&mut command_rx, &pending, &mut config, &local_clip) {
                    break;
                }
                if let Some(attempt) = reconnect_attempt {
                    event_cb(SessionEvent::Reconnecting {
                        attempt,
                        max_attempts: MAX_RECONNECT_FAILURES,
                    });
                }
                if wait_for_retry(delay, &mut command_rx, &pending, &mut config, &local_clip).await
                {
                    break;
                }
            }
        }
    }
}

/// A resize observed while disconnected becomes the size of the next connect,
/// so the session comes back matching the current window.
fn absorb_offline_command(
    command: Option<SessionCommand>,
    config: &mut SessionConfig,
    local_clip: &LocalClipState,
) {
    match command {
        Some(SessionCommand::Resize {
            width,
            height,
            scale,
        }) => {
            config.width = width;
            config.height = height;
            config.scale = scale;
        }
        Some(SessionCommand::LocalClipboard(text)) => {
            local_clip.lock().unwrap().replace_text(text);
        }
        Some(SessionCommand::PasteLocalClipboard(text))
            if text.len() <= MAX_CLIPBOARD_TEXT_BYTES =>
        {
            // Keep the dictated text available after reconnecting, but never
            // perform a delayed paste into a potentially different remote caret.
            local_clip.lock().unwrap().replace(LocalClip::Text(text));
        }
        Some(SessionCommand::LocalClipboardFiles(paths)) => {
            local_clip.lock().unwrap().replace(LocalClip::PendingFiles {
                id: uuid::Uuid::new_v4(),
                paths,
            });
        }
        _ => {}
    }
}

async fn wait_for_retry(
    delay: Duration,
    command_rx: &mut Receiver<SessionCommand>,
    pending: &PendingCommands,
    config: &mut SessionConfig,
    local_clip: &LocalClipState,
) -> bool {
    let deadline = tokio::time::Instant::now() + delay;
    loop {
        if pending.shutdown.swap(false, Ordering::AcqRel) {
            return true;
        }
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return false,
            command = command_rx.recv() => match command {
                Some(SessionCommand::Shutdown) | None => return true,
                Some(command) => {
                    absorb_offline_command(
                        resolve_pending_command(command, pending),
                        config,
                        local_clip,
                    );
                }
            }
        }
    }
}

/// Drain any pending commands between reconnects. Returns true if the session
/// should stop (the window was closed, so a Shutdown is queued or all senders
/// are gone).
fn drain_should_stop(
    command_rx: &mut Receiver<SessionCommand>,
    pending: &PendingCommands,
    config: &mut SessionConfig,
    local_clip: &LocalClipState,
) -> bool {
    use tokio::sync::mpsc::error::TryRecvError;
    if pending.shutdown.swap(false, Ordering::AcqRel) {
        return true;
    }
    loop {
        match command_rx.try_recv() {
            Ok(SessionCommand::Shutdown) => return true,
            Ok(command) => {
                absorb_offline_command(
                    resolve_pending_command(command, pending),
                    config,
                    local_clip,
                );
            }
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => return true,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_session(
    connection_result: ConnectionResult,
    framed: SessionFramed,
    policy: &gateway::Policy,
    config: &mut SessionConfig,
    framebuffer: &SharedFramebuffer,
    command_rx: &mut Receiver<SessionCommand>,
    pending: &PendingCommands,
    mut clip_rx: Receiver<ClipSignal>,
    clip_tx: Sender<ClipSignal>,
    local_clip: &LocalClipState,
    event_cb: &EventCb,
) -> SessionEnd {
    let width = connection_result.desktop_size.width;
    let height = connection_result.desktop_size.height;
    if width > crate::profile::MAX_REMOTE_DIMENSION || height > crate::profile::MAX_REMOTE_DIMENSION
    {
        return SessionEnd::Disconnected(format!(
            "server negotiated an unreasonable desktop size {width}x{height}"
        ));
    }
    framebuffer.resize(width, height);
    let mut image = DecodedImage::new(PIXEL_FORMAT, width, height);
    let activation_factory = connection_result.activation_factory;
    let mut active_stage = ActiveStageBuilder {
        static_channels: connection_result.static_channels,
        user_channel_id: connection_result.user_channel_id,
        io_channel_id: connection_result.io_channel_id,
        message_channel_id: connection_result.message_channel_id,
        share_id: connection_result.share_id,
        compression_type: connection_result.compression_type,
        enable_server_pointer: connection_result.enable_server_pointer,
        pointer_software_rendering: connection_result.pointer_software_rendering,
    }
    .build();
    let mut input_db = Database::new();

    // Split the stream so a write blocked on TCP backpressure can never stall
    // reads: reads run here, writes drain on a dedicated task.
    let (mut reader, writer) = split_tokio_framed(framed);
    let (out_tx, out_rx) = channel::<Vec<u8>>(OUTPUT_QUEUE_CAPACITY);
    let mut writer_task = tokio::spawn(writer_loop(writer, out_rx));
    if let Err(error) =
        synchronize_initial_keyboard_state(&mut active_stage, &mut image, &out_tx).await
    {
        drop(out_tx);
        writer_task.abort();
        return SessionEnd::Disconnected(format!("{error:#}"));
    }
    event_cb(SessionEvent::Connected { width, height });
    // With clipboard disabled the sender is dropped at connect; stop polling the
    // closed channel or the select loop would spin at 100% CPU.
    let mut clip_open = true;
    let mut remote_clip = ClipboardFileWorker::start(clip_tx);
    if policy.files {
        let state = local_clip.lock().unwrap();
        if let LocalClip::PendingFiles { id, paths } = &state.clip {
            let _ = remote_clip.submit(ClipSignal::CollectLocalFiles {
                id: *id,
                paths: paths.clone(),
            });
        }
    }
    let mut clipboard_timeout_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + CLIPBOARD_TIMEOUT_TICK,
        CLIPBOARD_TIMEOUT_TICK,
    );
    clipboard_timeout_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Idle keep-alive bookkeeping: `last_input` is pushed forward by every real
    // user command, so the timer arm below only fires after a full idle
    // interval. The tap is also skipped while a key is held so the injected
    // F15 can never merge with a modifier the user is pressing.
    let mut last_input = tokio::time::Instant::now();
    let mut pending_resize = None;

    let end = cancel_on_shutdown(pending, async {
        loop {
            if let Err(error) = flush_pending_resize(&mut pending_resize, &mut active_stage, &out_tx).await {
                break SessionEnd::Disconnected(format!("{error:#}"));
            }
            let (rejected, response_lost) = {
                let mut state = local_clip.lock().unwrap();
                (std::mem::take(&mut state.rejected_file_requests),
                 std::mem::take(&mut state.remote_file_response_lost))
            };
            for stream_id in rejected {
                if let Err(error) = send_cliprdr(&mut active_stage, &out_tx, |clipboard| {
                    clipboard.submit_file_contents(FileContentsResponse::new_error(stream_id))
                }).await {
                    tracing::warn!("clipboard: could not reject file request: {error:#}");
                }
            }
            if response_lost {
                let _ = remote_clip.submit(ClipSignal::InvalidateRemoteFiles);
                event_cb(SessionEvent::ClipboardFilesFailed(
                    "The file transfer is busy. Please retry copying the file.".into(),
                ));
            }
            tokio::select! {
                _ = tokio::time::sleep_until(last_input.checked_add(policy.idle_timeout.unwrap_or_default()).unwrap_or(last_input)),
                    if policy.idle_timeout.is_some() => break SessionEnd::GatewayIdleTimeout,
                _ = &mut writer_task => {
                    break SessionEnd::Disconnected("The connection stopped sending data or timed out.".into());
                }
                cmd = command_rx.recv() => {
                    let Some(cmd) = cmd else { break SessionEnd::UserQuit };
                    let Some(cmd) = resolve_pending_command(cmd, pending) else {
                        continue;
                    };
                    if !policy.clipboard && matches!(cmd, SessionCommand::LocalClipboard(_)
                        | SessionCommand::LocalClipboardFiles(_) | SessionCommand::PasteLocalClipboard(_)) {
                        continue;
                    }
                    let cmd = if !policy.files && matches!(cmd, SessionCommand::LocalClipboardFiles(_)) {
                        SessionCommand::LocalClipboard(String::new())
                    } else { cmd };
                    if matches!(cmd, SessionCommand::Input(_)) {
                        last_input = tokio::time::Instant::now();
                    }
                    match handle_command(
                        cmd, config, &mut reader, &out_tx, &mut active_stage, &mut image,
                        &activation_factory, &mut input_db, framebuffer, local_clip,
                        &mut remote_clip, &mut pending_resize, event_cb,
                    ).await {
                        Ok(true) => break SessionEnd::UserQuit,
                        Ok(false) => {}
                        Err(e) => break SessionEnd::Disconnected(format!("{e:#}")),
                    }
                }

                sig = clip_rx.recv(), if clip_open => {
                    match sig {
                        Some(sig) => {
                            let is_external_paste = matches!(sig, ClipSignal::PasteAccepted { .. });
                            match handle_clip_signal(
                                sig,
                                &mut reader,
                                &out_tx,
                                &mut active_stage,
                                &mut image,
                                &activation_factory,
                                &mut input_db,
                                framebuffer,
                                local_clip,
                                &mut remote_clip,
                                event_cb,
                            ).await {
                                Ok(true) => break SessionEnd::Disconnected(REMOTE_ENDED.to_string()),
                                Ok(false) => {
                                    if is_external_paste {
                                        last_input = tokio::time::Instant::now();
                                    }
                                }
                                Err(e) => tracing::warn!("clipboard: {e}"),
                            }
                        }
                        None => clip_open = false,
                    }
                }

                _ = clipboard_timeout_tick.tick(), if policy.clipboard && config.clipboard.enabled() => {
                    if let Err(error) = send_cliprdr(&mut active_stage, &out_tx, |clipboard| {
                        clipboard.drive_timeouts()
                    }).await {
                        tracing::warn!("clipboard: timeout maintenance failed: {error:#}");
                    }
                }

                // Idle keep-alive. Disabled unless enabled and no key is held; the
                // sleep target moves with `last_input`, so any real input reschedules
                // it and the tap only fires after a full idle interval.
                _ = tokio::time::sleep_until(last_input + KEEP_ALIVE_INTERVAL),
                    if config.keep_alive && policy.idle_timeout.is_none() && !any_key_held(&input_db) =>
                {
                    match send_keepalive_tap(
                        &mut reader, &out_tx, &mut active_stage, &mut image,
                        &activation_factory, &mut input_db, framebuffer, event_cb,
                    ).await {
                        Ok(true) => break SessionEnd::Disconnected(REMOTE_ENDED.to_string()),
                        Ok(false) => {}
                        Err(e) => break SessionEnd::Disconnected(format!("{e:#}")),
                    }
                    last_input = tokio::time::Instant::now();
                }

                pdu = reader.read_pdu() => {
                    match pdu {
                        Ok((action, payload)) => match active_stage.process(&mut image, action, &payload, reader.last_read_at()) {
                            Ok(outputs) => match drain_outputs(
                                outputs,
                                &mut reader,
                                &out_tx,
                                &mut active_stage,
                                &activation_factory,
                                &mut image,
                                framebuffer,
                                event_cb,
                            ).await {
                                Ok(true) => break SessionEnd::Disconnected(REMOTE_ENDED.to_string()),
                                Ok(false) => {}
                                Err(e) => break SessionEnd::Disconnected(format!("{e:#}")),
                            },
                            Err(e) => break SessionEnd::Disconnected(format!("{e:#}")),
                        },
                        Err(e) => break SessionEnd::Disconnected(format!("{e:#}")),
                    }
                }
            }
        }
    }).await;
    let end = match end {
        Some(end) => end,
        None => {
            let _ = tokio::time::timeout(
                SHUTDOWN_FLUSH,
                handle_command(
                    SessionCommand::Shutdown,
                    config,
                    &mut reader,
                    &out_tx,
                    &mut active_stage,
                    &mut image,
                    &activation_factory,
                    &mut input_db,
                    framebuffer,
                    local_clip,
                    &mut remote_clip,
                    &mut pending_resize,
                    event_cb,
                ),
            )
            .await;
            SessionEnd::UserQuit
        }
    };

    // Close the queue so the writer drains and exits. On a clean quit, wait for
    // the drain (bounded) so the graceful-shutdown PDU is flushed; then abort so
    // a task blocked on a wedged socket can never leak.
    drop(out_tx);
    if matches!(end, SessionEnd::UserQuit) {
        let _ = tokio::time::timeout(SHUTDOWN_FLUSH, &mut writer_task).await;
    }
    writer_task.abort();
    end
}

async fn cancel_on_shutdown<T>(
    pending: &PendingCommands,
    work: impl std::future::Future<Output = T>,
) -> Option<T> {
    if pending.shutdown.load(Ordering::Acquire) {
        return None;
    }
    tokio::select! {
        biased;
        _ = pending.shutdown_notify.notified() => None,
        result = work => Some(result),
    }
}

fn resolve_pending_command(
    command: SessionCommand,
    pending: &PendingCommands,
) -> Option<SessionCommand> {
    match command {
        SessionCommand::Shutdown => pending
            .shutdown
            .swap(false, Ordering::AcqRel)
            .then_some(SessionCommand::Shutdown),
        SessionCommand::Input(events)
            if matches!(events.as_slice(), [InputEvent::MouseMove { .. }]) =>
        {
            let mut slot = pending.mouse_move.lock().unwrap();
            slot.queued = false;
            slot.value
                .take()
                .map(|(x, y)| SessionCommand::Input(vec![InputEvent::MouseMove { x, y }]))
        }
        SessionCommand::Resize { .. } => {
            let mut slot = pending.resize.lock().unwrap();
            slot.queued = false;
            slot.value
                .take()
                .map(|(width, height, scale)| SessionCommand::Resize {
                    width,
                    height,
                    scale,
                })
        }
        command => Some(command),
    }
}

/// Drain queued frames to the socket. Runs concurrently with the read loop so a
/// blocked write never stalls reads.
async fn writer_loop(mut writer: SessionWriter, mut out_rx: Receiver<Vec<u8>>) {
    while let Some(bytes) = out_rx.recv().await {
        if !matches!(
            tokio::time::timeout(PROTOCOL_TIMEOUT, writer.write_all(&bytes)).await,
            Ok(Ok(()))
        ) {
            tracing::debug!("write failed or timed out, stopping writer");
            break;
        }
    }
}

async fn connect(
    config: &SessionConfig,
    rdsaad_client: &mut Option<RdsAadClient>,
    session_trusted: &mut Option<String>,
    local_clip: LocalClipState,
    clip_tx: Sender<ClipSignal>,
    audio: Option<&crate::audio::AudioPlayer>,
    shutdown: &AtomicBool,
    event_cb: &mut EventCb,
) -> std::result::Result<(ConnectionResult, SessionFramed, gateway::Policy), ConnectFailure> {
    let (stream, client_addr, policy): (Box<dyn RdpTransport>, _, _) =
        if let Some(settings) = &config.gateway {
            let (stream, addr, policy) =
                gateway::open(settings, &config.host, config.port, shutdown, event_cb).await?;
            (Box::new(stream), addr, policy)
        } else {
            let tcp = connect_tcp(&config.host, config.port).await?;
            tcp.set_nodelay(true).ok();
            if let Err(error) = socket2::SockRef::from(&tcp).set_tcp_keepalive(&TCP_KEEPALIVE) {
                tracing::warn!("could not enable TCP keepalive: {error}");
            }
            let addr = tcp
                .local_addr()
                .context("resolving local address")
                .map_err(ConnectFailure::fatal)?;
            (Box::new(tcp), addr, gateway::Policy::UNRESTRICTED)
        };

    let result = negotiate(
        stream,
        client_addr,
        &policy,
        config,
        rdsaad_client,
        session_trusted,
        local_clip,
        clip_tx,
        audio,
        event_cb,
    )
    .await;
    if policy.authorization_ended() {
        return Err(ConnectFailure::fatal(anyhow!(gateway::AUTHORIZATION_ENDED)));
    }
    result.map(|(connected, framed)| (connected, framed, policy))
}

async fn negotiate(
    stream: Box<dyn RdpTransport>,
    client_addr: SocketAddr,
    policy: &gateway::Policy,
    config: &SessionConfig,
    rdsaad_client: &mut Option<RdsAadClient>,
    session_trusted: &mut Option<String>,
    local_clip: LocalClipState,
    clip_tx: Sender<ClipSignal>,
    audio: Option<&crate::audio::AudioPlayer>,
    event_cb: &EventCb,
) -> std::result::Result<(ConnectionResult, SessionFramed), ConnectFailure> {
    let audio = audio.filter(|_| policy.audio);
    let display_control = DisplayControlClient::new(|_caps| Ok(Vec::new()));
    let mut drdynvc = DrdynvcClient::new()
        .with_max_message_size(MAX_DYNAMIC_MESSAGE_BYTES)
        .with_dynamic_channel(display_control);
    if let Some(player) = audio {
        // Windows 7+ prefers audio over the dynamic channel when the client
        // supports DVC; without this listener the session stays silent.
        drdynvc =
            drdynvc.with_dynamic_channel(crate::audio::RdpsndDvcChannel::new(player.handler()));
    }
    if config.graphics == GraphicsMode::Egfx {
        // H.264 decode failing to initialize is not fatal: the pipeline still
        // renders uncompressed updates, and the server prefers AVC only when
        // the (filtered) capabilities advertise it.
        let decoder = match crate::gfx::h264_decoder() {
            Ok(d) => Some(d),
            Err(e) => {
                tracing::warn!("egfx: H.264 decoder unavailable ({e}); using fallback caps");
                None
            }
        };
        let handler = crate::gfx::GfxHandler;
        drdynvc = drdynvc.with_dynamic_channel(ironrdp_egfx::client::GraphicsPipelineClient::new(
            Box::new(handler),
            decoder,
        ));
    }

    let mut connector =
        build_connector(config, audio.is_some(), client_addr).with_static_channel(drdynvc);

    if let Some(player) = audio {
        connector.attach_static_channel(Rdpsnd::new(Box::new(player.handler())));
        // mstsc always announces device redirection; some servers gate parts
        // of channel setup (audio among them) on its presence. No devices are
        // shared — the Noop backend only completes the core handshake.
        connector
            .attach_static_channel(Rdpdr::new(Box::new(NoopRdpdrBackend), "RDP123".to_owned()));
    }

    // Only register clipboard redirection when it is enabled.
    if policy.clipboard && config.clipboard.enabled() {
        {
            let mut state = local_clip.lock().unwrap();
            state.reset_connection();
            if !policy.files
                && matches!(
                    state.clip,
                    LocalClip::Files(_) | LocalClip::PendingFiles { .. }
                )
            {
                state.replace_now(LocalClip::Empty);
            }
        }
        let backend = MacClipboardBackend {
            pending_copies: 0,
            tx: clip_tx,
            local_clip,
            tmp: std::env::temp_dir().to_string_lossy().into_owned(),
            mode: config.clipboard,
            files_allowed: policy.files,
        };
        connector.attach_static_channel(CliprdrClient::new(Box::new(backend)));
    } else {
        drop((clip_tx, local_clip));
    }

    let mut framed = TokioFramed::new(stream);

    // 1. Pre-TLS X.224 negotiation.
    let should_upgrade =
        tokio::time::timeout(PROTOCOL_TIMEOUT, connect_begin(&mut framed, &mut connector))
            .await
            .context("RDP negotiation timed out")
            .map_err(ConnectFailure::retryable)?
            .map_err(connector_failure)?;

    // 2. TLS handshake. CA/hostname verification is intentionally replaced by
    // TOFU below, but the server must still prove possession of the certificate
    // private key by signing the TLS handshake.
    let (initial_stream, leftover) = framed.into_inner();
    let (tls_stream, server_public_key) = tokio::time::timeout(
        PROTOCOL_TIMEOUT,
        crate::tls::upgrade(initial_stream, &config.host),
    )
    .await
    .context("TLS handshake timed out")
    .map_err(ConnectFailure::retryable)?
    .context("TLS handshake")
    .map_err(ConnectFailure::fatal)?;

    // 3. Trust-on-first-use gate — before any credentials are sent via CredSSP.
    let fingerprint = fingerprint_hex(&server_public_key);
    tofu_gate(config, session_trusted, &fingerprint, event_cb)
        .await
        .map_err(ConnectFailure::fatal)?;

    // 4. Finalize (MCS, licensing, capabilities, CredSSP/NLA).
    let upgraded = mark_as_upgraded(should_upgrade, &mut connector);
    let mut framed = TokioFramed::new_with_leftover(tls_stream, leftover);
    if connector.should_perform_entra_auth() {
        let client = rdsaad_client
            .as_mut()
            .context("RDS AAD authentication state is missing")
            .map_err(ConnectFailure::fatal)?;
        client
            .authenticate(&mut framed, &mut connector, &config.username, event_cb)
            .await
            .context("Microsoft Entra RDP authentication")
            .map_err(ConnectFailure::fatal)?;
    }
    let mut network_client = NoNetworkClient;
    let result = tokio::time::timeout(
        PROTOCOL_TIMEOUT,
        connect_finalize(
            upgraded,
            connector,
            &mut framed,
            &mut network_client,
            ServerName::new(&config.host),
            server_public_key,
            None,
        ),
    )
    .await
    .context("RDP authentication or activation timed out")
    .map_err(ConnectFailure::retryable)?
    .map_err(connector_failure)?;

    match result {
        ironrdp_connector::ConnectionOutcome::Connected(result) => Ok((result, framed)),
        ironrdp_connector::ConnectionOutcome::Redirected(_) => Err(ConnectFailure::fatal(anyhow!(
            "The server requested a connection to another host. Connect to that host directly."
        ))),
    }
}

enum TcpHostFailure {
    Resolve(io::Error),
    Connect(io::Error),
}

/// Return the Bonjour/mDNS form of a single-label host name. Microsoft clients
/// can resolve these names through local discovery even when macOS DNS cannot;
/// appending `.local` lets the system mDNS resolver provide the same address.
fn mdns_fallback_hostname(host: &str) -> Option<String> {
    let host = host.trim();
    if host.is_empty() || host.contains('.') || host.contains(':') || host.parse::<IpAddr>().is_ok()
    {
        return None;
    }
    Some(format!("{host}.local"))
}

/// Resolve and connect to one host, retaining whether failure happened during
/// name resolution or while opening the socket. The distinction prevents a
/// reachable DNS host with a closed RDP port from being redirected elsewhere.
async fn connect_tcp_host(host: &str, port: u16) -> std::result::Result<TcpStream, TcpHostFailure> {
    let addresses = tokio::net::lookup_host((host, port))
        .await
        .map_err(TcpHostFailure::Resolve)?;
    connect_tcp_addresses(addresses.collect(), TcpStream::connect)
        .await
        .map_err(TcpHostFailure::Connect)
}

async fn connect_tcp_addresses<F>(
    addresses: Vec<SocketAddr>,
    connect: impl Fn(SocketAddr) -> F,
) -> io::Result<TcpStream>
where
    F: std::future::Future<Output = io::Result<TcpStream>> + Send + 'static,
{
    let mut addresses = std::collections::VecDeque::from(addresses);
    // Losing attempts are cancelled when this set drops, including on timeout.
    let mut attempts = tokio::task::JoinSet::new();
    let mut next_attempt = tokio::time::Instant::now();
    let mut last_error = None;

    while !addresses.is_empty() || !attempts.is_empty() {
        if attempts.is_empty() || tokio::time::Instant::now() >= next_attempt {
            if let Some(address) = addresses.pop_front() {
                attempts.spawn(connect(address));
                next_attempt = tokio::time::Instant::now() + ADDRESS_CONNECT_DELAY;
                // Preserve resolver preference within each family, but give
                // the other family the next chance instead of exhausting one.
                if let Some(index) = addresses
                    .iter()
                    .position(|next| next.is_ipv6() != address.is_ipv6())
                {
                    let other = addresses.remove(index).expect("address index exists");
                    addresses.push_front(other);
                }
            }
        }
        tokio::select! {
            result = attempts.join_next() => match result {
                Some(Ok(Ok(stream))) => return Ok(stream),
                Some(Ok(Err(error))) => last_error = Some(error),
                Some(Err(error)) => last_error = Some(io::Error::other(error)),
                None => {}
            },
            _ = tokio::time::sleep_until(next_attempt), if !addresses.is_empty() => {}
        }
    }

    Err(last_error.unwrap_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "name resolved to no addresses")
    }))
}

/// Open the TCP socket with a bounded timeout. For a single-label LAN host,
/// fall back to Bonjour/mDNS only when ordinary DNS resolution fails. The
/// configured host remains unchanged for TLS, Entra and CredSSP identity.
async fn connect_tcp(host: &str, port: u16) -> std::result::Result<TcpStream, ConnectFailure> {
    let connect = async {
        match connect_tcp_host(host, port).await {
            Ok(stream) => Ok(stream),
            Err(TcpHostFailure::Resolve(primary_error)) => {
                if let Some(mdns_host) = mdns_fallback_hostname(host) {
                    tracing::info!(
                        host,
                        mdns_host,
                        "ordinary host lookup failed; trying Bonjour/mDNS"
                    );
                    match connect_tcp_host(&mdns_host, port).await {
                        Ok(stream) => Ok(stream),
                        Err(TcpHostFailure::Resolve(mdns_error)) => Err(anyhow!(
                            "could not resolve {host}:{port} ({primary_error}); also tried \
                             {mdns_host}:{port} via Bonjour/mDNS ({mdns_error}). If this host \
                             works in other RDP clients, enable RDP123 under System Settings → \
                             Privacy & Security → Local Network, then try again."
                        )),
                        Err(TcpHostFailure::Connect(mdns_error)) => Err(anyhow!(
                            "resolved {host} as {mdns_host} via Bonjour/mDNS, but could not \
                             reach port {port} ({mdns_error}). Check that RDP is enabled and \
                             RDP123 is allowed under System Settings → Privacy & Security → \
                             Local Network."
                        )),
                    }
                } else {
                    Err(anyhow!(
                        "could not resolve {host}:{port} ({primary_error}). Check the host name \
                         and network connection."
                    ))
                }
            }
            Err(TcpHostFailure::Connect(error)) => Err(anyhow!(
                "could not reach {host}:{port} ({error}). If this host works in other RDP \
                 clients, enable RDP123 under System Settings → Privacy & Security → Local \
                 Network, then try again."
            )),
        }
    };

    match tokio::time::timeout(CONNECT_TIMEOUT, connect).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(error)) => Err(ConnectFailure::retryable(error)),
        Err(_) => Err(ConnectFailure::retryable(anyhow!(
            "timed out reaching {host}:{port}. Check the host and port, and that RDP123 \
             is allowed under System Settings → Privacy & Security → Local Network."
        ))),
    }
}

async fn tofu_gate(
    config: &SessionConfig,
    session_trusted: &mut Option<String>,
    fingerprint: &str,
    event_cb: &EventCb,
) -> Result<()> {
    if session_trusted.as_deref() == Some(fingerprint) {
        return Ok(());
    }
    let is_change = session_trusted.is_some();
    let (reply, rx) = oneshot::channel();
    event_cb(SessionEvent::CertificateApproval {
        host: config.host.clone(),
        port: config.port,
        fingerprint: fingerprint.to_string(),
        is_change,
        reply,
    });
    if rx.await.unwrap_or(false) {
        event_cb(SessionEvent::CertTrusted {
            fingerprint: fingerprint.to_string(),
        });
        *session_trusted = Some(fingerprint.to_string());
        Ok(())
    } else {
        Err(anyhow!("server certificate not trusted"))
    }
}

type ResizeRequest = (u16, u16, Option<u32>);

async fn flush_pending_resize(
    pending: &mut Option<ResizeRequest>,
    active_stage: &mut ActiveStage,
    out_tx: &OutSender,
) -> Result<()> {
    if let Some((width, height, scale)) = *pending {
        let (w, h) = MonitorLayoutEntry::adjust_display_size(u32::from(width), u32::from(height));
        match active_stage.encode_resize(w, h, scale, None) {
            Some(Ok(frame)) => {
                emit(out_tx, frame).await?;
                *pending = None;
            }
            Some(Err(e)) => {
                *pending = None;
                tracing::warn!("resize encode failed: {e}");
            }
            None => {}
        }
    }
    Ok(())
}

async fn handle_command(
    cmd: SessionCommand,
    config: &mut SessionConfig,
    reader: &mut SessionReader,
    out_tx: &OutSender,
    active_stage: &mut ActiveStage,
    image: &mut DecodedImage,
    activation_factory: &ConnectionActivationFactory,
    input_db: &mut Database,
    framebuffer: &SharedFramebuffer,
    local_clip: &LocalClipState,
    file_worker: &mut ClipboardFileWorker,
    pending_resize: &mut Option<ResizeRequest>,
    event_cb: &EventCb,
) -> Result<bool> {
    match cmd {
        SessionCommand::Input(_) | SessionCommand::ReleaseAllKeys => {
            let fp_events = if let SessionCommand::Input(events) = cmd {
                let (operations, last_mouse) = translate_input(events, config.swap_cmd_alt);
                if let Some((x, y)) = last_mouse {
                    active_stage.update_mouse_pos(x, y);
                }
                input_db.apply(operations)
            } else {
                input_db.release_all()
            };
            if !fp_events.is_empty() {
                let outputs = active_stage.process_fastpath_input(image, &fp_events)?;
                return drain_outputs(
                    outputs,
                    reader,
                    out_tx,
                    active_stage,
                    activation_factory,
                    image,
                    framebuffer,
                    event_cb,
                )
                .await;
            }
        }
        SessionCommand::Resize {
            width,
            height,
            scale,
        } => {
            // Fixed-resolution sessions keep the remote size; the window just scales it.
            if !config.dynamic_resolution {
                return Ok(false);
            }
            // A reconnect opens at the size the window has now.
            config.width = width;
            config.height = height;
            config.scale = scale;
            *pending_resize = Some((width, height, scale));
        }
        SessionCommand::LocalClipboard(text) => {
            let _ = file_worker.submit(ClipSignal::InvalidateRemoteFiles);
            let generation = local_clip.lock().unwrap().replace_text(text);
            advertise_local_clipboard(generation, local_clip, active_stage, out_tx).await?;
        }
        SessionCommand::PasteLocalClipboard(text) => {
            if !config.clipboard.allow_local_to_remote() {
                tracing::debug!(
                    "external STT paste ignored because local-to-remote clipboard is disabled"
                );
                return Ok(false);
            }
            if text.is_empty() || text.len() > MAX_CLIPBOARD_TEXT_BYTES {
                tracing::warn!(
                    "external STT paste text is empty or too large ({} bytes)",
                    text.len()
                );
                return Ok(false);
            }
            let generation = local_clip.lock().unwrap().replace_for_paste(text);
            advertise_local_clipboard(generation, local_clip, active_stage, out_tx).await?;
        }
        SessionCommand::LocalClipboardFiles(paths) => {
            let _ = file_worker.submit(ClipSignal::InvalidateRemoteFiles);
            let id = uuid::Uuid::new_v4();
            local_clip.lock().unwrap().replace(LocalClip::PendingFiles {
                id,
                paths: paths.clone(),
            });
            if let Err(error) = file_worker.submit(ClipSignal::CollectLocalFiles { id, paths }) {
                event_cb(SessionEvent::ClipboardFilesFailed(error.to_string()));
            }
        }
        SessionCommand::Shutdown => {
            if let Ok(outputs) = active_stage.graceful_shutdown() {
                for out in outputs {
                    if let ActiveStageOutput::ResponseFrame(frame) = out {
                        emit(out_tx, frame).await?;
                    }
                }
            }
            return Ok(true);
        }
    }
    Ok(false)
}

async fn handle_clip_signal(
    sig: ClipSignal,
    reader: &mut SessionReader,
    out_tx: &OutSender,
    active_stage: &mut ActiveStage,
    image: &mut DecodedImage,
    activation_factory: &ConnectionActivationFactory,
    input_db: &mut Database,
    framebuffer: &SharedFramebuffer,
    local_clip: &LocalClipState,
    remote_clip: &mut ClipboardFileWorker,
    event_cb: &EventCb,
) -> Result<bool> {
    let Some(sig) = remote_clip.current_result(sig) else {
        return Ok(false);
    };
    match sig {
        ClipSignal::CollectedLocalFiles { id, result } => {
            let generation = {
                let mut state = local_clip.lock().unwrap();
                let target = if matches!(&state.clip, LocalClip::PendingFiles { id: current, .. } if *current == id)
                {
                    Some(&mut state.clip)
                } else if matches!(&state.deferred_clip, Some(LocalClip::PendingFiles { id: current, .. }) if *current == id)
                {
                    state.deferred_clip.as_mut()
                } else {
                    None
                };
                let Some(target) = target else {
                    return Ok(false);
                };
                *target = match result {
                    Ok(files) => LocalClip::Files(files),
                    Err(reason) => {
                        event_cb(SessionEvent::ClipboardFilesFailed(reason));
                        LocalClip::Empty
                    }
                };
                state.generation
            };
            advertise_local_clipboard(generation, local_clip, active_stage, out_tx).await?;
            Ok(false)
        }
        ClipSignal::PreparedRemoteOffer(offer) => {
            event_cb(SessionEvent::ClipboardFilesOffered(offer));
            Ok(false)
        }
        ClipSignal::RequestRemoteFile(request) => {
            send_cliprdr(active_stage, out_tx, |c| c.request_file_contents(request)).await?;
            Ok(false)
        }
        ClipSignal::FileTransferFailed(reason) => {
            event_cb(SessionEvent::ClipboardFilesFailed(reason));
            Ok(false)
        }
        ClipSignal::CollectLocalFiles { .. } | ClipSignal::FileWorkResult { .. } => {
            unreachable!("file work is sent to the disk worker")
        }
        ClipSignal::InitializeClipboard => {
            let formats = local_clip.lock().unwrap().begin_initial_offer();
            if let Some(formats) = formats {
                send_cliprdr(active_stage, out_tx, |c| c.initiate_copy(&formats)).await?;
            }
            Ok(false)
        }
        ClipSignal::AdvertiseLocal { generation } => {
            advertise_local_clipboard(generation, local_clip, active_stage, out_tx).await?;
            Ok(false)
        }
        ClipSignal::PasteAccepted { generation } => {
            if !local_clip
                .lock()
                .unwrap()
                .consume_confirmed_paste(generation)
            {
                tracing::debug!(generation, "clipboard: cancelled stale external STT paste");
                return Ok(false);
            }
            tracing::debug!(
                generation,
                "clipboard: remote accepted external STT text; injecting Ctrl+V"
            );
            let ended = send_remote_clipboard_paste(
                reader,
                out_tx,
                active_stage,
                image,
                activation_factory,
                input_db,
                framebuffer,
                event_cb,
            )
            .await?;
            Ok(ended)
        }
        ClipSignal::PasteDataTimedOut { generation } => {
            let deferred_generation = local_clip
                .lock()
                .unwrap()
                .expire_unrequested_paste(generation);
            if let Some(deferred_generation) = deferred_generation {
                tracing::debug!(
                    generation,
                    "clipboard: external STT data request timed out; restoring deferred clipboard"
                );
                advertise_local_clipboard(deferred_generation, local_clip, active_stage, out_tx)
                    .await?;
            }
            Ok(false)
        }
        ClipSignal::SubmitFileContents(response) => {
            send_cliprdr(active_stage, out_tx, |c| c.submit_file_contents(response)).await?;
            Ok(false)
        }
        ClipSignal::InvalidateRemoteFiles => {
            let _ = remote_clip.submit(ClipSignal::InvalidateRemoteFiles);
            Ok(false)
        }
        ClipSignal::InitiatePaste(format) => {
            let _ = remote_clip.submit(ClipSignal::InvalidateRemoteFiles);
            event_cb(SessionEvent::ClipboardRequested);
            send_cliprdr(active_stage, out_tx, |c| c.initiate_paste(format)).await?;
            Ok(false)
        }
        ClipSignal::SubmitData {
            response,
            paste_generation,
        } => {
            send_cliprdr(active_stage, out_tx, |c| c.submit_format_data(response)).await?;
            if let Some(generation) = paste_generation {
                let deferred_generation =
                    local_clip.lock().unwrap().finish_serving_paste(generation);
                if let Some(deferred_generation) = deferred_generation {
                    advertise_local_clipboard(
                        deferred_generation,
                        local_clip,
                        active_stage,
                        out_tx,
                    )
                    .await?;
                }
            }
            Ok(false)
        }
        ClipSignal::RemoteText(text) => {
            event_cb(SessionEvent::ClipboardText(text));
            Ok(false)
        }
        signal @ (ClipSignal::RemoteFileList { .. }
        | ClipSignal::FetchFile { .. }
        | ClipSignal::RemoteFileContents { .. }) => {
            if let Err(error) = remote_clip.submit(signal) {
                let _ = remote_clip.submit(ClipSignal::InvalidateRemoteFiles);
                event_cb(SessionEvent::ClipboardFilesFailed(error.to_string()));
            }
            Ok(false)
        }
    }
}

async fn advertise_local_clipboard(
    generation: u64,
    local_clip: &LocalClipState,
    active_stage: &mut ActiveStage,
    out_tx: &OutSender,
) -> Result<()> {
    let offer = {
        let mut state = local_clip.lock().unwrap();
        if !state.is_ready() {
            return Ok(());
        }
        state.begin_offer(generation)
    };
    match offer {
        Some(LocalClipboardOffer::Text(formats)) => {
            send_cliprdr(active_stage, out_tx, |c| c.initiate_copy(&formats)).await
        }
        Some(LocalClipboardOffer::Files(descriptors)) => {
            send_cliprdr(active_stage, out_tx, |c| c.initiate_file_copy(descriptors)).await
        }
        None => Ok(()),
    }
}

/// Queue a frame for the writer task with bounded backpressure.
async fn emit(out_tx: &OutSender, bytes: Vec<u8>) -> Result<()> {
    tokio::time::timeout(PROTOCOL_TIMEOUT, out_tx.send(bytes))
        .await
        .context("session writer timed out")?
        .map_err(|_| anyhow!("session writer stopped"))
}

/// Call a `CliprdrClient` method (if the channel exists), then encode and queue
/// the resulting messages.
async fn send_cliprdr<F>(active_stage: &mut ActiveStage, out_tx: &OutSender, make: F) -> Result<()>
where
    F: FnOnce(&mut CliprdrClient) -> PduResult<CliprdrSvcMessages<Client>>,
{
    let produced = active_stage
        .get_svc_processor_mut::<CliprdrClient>()
        .map(make);
    if let Some(result) = produced {
        let messages = result.map_err(|e| anyhow!("cliprdr: {e}"))?;
        let bytes = active_stage
            .process_svc_processor_messages(messages)
            .map_err(|e| anyhow!("cliprdr encode: {e}"))?;
        emit(out_tx, bytes).await?;
    }
    Ok(())
}

/// Apply every `ActiveStageOutput`. Returns `Ok(true)` when the session should end.
async fn drain_outputs(
    outputs: Vec<ActiveStageOutput>,
    reader: &mut SessionReader,
    out_tx: &OutSender,
    active_stage: &mut ActiveStage,
    activation_factory: &ConnectionActivationFactory,
    image: &mut DecodedImage,
    framebuffer: &SharedFramebuffer,
    event_cb: &EventCb,
) -> Result<bool> {
    let (width, height) = (image.width(), image.height());
    if framebuffer.dimensions() != (width, height) {
        if width == 0
            || height == 0
            || width > crate::profile::MAX_REMOTE_DIMENSION
            || height > crate::profile::MAX_REMOTE_DIMENSION
        {
            return Err(anyhow!(
                "server requested an unreasonable desktop size {width}x{height}"
            ));
        }
        framebuffer.resize(width, height);
        event_cb(SessionEvent::Resized { width, height });
    }
    for output in outputs {
        match output {
            ActiveStageOutput::ResponseFrame(frame) => emit(out_tx, frame).await?,
            ActiveStageOutput::GraphicsUpdate(region) => {
                let width = region.width();
                let height = region.height();
                framebuffer.blit_rect(image.data(), region.left, region.top, width, height);
                event_cb(SessionEvent::FrameUpdated {
                    x: region.left,
                    y: region.top,
                    width,
                    height,
                });
            }
            ActiveStageOutput::DeactivateAll => {
                reactivate(
                    activation_factory.create(),
                    reader,
                    out_tx,
                    active_stage,
                    image,
                    framebuffer,
                    event_cb,
                )
                .await?;
            }
            ActiveStageOutput::Terminate(reason) => {
                if is_remote_logoff(&reason) {
                    return Ok(true);
                }
                return Err(anyhow!(reason.description()));
            }
            // Pointer shapes are mirrored onto the native macOS cursor so the
            // remote shape (resize arrows, I-beam, hand) shows without the
            // laggy server-composited cursor.
            ActiveStageOutput::PointerBitmap(pointer) => {
                event_cb(SessionEvent::PointerBitmap {
                    width: pointer.width,
                    height: pointer.height,
                    hotspot_x: pointer.hotspot_x,
                    hotspot_y: pointer.hotspot_y,
                    rgba: pointer.bitmap_data.clone(),
                });
            }
            ActiveStageOutput::PointerDefault => event_cb(SessionEvent::PointerDefault),
            ActiveStageOutput::PointerHidden => event_cb(SessionEvent::PointerHidden),
            // Server-initiated pointer warps are not applied to the local
            // mouse; the multitransport/autodetect paths are unused.
            ActiveStageOutput::PointerPosition { .. }
            | ActiveStageOutput::KeyboardIndicators(_)
            | ActiveStageOutput::KeyboardImeStatus(_)
            | ActiveStageOutput::PlaySound(_)
            | ActiveStageOutput::ServerStatus(_)
            | ActiveStageOutput::MultitransportRequest(_)
            | ActiveStageOutput::AutoDetect(_)
            | ActiveStageOutput::MonitorLayout(_)
            | ActiveStageOutput::WindowingOrders(_)
            | ActiveStageOutput::WindowSurfaceUpdates(_)
            | ActiveStageOutput::SaveSessionInfo { .. }
            | ActiveStageOutput::SessionId(_)
            | ActiveStageOutput::AutoReconnectCookie(_) => {}
            ActiveStageOutput::LogonErrors(_) => {
                tracing::warn!("the server reported a logon warning");
            }
            ActiveStageOutput::AutoReconnectFailed => {
                return Err(anyhow!("The server could not resume the previous session."));
            }
            ActiveStageOutput::ServerRedirection(_) => {
                return Err(anyhow!("The server requested a connection to another host. Connect to that host directly."));
            }
        }
    }
    Ok(false)
}

fn is_remote_logoff(reason: &ironrdp_session::GracefulDisconnectReason) -> bool {
    use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
    use ironrdp_session::GracefulDisconnectReason;
    match reason {
        GracefulDisconnectReason::UserInitiated => true,
        GracefulDisconnectReason::ServerInitiated => false,
        // IronRDP exposes ErrorInfo as text here. Compare its own descriptions,
        // not substrings that could also match a shutdown or protocol failure.
        GracefulDisconnectReason::Other(description) => [
            ProtocolIndependentCode::LogoffByUser,
            ProtocolIndependentCode::RpcInitiatedLogoff,
            ProtocolIndependentCode::RpcInitiatedDisconnectByuser,
        ]
        .iter()
        .any(|code| *description == ErrorInfo::ProtocolIndependentCode(*code).description()),
    }
}

/// Whether a dropped session must not reconnect on its own. An administrator
/// or another client took the session over; reconnecting would take it back
/// and start a tug of war with the other client.
fn ends_for_good(reason: &str) -> bool {
    use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
    reason == REMOTE_ENDED
        || [
            ProtocolIndependentCode::RpcInitiatedDisconnect,
            ProtocolIndependentCode::DisconnectedByOtherconnection,
        ]
        .iter()
        .any(|code| reason == ErrorInfo::ProtocolIndependentCode(*code).description())
}

/// Drive a Deactivation-Reactivation sequence (e.g. a server-side resolution
/// change) to completion, then re-size local state to the new desktop.
async fn reactivate(
    mut cas: ConnectionActivationSequence,
    reader: &mut SessionReader,
    out_tx: &OutSender,
    active_stage: &mut ActiveStage,
    image: &mut DecodedImage,
    framebuffer: &SharedFramebuffer,
    event_cb: &EventCb,
) -> Result<()> {
    let (
        size,
        share_id,
        enable_server_pointer,
        pointer_software_rendering,
        static_channel_chunk_size,
    ) = loop {
        if let ConnectionActivationState::Finalized {
            desktop_size,
            share_id,
            enable_server_pointer,
            pointer_software_rendering,
            static_channel_chunk_size,
            ..
        } = cas.connection_activation_state()
        {
            break (
                desktop_size,
                share_id,
                enable_server_pointer,
                pointer_software_rendering,
                static_channel_chunk_size,
            );
        }
        if matches!(
            cas.connection_activation_state(),
            ConnectionActivationState::Redirected { .. }
        ) {
            return Err(anyhow!(
                "The server requested a connection to another host. Connect to that host directly."
            ));
        }
        // Read + step on the read half; queue any response for the writer task.
        let mut buf = WriteBuf::new();
        tokio::time::timeout(
            PROTOCOL_TIMEOUT,
            single_sequence_step_read(reader, &mut cas, &mut buf),
        )
        .await
        .context("desktop reactivation timed out")?
        .map_err(connector_err)?;
        if !buf.filled().is_empty() {
            emit(out_tx, buf.filled().to_vec()).await?;
        }
    };

    // Never allocate for an absurd server-announced size (a hostile or buggy
    // server could otherwise request a multi-gigabyte framebuffer).
    if size.width > crate::profile::MAX_REMOTE_DIMENSION
        || size.height > crate::profile::MAX_REMOTE_DIMENSION
    {
        return Err(anyhow!(
            "server requested an unreasonable desktop size {}x{}",
            size.width,
            size.height
        ));
    }
    *image = DecodedImage::new(PIXEL_FORMAT, size.width, size.height);
    framebuffer.resize(size.width, size.height);
    if !active_stage.reactivate(
        cas.io_channel_id(),
        cas.user_channel_id(),
        share_id,
        enable_server_pointer,
        pointer_software_rendering,
        static_channel_chunk_size,
    ) {
        return Err(anyhow!(
            "The server returned an invalid channel configuration."
        ));
    }
    synchronize_initial_keyboard_state(active_stage, image, out_tx).await?;
    event_cb(SessionEvent::Resized {
        width: size.width,
        height: size.height,
    });
    Ok(())
}

/// Set a deterministic remote toggle-key state. A synchronize event is
/// idempotent, unlike pressing Num Lock, which could turn an already-on state
/// back off.
fn initial_keyboard_sync_event() -> FastPathInputEvent {
    synchronize_event(false, true, false, false)
}

/// Send Num Lock = on after each activation (initial connect, reconnect, or a
/// server-initiated Deactivation-Reactivation cycle).
async fn synchronize_initial_keyboard_state(
    active_stage: &mut ActiveStage,
    image: &mut DecodedImage,
    out_tx: &OutSender,
) -> Result<()> {
    let outputs = active_stage.process_fastpath_input(image, &[initial_keyboard_sync_event()])?;
    for output in outputs {
        match output {
            ActiveStageOutput::ResponseFrame(frame) => emit(out_tx, frame).await?,
            _ => {
                return Err(anyhow!(
                    "unexpected session output while synchronizing keyboard state"
                ));
            }
        }
    }
    Ok(())
}

/// Whether the remote still sees a key as pressed. IronRDP's input state
/// records each key once, so auto-repeat key-downs need only one key-up.
fn any_key_held(input_db: &Database) -> bool {
    input_db.keyboard_state().any()
}

/// Inject a single invisible F15 tap (down+up) straight into the FastPath input
/// stream, bypassing the mac→scancode keymap. Returns `Ok(true)` if flushing the
/// tap revealed that the remote had already ended. Used by the idle keep-alive.
#[allow(clippy::too_many_arguments)]
async fn send_keepalive_tap(
    reader: &mut SessionReader,
    out_tx: &OutSender,
    active_stage: &mut ActiveStage,
    image: &mut DecodedImage,
    activation_factory: &ConnectionActivationFactory,
    input_db: &mut Database,
    framebuffer: &SharedFramebuffer,
    event_cb: &EventCb,
) -> Result<bool> {
    let scan = Scancode::from_u8(false, KEEP_ALIVE_SCANCODE);
    let fp_events = input_db.apply(vec![
        Operation::KeyPressed(scan),
        Operation::KeyReleased(scan),
    ]);
    if fp_events.is_empty() {
        return Ok(false);
    }
    let outputs = active_stage.process_fastpath_input(image, &fp_events)?;
    drain_outputs(
        outputs,
        reader,
        out_tx,
        active_stage,
        activation_factory,
        image,
        framebuffer,
        event_cb,
    )
    .await
}

fn remote_clipboard_paste_operations() -> [Operation; 4] {
    let ctrl = Scancode::from_u8(false, LEFT_CTRL_SCANCODE);
    let v = Scancode::from_u8(false, V_SCANCODE);
    [
        Operation::KeyPressed(ctrl),
        Operation::KeyPressed(v),
        Operation::KeyReleased(v),
        Operation::KeyReleased(ctrl),
    ]
}

fn remote_clipboard_paste_input_events(input_db: &mut Database) -> Vec<FastPathInputEvent> {
    let mut events: Vec<_> = input_db.release_all().into_iter().collect();
    events.extend(input_db.apply(remote_clipboard_paste_operations()));
    events
}

/// Release any physical modifiers still held by the macOS paste shortcut, then
/// inject an isolated remote Ctrl+V. This prevents ⌘ from becoming Win+Ctrl+V.
async fn send_remote_clipboard_paste(
    reader: &mut SessionReader,
    out_tx: &OutSender,
    active_stage: &mut ActiveStage,
    image: &mut DecodedImage,
    activation_factory: &ConnectionActivationFactory,
    input_db: &mut Database,
    framebuffer: &SharedFramebuffer,
    event_cb: &EventCb,
) -> Result<bool> {
    let fp_events = remote_clipboard_paste_input_events(input_db);
    let outputs = active_stage.process_fastpath_input(image, &fp_events)?;
    drain_outputs(
        outputs,
        reader,
        out_tx,
        active_stage,
        activation_factory,
        image,
        framebuffer,
        event_cb,
    )
    .await
}

/// Convert UI input into IronRDP operations, returning the last mouse position seen.
fn translate_input(
    events: Vec<InputEvent>,
    swap_cmd_alt: bool,
) -> (Vec<Operation>, Option<(u16, u16)>) {
    let mut ops = Vec::with_capacity(events.len() + 2);
    let mut last_mouse = None;
    for event in events {
        match event {
            InputEvent::Key { keycode, down } => {
                if let Some(sc) = keymap::mac_keycode_to_scancode(keycode, swap_cmd_alt) {
                    let scan = Scancode::from_u8(sc.extended, sc.code as u8);
                    ops.push(if down {
                        Operation::KeyPressed(scan)
                    } else {
                        Operation::KeyReleased(scan)
                    });
                }
            }
            InputEvent::MouseMove { x, y } => {
                last_mouse = Some((x, y));
                ops.push(Operation::MouseMove(MousePosition { x, y }));
            }
            InputEvent::MouseButton { button, down, x, y } => {
                last_mouse = Some((x, y));
                ops.push(Operation::MouseMove(MousePosition { x, y }));
                let b = match button {
                    PointerButton::Left => MouseButton::Left,
                    PointerButton::Right => MouseButton::Right,
                    PointerButton::Middle => MouseButton::Middle,
                };
                ops.push(if down {
                    Operation::MouseButtonPressed(b)
                } else {
                    Operation::MouseButtonReleased(b)
                });
            }
            InputEvent::Wheel { delta, horizontal } => {
                ops.push(Operation::WheelRotations(WheelRotations {
                    is_vertical: !horizontal,
                    rotation_units: delta,
                }));
            }
        }
    }
    (ops, last_mouse)
}

fn build_connector(
    config: &SessionConfig,
    audio_active: bool,
    client_addr: std::net::SocketAddr,
) -> ClientConnector {
    let mut connector = ClientConnector::new(build_config(config, audio_active), client_addr);
    if config.administrative_session && config.avd.is_none() {
        use ironrdp_pdu::gcc::{ClientClusterData, RedirectionFlags, RedirectionVersion};
        // Request session zero without advertising server redirection support.
        connector = connector.with_cluster_data(ClientClusterData {
            flags: RedirectionFlags::REDIRECTED_SESSION_FIELD_VALID,
            redirection_version: RedirectionVersion::V1,
            redirected_session_id: 0,
        });
    }
    // This limits each message, not the size of a file transferred in ranges.
    connector
        .static_channels
        .set_max_message_size(MAX_STATIC_MESSAGE_BYTES);
    if config.authentication == AuthenticationMode::EntraWeb {
        connector.with_entra_auth()
    } else {
        connector
    }
}

fn build_config(config: &SessionConfig, audio_active: bool) -> Config {
    use ironrdp_connector::AudioPlaybackMode;
    let bitmap = Some(BitmapConfig {
        drawing_orders: false,
        lossy_compression: true,
        color_depth: config.color_depth,
        codecs: client_codecs_capabilities(&[]).expect("default codecs"),
    });
    #[allow(deprecated)] // IronRDP still requires the legacy audio field in Config.
    let connector_config = Config {
        rdp_version: ironrdp_pdu::gcc::RdpVersion::V5_PLUS,
        desktop_size: DesktopSize {
            width: config.width,
            height: config.height,
        },
        desktop_scale_factor: config.scale.unwrap_or(100),
        monitor_layout: None,
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        enable_tls: false,
        enable_standard_rdp_security: false,
        enable_credssp: config.authentication == AuthenticationMode::Password,
        credentials: Credentials::UsernamePassword {
            username: config.username.clone(),
            password: config.password.clone(),
        },
        domain: config.domain.clone(),
        client_build: 0,
        client_name: "RDP123".to_string(),
        keyboard_type: KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_functional_keys_count: 12,
        keyboard_layout: 0,
        connection_type: ironrdp_pdu::gcc::ConnectionType::Lan,
        ime_file_name: String::new(),
        bitmap,
        dig_product_id: String::new(),
        client_dir: String::new(),
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: ironrdp_pdu::rdp::capability_sets::RailSupportLevel::empty(),
        platform: MajorPlatformType::MACINTOSH,
        hardware_id: None,
        request_data: None,
        autologon: false,
        enable_audio_playback: false,
        redirect_multiple_audio_devices: false,
        audio_playback_mode: Some(match config.audio {
            AudioMode::ThisComputer if audio_active => AudioPlaybackMode::Client,
            AudioMode::RemoteComputer => AudioPlaybackMode::Server,
            AudioMode::ThisComputer | AudioMode::Never => AudioPlaybackMode::Disabled,
        }),
        enable_audio_capture: false,
        support_dyn_vc_gfx_protocol: config.graphics == GraphicsMode::Egfx,
        // Ask the host to render text with ClearType/anti-aliasing; without this
        // fonts come across rough and un-smoothed.
        performance_flags: PerformanceFlags::ENABLE_FONT_SMOOTHING,
        license_cache: None,
        timezone_info: TimezoneInfo::default(),
        dynamic_time_zone: None,
        compression_type: config.compression.then_some(CompressionType::Rdp61),
        // Do not composite the server pointer into the framebuffer: that produces
        // a laggy remote cursor that lingers. Pointer shapes are decoded to RGBA
        // and applied to the native macOS cursor instead (see drain_outputs).
        enable_server_pointer: true,
        pointer_software_rendering: false,
        multitransport_flags: None,
    };
    connector_config
}

fn fingerprint_hex(public_key: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(public_key);
    let digest = hasher.finalize();
    let mut out = String::from("sha256:");
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn connector_err(e: ConnectorError) -> anyhow::Error {
    tracing::debug!("RDP connector failure: {}", e.report());
    let message = match e.kind() {
        ConnectorErrorKind::Decode(_) => {
            "The remote computer closed the connection or sent an incomplete RDP response. \
             It may be offline, restarting, or not ready to accept RDP connections yet."
                .to_string()
        }
        ConnectorErrorKind::Credssp(_) if connector_credentials_rejected(e.kind()) => {
            "The remote computer rejected the sign-in. Check the username, password, and account \
             permissions."
                .to_string()
        }
        ConnectorErrorKind::Credssp(_) => {
            "The remote computer is not ready to complete authentication yet.".to_string()
        }
        ConnectorErrorKind::AccessDenied => {
            "The remote computer rejected the sign-in. Check the username, password, and account \
             permissions."
                .to_string()
        }
        ConnectorErrorKind::Negotiation(_) => {
            "The remote computer rejected the requested RDP security protocol.".to_string()
        }
        ConnectorErrorKind::Reason(description) => {
            format!("The remote computer rejected the connection: {description}")
        }
        _ => "The RDP connection could not be established.".to_string(),
    };
    anyhow!(message)
}

fn connector_credentials_rejected(kind: &ConnectorErrorKind) -> bool {
    match kind {
        ConnectorErrorKind::AccessDenied => true,
        ConnectorErrorKind::Credssp(error) => matches!(
            error.error_type,
            SspiErrorKind::LogonDenied
                | SspiErrorKind::UnknownCredentials
                | SspiErrorKind::NoCredentials
                | SspiErrorKind::IncompleteCredentials
                | SspiErrorKind::WrongCredentialHandle
        ),
        _ => false,
    }
}

fn user_facing_disconnect_reason(reason: &str) -> String {
    let lower = reason.to_ascii_lowercase();
    if lower.contains("operation timed out") || lower.contains("connection timed out") {
        return "The remote computer did not respond in time.".to_string();
    }
    if lower.contains("credssp") {
        if lower.contains("logondenied")
            || lower.contains("logon denied")
            || lower.contains("access denied")
            || lower.contains("unknown credentials")
        {
            return "The remote computer rejected the sign-in. Check the username, password, and \
                    account permissions."
                .to_string();
        }
        return "The remote computer is not ready to complete authentication yet.".to_string();
    }
    if lower.contains("decode error") || lower.contains("[connector error @") {
        return "The remote computer closed the connection or sent an incomplete RDP response. \
                It may be offline, restarting, or not ready to accept RDP connections yet."
            .to_string();
    }

    let mut cleaned = reason.to_string();
    while let Some(start) = cleaned.find('[') {
        let Some(relative_end) = cleaned[start..].find(']') else {
            break;
        };
        let end = start + relative_end + 1;
        if !cleaned[start..end].contains(" @ ") {
            break;
        }
        let remove_end = if cleaned.as_bytes().get(end) == Some(&b' ') {
            end + 1
        } else {
            end
        };
        cleaned.replace_range(start..remove_end, "");
    }
    while let Some(start) = cleaned.find("(os error ") {
        let Some(relative_end) = cleaned[start..].find(')') else {
            break;
        };
        let end = start + relative_end + 1;
        let remove_start = if start > 0 && cleaned.as_bytes()[start - 1] == b' ' {
            start - 1
        } else {
            start
        };
        cleaned.replace_range(remove_start..end, "");
    }
    cleaned
}

fn connector_failure(e: ConnectorError) -> ConnectFailure {
    let retryable = match e.kind() {
        ConnectorErrorKind::Decode(_) => true,
        ConnectorErrorKind::Credssp(_) | ConnectorErrorKind::AccessDenied => {
            !connector_credentials_rejected(e.kind())
        }
        _ => false,
    };
    let error = connector_err(e);
    if retryable {
        ConnectFailure::retryable(error)
    } else {
        ConnectFailure::fatal(error)
    }
}

fn ensure_crypto_provider() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

/// CredSSP with password auth (NTLM) needs no out-of-band network access; this
/// stub errors if the connector ever tries a Kerberos KDC request.
#[derive(Debug)]
struct NoNetworkClient;

impl NetworkClient for NoNetworkClient {
    fn send(
        &mut self,
        _request: &NetworkRequest,
    ) -> impl std::future::Future<Output = ConnectorResult<Vec<u8>>> {
        std::future::ready(Err(ConnectorError::general(
            "out-of-band network requests (Kerberos) are not supported",
        )))
    }
}

/// A clipboard backend bridging CLIPRDR to `NSPasteboard` (via the app):
/// Unicode text in both directions plus local files offered to the remote
/// (file streams, MS-RDPECLIP 3.1.1.4).
#[derive(Debug)]
struct MacClipboardBackend {
    pending_copies: usize,
    tx: Sender<ClipSignal>,
    local_clip: LocalClipState,
    tmp: String,
    mode: ClipboardMode,
    files_allowed: bool,
}

impl MacClipboardBackend {
    // IronRDP answers format requests in order. Never publish an older
    // response using the newer copy's pasteboard snapshot.
    fn latest_copy(&mut self) -> bool {
        if self.pending_copies == 0 {
            return false;
        }
        self.pending_copies -= 1;
        self.pending_copies == 0
    }

    fn queue_signal(&self, signal: ClipSignal) {
        if let Err(error) = self.tx.try_send(signal) {
            tracing::warn!("clipboard: signal queue is full or closed: {error}");
        }
    }

    fn queue_file_contents_response(&self, request: FileContentsRequest) {
        let Ok(admission) = LOCAL_FILE_REQUEST_PERMITS.try_acquire() else {
            let mut state = self.local_clip.lock().unwrap();
            if state.rejected_file_requests.len() < 128 {
                state.rejected_file_requests.push(request.stream_id);
            }
            return;
        };
        let tx = self.tx.clone();
        let file = local_file_for_request(&self.local_clip, self.mode, &request);
        let stream_id = request.stream_id;
        tokio::spawn(async move {
            let _admission = admission;
            let Ok(permit) = LOCAL_FILE_READ_PERMITS.acquire().await else {
                return;
            };
            let response = tokio::task::spawn_blocking(move || {
                local_file_contents_response(file.as_ref(), &request)
            })
            .await
            .unwrap_or_else(|error| {
                tracing::warn!("clipboard: local file read task failed: {error}");
                FileContentsResponse::new_error(stream_id)
            });
            if tx
                .send(ClipSignal::SubmitFileContents(response))
                .await
                .is_err()
            {
                tracing::debug!("clipboard: session ended before a file response was sent");
            }
            drop(permit);
        });
    }
}

/// Snapshot the requested entry while still handling the matching RDP PDU, so
/// asynchronous disk work cannot accidentally resolve the same index against
/// a newer clipboard selection.
fn local_file_for_request(
    local_clip: &LocalClipState,
    mode: ClipboardMode,
    request: &FileContentsRequest,
) -> Option<LocalClipFile> {
    if !mode.allow_local_to_remote() {
        return None;
    }
    let clip = local_clip.lock().unwrap();
    let LocalClip::Files(files) = &clip.clip else {
        return None;
    };
    let file = usize::try_from(request.index)
        .ok()
        .and_then(|index| files.get(index))
        .cloned();
    if file.is_none() {
        tracing::warn!(
            "clipboard: FileContents request for unknown index {}",
            request.index
        );
    }
    file
}

/// Read one requested local file range without holding the clipboard mutex.
/// This runs on Tokio's blocking pool so filesystem latency cannot freeze RDP
/// decoding, input, audio, or keep-alive processing.
fn local_file_contents_response(
    file: Option<&LocalClipFile>,
    request: &FileContentsRequest,
) -> FileContentsResponse<'static> {
    use std::io::{Read as _, Seek as _};

    let error = FileContentsResponse::new_error(request.stream_id);
    let Some(file) = file else { return error };

    if request.flags.contains(FileContentsFlags::SIZE) {
        return FileContentsResponse::new_size_response(request.stream_id, file.size);
    }
    if !request.flags.contains(FileContentsFlags::RANGE) || file.is_dir {
        return error;
    }

    let requested = request.requested_size.min(MAX_FILE_CHUNK_BYTES) as usize;
    let mut options = std::fs::File::options();
    options.read(true);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Darwin sys/fcntl.h: reject a swapped symlink and never wait on a FIFO.
        const O_NOFOLLOW: i32 = 0x100;
        const O_NONBLOCK: i32 = 0x04;
        options.custom_flags(O_NOFOLLOW | O_NONBLOCK);
    }
    #[cfg(not(target_os = "macos"))]
    if !file.path.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return error;
    }
    let mut open = match options.open(&file.path) {
        Ok(open) => open,
        Err(e) => {
            tracing::warn!("clipboard: cannot open {}: {e}", file.path.display());
            return error;
        }
    };
    // Check the handle we actually read, not the path before opening.
    let matches_offer = |m: std::fs::Metadata| {
        m.is_file() && m.len() == file.size && FileIdentity::from_metadata(&m) == file.identity
    };
    if !open.metadata().is_ok_and(matches_offer) {
        return error;
    }
    if let Err(e) = open.seek(std::io::SeekFrom::Start(request.position)) {
        tracing::warn!("clipboard: seek in {} failed: {e}", file.path.display());
        return error;
    }
    let mut data = vec![0u8; requested];
    let mut filled = 0usize;
    while filled < requested {
        match open.read(&mut data[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) => {
                tracing::warn!("clipboard: read from {} failed: {e}", file.path.display());
                return error;
            }
        }
    }
    if !open.metadata().is_ok_and(matches_offer) {
        return error;
    }
    data.truncate(filled);
    FileContentsResponse::new_data_response(request.stream_id, data)
}

impl ironrdp_core::AsAny for MacClipboardBackend {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

impl CliprdrBackend for MacClipboardBackend {
    fn temporary_directory(&self) -> &str {
        &self.tmp
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        if !self.files_allowed {
            return ClipboardGeneralCapabilityFlags::empty();
        }
        // File streams for Finder -> Explorer copies; names stay relative.
        ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
            | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED
    }

    fn on_ready(&mut self) {
        self.local_clip.lock().unwrap().mark_ready();
    }

    fn on_request_format_list(&mut self) {
        // IronRDP requires the initialization FormatList to go through
        // `initiate_copy`; file offers are sent after `on_ready` instead.
        self.queue_signal(ClipSignal::InitializeClipboard);
    }

    fn on_format_list_response(&mut self, ok: bool) {
        let result = self.local_clip.lock().unwrap().complete_offer(ok);
        match result {
            LocalClipboardOfferResult::None => {}
            LocalClipboardOfferResult::PasteReady { generation } => {
                self.queue_signal(ClipSignal::PasteAccepted { generation });
                let tx = self.tx.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(EXTERNAL_PASTE_DATA_TIMEOUT).await;
                    if tx
                        .send(ClipSignal::PasteDataTimedOut { generation })
                        .await
                        .is_err()
                    {
                        tracing::debug!("clipboard: session ended before the STT data timeout");
                    }
                });
            }
            LocalClipboardOfferResult::AdvertiseCurrent { generation } => {
                self.queue_signal(ClipSignal::AdvertiseLocal { generation });
            }
            LocalClipboardOfferResult::Retry { generation, delay } => {
                let tx = self.tx.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    if tx
                        .send(ClipSignal::AdvertiseLocal { generation })
                        .await
                        .is_err()
                    {
                        tracing::debug!("clipboard: session ended before a retry was sent");
                    }
                });
            }
            LocalClipboardOfferResult::RetryInitialization { delay } => {
                let tx = self.tx.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    if tx.send(ClipSignal::InitializeClipboard).await.is_err() {
                        tracing::debug!(
                            "clipboard: session ended before initialization could be retried"
                        );
                    }
                });
            }
        }
    }

    fn on_process_negotiated_capabilities(&mut self, _caps: ClipboardGeneralCapabilityFlags) {}

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        // Fetch what the remote copied only if remote -> local is allowed.
        // A file copy wins over the file-name text that accompanies it.
        if !self.mode.allow_remote_to_local() {
            return;
        }
        let file_list = available_formats.iter().find(|f| {
            f.name()
                .is_some_and(|name| name.value() == "FileGroupDescriptorW")
        });
        let format = if let Some(format) = file_list.filter(|_| self.files_allowed) {
            format.id()
        } else if available_formats
            .iter()
            .any(|f| f.id == ClipboardFormatId::CF_UNICODETEXT)
        {
            ClipboardFormatId::CF_UNICODETEXT
        } else {
            self.queue_signal(ClipSignal::InvalidateRemoteFiles);
            return;
        };
        if self.tx.try_send(ClipSignal::InitiatePaste(format)).is_ok() {
            self.pending_copies += 1;
        }
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        let (response, paste_generation) = if self.mode.allow_local_to_remote()
            && request.format == ClipboardFormatId::CF_UNICODETEXT
        {
            let mut clip = self.local_clip.lock().unwrap();
            let text = match &clip.clip {
                LocalClip::Text(text) => text.clone(),
                _ => String::new(),
            };
            let crlf = normalize_clipboard_to_crlf(&text);
            (
                FormatDataResponse::new_unicode_string(&crlf),
                clip.begin_paste_data_response(),
            )
        } else {
            (FormatDataResponse::new_error(), None)
        };
        self.queue_signal(ClipSignal::SubmitData {
            response,
            paste_generation,
        });
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        if !self.latest_copy() || response.is_error() || !self.mode.allow_remote_to_local() {
            return;
        }
        // UTF-16 needs at most two wire bytes per UTF-8 byte, plus the terminator.
        if response.data().len() > MAX_CLIPBOARD_TEXT_BYTES * 2 + 2 {
            return;
        }
        if let Ok(text) = response.to_unicode_string() {
            if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
                tracing::warn!(
                    "remote clipboard text is too large to accept ({} bytes)",
                    text.len()
                );
                return;
            }
            self.queue_signal(ClipSignal::RemoteText(text.replace("\r\n", "\n")));
        }
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        if self.files_allowed {
            self.queue_file_contents_response(request);
        } else {
            self.queue_signal(ClipSignal::SubmitFileContents(
                FileContentsResponse::new_error(request.stream_id),
            ));
        }
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        if !self.files_allowed {
            return;
        }
        let data = if response.is_error() || response.data().len() > FETCH_CHUNK_BYTES as usize {
            None
        } else {
            Some(response.data().to_vec())
        };
        let signal = ClipSignal::RemoteFileContents {
            stream_id: response.stream_id(),
            data,
        };
        if self.tx.try_send(signal).is_err() {
            self.local_clip.lock().unwrap().remote_file_response_lost = true;
        }
    }

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], clip_data_id: Option<u32>) {
        if !self.latest_copy() || !self.files_allowed || !self.mode.allow_remote_to_local() {
            return;
        }
        let entries: Vec<RemoteFileEntry> = files
            .iter()
            .map(|descriptor| RemoteFileEntry {
                wire_name: match descriptor.relative_path.as_deref() {
                    Some(path) if !path.is_empty() => format!("{path}\\{}", descriptor.name),
                    _ => descriptor.name.clone(),
                },
                size: descriptor.file_size,
                is_dir: descriptor
                    .attributes
                    .is_some_and(|a| a.contains(ClipboardFileAttributes::DIRECTORY)),
            })
            .collect();
        self.queue_signal(ClipSignal::RemoteFileList {
            tx: self.tx.clone(),
            files: entries,
            data_id: clip_data_id,
        });
    }

    // Lock snapshots for outgoing copies are managed inside ironrdp-cliprdr.
    fn on_lock(&mut self, _data_id: LockDataId) {}
    fn on_unlock(&mut self, _data_id: LockDataId) {}
}

fn normalize_clipboard_to_crlf(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\r\n")
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn failed_remote_download_releases_the_paste_waiter() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let mut worker = super::ClipboardFileWorker::start(tx.clone());
        worker
            .submit(ClipSignal::RemoteFileList {
                tx,
                files: vec![RemoteFileEntry {
                    wire_name: "file.txt".into(),
                    size: Some(4),
                    is_dir: false,
                }],
                data_id: None,
            })
            .unwrap();
        let Some(ClipSignal::PreparedRemoteOffer(offer)) =
            worker.current_result(rx.recv().await.unwrap())
        else {
            panic!("missing offer")
        };
        let (reply, result) = std::sync::mpsc::channel();
        worker
            .submit(ClipSignal::FetchFile {
                generation: offer.generation,
                name: "file.txt".into(),
                reply,
            })
            .unwrap();
        let Some(ClipSignal::RequestRemoteFile(request)) =
            worker.current_result(rx.recv().await.unwrap())
        else {
            panic!("missing request")
        };
        worker
            .submit(ClipSignal::RemoteFileContents {
                stream_id: request.stream_id,
                data: None,
            })
            .unwrap();
        let signal = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            worker.current_result(signal),
            Some(ClipSignal::FileTransferFailed(_))
        ));
        assert!(matches!(
            result.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
    }

    #[tokio::test]
    async fn busy_file_worker_keeps_only_the_latest_clipboard_selection() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        tx.send(ClipSignal::RemoteText("occupied".into()))
            .await
            .unwrap();
        let mut worker = super::ClipboardFileWorker::start(tx);
        let mut latest = uuid::Uuid::nil();
        for _ in 0..100 {
            latest = uuid::Uuid::new_v4();
            worker.submit(ClipSignal::InvalidateRemoteFiles).unwrap();
            worker
                .submit(ClipSignal::CollectLocalFiles {
                    id: latest,
                    paths: vec![],
                })
                .unwrap();
        }
        assert!(!worker.stopped.load(Ordering::Acquire));
        let (other_tx, mut other_rx) = tokio::sync::mpsc::channel(1);
        let mut other = super::ClipboardFileWorker::start(other_tx);
        other
            .submit(ClipSignal::CollectLocalFiles {
                id: latest,
                paths: vec![],
            })
            .unwrap();
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(2), other_rx.recv())
                .await
                .unwrap(),
            Some(ClipSignal::CollectedLocalFiles { .. })
        ));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(signal) = rx.recv().await {
                if matches!(signal, ClipSignal::CollectedLocalFiles { id, .. } if id == latest) {
                    return;
                }
            }
            panic!("latest clipboard selection was lost");
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn stale_file_worker_results_cannot_replace_a_newer_clipboard() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let mut worker = super::ClipboardFileWorker::start(tx.clone());
        worker
            .submit(ClipSignal::RemoteFileList {
                tx,
                files: vec![],
                data_id: None,
            })
            .unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        worker.submit(ClipSignal::InvalidateRemoteFiles).unwrap();
        assert!(worker.current_result(result).is_none());
    }

    #[tokio::test]
    #[ignore = "exhausts the shared file-request quota; run separately"]
    async fn file_request_overload_is_bounded() {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let local_clip: LocalClipState = Default::default();
        let backend = MacClipboardBackend {
            pending_copies: 0,
            tx,
            local_clip: local_clip.clone(),
            tmp: "/tmp".into(),
            mode: ClipboardMode::Bidirectional,
            files_allowed: true,
        };
        for stream_id in 0..129 {
            backend.queue_file_contents_response(FileContentsRequest {
                stream_id,
                index: 0,
                flags: FileContentsFlags::SIZE,
                position: 0,
                requested_size: 8,
                data_id: None,
            });
        }
        assert_eq!(local_clip.lock().unwrap().rejected_file_requests, [128]);
        assert!(!local_clip.lock().unwrap().remote_file_response_lost);
        assert_eq!(super::LOCAL_FILE_REQUEST_PERMITS.available_permits(), 0);
        drop(rx);
        drop(backend);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while super::LOCAL_FILE_REQUEST_PERMITS.available_permits() != 128 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(super::LOCAL_FILE_READ_PERMITS.available_permits(), 4);
    }

    #[test]
    fn selections_are_complete_or_rejected() {
        let root = std::env::temp_dir().join(format!("rdp123-selection-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let file = root.join("file.txt");
        std::fs::write(&file, b"data").unwrap();
        assert!(
            super::collect_clipboard_files(&vec![file.clone(); super::MAX_CLIPBOARD_FILES]).is_ok()
        );
        assert!(super::collect_clipboard_files(&vec![
            file.clone();
            super::MAX_CLIPBOARD_FILES + 1
        ])
        .is_err());
        assert!(super::collect_clipboard_files(&[file.clone(), root.join("missing")]).is_err());
        std::os::unix::fs::symlink(&root, root.join("cycle")).unwrap();
        assert!(super::collect_clipboard_files(std::slice::from_ref(&root)).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cache_cleanup_expires_individual_and_legacy_transfers() {
        use std::time::{Duration, SystemTime};
        let root = std::env::temp_dir().join(format!("rdp123-cleanup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let now = SystemTime::now();
        let old = now - Duration::from_secs(200);
        let legacy = root.join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&legacy).unwrap();
        std::fs::File::open(&legacy)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
        let transfer = root.join("transfer-example");
        std::fs::create_dir(&transfer).unwrap();
        let lease = std::fs::File::create(transfer.join(".lease")).unwrap();
        lease
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
        lease.lock().unwrap();
        super::cleanup_clipboard_caches(&root, now, Duration::from_secs(100));
        assert!(
            transfer.exists(),
            "active downloads and pasteboard URLs must stay usable"
        );
        drop(lease);
        super::cleanup_clipboard_caches(&root, now, Duration::from_secs(100));
        assert!(
            !transfer.exists(),
            "expired individual transfers must be removed without restarting"
        );
        assert!(!legacy.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cache_cleanup_preserves_active_and_recent_downloads() {
        use std::time::{Duration, SystemTime};
        let root = std::env::temp_dir().join(format!("rdp123-cleanup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let now = SystemTime::now();
        let mut active = None;
        for (name, age, locked) in [
            ("owner-old", 200, false),
            ("owner-active", 200, true),
            ("owner-recent", 0, false),
        ] {
            let dir = root.join(name);
            std::fs::create_dir(&dir).unwrap();
            let lease = std::fs::File::create(dir.join(".lease")).unwrap();
            lease
                .set_times(std::fs::FileTimes::new().set_modified(now - Duration::from_secs(age)))
                .unwrap();
            if locked {
                lease.lock().unwrap();
                active = Some(lease);
            }
        }
        super::cleanup_clipboard_caches(&root, now, Duration::from_secs(100));
        assert!(!root.join("owner-old").exists());
        assert!(root.join("owner-active").exists());
        assert!(root.join("owner-recent").exists());
        drop(active);
        super::cleanup_clipboard_caches(&root, now, Duration::from_secs(100));
        assert!(!root.join("owner-active").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn multiple_file_pastes_keep_cache_leases_until_the_offer_is_replaced() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut worker = super::ClipboardFileWorker::start(tx.clone());
        let bytes: Vec<u8> = (0..2 * 1024 * 1024 + 13).map(|i| (i % 251) as u8).collect();
        worker
            .submit(ClipSignal::RemoteFileList {
                tx,
                files: vec![
                    RemoteFileEntry {
                        wire_name: ".lease".into(),
                        size: None,
                        is_dir: true,
                    },
                    RemoteFileEntry {
                        wire_name: "binary.dat".into(),
                        size: Some(bytes.len() as u64),
                        is_dir: false,
                    },
                ],
                data_id: None,
            })
            .unwrap();
        let Some(ClipSignal::PreparedRemoteOffer(offer)) =
            worker.current_result(rx.recv().await.unwrap())
        else {
            panic!("missing offer");
        };
        let mut paste = tokio::task::spawn_blocking(move || {
            let binary = offer.fetch(1).unwrap();
            let empty = offer.fetch(0).unwrap();
            (offer, binary, empty)
        });
        let (offer, binary, empty) = loop {
            let signal = tokio::select! {
                result = &mut paste => break result.unwrap(),
                signal = rx.recv() => signal.unwrap(),
                _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => panic!("file paste stalled"),
            };
            match worker.current_result(signal).unwrap() {
                request @ ClipSignal::FetchFile { .. } => worker.submit(request).unwrap(),
                ClipSignal::RequestRemoteFile(request) => {
                    assert_eq!(request.index, 1);
                    let start = request.position as usize;
                    let end = (start + request.requested_size as usize).min(bytes.len());
                    worker
                        .submit(ClipSignal::RemoteFileContents {
                            stream_id: request.stream_id,
                            data: Some(bytes[start..end].to_vec()),
                        })
                        .unwrap();
                }
                _ => panic!("unexpected file signal"),
            }
        };
        assert_eq!(std::fs::read(&binary).unwrap(), bytes);
        assert!(empty.is_dir());
        for path in [&binary, &empty] {
            let probe = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path.parent().unwrap().parent().unwrap().join(".lease"))
                .unwrap();
            assert!(
                probe.try_lock().is_err(),
                "Finder URLs must remain protected"
            );
        }
        drop(offer);
        for path in [binary, empty] {
            let probe = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path.parent().unwrap().parent().unwrap().join(".lease"))
                .unwrap();
            assert!(probe.try_lock().is_ok());
            assert!(
                probe
                    .metadata()
                    .unwrap()
                    .modified()
                    .unwrap()
                    .elapsed()
                    .unwrap()
                    .as_secs()
                    < 5
            );
            std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap()).unwrap();
        }
    }

    #[tokio::test]
    async fn file_worker_preserves_nested_empty_and_unknown_size_files() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut worker = super::ClipboardFileWorker::start(tx.clone());
        let files = vec![
            RemoteFileEntry {
                wire_name: "folder".into(),
                size: None,
                is_dir: true,
            },
            RemoteFileEntry {
                wire_name: "folder\\empty".into(),
                size: Some(0),
                is_dir: false,
            },
            RemoteFileEntry {
                wire_name: "folder\\sub\\text.txt".into(),
                size: None,
                is_dir: false,
            },
        ];
        worker
            .submit(ClipSignal::RemoteFileList {
                tx,
                files,
                data_id: None,
            })
            .unwrap();
        let Some(ClipSignal::PreparedRemoteOffer(offer)) =
            worker.current_result(rx.recv().await.unwrap())
        else {
            panic!("missing offer")
        };
        let (reply, result) = std::sync::mpsc::channel();
        worker
            .submit(ClipSignal::FetchFile {
                generation: offer.generation,
                name: "folder".into(),
                reply,
            })
            .unwrap();
        for data in [3u64.to_le_bytes().to_vec(), b"abc".to_vec()] {
            let signal = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            let Some(ClipSignal::RequestRemoteFile(request)) = worker.current_result(signal) else {
                panic!("missing request")
            };
            worker
                .submit(ClipSignal::RemoteFileContents {
                    stream_id: request.stream_id,
                    data: Some(data),
                })
                .unwrap();
        }
        let (path, lease) = tokio::task::spawn_blocking(move || {
            result.recv_timeout(std::time::Duration::from_secs(2))
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(std::fs::read(path.join("empty")).unwrap(), b"");
        assert_eq!(std::fs::read(path.join("sub/text.txt")).unwrap(), b"abc");
        drop(lease);
        std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap()).unwrap();
    }

    #[test]
    fn logoff_stops_but_server_shutdown_remains_reconnectable() {
        use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
        use ironrdp_session::GracefulDisconnectReason;
        for code in [
            ProtocolIndependentCode::LogoffByUser,
            ProtocolIndependentCode::RpcInitiatedLogoff,
            ProtocolIndependentCode::RpcInitiatedDisconnectByuser,
        ] {
            assert!(super::is_remote_logoff(&GracefulDisconnectReason::Other(
                ErrorInfo::ProtocolIndependentCode(code).description()
            )));
        }
        assert!(!super::is_remote_logoff(&GracefulDisconnectReason::Other(
            ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::ServerShutdown)
                .description()
        )));
        assert!(!super::is_remote_logoff(
            &GracefulDisconnectReason::ServerInitiated
        ));
    }

    #[test]
    fn takeover_by_admin_or_other_client_does_not_reconnect() {
        use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
        let reason = |code| ErrorInfo::ProtocolIndependentCode(code).description();
        assert!(super::ends_for_good(super::REMOTE_ENDED));
        assert!(super::ends_for_good(&reason(
            ProtocolIndependentCode::RpcInitiatedDisconnect
        )));
        assert!(super::ends_for_good(&reason(
            ProtocolIndependentCode::DisconnectedByOtherconnection
        )));
        assert!(!super::ends_for_good(&reason(
            ProtocolIndependentCode::ServerShutdown
        )));
        assert!(!super::ends_for_good("connection reset by peer"));
    }

    #[test]
    fn shutdown_cancels_a_silent_handshake() {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut config = test_session_config(GraphicsMode::Classic, true);
        config.host = "127.0.0.1".into();
        config.port = listener.local_addr().unwrap().port();
        let session = super::spawn(config, Box::new(|_| {}));
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let mut bytes = [0u8; 4096];
        assert!(socket.read(&mut bytes).unwrap() > 0);
        session.command(SessionCommand::Shutdown);
        let result = socket.read(&mut bytes);
        drop(socket);
        assert_eq!(
            result.unwrap(),
            0,
            "shutdown must close the pending handshake"
        );
    }

    #[tokio::test]
    async fn shutdown_cancels_work_inside_an_active_session() {
        let pending = PendingCommands::default();
        let (started, ready) = tokio::sync::oneshot::channel();
        let stopped = super::cancel_on_shutdown(&pending, async {
            started.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        let close = async {
            ready.await.unwrap();
            pending.shutdown.store(true, Ordering::Release);
            pending.shutdown_notify.notify_one();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            tokio::join!(stopped, close)
        })
        .await
        .expect("closing must interrupt a blocked reactivation");
        assert!(result.is_none());
    }

    use super::{
        absorb_offline_command, build_config, connector_failure, initial_keyboard_sync_event,
        mdns_fallback_hostname, normalize_clipboard_to_crlf, plan_remote_clipboard_cache,
        remote_clipboard_paste_input_events, remote_top_level_destination, resolve_pending_command,
        to_file_descriptors, user_facing_disconnect_reason, validate_remote_file_range, ClipSignal,
        InputEvent, LocalClip, LocalClipFile, LocalClipState, LocalClipboardOfferResult,
        LocalClipboardState, MacClipboardBackend, PendingCommands, RemoteClipboard,
        RemoteFileEntry, SessionCommand, SessionConfig, SessionHandle, CLIPBOARD_RETRY_DELAYS,
    };
    use crate::profile::{AudioMode, AuthenticationMode, ClipboardMode, GraphicsMode};
    use ironrdp_cliprdr::backend::CliprdrBackend;
    use ironrdp_cliprdr::pdu::{
        ClipboardFormatId, FileContentsFlags, FileContentsRequest, FormatDataRequest,
    };
    use ironrdp_cliprdr::{CliprdrClient, CliprdrServer};
    use ironrdp_connector::sspi::{Error as SspiError, ErrorKind as SspiErrorKind};
    use ironrdp_connector::{ConnectorError, ConnectorErrorExt};
    use ironrdp_core::{not_enough_bytes_err, DecodeError};
    use ironrdp_input::{Database, Operation, Scancode};
    use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags, SynchronizeFlags};
    use ironrdp_pdu::rdp::client_info::CompressionType;
    use ironrdp_svc::{StaticVirtualChannel, SvcMessage};
    use std::sync::atomic::Ordering;

    #[test]
    fn gateway_drive_policy_keeps_text_but_never_requests_or_serves_file_data() {
        use ironrdp_cliprdr::pdu::{ClipboardFormat, ClipboardFormatName};
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut backend = MacClipboardBackend {
            pending_copies: 0,
            tx,
            local_clip: Default::default(),
            tmp: String::new(),
            mode: ClipboardMode::Bidirectional,
            files_allowed: false,
        };
        assert!(backend.client_capabilities().is_empty());
        let file_format = ClipboardFormat::new(ClipboardFormatId(0xc123))
            .with_name(ClipboardFormatName::FILE_LIST);
        backend.on_remote_copy(&[
            file_format,
            ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT),
        ]);
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClipSignal::InitiatePaste(ClipboardFormatId::CF_UNICODETEXT)
        ));
        backend.on_remote_file_list(&[], None);
        assert!(rx.try_recv().is_err());
        backend.on_file_contents_request(FileContentsRequest {
            stream_id: 7,
            index: 0,
            flags: FileContentsFlags::SIZE,
            position: 0,
            requested_size: 8,
            data_id: None,
        });
        assert!(
            matches!(rx.try_recv().unwrap(), ClipSignal::SubmitFileContents(resp) if resp.is_error() && resp.stream_id() == 7)
        );
    }

    #[test]
    fn dvc_rejects_large_messages_before_collecting_fragments() {
        use ironrdp_core::{decode, encode_vec};
        use ironrdp_dvc::pdu::{
            ClosePdu, CreateRequestPdu, DataFirstCompressedPdu, DataFirstPdu, DrdynvcClientPdu,
            DrdynvcDataPdu, DrdynvcServerPdu,
        };
        use ironrdp_svc::SvcProcessor;

        // Use the graphics channel: Display Control now has its own 4 KiB limit.
        let send = |packet| {
            let gfx = ironrdp_egfx::client::GraphicsPipelineClient::new(
                Box::new(crate::gfx::GfxHandler),
                None,
            );
            let mut client = ironrdp_dvc::DrdynvcClient::new()
                .with_max_message_size(super::MAX_DYNAMIC_MESSAGE_BYTES)
                .with_dynamic_channel(gfx);
            let create = DrdynvcServerPdu::Create(CreateRequestPdu::new(
                1,
                ironrdp_egfx::CHANNEL_NAME.into(),
            ));
            client.process(&encode_vec(&create).unwrap()).unwrap();
            client.process(&encode_vec(&packet).unwrap()).unwrap()
        };
        for size in [128 * 1024 * 1024 + 1, u32::MAX] {
            for packet in [
                DrdynvcDataPdu::DataFirst(DataFirstPdu::new(1, size, vec![0])),
                // Invalid compressed data must be rejected by size before decoding.
                DrdynvcDataPdu::DataFirstCompressed(DataFirstCompressedPdu::new(
                    1,
                    size,
                    vec![0xff],
                )),
            ] {
                let replies = send(packet);
                assert_eq!(replies.len(), 1);
                let bytes = replies[0].encode_unframed_pdu().unwrap();
                assert_eq!(
                    decode::<DrdynvcClientPdu>(&bytes).unwrap(),
                    DrdynvcClientPdu::Close(ClosePdu::new(1))
                );
            }
        }
        let frame = DrdynvcDataPdu::DataFirst(DataFirstPdu::new(1, 68 * 1024 * 1024, vec![0]));
        assert!(
            send(frame).is_empty(),
            "a full 4096x4096 frame must still fit"
        );
    }

    #[tokio::test]
    async fn early_resize_is_sent_once_after_display_capabilities_arrive() {
        use ironrdp_displaycontrol::pdu::{DisplayControlCapabilities, DisplayControlPdu};
        use ironrdp_dvc::pdu::{CreateRequestPdu, DataPdu, DrdynvcDataPdu, DrdynvcServerPdu};
        use ironrdp_svc::{StaticChannelSet, SvcProcessor};
        use std::any::TypeId;

        let mut channels = StaticChannelSet::new();
        channels.insert(ironrdp_dvc::DrdynvcClient::new().with_dynamic_channel(
            ironrdp_displaycontrol::client::DisplayControlClient::new(|_| Ok(Vec::new())),
        ));
        channels.attach_channel_id(TypeId::of::<ironrdp_dvc::DrdynvcClient>(), 1004);
        let mut stage = ironrdp_session::ActiveStageBuilder {
            static_channels: channels,
            user_channel_id: 1001,
            io_channel_id: 1003,
            message_channel_id: None,
            share_id: 1,
            compression_type: None,
            enable_server_pointer: false,
            pointer_software_rendering: false,
        }
        .build();
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let mut pending = Some((1280, 720, Some(100)));
        super::flush_pending_resize(&mut pending, &mut stage, &tx)
            .await
            .unwrap();
        assert!(rx.try_recv().is_err());
        assert!(
            pending.is_some(),
            "resize must survive an unavailable display channel"
        );

        // A newer window size replaces the unsent one.
        pending = Some((1600, 900, Some(200)));
        let dvc = stage
            .get_svc_processor_mut::<ironrdp_dvc::DrdynvcClient>()
            .unwrap();
        let create = DrdynvcServerPdu::Create(CreateRequestPdu::new(
            1,
            ironrdp_displaycontrol::CHANNEL_NAME.into(),
        ));
        dvc.process(&ironrdp_core::encode_vec(&create).unwrap())
            .unwrap();
        super::flush_pending_resize(&mut pending, &mut stage, &tx)
            .await
            .unwrap();
        assert!(pending.is_some(), "channel creation alone is not enough");
        assert!(rx.try_recv().is_err());
        let dvc = stage
            .get_svc_processor_mut::<ironrdp_dvc::DrdynvcClient>()
            .unwrap();
        let caps = DisplayControlPdu::Caps(DisplayControlCapabilities::new(1, 3840, 2400).unwrap());
        let data = DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(
            1,
            ironrdp_core::encode_vec(&caps).unwrap(),
        )));
        dvc.process(&ironrdp_core::encode_vec(&data).unwrap())
            .unwrap();
        let expected = stage
            .encode_resize(1600, 900, Some(200), None)
            .unwrap()
            .unwrap();
        super::flush_pending_resize(&mut pending, &mut stage, &tx)
            .await
            .unwrap();
        assert_eq!(rx.try_recv().unwrap(), expected);
        assert!(pending.is_none());
        super::flush_pending_resize(&mut pending, &mut stage, &tx)
            .await
            .unwrap();
        assert!(rx.try_recv().is_err(), "do not send the resize twice");
    }

    #[tokio::test]
    async fn stalled_ipv6_addresses_do_not_delay_ipv4() {
        struct CancelledOnDrop(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for CancelledOnDrop {
            fn drop(&mut self) {
                if let Some(sender) = self.0.take() {
                    let _ = sender.send(());
                }
            }
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let reachable = listener.local_addr().unwrap();
        let addresses = vec![
            "[2001:db8::1]:3389".parse().unwrap(),
            "[2001:db8::2]:3389".parse().unwrap(),
            "[2001:db8::3]:3389".parse().unwrap(),
            reachable,
        ];
        let (cancelled_tx, cancelled_rx) = tokio::sync::oneshot::channel();
        let cancellation = std::sync::Mutex::new(Some(cancelled_tx));
        let connect = super::connect_tcp_addresses(addresses, |address| {
            let guard = if address.is_ipv6() {
                Some(CancelledOnDrop(cancellation.lock().unwrap().take()))
            } else {
                None
            };
            async move {
                let _guard = guard;
                if address.is_ipv6() {
                    std::future::pending().await
                } else {
                    tokio::net::TcpStream::connect(address).await
                }
            }
        });
        let stream = tokio::time::timeout(std::time::Duration::from_secs(2), connect)
            .await
            .expect("IPv4 must start before stalled IPv6 attempts time out")
            .unwrap();
        assert_eq!(stream.peer_addr().unwrap(), reachable);
        tokio::time::timeout(std::time::Duration::from_secs(1), cancelled_rx)
            .await
            .unwrap()
            .expect("the losing attempt must be cancelled");
    }

    #[tokio::test]
    async fn fallback_failure_does_not_cancel_a_slower_working_address() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let reachable = listener.local_addr().unwrap();
        let addresses = vec!["[2001:db8::1]:3389".parse().unwrap(), reachable];
        let connect = super::connect_tcp_addresses(addresses, move |address| async move {
            if address.is_ipv6() {
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                tokio::net::TcpStream::connect(reachable).await
            } else {
                Err(std::io::Error::from(std::io::ErrorKind::ConnectionRefused))
            }
        });
        let stream = tokio::time::timeout(std::time::Duration::from_secs(2), connect)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stream.peer_addr().unwrap(), reachable);
    }

    #[tokio::test]
    async fn failed_addresses_return_an_error_without_waiting_for_the_deadline() {
        let connect = |_: std::net::SocketAddr| async {
            Err::<tokio::net::TcpStream, _>(std::io::Error::from(
                std::io::ErrorKind::ConnectionRefused,
            ))
        };
        let addresses = vec![
            "[::1]:3389".parse().unwrap(),
            "127.0.0.1:3389".parse().unwrap(),
        ];
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            super::connect_tcp_addresses(addresses, connect),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionRefused);
        assert_eq!(
            super::connect_tcp_addresses(Vec::new(), connect)
                .await
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );
    }

    fn bounded_channel() -> StaticVirtualChannel {
        let config = test_session_config(GraphicsMode::Classic, true);
        let mut connector =
            super::build_connector(&config, false, "127.0.0.1:3389".parse().unwrap());
        connector.attach_static_channel(ironrdp_dvc::DrdynvcClient::new());
        connector
            .static_channels
            .remove_by_type::<ironrdp_dvc::DrdynvcClient>()
            .unwrap()
    }

    #[test]
    fn svc_rejects_oversized_first_fragment_without_waiting_for_the_body() {
        let mut channel = bounded_channel();
        let header = |len: u32| [len.to_le_bytes(), 1u32.to_le_bytes()].concat();
        assert!(channel.process(&header(64 * 1024 * 1024 + 1)).is_err());
        assert!(channel.process(&header(16 * 1024 * 1024 + 16)).is_ok());
    }

    #[test]
    fn compressed_fragments_cannot_bypass_the_receive_limit() {
        let mut channel = bounded_channel();
        let mut packet = [
            (64u32 * 1024 * 1024).to_le_bytes(),
            0x0020_0001u32.to_le_bytes(),
        ]
        .concat();
        packet.resize(8 + 16_000, 0);
        channel.process(&packet).unwrap();
        packet[4..8].copy_from_slice(&0x0020_0000u32.to_le_bytes());
        for _ in 1..(64 * 1024 * 1024 / 16_000) {
            channel.process(&packet).unwrap();
        }
        let error = channel.process(&packet).unwrap_err();
        assert!(format!("{error:?}").contains("exceeds configured maximum size"));
        // A new valid FIRST fragment is accepted after the rejected sequence.
        assert!(channel.process(&[4, 0, 0, 0, 1, 0, 0, 0, 0x50]).is_ok());
    }

    #[test]
    fn audio_destination_matches_profile_and_device_availability() {
        use ironrdp_connector::AudioPlaybackMode::{Client, Disabled, Server};
        let mut config = test_session_config(GraphicsMode::Classic, true);
        for (mode, active, expected) in [
            (AudioMode::ThisComputer, true, Client),
            (AudioMode::ThisComputer, false, Disabled),
            (AudioMode::RemoteComputer, false, Server),
            (AudioMode::Never, false, Disabled),
        ] {
            config.audio = mode;
            assert_eq!(
                super::build_config(&config, active).audio_playback_mode(),
                expected
            );
        }
    }

    #[test]
    fn replacing_a_file_offer_cancels_waiters_and_removes_partial_downloads() {
        let mut clipboard = RemoteClipboard::default();
        let entry = RemoteFileEntry {
            wire_name: "folder".into(),
            size: None,
            is_dir: true,
        };
        let (tx, _rx) = tokio::sync::mpsc::channel(2);
        let offer = clipboard.offer(vec![entry], None, tx);
        let (reply, result) = std::sync::mpsc::channel();
        assert!(clipboard
            .request(offer.generation, "folder".into(), reply)
            .unwrap());
        let dir = clipboard.job.as_ref().unwrap().cache_dir.clone();
        clipboard.invalidate();
        assert!(!dir.exists());
        assert!(result.recv().is_err());
        let (reply, _) = std::sync::mpsc::channel();
        assert!(!clipboard
            .request(offer.generation, "folder".into(), reply)
            .unwrap());
    }

    fn test_session_config(graphics: GraphicsMode, compression: bool) -> SessionConfig {
        SessionConfig {
            avd: None,
            host: "example.test".to_string(),
            port: 3389,
            gateway: None,
            username: "user".to_string(),
            password: "password".to_string(),
            domain: None,
            authentication: AuthenticationMode::Password,
            width: 1280,
            height: 720,
            scale: Some(100),
            expected_fingerprint: None,
            color_depth: 32,
            compression,
            clipboard: ClipboardMode::Disabled,
            audio: AudioMode::Never,
            graphics,
            dynamic_resolution: false,
            administrative_session: false,
            reconnect: false,
            reconnect_per_minute: 0,
            swap_cmd_alt: false,
            wake_mac: None,
            keep_alive: false,
        }
    }

    #[tokio::test]
    async fn invalid_gateway_never_falls_back_to_the_reachable_target() {
        let target = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let mut config = test_session_config(GraphicsMode::default(), false);
        config.host = "127.0.0.1".into();
        config.port = target.local_addr().unwrap().port();
        config.gateway = Some(super::GatewayConfig {
            endpoint: "http://invalid".into(),
            username: "gw-user".into(),
            password: "gw-pw".into(),
        });
        config.reconnect = true;
        let (_tx, rx) = tokio::sync::mpsc::channel(1);
        let (event_tx, events) = std::sync::mpsc::channel();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            super::run(
                config,
                crate::SharedFramebuffer::new(),
                rx,
                Default::default(),
                Box::new(move |event| event_tx.send(event).unwrap()),
            ),
        )
        .await
        .expect("a misconfigured gateway must stop immediately");
        assert!(
            matches!(events.try_recv(), Ok(super::SessionEvent::Error(msg)) if msg.contains("RD Gateway"))
        );
        assert_eq!(
            target.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn gateway_revocation_or_idle_limit_stops_reconnect_even_if_io_looks_transient() {
        use super::{after_active_session, Outcome, SessionEnd, TerminalEvent};
        let mut config = test_session_config(GraphicsMode::default(), false);
        config.reconnect = true;
        for reason in [
            "unexpected end of file",
            "writer queue closed",
            "reactivation ended",
        ] {
            let revoked = after_active_session(
                SessionEnd::Disconnected(reason.into()),
                &config,
                true,
                false,
            );
            assert!(
                matches!(revoked, Outcome::Fail { reason, event: TerminalEvent::Disconnected } if reason == super::gateway::AUTHORIZATION_ENDED)
            );
            let interrupted = after_active_session(
                SessionEnd::Disconnected(reason.into()),
                &config,
                false,
                false,
            );
            assert!(matches!(interrupted, Outcome::Retry { .. }));
        }
        assert!(matches!(
            after_active_session(SessionEnd::GatewayIdleTimeout, &config, false, true),
            Outcome::Fail { .. }
        ));
        assert!(matches!(
            after_active_session(SessionEnd::UserQuit, &config, true, true),
            Outcome::Stop
        ));
    }

    #[tokio::test]
    async fn blank_username_stops_before_connecting_or_retrying() {
        for username in ["", "   ", "\t\n", "\u{2003}"] {
            for reconnect in [false, true] {
                let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                listener.set_nonblocking(true).unwrap();
                let mut config = test_session_config(GraphicsMode::default(), false);
                config.host = "127.0.0.1".into();
                config.port = listener.local_addr().unwrap().port();
                config.username = username.into();
                config.reconnect = reconnect;
                let (_tx, rx) = tokio::sync::mpsc::channel(1);
                let (events_tx, events_rx) = std::sync::mpsc::channel();
                let result = tokio::time::timeout(
                    std::time::Duration::from_secs(1),
                    super::run(
                        config,
                        crate::SharedFramebuffer::new(),
                        rx,
                        std::sync::Arc::new(PendingCommands::default()),
                        Box::new(move |event| events_tx.send(event).unwrap()),
                    ),
                )
                .await;
                assert!(
                    result.is_ok(),
                    "invalid username must stop without retrying"
                );
                let events: Vec<_> = events_rx.try_iter().collect();
                assert!(matches!(
                    events.as_slice(),
                    [super::SessionEvent::Error(message)]
                        if message == "Enter a username for this connection."
                ));
                assert_eq!(
                    listener.accept().unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock,
                    "invalid username must not open a network connection"
                );
            }
        }
    }

    fn deliver_cliprdr(
        messages: Vec<SvcMessage>,
        receiver: &mut StaticVirtualChannel,
    ) -> Vec<SvcMessage> {
        let mut replies = Vec::new();
        for chunk in StaticVirtualChannel::chunkify(messages).unwrap() {
            replies.extend(receiver.process(chunk.filled()).unwrap());
        }
        replies
    }

    #[test]
    fn clipboard_line_endings_are_normalized_without_doubling_crlf() {
        assert_eq!(
            normalize_clipboard_to_crlf("one\r\ntwo\nthree\rfour"),
            "one\r\ntwo\r\nthree\r\nfour"
        );
    }

    #[test]
    fn empty_clipboard_withdraws_the_previous_offer() {
        let mut state = LocalClipboardState::default();
        state.mark_ready();
        let old = state.replace(LocalClip::Text("previous".into()));
        state.begin_offer(old).unwrap();
        state.complete_offer(true);
        let clear = state.replace_text(String::new());
        let Some(super::LocalClipboardOffer::Text(formats)) = state.begin_offer(clear) else {
            panic!("missing withdrawal");
        };
        assert!(
            formats.is_empty(),
            "must not advertise Unicode text after clearing"
        );
        state.reset_connection();
        assert!(state.begin_initial_offer().unwrap().is_empty());
    }

    #[test]
    fn replaced_file_is_not_served() {
        let root = std::env::temp_dir().join(format!("rdp123-swap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("item");
        let original = root.join("original");
        std::fs::write(&path, b"abc").unwrap();
        let files = super::collect_clipboard_files(std::slice::from_ref(&path)).unwrap();
        let local: LocalClipState = Default::default();
        local
            .lock()
            .unwrap()
            .replace(LocalClip::Files(files.clone()));
        let request = FileContentsRequest {
            stream_id: 1,
            index: 0,
            flags: FileContentsFlags::RANGE,
            position: 0,
            requested_size: 3,
            data_id: None,
        };
        assert!(
            super::local_file_for_request(&local, ClipboardMode::Bidirectional, &request).is_some()
        );
        local.lock().unwrap().replace_text(String::new());
        assert!(
            super::local_file_for_request(&local, ClipboardMode::Bidirectional, &request).is_none()
        );
        let read = || super::local_file_contents_response(files.first(), &request);
        assert_eq!(read().data(), b"abc");
        std::fs::rename(&path, &original).unwrap();
        std::fs::write(&path, b"xyz").unwrap();
        let replacement = read();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&original, &path).unwrap();
        let symlink = read();
        std::fs::remove_dir_all(root).unwrap();
        assert!(
            replacement.is_error(),
            "served a replacement with the same size"
        );
        assert!(symlink.is_error(), "followed a substituted symlink");
    }

    #[test]
    fn file_clipboard_waits_for_cliprdr_initialization() {
        let mut state = LocalClipboardState::default();
        let generation = state.replace(LocalClip::Files(vec![LocalClipFile {
            identity: Default::default(),
            path: "/tmp/report.txt".into(),
            wire_name: "report.txt".to_string(),
            size: 7,
            is_dir: false,
        }]));

        let formats = state
            .begin_initial_offer()
            .expect("file clipboard needs a generic initialization offer");
        assert_eq!(formats.len(), 1);
        assert_eq!(formats[0].id(), ClipboardFormatId::CF_UNICODETEXT);
        assert!(!state.is_ready());

        state.mark_ready();
        assert_eq!(
            state.complete_offer(true),
            LocalClipboardOfferResult::AdvertiseCurrent { generation }
        );
        assert!(matches!(
            state.begin_offer(generation),
            Some(super::LocalClipboardOffer::Files(_))
        ));
    }

    #[test]
    fn reconnect_reinitializes_before_readvertising_files() {
        let mut state = LocalClipboardState::default();
        state.mark_ready();
        let generation = state.replace(LocalClip::Files(vec![LocalClipFile {
            identity: Default::default(),
            path: "/tmp/report.txt".into(),
            wire_name: "report.txt".to_string(),
            size: 7,
            is_dir: false,
        }]));
        assert!(state.begin_offer(generation).is_some());

        state.reset_connection();
        assert!(!state.is_ready());
        assert!(state.begin_initial_offer().is_some());
    }

    #[tokio::test]
    async fn rejected_local_clipboard_offer_is_retried() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let mut state = LocalClipboardState::default();
        let generation = state.replace(LocalClip::Text("retry me".into()));
        assert!(state.begin_offer(generation).is_some());
        let local_clip: LocalClipState = std::sync::Arc::new(std::sync::Mutex::new(state));
        let mut backend = MacClipboardBackend {
            pending_copies: 0,
            tx,
            local_clip,
            tmp: "/tmp".to_string(),
            mode: ClipboardMode::Bidirectional,
            files_allowed: true,
        };

        backend.on_format_list_response(false);

        let signal = tokio::time::timeout(std::time::Duration::from_millis(250), rx.recv())
            .await
            .expect("a rejected clipboard offer must be retried")
            .expect("clipboard signal channel must remain open");
        assert!(matches!(
            signal,
            ClipSignal::AdvertiseLocal {
                generation: retry_generation
            } if retry_generation == generation
        ));
    }

    #[tokio::test]
    async fn accepted_local_clipboard_offer_is_not_retried() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let mut state = LocalClipboardState::default();
        let generation = state.replace(LocalClip::Text("accepted".into()));
        assert!(state.begin_offer(generation).is_some());
        let local_clip: LocalClipState = std::sync::Arc::new(std::sync::Mutex::new(state));
        let mut backend = MacClipboardBackend {
            pending_copies: 0,
            tx,
            local_clip,
            tmp: "/tmp".to_string(),
            mode: ClipboardMode::Bidirectional,
            files_allowed: true,
        };

        backend.on_format_list_response(true);

        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(80), rx.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn pipelined_windows_file_requests_are_never_dropped() {
        let root = std::env::temp_dir().join(format!(
            "rdp123-file-response-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&root, b"abc").unwrap();
        let mut state = LocalClipboardState::default();
        state.replace(LocalClip::Files(
            super::collect_clipboard_files(std::slice::from_ref(&root)).unwrap(),
        ));
        // A deliberately small queue reproduces Windows pipelining multiple
        // requests before the session loop has drained the first response.
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let mut backend = MacClipboardBackend {
            pending_copies: 0,
            tx,
            local_clip: std::sync::Arc::new(std::sync::Mutex::new(state)),
            tmp: "/tmp".to_string(),
            mode: ClipboardMode::Bidirectional,
            files_allowed: true,
        };

        for stream_id in 1..=64 {
            backend.on_file_contents_request(FileContentsRequest {
                stream_id,
                index: 0,
                flags: FileContentsFlags::RANGE,
                position: 0,
                requested_size: 1,
                data_id: None,
            });
        }

        let mut received = Vec::new();
        for _ in 0..64 {
            let signal = tokio::time::timeout(std::time::Duration::from_millis(100), rx.recv())
                .await
                .expect("every Windows file request must receive a response")
                .expect("clipboard response channel must remain open");
            let ClipSignal::SubmitFileContents(response) = signal else {
                panic!("expected a file contents response");
            };
            assert_eq!(response.data(), b"a");
            received.push(response.stream_id());
        }
        received.sort_unstable();
        assert_eq!(received, (1..=64).collect::<Vec<_>>());

        let _ = std::fs::remove_file(root);
    }

    #[tokio::test]
    async fn file_copy_round_trips_through_cliprdr_in_both_directions() {
        let source = std::env::temp_dir().join(format!(
            "rdp123-remote-source-test-{}",
            uuid::Uuid::new_v4()
        ));
        // Larger than the SVC receive limit, but streamed as independent file ranges.
        let data: Vec<u8> = (0..65 * 1024 * 1024 + 17)
            .map(|n| (n % 251) as u8)
            .collect();
        std::fs::write(&source, &data).unwrap();
        let mut source_file = super::collect_clipboard_files(std::slice::from_ref(&source))
            .unwrap()
            .remove(0);
        source_file.wire_name = "report.txt".into();

        let (client_tx, mut client_rx) = tokio::sync::mpsc::channel(8);
        let (server_tx, mut server_rx) = tokio::sync::mpsc::channel(8);
        let client_state: LocalClipState = Default::default();
        let mut server_state = LocalClipboardState::default();
        server_state.replace(LocalClip::Files(vec![source_file.clone()]));
        let server_state: LocalClipState = std::sync::Arc::new(std::sync::Mutex::new(server_state));
        let client = CliprdrClient::new(Box::new(MacClipboardBackend {
            pending_copies: 0,
            tx: client_tx.clone(),
            local_clip: client_state.clone(),
            tmp: "/tmp".to_string(),
            mode: ClipboardMode::Bidirectional,
            files_allowed: true,
        }));
        let server = CliprdrServer::new(Box::new(MacClipboardBackend {
            pending_copies: 0,
            tx: server_tx,
            local_clip: server_state,
            tmp: "/tmp".to_string(),
            mode: ClipboardMode::Bidirectional,
            files_allowed: true,
        }));

        let mut client = super::build_connector(
            &test_session_config(GraphicsMode::Classic, true),
            false,
            "127.0.0.1:3389".parse().unwrap(),
        )
        .with_static_channel(client)
        .static_channels
        .remove_by_type::<CliprdrClient>()
        .unwrap();
        let mut server = StaticVirtualChannel::new(server);
        // Complete the real CLIPRDR client/server initialization handshake.
        let replies = deliver_cliprdr(server.start().unwrap(), &mut client);
        assert!(replies.is_empty());
        assert!(matches!(
            client_rx.recv().await,
            Some(ClipSignal::InitializeClipboard)
        ));
        let initial_formats = client_state.lock().unwrap().begin_initial_offer().unwrap();
        let initial: Vec<_> = client
            .channel_processor_downcast_mut::<CliprdrClient>()
            .unwrap()
            .initiate_copy(&initial_formats)
            .unwrap()
            .into();
        let replies = deliver_cliprdr(initial, &mut server);
        let trailing = deliver_cliprdr(replies, &mut client);
        assert!(trailing.is_empty());
        assert!(matches!(
            server_rx.try_recv(),
            Ok(ClipSignal::InvalidateRemoteFiles)
        ));

        assert!(client_state.lock().unwrap().is_ready());
        // Offer a Mac file at the 259 UTF-16 code-unit path limit.
        let mut local = source_file.clone();
        local.wire_name = format!("{}\\📝.txt", "a".repeat(252));
        client_state
            .lock()
            .unwrap()
            .replace(LocalClip::Files(vec![local.clone()]));
        let sender = client
            .channel_processor_downcast_mut::<CliprdrClient>()
            .unwrap();
        let files = sender
            .initiate_file_copy(to_file_descriptors(std::slice::from_ref(&local)))
            .unwrap();
        let replies = deliver_cliprdr(files.into(), &mut server);
        deliver_cliprdr(replies, &mut client);
        let ClipSignal::InitiatePaste(format) = server_rx.try_recv().unwrap() else {
            panic!("expected local file offer")
        };
        let receiver = server
            .channel_processor_downcast_mut::<CliprdrServer>()
            .unwrap();
        let request = receiver.initiate_paste(format).unwrap();
        let list = deliver_cliprdr(request.into(), &mut client);
        assert!(deliver_cliprdr(list, &mut server).is_empty());
        let ClipSignal::RemoteFileList { files, .. } = server_rx.try_recv().unwrap() else {
            panic!("expected local file list")
        };
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].wire_name, local.wire_name);

        // Windows omits clipDataId without locking; xrdp may still send zero.
        let block = super::FETCH_CHUNK_BYTES as usize;
        for (index, expected) in data.chunks(block).enumerate() {
            let stream_id = index as u32 + 1;
            let request = FileContentsRequest {
                stream_id,
                data_id: (index % 2 == 1).then_some(0),
                index: 0,
                flags: FileContentsFlags::RANGE,
                position: (index * block) as u64,
                requested_size: expected.len() as u32,
            };
            let messages = server
                .channel_processor_downcast_mut::<CliprdrServer>()
                .unwrap()
                .request_file_contents(request)
                .unwrap();
            assert!(deliver_cliprdr(messages.into(), &mut client).is_empty());
            let Some(ClipSignal::SubmitFileContents(response)) =
                tokio::time::timeout(std::time::Duration::from_secs(2), client_rx.recv())
                    .await
                    .unwrap()
            else {
                panic!("expected local file response")
            };
            let messages = client
                .channel_processor_downcast_mut::<CliprdrClient>()
                .unwrap()
                .submit_file_contents(response)
                .unwrap();
            assert!(deliver_cliprdr(messages.into(), &mut server).is_empty());
            let ClipSignal::RemoteFileContents {
                stream_id: id,
                data: Some(chunk),
            } = server_rx.try_recv().unwrap()
            else {
                panic!("expected uploaded data")
            };
            assert_eq!(id, stream_id);
            assert!(chunk == expected, "upload mismatch at block {index}");
        }

        // A withdrawal must also reach a peer after the initial handshake.
        client_state.lock().unwrap().replace_text(String::new());
        let clear = client
            .channel_processor_downcast_mut::<CliprdrClient>()
            .unwrap()
            .initiate_copy(&[])
            .unwrap();
        let replies = deliver_cliprdr(clear.into(), &mut server);
        deliver_cliprdr(replies, &mut client);
        assert!(matches!(
            server_rx.try_recv(),
            Ok(ClipSignal::InvalidateRemoteFiles)
        ));

        // The simulated Windows side advertises a copied file. RDP123 requests
        // its file list using IronRDP's normal delayed-rendering exchange.
        let remote_offer: Vec<_> = server
            .channel_processor_downcast_mut::<CliprdrServer>()
            .unwrap()
            .initiate_file_copy(to_file_descriptors(&[source_file]))
            .unwrap()
            .into();
        let acknowledgements = deliver_cliprdr(remote_offer, &mut client);
        let trailing = deliver_cliprdr(acknowledgements, &mut server);
        assert!(trailing.is_empty());
        let format = match client_rx.recv().await {
            Some(ClipSignal::InitiatePaste(format)) => format,
            _ => panic!("expected remote file-list request"),
        };
        let list_request: Vec<_> = client
            .channel_processor_downcast_mut::<CliprdrClient>()
            .unwrap()
            .initiate_paste(format)
            .unwrap()
            .into();
        let list_response = deliver_cliprdr(list_request, &mut server);
        let trailing = deliver_cliprdr(list_response, &mut client);
        assert!(trailing.is_empty());
        let mut worker = super::ClipboardFileWorker::start(client_tx);
        worker.submit(client_rx.recv().await.unwrap()).unwrap();
        let Some(ClipSignal::PreparedRemoteOffer(offer)) =
            worker.current_result(client_rx.recv().await.unwrap())
        else {
            panic!("expected prepared file offer")
        };
        assert_eq!(offer.len(), 1);
        let mut paste = tokio::task::spawn_blocking(move || offer.fetch(0));
        let Some(ClipSignal::FetchFile {
            generation,
            name,
            reply,
        }) = client_rx.recv().await
        else {
            panic!("expected paste request")
        };
        worker
            .submit(ClipSignal::FetchFile {
                generation,
                name,
                reply,
            })
            .unwrap();

        let path = loop {
            let signal = tokio::select! {
                result = &mut paste => break result.unwrap().unwrap(),
                signal = client_rx.recv() => signal.unwrap(),
                _ = tokio::time::sleep(std::time::Duration::from_secs(10)) => panic!("download stalled"),
            };
            match worker.current_result(signal).unwrap() {
                ClipSignal::RequestRemoteFile(request) => {
                    assert_ne!(request.stream_id, 0);
                    let request_messages: Vec<_> = client
                        .channel_processor_downcast_mut::<CliprdrClient>()
                        .unwrap()
                        .request_file_contents(request)
                        .unwrap()
                        .into();
                    let immediate = deliver_cliprdr(request_messages, &mut server);
                    assert!(immediate.is_empty());
                    let response = match server_rx.recv().await {
                        Some(ClipSignal::SubmitFileContents(response)) => response,
                        _ => panic!("expected Windows file response"),
                    };
                    let response_messages: Vec<_> = server
                        .channel_processor_downcast_mut::<CliprdrServer>()
                        .unwrap()
                        .submit_file_contents(response)
                        .unwrap()
                        .into();
                    let trailing = deliver_cliprdr(response_messages, &mut client);
                    assert!(trailing.is_empty());
                    let (stream_id, data) = match client_rx.recv().await {
                        Some(ClipSignal::RemoteFileContents { stream_id, data }) => {
                            (stream_id, data)
                        }
                        _ => panic!("expected downloaded file data"),
                    };
                    worker
                        .submit(ClipSignal::RemoteFileContents { stream_id, data })
                        .unwrap();
                }
                _ => panic!("unexpected clipboard worker signal"),
            }
        };
        assert_eq!(path.file_name().unwrap(), "report.txt");
        assert!(std::fs::read(&path).unwrap() == data);
        std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap()).unwrap();
        let _ = std::fs::remove_file(source);
    }

    #[test]
    fn stale_clipboard_rejection_does_not_retry_a_newer_copy() {
        let mut state = LocalClipboardState::default();
        let old_generation = state.replace(LocalClip::Text("old".into()));
        assert!(state.begin_offer(old_generation).is_some());
        let new_generation = state.replace(LocalClip::Text("new".into()));

        assert_eq!(
            state.complete_offer(false),
            LocalClipboardOfferResult::AdvertiseCurrent {
                generation: new_generation
            }
        );
        assert!(state.begin_offer(new_generation).is_some());
    }

    #[test]
    fn stt_runtime_regression_tracks_the_latest_format_list_offer() {
        let mut state = LocalClipboardState::default();
        let ordinary_generation = state.replace(LocalClip::Text("ordinary clipboard".into()));
        assert!(state.begin_offer(ordinary_generation).is_some());

        let paste_generation = state.replace_for_paste("dictated text".into());

        assert!(
            state.begin_offer(paste_generation).is_some(),
            "a stale initialization offer must not block the explicit STT paste"
        );
        assert_eq!(
            state.complete_offer(true),
            LocalClipboardOfferResult::PasteReady {
                generation: paste_generation
            }
        );
    }

    #[test]
    fn clipboard_retries_are_bounded() {
        let mut state = LocalClipboardState::default();
        let generation = state.replace(LocalClip::Text("bounded".into()));

        for _ in CLIPBOARD_RETRY_DELAYS {
            assert!(state.begin_offer(generation).is_some());
            assert!(matches!(
                state.complete_offer(false),
                LocalClipboardOfferResult::Retry { .. }
            ));
        }
        assert!(state.begin_offer(generation).is_some());
        assert_eq!(state.complete_offer(false), LocalClipboardOfferResult::None);
    }

    #[test]
    fn rejected_external_stt_paste_restores_the_deferred_clipboard() {
        let mut state = LocalClipboardState::default();
        let generation = state.replace_for_paste("dictated text".into());
        assert!(state.begin_offer(generation).is_some());
        state.replace(LocalClip::Text("restored original".into()));

        for _ in CLIPBOARD_RETRY_DELAYS {
            assert!(matches!(
                state.complete_offer(false),
                LocalClipboardOfferResult::Retry { .. }
            ));
            assert!(state.begin_offer(generation).is_some());
        }

        let result = state.complete_offer(false);
        let LocalClipboardOfferResult::AdvertiseCurrent {
            generation: restored_generation,
        } = result
        else {
            panic!("expected the restored clipboard to be advertised");
        };
        assert_ne!(restored_generation, generation);
        assert!(matches!(
            &state.clip,
            LocalClip::Text(text) if text == "restored original"
        ));
    }

    #[test]
    fn external_stt_paste_waits_for_clipboard_acceptance() {
        let mut state = LocalClipboardState::default();
        let generation = state.replace_for_paste("dictated text".into());

        assert!(state.begin_offer(generation).is_some());
        assert_eq!(
            state.complete_offer(true),
            LocalClipboardOfferResult::PasteReady { generation }
        );
        assert!(state.consume_confirmed_paste(generation));
    }

    #[test]
    fn newer_clipboard_text_waits_until_external_stt_data_is_sent() {
        let mut state = LocalClipboardState::default();
        let generation = state.replace_for_paste("dictated text".into());
        assert!(state.begin_offer(generation).is_some());
        assert_eq!(
            state.complete_offer(true),
            LocalClipboardOfferResult::PasteReady { generation }
        );

        state.replace(LocalClip::Text("newer clipboard text".into()));

        assert!(state.consume_confirmed_paste(generation));
        let deferred_generation = state
            .finish_serving_paste(generation)
            .expect("newer clipboard text must remain queued");
        assert_ne!(deferred_generation, generation);
        assert!(matches!(
            &state.clip,
            LocalClip::Text(text) if text == "newer clipboard text"
        ));
    }

    #[test]
    fn repeated_external_stt_paste_of_same_text_starts_a_fresh_offer() {
        let mut state = LocalClipboardState::default();
        let first = state.replace_for_paste("same text".into());
        assert!(state.begin_offer(first).is_some());

        let second = state.replace_for_paste("same text".into());

        assert_ne!(second, first);
        assert_eq!(
            state.complete_offer(true),
            LocalClipboardOfferResult::AdvertiseCurrent { generation: second }
        );
        assert!(state.begin_offer(second).is_some());
        assert_eq!(
            state.complete_offer(true),
            LocalClipboardOfferResult::PasteReady { generation: second }
        );
    }

    #[test]
    fn normal_clipboard_acceptance_does_not_trigger_remote_paste() {
        let mut state = LocalClipboardState::default();
        let generation = state.replace(LocalClip::Text("ordinary copy".into()));

        assert!(state.begin_offer(generation).is_some());
        assert_eq!(state.complete_offer(true), LocalClipboardOfferResult::None);
    }

    #[test]
    fn clipboard_poller_cannot_cancel_matching_external_stt_paste() {
        let mut state = LocalClipboardState::default();
        let generation = state.replace_for_paste("dictated text".into());
        assert!(state.begin_offer(generation).is_some());

        let polled_generation = state.replace(LocalClip::Text("dictated text".into()));

        assert_eq!(polled_generation, generation);
        assert!(state.begin_offer(polled_generation).is_none());
        assert_eq!(
            state.complete_offer(true),
            LocalClipboardOfferResult::PasteReady { generation }
        );
    }

    #[test]
    fn stt_runtime_regression_clipboard_restore_cannot_cancel_pending_paste() {
        let mut state = LocalClipboardState::default();
        let generation = state.replace_for_paste("dictated text".into());
        assert!(state.begin_offer(generation).is_some());

        let polled_generation = state.replace(LocalClip::Text("restored original".into()));

        assert_eq!(polled_generation, generation);
        assert_eq!(
            state.complete_offer(true),
            LocalClipboardOfferResult::PasteReady { generation }
        );
        assert!(state.consume_confirmed_paste(generation));
        state
            .finish_serving_paste(generation)
            .expect("the original clipboard must be restored after the paste");
        assert!(matches!(
            &state.clip,
            LocalClip::Text(text) if text == "restored original"
        ));
    }

    #[test]
    fn stt_runtime_regression_dictated_text_survives_until_remote_data_request() {
        let mut state = LocalClipboardState::default();
        let generation = state.replace_for_paste("dictated text".into());
        assert!(state.begin_offer(generation).is_some());
        assert_eq!(
            state.complete_offer(true),
            LocalClipboardOfferResult::PasteReady { generation }
        );
        assert!(state.consume_confirmed_paste(generation));

        let polled_generation = state.replace(LocalClip::Text("restored original".into()));

        assert_eq!(polled_generation, generation);
        assert!(matches!(
            &state.clip,
            LocalClip::Text(text) if text == "dictated text"
        ));
        let restored_generation = state
            .finish_serving_paste(generation)
            .expect("the original clipboard must be restored after serving the dictated text");
        assert_ne!(restored_generation, generation);
        assert!(matches!(
            &state.clip,
            LocalClip::Text(text) if text == "restored original"
        ));
    }

    #[test]
    fn external_stt_timeout_restores_clipboard_only_without_a_data_request() {
        let mut requested = LocalClipboardState::default();
        let requested_generation = requested.replace_for_paste("requested text".into());
        assert!(requested.begin_offer(requested_generation).is_some());
        assert_eq!(
            requested.complete_offer(true),
            LocalClipboardOfferResult::PasteReady {
                generation: requested_generation
            }
        );
        assert!(requested.consume_confirmed_paste(requested_generation));
        requested.replace(LocalClip::Text("requested original".into()));
        assert_eq!(
            requested.begin_paste_data_response(),
            Some(requested_generation)
        );
        assert_eq!(
            requested.expire_unrequested_paste(requested_generation),
            None
        );
        assert!(matches!(
            &requested.clip,
            LocalClip::Text(text) if text == "requested text"
        ));

        let mut unrequested = LocalClipboardState::default();
        let unrequested_generation = unrequested.replace_for_paste("unrequested text".into());
        assert!(unrequested.begin_offer(unrequested_generation).is_some());
        assert_eq!(
            unrequested.complete_offer(true),
            LocalClipboardOfferResult::PasteReady {
                generation: unrequested_generation
            }
        );
        assert!(unrequested.consume_confirmed_paste(unrequested_generation));
        unrequested.replace(LocalClip::Text("unrequested original".into()));
        assert!(unrequested
            .expire_unrequested_paste(unrequested_generation)
            .is_some());
        assert!(matches!(
            &unrequested.clip,
            LocalClip::Text(text) if text == "unrequested original"
        ));
    }

    #[tokio::test]
    async fn external_stt_paste_is_signalled_only_after_clipboard_acceptance() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let mut state = LocalClipboardState::default();
        let generation = state.replace_for_paste("dictated text".into());
        assert!(state.begin_offer(generation).is_some());
        let local_clip: LocalClipState = std::sync::Arc::new(std::sync::Mutex::new(state));
        let mut backend = MacClipboardBackend {
            pending_copies: 0,
            tx,
            local_clip,
            tmp: "/tmp".to_string(),
            mode: ClipboardMode::Bidirectional,
            files_allowed: true,
        };

        backend.on_format_list_response(true);

        let signal = rx
            .recv()
            .await
            .expect("accepted STT paste must be signalled");
        assert!(matches!(
            signal,
            ClipSignal::PasteAccepted {
                generation: accepted
            } if accepted == generation
        ));
    }

    #[tokio::test]
    async fn external_stt_data_request_serves_dictated_text_before_restore() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let mut state = LocalClipboardState::default();
        let generation = state.replace_for_paste("dictated text".into());
        assert!(state.begin_offer(generation).is_some());
        assert_eq!(
            state.complete_offer(true),
            LocalClipboardOfferResult::PasteReady { generation }
        );
        assert!(state.consume_confirmed_paste(generation));
        state.replace(LocalClip::Text("restored original".into()));
        let local_clip: LocalClipState = std::sync::Arc::new(std::sync::Mutex::new(state));
        let mut backend = MacClipboardBackend {
            pending_copies: 0,
            tx,
            local_clip: local_clip.clone(),
            tmp: "/tmp".to_string(),
            mode: ClipboardMode::Bidirectional,
            files_allowed: true,
        };

        backend.on_format_data_request(FormatDataRequest {
            format: ClipboardFormatId::CF_UNICODETEXT,
        });

        let signal = rx
            .recv()
            .await
            .expect("the dictated clipboard data must be submitted");
        let ClipSignal::SubmitData {
            response,
            paste_generation,
        } = signal
        else {
            panic!("expected a clipboard data response");
        };
        assert_eq!(paste_generation, Some(generation));
        assert_eq!(
            response
                .to_unicode_string()
                .expect("the response must contain Unicode text"),
            "dictated text"
        );

        let restored_generation = local_clip
            .lock()
            .unwrap()
            .finish_serving_paste(generation)
            .expect("the original clipboard must be restored after the response");
        assert_ne!(restored_generation, generation);
        assert!(matches!(
            &local_clip.lock().unwrap().clip,
            LocalClip::Text(text) if text == "restored original"
        ));
    }

    #[test]
    fn full_session_queue_reports_clipboard_delivery_failure() {
        let (command_tx, _command_rx) = tokio::sync::mpsc::channel(1);
        command_tx
            .try_send(SessionCommand::Input(Vec::new()))
            .unwrap();
        let handle = SessionHandle {
            command_tx,
            framebuffer: crate::SharedFramebuffer::new(),
            pending: std::sync::Arc::new(PendingCommands::default()),
        };

        assert!(!handle.try_command(SessionCommand::LocalClipboard("must remain pending".into())));
    }

    #[test]
    fn clipboard_change_during_reconnect_is_kept_for_the_next_connection() {
        let mut config = test_session_config(GraphicsMode::Classic, true);
        let local_clip: LocalClipState =
            std::sync::Arc::new(std::sync::Mutex::new(LocalClipboardState::default()));

        absorb_offline_command(
            Some(SessionCommand::LocalClipboard("latest".into())),
            &mut config,
            &local_clip,
        );

        assert!(matches!(
            &local_clip.lock().unwrap().clip,
            LocalClip::Text(text) if text == "latest"
        ));
        absorb_offline_command(
            Some(SessionCommand::LocalClipboard(String::new())),
            &mut config,
            &local_clip,
        );
        assert!(matches!(local_clip.lock().unwrap().clip, LocalClip::Empty));
    }

    #[test]
    fn initial_keyboard_sync_enables_only_num_lock() {
        assert_eq!(
            initial_keyboard_sync_event(),
            FastPathInputEvent::SyncEvent(SynchronizeFlags::NUM_LOCK)
        );
    }

    #[test]
    fn external_stt_paste_releases_held_modifiers_before_ctrl_v() {
        let mut database = Database::new();
        let windows_key = Scancode::from_u8(true, 0x5b);
        let _ = database.apply([Operation::KeyPressed(windows_key)]);

        assert_eq!(
            remote_clipboard_paste_input_events(&mut database),
            vec![
                FastPathInputEvent::KeyboardEvent(
                    KeyboardFlags::RELEASE | KeyboardFlags::EXTENDED,
                    0x5b,
                ),
                FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x1d),
                FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x2f),
                FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x2f),
                FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x1d),
            ]
        );
    }

    #[test]
    fn connector_decode_errors_hide_internal_source_locations() {
        let decode: DecodeError = not_enough_bytes_err("test packet", 0, 4, None);
        let (error, retryable) = connector_failure(ConnectorError::decode(decode)).into_parts();
        let message = error.to_string();

        assert!(retryable);
        assert_eq!(
            message,
            "The remote computer closed the connection or sent an incomplete RDP response. \
             It may be offline, restarting, or not ready to accept RDP connections yet."
        );
        assert!(!message.contains("vendor/"));
        assert!(!message.contains("decode error"));
    }

    #[test]
    fn transient_credssp_failures_retry_without_exposing_source_paths() {
        let transient = ConnectorError::new(
            "CredSSP",
            ironrdp_connector::ConnectorErrorKind::Credssp(SspiError::new(
                SspiErrorKind::InternalError,
                "server is still starting",
            )),
        );
        let (error, retryable) = connector_failure(transient).into_parts();
        let message = error.to_string();

        assert!(retryable);
        assert_eq!(
            message,
            "The remote computer is not ready to complete authentication yet."
        );
        assert!(!message.contains("/Users/"));
        assert!(!message.contains(".cargo"));

        let rejected = ConnectorError::new(
            "CredSSP",
            ironrdp_connector::ConnectorErrorKind::Credssp(SspiError::new(
                SspiErrorKind::LogonDenied,
                "bad credentials",
            )),
        );
        let (error, retryable) = connector_failure(rejected).into_parts();
        assert!(!retryable);
        assert_eq!(
            error.to_string(),
            "The remote computer rejected the sign-in. Check the username, password, and account permissions."
        );

        let reconnect_rejection = ConnectorError::new(
            "CredSSP",
            ironrdp_connector::ConnectorErrorKind::AccessDenied,
        );
        let (_, retryable) = connector_failure(reconnect_rejection).into_parts();
        assert!(
            !retryable,
            "do not retry rejected credentials after a successful login"
        );
    }

    #[test]
    fn disconnect_timeouts_hide_operating_system_error_codes() {
        assert_eq!(
            user_facing_disconnect_reason("Operation timed out (os error 60)"),
            "The remote computer did not respond in time."
        );
        assert_eq!(
            user_facing_disconnect_reason("Connection reset by peer (os error 54)"),
            "Connection reset by peer"
        );
        assert_eq!(
            user_facing_disconnect_reason(
                "[connector error @ /Users/builder/.cargo/registry/src/lib.rs:413] decode error"
            ),
            "The remote computer closed the connection or sent an incomplete RDP response. \
             It may be offline, restarting, or not ready to accept RDP connections yet."
        );
        assert_eq!(
            user_facing_disconnect_reason(
                "[CredSSP @ /Users/builder/.cargo/registry/src/lib.rs:413] CredSSP, caused by: \
                 InternalError: server is restarting"
            ),
            "The remote computer is not ready to complete authentication yet."
        );
    }

    #[test]
    fn remote_file_range_rejects_more_data_than_requested_or_remaining() {
        assert!(validate_remote_file_range(1_048_576, 2_000_000, 1_048_577).is_err());
        assert!(validate_remote_file_range(1_048_576, 12, 13).is_err());
    }

    #[test]
    fn remote_file_range_accepts_full_and_short_final_chunks() {
        assert!(validate_remote_file_range(1_048_576, 2_000_000, 1_048_576).is_ok());
        assert!(validate_remote_file_range(1_048_576, 12, 12).is_ok());
    }

    #[test]
    fn single_label_hosts_get_an_mdns_fallback() {
        assert_eq!(
            mdns_fallback_hostname("WIN-EXAMPLE").as_deref(),
            Some("WIN-EXAMPLE.local")
        );
        assert_eq!(
            mdns_fallback_hostname(" workstation ").as_deref(),
            Some("workstation.local")
        );
    }

    #[test]
    fn addresses_and_qualified_hosts_do_not_get_an_mdns_fallback() {
        assert_eq!(mdns_fallback_hostname("server.example.test"), None);
        assert_eq!(mdns_fallback_hostname("192.0.2.10"), None);
        assert_eq!(mdns_fallback_hostname("2001:db8::1"), None);
        assert_eq!(mdns_fallback_hostname(""), None);
    }

    #[test]
    fn control_flags_do_not_consume_coalesced_mouse_markers() {
        let pending = PendingCommands::default();
        {
            let mut mouse = pending.mouse_move.lock().unwrap();
            mouse.value = Some((40, 50));
            mouse.queued = true;
        }
        pending.shutdown.store(true, Ordering::Release);

        let command = resolve_pending_command(
            SessionCommand::Input(vec![InputEvent::MouseMove { x: 1, y: 2 }]),
            &pending,
        );
        assert!(matches!(
            command,
            Some(SessionCommand::Input(events))
                if matches!(events.as_slice(), [InputEvent::MouseMove { x: 40, y: 50 }])
        ));
        assert!(pending.shutdown.load(Ordering::Acquire));
    }

    #[test]
    fn focus_loss_releases_after_queued_input_even_under_load() {
        let (command_tx, mut rx) = tokio::sync::mpsc::channel(2);
        let handle = SessionHandle {
            command_tx,
            framebuffer: crate::SharedFramebuffer::new(),
            pending: Default::default(),
        };
        let ctrl = |down| {
            SessionCommand::Input(vec![InputEvent::Key {
                keycode: 0x3b,
                down,
            }])
        };
        assert!(handle.try_command(ctrl(true)));
        assert!(!handle.try_command(SessionCommand::LocalClipboard("retry".into())));
        assert!(handle.try_command(SessionCommand::ReleaseAllKeys));
        let mut next = || resolve_pending_command(rx.try_recv().unwrap(), &handle.pending).unwrap();
        let SessionCommand::Input(events) = next() else {
            panic!()
        };
        let mut keys = Database::new();
        keys.apply(super::translate_input(events, false).0);
        assert!(super::any_key_held(&keys));
        assert!(matches!(next(), SessionCommand::ReleaseAllKeys));
        keys.release_all();
        assert!(!super::any_key_held(&keys));

        assert!(handle.try_command(ctrl(true)));
        assert!(!handle.try_command(ctrl(false)));
        assert!(matches!(next(), SessionCommand::Input(_)));
        assert!(matches!(next(), SessionCommand::ReleaseAllKeys));
    }

    #[test]
    fn reconnect_never_exceeds_the_configured_rate() {
        let mut config = test_session_config(GraphicsMode::Classic, true);
        for rate in 1..=60 {
            config.reconnect_per_minute = rate;
            let minute = super::reconnect_delay(&config) * rate;
            assert!((60_000..60_060).contains(&minute.as_millis()));
        }
    }

    #[test]
    fn stale_control_markers_are_ignored() {
        let pending = PendingCommands::default();

        assert!(resolve_pending_command(SessionCommand::Shutdown, &pending).is_none());
    }

    #[test]
    fn auto_repeat_needs_only_one_key_up_to_release() {
        let mut database = Database::new();
        let backspace = Scancode::from_u8(false, 0x0E);
        for _ in 0..15 {
            database.apply([Operation::KeyPressed(backspace)]);
        }
        assert!(super::any_key_held(&database));
        database.apply([Operation::KeyReleased(backspace)]);
        assert!(!super::any_key_held(&database));
    }

    #[test]
    fn transport_compression_is_independent_of_graphics_mode() {
        for graphics in [GraphicsMode::Classic, GraphicsMode::Egfx] {
            let enabled = build_config(&test_session_config(graphics, true), false);
            assert_eq!(enabled.compression_type, Some(CompressionType::Rdp61));

            let disabled = build_config(&test_session_config(graphics, false), false);
            assert_eq!(disabled.compression_type, None);
        }
    }

    #[test]
    fn only_admin_sessions_request_session_zero() {
        use ironrdp_connector::{ClientConnectorState, Sequence as _};
        use ironrdp_pdu::{
            gcc::RedirectionFlags, mcs::ConnectInitial, nego::SecurityProtocol, x224::X224,
        };
        for admin in [false, true] {
            let mut config = test_session_config(GraphicsMode::Classic, true);
            config.administrative_session = admin;
            let mut connector =
                super::build_connector(&config, false, "127.0.0.1:12345".parse().unwrap());
            connector.state = ClientConnectorState::BasicSettingsExchangeSendInitial {
                selected_protocol: SecurityProtocol::HYBRID,
            };
            let mut buf = ironrdp_core::WriteBuf::new();
            connector.step_no_input(&mut buf).unwrap();
            let packet: X224<ironrdp_pdu::x224::X224Data<'_>> =
                ironrdp_core::decode(buf.filled()).unwrap();
            let request: ConnectInitial = ironrdp_core::decode(packet.0.data.as_ref()).unwrap();
            let cluster = request.conference_create_request.into_gcc_blocks().cluster;
            if admin {
                let data = cluster.unwrap();
                assert_eq!(data.flags, RedirectionFlags::REDIRECTED_SESSION_FIELD_VALID);
                assert_eq!(data.redirected_session_id, 0);
            } else {
                assert!(cluster.is_none());
            }
        }
    }

    #[test]
    fn authentication_mode_selects_exactly_one_pre_session_protocol() {
        use super::build_connector;
        use ironrdp_connector::Sequence as _;
        use ironrdp_core::WriteBuf;
        use ironrdp_pdu::{
            nego::{ConnectionRequest, SecurityProtocol},
            x224::X224,
        };
        for (mode, expected) in [
            (
                AuthenticationMode::Password,
                SecurityProtocol::HYBRID | SecurityProtocol::HYBRID_EX,
            ),
            (AuthenticationMode::EntraWeb, SecurityProtocol::RDSAAD),
        ] {
            let mut config = test_session_config(GraphicsMode::Classic, true);
            config.authentication = mode;
            let mut connector = build_connector(&config, false, "127.0.0.1:12345".parse().unwrap());
            let mut buffer = WriteBuf::new();
            connector.step_no_input(&mut buffer).unwrap();
            let request: X224<ConnectionRequest> = ironrdp_core::decode(buffer.filled()).unwrap();
            assert_eq!(request.0.protocol, expected);
        }
    }

    #[test]
    fn file_descriptors_split_wire_names_and_mark_directories() {
        use super::{to_file_descriptors, LocalClipFile};
        use ironrdp_cliprdr::pdu::ClipboardFileAttributes;

        let files = vec![
            LocalClipFile {
                identity: Default::default(),
                path: "/tmp/report.pdf".into(),
                wire_name: "report.pdf".to_string(),
                size: 1234,
                is_dir: false,
            },
            LocalClipFile {
                identity: Default::default(),
                path: "/tmp/project".into(),
                wire_name: "project".to_string(),
                size: 0,
                is_dir: true,
            },
            LocalClipFile {
                identity: Default::default(),
                path: "/tmp/project/src/main.rs".into(),
                wire_name: "project\\src\\main.rs".to_string(),
                size: 7,
                is_dir: false,
            },
        ];
        let descriptors = to_file_descriptors(&files);

        assert_eq!(descriptors[0].name, "report.pdf");
        assert_eq!(descriptors[0].relative_path, None);
        assert_eq!(descriptors[0].file_size, Some(1234));

        assert_eq!(descriptors[1].name, "project");
        assert_eq!(
            descriptors[1].attributes,
            Some(ClipboardFileAttributes::DIRECTORY)
        );
        assert_eq!(descriptors[1].file_size, None);

        assert_eq!(descriptors[2].name, "main.rs");
        assert_eq!(
            descriptors[2].relative_path.as_deref(),
            Some("project\\src")
        );
    }

    #[test]
    fn duplicate_remote_file_cannot_truncate_the_first_copy() {
        let entries = [4, 0].map(|size| RemoteFileEntry {
            wire_name: "report.txt".into(),
            size: Some(size),
            is_dir: false,
        });
        let mut remote = RemoteClipboard {
            files: entries.into(),
            ..Default::default()
        };
        let (reply, result) = std::sync::mpsc::channel();
        remote.request(0, "report.txt".into(), reply).unwrap();
        let job = remote.job.as_ref().unwrap();
        let dest = job.top_level_path.clone();
        let cache = job.cache_dir.clone();
        let super::RemoteFetchAction::Request(request) =
            super::next_remote_fetch_action(&mut remote).unwrap()
        else {
            panic!()
        };
        super::apply_remote_file_contents(&mut remote, request.stream_id, Some(b"data".to_vec()))
            .unwrap();
        assert!(super::next_remote_fetch_action(&mut remote).is_err());
        assert_eq!(std::fs::read(dest).unwrap(), b"data");
        remote.invalidate();
        assert!(result.recv().is_err());
        assert!(!cache.exists());
    }

    #[test]
    fn only_the_latest_remote_copy_reaches_the_mac() {
        use ironrdp_cliprdr::pdu::{ClipboardFormat, FormatDataResponse};
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut backend = MacClipboardBackend {
            tx,
            pending_copies: 0,
            local_clip: Default::default(),
            tmp: String::new(),
            mode: ClipboardMode::Bidirectional,
            files_allowed: true,
        };
        for _ in 0..2 {
            backend.on_remote_copy(&[ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)]);
            assert!(matches!(rx.try_recv(), Ok(ClipSignal::InitiatePaste(_))));
        }
        backend.on_format_data_response(FormatDataResponse::new_unicode_string("old"));
        backend.on_format_data_response(FormatDataResponse::new_unicode_string("new"));
        assert!(matches!(rx.try_recv(),Ok(ClipSignal::RemoteText(text)) if text == "new"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn remote_clipboard_cache_preserves_multiple_files_and_folders() {
        let remote = RemoteClipboard {
            files: vec![
                RemoteFileEntry {
                    wire_name: "report.txt".to_string(),
                    size: Some(6),
                    is_dir: false,
                },
                RemoteFileEntry {
                    wire_name: "project".to_string(),
                    size: None,
                    is_dir: true,
                },
                RemoteFileEntry {
                    wire_name: "project\\notes.txt".to_string(),
                    size: Some(5),
                    is_dir: false,
                },
            ],
            ..RemoteClipboard::default()
        };
        let cache_dir =
            std::env::temp_dir().join(format!("rdp123-remote-cache-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cache_dir).unwrap();

        for (name, expected) in [
            ("report.txt", vec!["report.txt"]),
            ("project", vec!["project", "project/notes.txt"]),
        ] {
            std::fs::create_dir_all(&cache_dir).unwrap();
            let job = plan_remote_clipboard_cache(&remote, name, cache_dir.clone()).unwrap();
            assert_eq!(job.top_level_path, cache_dir.join("files").join(name));
            let destinations: Vec<_> = job
                .queue
                .iter()
                .map(|entry| {
                    entry
                        .dest
                        .strip_prefix(cache_dir.join("files"))
                        .unwrap()
                        .to_path_buf()
                })
                .collect();
            assert_eq!(
                destinations,
                expected
                    .into_iter()
                    .map(std::path::PathBuf::from)
                    .collect::<Vec<_>>()
            );
            drop(job);
            assert!(!cache_dir.exists(), "unfinished caches must be removed");
        }
    }

    #[test]
    fn invalid_remote_cache_offer_removes_its_empty_cache() {
        let remote = RemoteClipboard::default();
        let cache_dir = std::env::temp_dir().join(format!(
            "rdp123-invalid-cache-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&cache_dir).unwrap();

        let result = plan_remote_clipboard_cache(&remote, "missing.txt", cache_dir.clone());

        assert!(result.is_err());
        assert!(!cache_dir.exists(), "rejected cache plans must be removed");
    }

    #[test]
    fn remote_clipboard_top_level_names_cannot_escape_the_cache() {
        let root = std::path::Path::new("/tmp/RDP123/Clipboard/cache-id");

        assert_eq!(
            remote_top_level_destination(root, "report.txt").unwrap(),
            root.join("report.txt")
        );
        for unsafe_name in ["", ".", "..", "../outside", "/tmp/outside", "folder/file"] {
            assert!(
                remote_top_level_destination(root, unsafe_name).is_err(),
                "{unsafe_name:?} must be rejected"
            );
        }
    }

    #[test]
    fn collected_selection_walks_folders_with_relative_wire_names() {
        use super::collect_clipboard_files;

        let root = std::env::temp_dir().join(format!("rdp123-clip-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("folder/inner")).unwrap();
        std::fs::write(root.join("folder/a.txt"), b"aaa").unwrap();
        std::fs::write(root.join("folder/inner/b.txt"), b"bb").unwrap();

        let files = collect_clipboard_files(&[root.join("folder")]).unwrap();
        let mut names: Vec<&str> = files.iter().map(|f| f.wire_name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "folder",
                "folder\\a.txt",
                "folder\\inner",
                "folder\\inner\\b.txt"
            ]
        );
        let a = files
            .iter()
            .find(|f| f.wire_name == "folder\\a.txt")
            .unwrap();
        assert_eq!(a.size, 3);
        assert!(!a.is_dir);

        let _ = std::fs::remove_dir_all(&root);
    }
}
