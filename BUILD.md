# Build RDP123 from source

Most people should install with Homebrew. To build RDP123 yourself, you need
the Xcode Command Line Tools (`xcode-select --install`) and Rust 1.94 or newer
via [rustup](https://rustup.rs).

## Build and install

```sh
git clone https://github.com/asd123ch/rdp123.git
cd RDP123
scripts/make-signing-identity.sh   # one-time: stable local signing identity
cargo xtask install                # release build, sign, install in /Applications
open /Applications/RDP123.app
```

Use `cargo xtask bundle` to create `dist/RDP123.app` without installing.
Run the signing helper once to keep macOS permissions stable across builds.

## Local signing and bundle details

Running `scripts/make-signing-identity.sh` once is strongly recommended. macOS
ties the Keychain **Always Allow** decision and **Local Network** permission to
the app's code identity. An ad-hoc identity changes with every build, causing
repeated prompts and potentially a failed first LAN connection after rebuilding.

The script is non-interactive, free, and requires no Apple account. It creates
a self-signed **RDP123 Local** certificate with a non-extractable private key in
a dedicated keychain; it never uses your login keychain.

Both build commands use **RDP123 Local** when available, otherwise an ad-hoc
signature (`-`). The bundle includes the AGPLv3 license under
`Contents/Resources`. Bundling replaces home and workspace paths with generic
build paths and refuses binaries that still contain either original path.

The signing keychain is
`~/Library/Keychains/rdp123-signing.keychain-db`. Its random password is kept in
a user-only file at
`~/Library/Application Support/RDP123/signing-keychain-password`, and only
Apple's signing tools are authorized to use the private key. The build unlocks
this keychain automatically without a GUI prompt.

Remove the local identity with:

```sh
security delete-keychain ~/Library/Keychains/rdp123-signing.keychain-db
rm -f "$HOME/Library/Application Support/RDP123/signing-keychain-password"
```

Use your own identity with
`RDP123_SIGN_IDENTITY="My Identity" cargo xtask bundle`. A local build remains
unnotarized, which is unnecessary when running it on the Mac that built it.

## Back up and restore a source build

Quit RDP123 before updating. Keep the signed app and a separate profile backup
outside the repository:

```sh
backup="$HOME/Library/Application Support/RDP123/Backups/$(date +%Y%m%d-%H%M%S)"
mkdir -p -m 700 "$backup"
ditto -c -k --sequesterRsrc --keepParent /Applications/RDP123.app "$backup/RDP123.app.zip"
cp "$HOME/Library/Application Support/ch.asd123.RDP123/connections.json" "$backup/connections.json"
chmod 600 "$backup/connections.json"
```

To check or restore the app, keep `backup` set to the chosen backup directory:

```sh
restore="$(mktemp -d)"
ditto -x -k "$backup/RDP123.app.zip" "$restore"
codesign --verify --deep --strict "$restore/RDP123.app"
open "$restore"
```

For rollback, quit RDP123, move the current app out of `/Applications`, then
move the verified extracted app into `/Applications` and launch it. Do not
merge app bundles. Replacing the app does not replace profiles or Keychain
passwords; restore `connections.json` separately only if needed. Backups may
contain private connection details and must never be committed or published.

See the [README](README.md#usage) for first connection prompts and Keychain
troubleshooting, or the [development guide](DEVELOPMENT.md) for tests.
