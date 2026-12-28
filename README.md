# Snapix

Snapix is a lightweight Linux screenshot utility written in Rust and GTK4, inspired by [Mysnap](https://github.com/justmearlandolol/Mysnap) for macOS. It is designed for older and low-resource laptops (including 4 GB RAM systems) with Linux Mint Cinnamon as the primary target.

All Rust application logic lives in a single source file: `src/main.rs`.

## Features

- **Exactly two capture modes**:
  - **Area Selection** — drag a rectangle over the screen; press `Escape` to cancel.
  - **Full Screen** — capture the primary display.
- **Preview window** — displays the captured image with true pixel dimensions and capture mode, plus **Save PNG**, **Copy PNG**, and **Close**.
- **Last capture retained** — closing the preview does not discard the last capture.
- **PNG output with atomic saves** — default directory `~/Pictures/Snapix/`, default template `Snapix_%Y-%m-%d_%H-%M-%S.png`, automatic `_1`, `_2`, ... collision suffixing.
- **Image clipboard copy** — copies actual `image/png` bytes (not just a file path). **Auto-copy** is enabled by default and can be toggled in Settings.
- **Background-first lifecycle** — closing the main window hides it instead of exiting; use **Quit Snapix** to exit cleanly. Single-instance behavior is enforced via GTK `Application` ID.
- **Optional XDG autostart** — off by default; opt in via Settings to create `~/.config/autostart/snapix.desktop`.
- **On-demand memory reporting** — displays Snapix process RSS (MiB) read from `/proc/self/status`.

## Terminal Installation (No Rust Required)

Prebuilt `x86_64-unknown-linux-gnu` release archives and SHA256 checksums are published to GitHub Releases by `.github/workflows/release.yml`.

```bash
curl -fsSL https://raw.githubusercontent.com/justmearlandolol/snapix/main/scripts/install.sh | bash
```

The installer verifies the SHA256 checksum and installs under your home directory without `sudo`:

- Binary: `~/.local/bin/snapix`
- Desktop launcher: `~/.local/share/applications/snapix.desktop`
- App icon: `~/.local/share/icons/hicolor/256x256/apps/snapix.png`

### Runtime Dependencies (Linux Mint / Ubuntu)

```bash
sudo apt-get install libgtk-4-1 libglib2.0-0 libxcb1 libxcb-randr0 libxcb-shm0 libxcb-xfixes0
```

### Uninstall

```bash
rm -f ~/.local/bin/snapix \
      ~/.local/share/applications/snapix.desktop \
      ~/.local/share/icons/hicolor/256x256/apps/snapix.png \
      ~/.config/autostart/snapix.desktop
```

## Global Shortcut (`Ctrl+S`) and Session Compatibility

| Session | Status | Details |
|---|---|---|
| **X11 (Cinnamon)** | Window-focused `Ctrl+S` built in | For system-wide `Ctrl+S`, bind `snapix --capture` in **System Settings → Keyboard → Shortcuts → Custom Shortcuts**. |
| **Wayland** | Manual / Desktop shortcut | Global shortcuts on Wayland require XDG Desktop Portal `GlobalShortcuts` support from the compositor. |

Snapix honestly reports its shortcut status and never claims a failed global shortcut is active.

## Building from Source

```bash
sudo apt-get install pkg-config libgtk-4-dev libglib2.0-dev libpango1.0-dev \
  libcairo2-dev libgdk-pixbuf-2.0-dev libx11-dev libxcb1-dev \
  libxcb-randr0-dev libxcb-shm0-dev libxcb-xfixes0-dev libdbus-1-dev \
  libpipewire-0.3-dev libclang-dev

cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
cargo build --release
```

## Manual Test Checklist (Linux Mint Cinnamon)

- [ ] Launch Snapix and verify icon, name, and exactly two modes.
- [ ] Close main window; verify process stays running.
- [ ] Press `Ctrl+S` while focused on Snapix and via Cinnamon custom shortcut (`snapix --capture`).
- [ ] Test Area Selection (including reverse-direction drag and `Escape` cancel).
- [ ] Test Full Screen capture and verify Snapix UI is not captured.
- [ ] Verify preview dimensions match actual PNG dimensions.
- [ ] Verify **Copy PNG** pastes an image into GIMP / LibreOffice.
- [ ] Verify **Auto-copy** ON and OFF behavior.
- [ ] Verify **Save PNG** collision suffixing (`_1`, `_2`).
- [ ] Verify settings and autostart toggle persist after restart.
- [ ] Check Snapix process memory (RSS) in Settings before and after repeated captures.
