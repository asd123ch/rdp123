<p align="center">
  <img src="assets/logo.png" alt="RDP123" width="120">
</p>

<h1 align="center">RDP123</h1>

<p align="center">
  A minimal, fast, and responsive <strong>RDP client for macOS</strong>, built in Rust.
</p>

<p align="center">
  <img alt="Version 0.7.20-beta.16" src="https://img.shields.io/badge/version-0.7.20--beta.16-2f81f7">
  <a href="LICENSE"><img alt="GNU AGPL v3.0" src="https://img.shields.io/badge/license-AGPLv3-3da639"></a>
  <img alt="macOS 11 or newer" src="https://img.shields.io/badge/macOS-11%2B-black">
  <img alt="Rust 1.94 or newer" src="https://img.shields.io/badge/Rust-1.94%2B-b7410e">
  <a href="#privacy"><img alt="Privacy: no telemetry" src="https://img.shields.io/badge/privacy-no_telemetry-6f42c1"></a>
</p>

<p align="center">
  <a href="#features">Features</a> ·
  <a href="#install">Install</a> ·
  <a href="#usage">Usage</a> ·
  <a href="#security">Security</a> ·
  <a href="#privacy">Privacy</a> ·
  <a href="#credits">Credits</a>
</p>

RDP123 lives in the menu bar and opens each saved connection in a clean native
window. While sessions are open, they appear in the Dock and ⌘-Tab; when the
last one closes, the app quietly returns to the menu bar.

<p align="center">
  <img src="assets/screenshot-session.png" alt="A remote Windows 11 desktop in a plain macOS window" width="720">
</p>

## Why RDP123

RDP123 is a native AppKit app written in Rust, with no Electron or bundled
browser. It focuses on everyday remote access rather than enterprise
management and occupies about 15 MB when installed.

<p align="center">
  <img src="assets/size-comparison.svg" alt="Installed size: RDP123 15 MB, Microsoft Windows App 228 MB, Remote Desktop Manager (Devolutions) 993 MB" width="640">
</p>

RDP123's size is measured from v0.7.16; comparison app sizes are from mid-2026.

Classic RDP 6.1 graphics is the default. Experimental RDP 8 graphics, including
H.264, can be enabled per connection.

## Features

- Manage multiple sessions through native windows, the Dock, and ⌘-Tab.
- Use Retina-aware resizing, fixed resolutions, remembered window sizes,
  full screen, and native remote cursors.
- Copy text, files, and folders in both directions, with per-connection
  clipboard controls.
