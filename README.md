# Snapix

Snapix is a lightweight Linux screenshot utility written in Rust and GTK4, inspired by [Mysnap](https://github.com/justmearlandolol/Mysnap) for macOS. It is designed for older and low-resource laptops (including 4 GB RAM systems) with Linux Mint Cinnamon as the primary target.

All Rust application logic lives in a single source file: `src/main.rs`.

## Features

- **Exactly two capture modes**:
  - **Area Selection** — drag a rectangle over the desktop; the surroundings dim, the
    selected region stays pixel-clear, and the live `width × height` readout follows the
    pointer. Press `Escape` to cancel.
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
- Desktop launcher: `~/.local/share/applications/com.justmearlandolol.snapix.desktop`
- App icons: `~/.local/share/icons/hicolor/{16,24,32,48,64,128,256,512}x*/apps/com.justmearlandolol.snapix.png`

The launcher is installed under the application ID (`com.justmearlandolol.snapix`) and
declares `StartupWMClass=com.justmearlandolol.snapix`, so Cinnamon and GNOME can match
the running window to its launcher, taskbar button and icon.

### Runtime Dependencies (Linux Mint / Ubuntu)

```bash
sudo apt-get install libgtk-4-1 libglib2.0-0 libxcb1 libxcb-randr0 libxcb-shm0 libxcb-xfixes0
```

### Uninstall

```bash
rm -f ~/.local/bin/snapix \
      ~/.local/share/applications/com.justmearlandolol.snapix.desktop \
      ~/.config/autostart/snapix.desktop
rm -f ~/.local/share/icons/hicolor/*/apps/com.justmearlandolol.snapix.png
rm -f ~/.local/share/icons/hicolor/256x256/apps/snapix.png
```

## Area Selection Overlay (Linux / GTK4)

The selection overlay deliberately does **not** depend on window opacity. A GTK4
toplevel only shows the live desktop through itself when its GDK surface really has
per-pixel alpha *and* the running X11 compositor blends ARGB windows; without that,
a translucent overlay is composited as an opaque rectangle and the desktop disappears
behind it.

Instead the overlay works like `maim`/`slop`/Flameshot:

1. Snapix's own windows are hidden so they cannot end up in the shot.
2. The desktop of the monitor Snapix is on is grabbed once into a `DesktopFrame`.
3. That frame is painted as the overlay backdrop (scaled to the logical canvas size).
4. Everything except the dragged rectangle is dimmed by 45 % and the rectangle itself is
   repainted from the untouched frame, so the area under inspection stays crisp.
5. The PNG is cropped out of the *same* frame, which also guarantees the overlay can
   never appear in the screenshot and keeps HiDPI scaling correct.

If the desktop grab fails, Snapix falls back to the previous behaviour (hide the
overlay, grab the screen with `xcap`, crop) and reports it in the status line.

## Application Icon (Linux)

- The in-app brand image is compiled into the binary from
  `assets/icons/hicolor/256x256/apps/com.justmearlandolol.snapix.png`, so it no longer
  depends on the working directory.
- The windowing system resolves `Icon=com.justmearlandolol.snapix` from the installed
  `hicolor` theme, which the installer populates for 16–512 px and refreshes with
  `gtk-update-icon-cache`.
- The launcher `com.justmearlandolol.snapix.desktop` uses the same ID as
  `gtk4::Application` and sets `StartupWMClass`, so Cinnamon's taskbar, window switcher
  and application menu show the penguin instead of a blank placeholder.

If the icon is cached as blank, log out and back in once or run:

```bash
gtk-update-icon-cache -f -t ~/.local/share/icons/hicolor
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
- [ ] Test Area Selection: desktop stays visible, the rectangle follows the pointer, the
      dimensions update live, reverse-direction drag works, `Escape` cancels.
- [ ] Verify the selection PNG contains exactly the dragged region (compare with the
      `width × height` readout).
- [ ] Verify the Snapix icon in the main window, title bar, preview window, application
      menu, Cinnamon taskbar and window switcher.
- [ ] Test Full Screen capture and verify Snapix UI is not captured.
- [ ] Verify preview dimensions match actual PNG dimensions.
- [ ] Verify **Copy PNG** pastes an image into GIMP / LibreOffice.
- [ ] Verify **Auto-copy** ON and OFF behavior.
- [ ] Verify **Save PNG** collision suffixing (`_1`, `_2`).
- [ ] Verify settings and autostart toggle persist after restart.
- [ ] Check Snapix process memory (RSS) in Settings before and after repeated captures.
