# yorusphoto for macOS

yorusphoto with the Codex assistant and YorusAi image tools, for Macs with Apple silicon
(M1 and later) running macOS 11 Big Sur or newer. Everything the Windows portable does is in this
build; this page covers what differs on a Mac. The features themselves are described in
[yorusphoto.md](yorusphoto.md).

## Install and first start

1. Unzip `yorusphoto-macos-arm64-portable.zip` (double-click it in Finder).
2. Drag **yorusphoto.app** to **Applications**, or keep it in any folder you like. Nothing else
   needs installing: the Codex runtime is inside the app.
3. Open it. This build is signed ad hoc, not with an Apple Developer ID, so the first time macOS
   says it cannot check the app for malicious software. Allow it once:
   - **macOS 15 Sequoia and newer:** close the message, open **System Settings → Privacy &
     Security**, scroll to *"yorusphoto" was blocked*, click **Open Anyway** and confirm.
   - **macOS 14 and older:** Control-click (right-click) yorusphoto.app, choose **Open**, then
     **Open** again.
   - **Terminal alternative:** `xattr -dr com.apple.quarantine /Applications/yorusphoto.app`
     removes the download flag; the app then opens normally.

   macOS remembers the choice; later starts open straight away.

## Where things are kept

| What | Where |
|---|---|
| Preferences, presets, saved Codex chats | `~/Library/Application Support/yorusphoto` |
| Crash-recovery autosaves | `~/Library/Application Support/yorusphoto/Recovery` |
| Codex chat workspace and image references | `~/Library/Application Support/yorusphoto/codex-workspace` |
| YorusAi Direct API keys | your login **Keychain**, as *yorusphoto.direct-api* (never in a file) |
| Codex sign-in | Codex's own folder, `~/.codex`, shared with the Codex CLI |

The Windows build's portable mode (`portable.txt`, `yorusphotoData` beside the program) does not
apply to the Mac app: macOS keeps an app's own folder read-only, and changing files inside a
signed app would break its signature.

## Codex

The **Codex** panel works as on Windows: **Continue with ChatGPT** signs in through your browser.
The app uses its bundled Codex runtime first. Automatic Codex runtime updates download the official
macOS package from npm, check its SHA-512 integrity and keep the previous runtime if anything
fails. If you choose a custom executable in the panel, pick the native `codex` binary.

When the app was packaged without the runtime (`--no-codex`), it looks for an installed Codex CLI in
Homebrew's and npm's usual places (`/opt/homebrew`, `/usr/local`, `~/.npm-global`, `~/.local`),
because apps opened from Finder do not see your shell's `PATH`.

## The command-line tool

`yorusphoto-cli` is inside the app. To use it from Terminal:

```sh
/Applications/yorusphoto.app/Contents/MacOS/yorusphoto-cli --help
```

## Building it yourself

On a Mac with Rust and the Xcode command-line tools, from the repository root:

```sh
git clone https://github.com/storytold/craft-i18n .toolchain/craft-i18n
git -C .toolchain/craft-i18n checkout "$(cat craft-i18n.rev)"
python3 scripts/yorusphoto/fetch_codex_runtime.py --version 0.175.0 --platform darwin-arm64
packaging/macos/package-yorusphoto.sh
```

The result is `dist/yorusphoto-macos-arm64-portable/` and its `.zip` with a `.sha256` beside it.