- Paste text from external speech-to-text apps into the active remote app.
- Play remote audio on the Mac, leave it on the remote computer, or disable it.
- Use non-US keyboard layouts and optional Mac-style ⌘ shortcuts.
- Configure automatic reconnect, Wake on LAN, and optional session keep-alive.
- Sign in with a password or Microsoft Entra web authentication.
- Reach an internal PC through a Microsoft Remote Desktop Gateway (RD Gateway).
- Browse [Azure Virtual Desktop workspaces](#azure-virtual-desktop-experimental) (experimental).
- Organize RDP and SSH profiles into collapsible groups and menu bar submenus.
  Search by name, group, host or IP across all groups.
- Import one or more `.rdp` files, or use Quick Connect without saving a profile.
- See open RDP windows marked in the menu and review recent connection errors.
- Open SSH connections in your preferred terminal using existing keys and config.

## Requirements

- A Mac with Apple Silicon (M1 or newer) and macOS 11 or newer. Intel Macs are
  not supported.
- A Windows host accepting password-based NLA or RDS AAD Auth. Entra mode
  requires the device hostname, not an IP address.

## Install

Download the [DMG](https://github.com/asd123ch/rdp123/releases/latest) and drag
RDP123 into Applications. Releases are Developer ID signed and notarized by
Apple. Alternatively, install with [Homebrew](https://brew.sh):

```sh
brew install --cask asd123ch/tap/rdp123
```

<a name="updates"></a>**Updates:** Run `brew upgrade --cask rdp123` or download the latest DMG.
RDP123 checks GitHub daily by default and shows **Update to RDP123 …** in the
menu when an update is available. It never downloads or installs updates for you.
Disable **Settings → Global → Check for updates automatically** or check
manually under **Settings → About → Check for Updates**.

<a name="build-from-source"></a>[Build from source](BUILD.md) with a stable local signing identity to avoid
repeated Keychain and Local Network prompts.

## Usage

1. Open **RDP → Settings… → Connections** from the menu bar.
2. Click **+**, enter the host and login details, then click **Save**.
3. Select the connection from the menu. Verify the server key before signing
   in. Entra opens Microsoft sign-in and MFA.

Open RDP sessions show a dot even while reconnecting. Select one to
bring its window forward, or use **Duplicate** for a second session with the
same settings. Right-click the Dock icon to list sessions and see which is active.

<p align="center">
  <img src="assets/screenshot-settings.png" alt="Connection settings with fictional example profiles" width="560">
</p>

In **Global**, configure the SSH terminal, ⌘/⌥ swap, Mac shortcuts, dictation,
launch at login, and update checks. **About** lists the version and libraries.

<p align="center">
  <img src="assets/screenshot-global.png" alt="Global settings for SSH, keyboard shortcuts, speech-to-text paste, and startup" width="560">
</p>

<details>
<summary>First connection prompts and Keychain troubleshooting</summary>

- **Local Network:** Click **Allow** for local devices. After approval, RDP123
  briefly retries TCP connections, never authentication, certificate or
  protocol failures, to avoid account lockouts.
- **Keychain:** With stable signing, save a password and click **Always Allow**
  once. If macOS rejects your login password, the keychain may be out of
  sync. In *Keychain Access*, right-click **login** and choose *Change
  Password for Keychain "login"…*.
  To store no password, select **Password handling → Always ask**.

</details>

<details>
<summary>Connection management</summary>

Profiles control display, colour depth, scaling, graphics, compression,
clipboard, audio (Mac by default), authentication, passwords and reconnect.
Wake on LAN uses the host's MAC address. **Keep session awake** sends an
invisible key tap while idle and is off by default.
**Connect to admin session** requests a Windows Server administration session
(`mstsc /admin`). It does not grant administrator rights.

**Menu bar:** With more than 10 connections, type to search RDP, SSH and loaded
Azure desktops by name, group, host, account or workspace. Use ↑/↓ to select a
match and Return to open it. Esc clears the search, then closes the menu.
The filter resets after 15 minutes without opening the menu. Disable search in
**Settings → Global → Menu bar**. Lists show 20 items, then **More**.

**Revert** discards edits. Switching profiles prompts for unsaved changes.
Right-click a profile to **Duplicate** or **Delete** it. To delete several,
Shift-click a range or ⌘-click individual profiles, then right-click the selection.
**Duplicate** creates an independent profile with a "Copy" suffix. It copies
any saved PC password, but not a separate gateway password or server-key approval.

**Groups:** Click **Add Group** or right-click the list and choose **New Group…**.
Choose a group or **Ungrouped** in the profile. Click a group to expand or
collapse it. Right-click an empty group to remove it. Clear the search and
save edits before dragging profiles between groups or rows.

**Import .rdp** opens one or more `.rdp` files (⌘A for all). The filename without
`.rdp` becomes the profile name. Check the destinations before saving. Import does not
verify signatures, connect, run commands or import passwords from files.
Invalid or incomplete sizes use **Fit to window**. Automatic gateway mode without a gateway
hostname imports as a direct connection. Enter any gateway username separately.

For multiple files, review the checked connections and optionally choose or
create a group. Skipped files show a reason and don't block valid ones.
Cancel or press Esc before importing to leave everything unchanged.
Duplicates are unchecked by default.
A shared PC username (e.g. `DOMAIN\user`) replaces the account on checked
password profiles. An optional password is saved separately for each in macOS
Keychain. Neither is applied to Microsoft Entra or RD Gateway sign-in.

**Quick Connect…** opens a temporary password-based RDP session. Use
**Save Quick Connection** while the window is open to review and save a
profile without the password.

**Recent Connection Errors…** appears after a failure. It keeps up to ten
entries in memory until you clear them or quit. **Copy Details** excludes
profile names, host addresses and raw server messages.

</details>

<details>
<summary><a name="azure-virtual-desktop-experimental"></a>Azure Virtual Desktop (experimental)</summary>

Open **Settings → Workspaces → Add Account** for each Microsoft work account.
In the preview, **Remember new accounts in Keychain** stores a separate
refresh token per account and reloads its desktops at startup. Uncheck it
before signing in for a session-only login. **Remove Account** deletes the
local sign-in, not the Microsoft account.
Use **Show Microsoft Sign-In** in Workspaces or the menu bar to return to a pending sign-in.
Switch accounts without disconnecting open desktops. Choose a desktop and click
**Connect**, or use **Azure Virtual Desktop → account → workspace** in the menu bar.
**Refresh**, **Remove Account** and **Open Azure File** apply only to the selected
account. Prefer the workspace list for Azure Virtual Desktop. Use **Open Azure File**
for signed Azure `.rdp` files instead of importing them as regular PCs.

This preview targets full desktops with Microsoft Entra sign-in in Azure
Public Cloud. It does not support RemoteApps, clipboard, file transfer,
audio or automatic reconnect. Microsoft may require you to sign in again.

</details>

<details>
<summary><a name="rd-gateway"></a>RD Gateway</summary>

In **Settings → Connections**, enter the internal PC's **Host** and **Port**.
Enable **Use RD Gateway** and enter its hostname (e.g. `gateway.example.com`).
The gateway uses HTTPS (port 443 unless specified) and connects to the PC.
RDP123 never falls back to a direct connection.

- **Separate credentials:** Enter a gateway username and password. Required
  for Microsoft Entra web sign-in, which authenticates only the PC login.
- **Use remote PC credentials:** Reuse the PC's password-based login.
- **Trust:** The gateway certificate must match its hostname and chain to a
  trusted root on the Mac. The PC has a separate server-key prompt.
- **Policy:** Gateway rules override profile settings. Blocking drive
  redirection blocks file copies but not text unless the clipboard is also
  blocked. Idle limits override **Keep session awake** and automatic reconnect.

</details>

<details>
<summary><a name="clipboard-and-speech-to-text"></a>Clipboard and speech to text</summary>

Limit or disable clipboard sharing per connection. Keep the session open
while copying files or folders. Windows files transfer in chunks when Finder
or another app requests their URLs.

For dictation, allow Mac-to-remote clipboard access and enable **Settings →
Global → Allow pasting from speech-to-text apps**. Use a shortcut without the
Windows key, such as ⌃+⇧+A.
RDP123 accepts the standard macOS Paste action, waits for Windows to confirm
the matching text, then sends Ctrl+V.

</details>

<details>
<summary><a name="ssh-terminals"></a>SSH terminals</summary>

SSH entries use your keys and `~/.ssh/config`. Select a terminal under
**Settings → Global**.

- **Terminal.app / iTerm2:** AppleScript through `osascript`.
- **Kaku / WezTerm:** `<cli> start -- ssh …`; binaries are found on `PATH`, in
  Homebrew locations, or inside the application bundle.
- **Ghostty / Alacritty:** `open -na <App> --args -e ssh …`.
- **Custom:** a `/bin/sh -c` template with `{ssh}`, `{host}`, `{port}`, and
  `{user}` placeholders.

</details>

<details>
<summary><a name="keyboard-and-karabiner"></a>Keyboard and Karabiner</summary>

RDP123 supports physical key mapping, including non-US layouts such as Swiss
German. [Karabiner-Elements](https://karabiner-elements.pqrs.org) rules also
affect keys sent to the remote session; excluding RDP123 from a rule disables
that rule while an RDP123 window is active.

For PC key positions inside sessions, enable **Settings → Global → Swap ⌘ and
⌥**. Then ⌘ acts as Alt and ⌥ as the Windows key. It is off by default.

**Settings → Global → Use ⌘ instead of Ctrl for common shortcuts** optionally sends
⌘C, ⌘V, ⌘X, ⌘A, ⌘Z, ⌘F and ⌘W as Ctrl shortcuts, including Shift variants.
It is off by default and also works with the ⌘/⌥ swap enabled. Other ⌘ keys,
a ⌘ tap, and combinations with Control or Option keep their normal mapping.

Shortcut detection follows the Mac keyboard layout, with physical US key
positions as a fallback for non-Latin layouts. Windows still interprets the
original physical key using its own layout. External STT paste takes priority
for ⌘V when enabled. RDP123 releases modifiers when switching applications.

**Hyper key opens Microsoft 365 Copilot or Office**

Windows interprets Hyper (⌘+⌃+⌥+⇧) as Windows+Ctrl+Alt+Shift, the Office
shortcut. To disable it for the current Windows user, run in PowerShell:

```powershell
reg add "HKCU\Software\Classes\ms-officeapp\Shell\Open\Command" /t REG_SZ /d rundll32 /f
```

To restore the default:

```powershell
reg delete "HKCU\Software\Classes\ms-officeapp\Shell" /f
```

After either command, restart Windows Explorer or sign out and back in.
No reboot is needed. See [Microsoft Q&A](https://learn.microsoft.com/en-us/answers/questions/4331341/disabling-the-office-hotkey-in-windows-10).

</details>

## Security

- **Passwords:** PC and gateway passwords are saved only in macOS Keychain,
  under separate services, never in profiles or logs.
- **Transport:** TLS 1.2+ through rustls with either NLA (CredSSP/NTLM) or RDS
  AAD Auth, negotiated before the session starts.
- **Entra:** access tokens are bound to a fresh 2048-bit RSA
  proof-of-possession key. Tokens and private keys remain in process memory.
  Web authentication for Entra-joined Windows 11 hosts is equivalent to
  `enablerdsaadauth:i:1`.
- **Server identity:** Before sending credentials on first connection, RDP123
  shows the server key's SHA-256 fingerprint. It pins the key and reports
  mismatches. Renewing a certificate with the same key needs no new approval.
- **Reduced attack surface:** no listening ports or drive, printer, microphone,
  or smart-card redirection. Clipboard and remote audio are optional.

## Privacy

- <a name="local-data"></a>**Local data:** Connection names, hosts, options and pinned
  server keys are in `~/Library/Application Support/ch.asd123.RDP123/connections.json`.
- **Network:** No data goes to the developer. RDP connects directly or via
  the selected gateway. SSH uses the local client. Entra contacts
  `login.microsoftonline.com` for authentication and the RDP token.
  Remembered workspaces contact Microsoft at startup to refresh the desktop list.
- **Updates:** The optional daily request to `api.github.com` checks the
  latest release and sends only the app version in the user agent.
- **Session data:** Clipboard and audio transfer only when enabled per connection.
- No telemetry, analytics, crash reporting, ads, tracking, RDP123 accounts,
  automatic downloads, hosted control plane or hidden background listener.

## Known limitations

- **RD Gateway:** HTTPS with password sign-in only, no browser login or smart
  cards. Wake on LAN requires a direct connection.
- **Entra:** Public Microsoft cloud only. Sovereign endpoints cannot be configured.
- **Sessions:** One monitor. Experimental RDP 8
  can show compositing artifacts. Classic is the reliable default.
- **Clipboard:** No images. Mac-to-Windows transfers allow 4,096 entries per
  selection. Split larger selections and archive symbolic links or paths
  Windows cannot accept before copying.
- **Audio:** Remote-to-Mac uncompressed PCM only, no microphone input.
- **Dictation:** Shortcuts must exclude the key mapped to Windows
  (⌘ by default, ⌥ with **Swap ⌘ and ⌥**).

## Development

<a name="architecture"></a>[Build from source](BUILD.md) covers signing and backups.
See the [development guide](DEVELOPMENT.md) for architecture, graphics and tests.
Keep credentials, hostnames, RDP traffic and private screenshots out of issues and PRs.

## Credits

### Contributors

- [willie](https://github.com/willie)

### Open-source libraries

- [IronRDP](https://github.com/Devolutions/IronRDP) — RDP protocol, channels,
  and graphics pipeline.
- [rustls](https://github.com/rustls/rustls) and
  [AWS-LC](https://github.com/aws/aws-lc-rs) — TLS and cryptography.
- [Tokio](https://github.com/tokio-rs/tokio) — asynchronous networking.
- [objc2](https://github.com/madsmtm/objc2) — native Apple-framework bindings.
- [OpenH264](https://github.com/cisco/openh264),
  [openh264-rs](https://github.com/ralfbiedert/openh264-rs), and
  [CPAL](https://github.com/RustAudio/cpal) — AVC420 and audio playback.
- RustCrypto, serde, tracing, and the wider Rust ecosystem.

Third-party copyright remains with its authors. `Cargo.lock` and crate metadata
record the locked dependency versions and licenses. Modified vendored IronRDP
components retain their MIT/Apache-2.0 license files under `vendor/`.

## License

Copyright (c) 2026 asd123.ai

RDP123 is licensed under the
[GNU Affero General Public License, version 3](LICENSE). You may use, study,
modify, and redistribute it under those terms. If you make a modified version
available to others over a network, you must also offer its corresponding
source. Third-party components remain under their own licenses.
