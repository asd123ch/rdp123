# RDP123 development

See [Build from source](BUILD.md) for prerequisites, signing and installation.
Keep credentials, hostnames, RDP traffic and private screenshots out of issues
and pull requests.

## Architecture

- `rdp123-core` handles RDP sessions, input, clipboard, graphics decoding and
  Keychain access. Each session runs on its own thread without AppKit.
- `rdp123-app` handles the AppKit UI and presents frames using IOSurface and
  Core Animation. It sends commands to sessions over channels and receives
  events on the main thread.

Keep changes to vendored IronRDP code small and document why they are needed.

## Checks

```sh
cargo fmt --all --check
cargo test --workspace --all-targets --locked
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo audit --ignore RUSTSEC-2026-0441 -D warnings
```

The audit exception matches [CI](.github/workflows/ci.yml) and covers the
unmaintained transitive dependency `pin-utils`.

Run VideoToolbox tests on a Mac with a hardware decoder:

```sh
cargo test -p rdp123-core --release videotoolbox --locked -- --include-ignored --test-threads=1 --nocapture
```
