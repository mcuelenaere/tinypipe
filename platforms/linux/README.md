# tinypipe — Linux app

Tray-resident agent for Linux desktops. GTK4 windows for pair / settings,
plus a `tray-icon`-backed status icon (which talks to a running
`libayatana-appindicator3` daemon).

## Quick start (on a Linux box)

```bash
# Build deps (Debian/Ubuntu)
sudo apt install libgtk-4-dev libayatana-appindicator3-dev libudev-dev

# Build deps (Fedora)
sudo dnf install gtk4-devel libayatana-appindicator3-devel systemd-devel

# Build deps (Arch)
sudo pacman -S gtk4 libayatana-appindicator

cargo run -p tinypipe-linux
```

Right-click the tray icon to see the menu.

## Required system pieces

- **`libgtk-4` ≥ 4.10** — toolkit for the pair / settings windows.
- **`libayatana-appindicator3`** — the daemon `tray-icon` talks to for the
  status icon. Without it, no icon appears.
  - **GNOME** does **not** ship AppIndicator support by default. Install
    [`gnome-shell-extension-appindicator`](https://extensions.gnome.org/extension/615/appindicator-support/)
    (sometimes packaged as `gnome-shell-extension-appindicator` or
    `gnome-shell-extensions-appindicator-support`) and enable it. Without
    the extension the agent runs but the icon is invisible.
  - KDE Plasma, Cinnamon, Xfce, Budgie, sway with `waybar`'s `tray`
    module, etc. all support AppIndicator natively.
- **udev rule** for hidraw access to the JetKVM. The clipboard HID gadget
  is identified by `Usage Page 0xFF54` / `Usage 0x4B56` (NOT by VID/PID,
  which are user-mutable on JetKVM). Drop a rule under
  `/etc/udev/rules.d/99-jetkvm-clipboard.rules` matching by HID descriptor;
  worked example deferred to step 11 of the build plan.

## Wayland clipboard support

The agent's clipboard-rs dependency needs the `wlr-data-control` protocol
to do event-driven clipboard reads on Wayland.

- ✅ Sway, Hyprland, KWin (Wayland) — `wlr-data-control` supported.
- ⚠️  GNOME Mutter — does **not** implement `wlr-data-control`, so the
  agent falls back to polling. Functional but slower.
- ✅ X11 — always works (X selections are intrinsically polled).

## Layout

```
platforms/linux/
├── Cargo.toml               # gtk4 / glib / tray-icon target.cfg(target_os="linux")
├── src/
│   ├── main.rs              # entry: tracing init + #[cfg(target_os="linux")] dispatch
│   ├── linux_impl.rs        # GTK4 Application, tray-icon, 500ms agent state poll
│   ├── pair_window.rs       # gtk4::ApplicationWindow + Entry + Submit
│   └── settings_window.rs   # status read-out + autostart CheckButton + forget-token
└── README.md
```

`platforms/linux` is in the workspace `members` but NOT in
`default-members`, so `cargo build` / `cargo test` from a macOS or Windows
host won't try to compile a GTK4 binary against system libraries that
aren't there. Build explicitly with `-p tinypipe-linux` from a Linux host.

## Open follow-ups

- Bundle a real icon (`.png` at 22×22 / 48×48 / 256×256 in `Resources/`
  installed under XDG paths) — current code passes no `.with_icon(...)`
  so `tray-icon` uses its default placeholder.
- Distributable packaging: `.desktop` file, udev rule, AppImage / `.deb` /
  `.rpm` builds (step 11 of the overall build plan).
