# RDP123 development

Issues and focused pull requests are welcome. Do not attach credentials,
hostnames, captured RDP traffic, or private desktop screenshots. Keep vendored
IronRDP changes narrow and documented for future upstreaming or rebasing.

See [Build from source](BUILD.md) for prerequisites, signing, and installation.

## Architecture

- **`rdp123-core`:** profiles, Keychain integration, RDP engine, input, resize,
  clipboard, shared framebuffer, and macOS-to-RDP scan-code mapping. It is
  unit-tested without AppKit.
- **`rdp123-app`:** native AppKit UI, menu-bar and Dock integration, windows,
  IOSurface/CoreAnimation rendering, input, and system-WebKit Entra login.

Each session owns a thread with a single-threaded Tokio runtime. Commands move
to the session over a channel; frame, clipboard, trust, and disconnect events
return to the main thread through GCD. The session never touches AppKit and the
UI never speaks RDP.

Microsoft Entra login uses the system WebKit framework only while authenticating.

Prerelease versions (e.g. `0.7.20-beta.6`) show unknown gateway field names and
numeric Microsoft and AVD error references. Stable versions omit these extra
diagnostics. Never share file contents or sign-in responses.

### Rendering

The first frame after idle is presented immediately. Frame bursts are coalesced
in an 8 ms window, supporting up to 120 fps on ProMotion displays. Dirty-region
tracking copies only changed pixels; pooled IOSurfaces and CoreAnimation avoid
per-frame image allocation, full-frame copies, and texture uploads. Remote
cursor shapes, including I-beam, hand, and resize arrows, use the native cursor.

### Graphics codecs

The experimental RDP 8 pipeline uses IronRDP's decoders for H.264/AVC420/AVC444,
RemoteFX Progressive, ClearCodec with NSCodec, and Planar, with cache-driven
compositing and ZGFX compression. AVC444 and AVC444v2 preserve full-colour detail
when selected by the server. H.264 uses VideoToolbox hardware decoding when
available, with OpenH264 as the software fallback. The decoder keeps up to
16 MiB or 512 H.264 access units since the last keyframe to restore reference
frames if hardware decoding fails. Streams exceeding either limit also switch
to software until the next full keyframe. Hardware failures keep the connection
on software until reconnect. Classic graphics is unaffected.

## Checks

CI checks formatting, tests, Clippy, bundling, and dependencies:

```sh
cargo fmt --all -- --check
cargo test --workspace --all-targets --locked
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo audit --ignore RUSTSEC-2026-0441 -D warnings
```

`RUSTSEC-2026-0441` reports that `pin-utils` is unmaintained, not a known
vulnerability. It is required indirectly through SSPI and `async-dnssd`.
This specific warning is temporarily exempted until that dependency chain
removes or replaces it. All other audit warnings remain blocking.

### VideoToolbox hardware tests

VideoToolbox hardware checks are separate from CI because virtual runners may
not expose a hardware decoder. On a local Mac, run the pixel comparisons,
AVC420/AVC444 pipeline, resize/reset, long-stream recovery, and pipeline timing:

```sh
cargo test -p rdp123-core --release videotoolbox --locked -- --include-ignored --test-threads=1 --nocapture
```

These tests use generated images, not saved connections or desktop captures.
