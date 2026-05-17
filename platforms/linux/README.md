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
- **No udev rule needed**. The JetKVM now appears to the host as a
  **USB CDC-NCM Ethernet device** — the kernel auto-configures it as
  `usb0` (or `enpXsY` on systemd-named distros) with an IPv6 link-local
  address (`fe80::02xx:xxff:fexx:xxxx`) via standard SLAAC. The agent
  listens on UDP `[::]:7783`, joined to `ff02::1` on every plausible
  interface, for the JetKVM's discovery beacon (a small JSON
  `{product, device_id, protocol_version, tcp_port}` blob multicast
  every few seconds). On the first valid beacon the agent connects to
  the advertised `tcp_port`'s `/agent` WebSocket with the paired token
  in `Authorization: Bearer …`. TLS verification is disabled because
  USB is point-to-point — the token is the authenticator.

  No `ip -6 neigh` shell-out, no `/info` probe — the beacon model is
  cross-platform and reacts instantly (sub-second) to a freshly-plugged
  JetKVM. The HID gadget from the v1 PoC (`Usage Page 0xFF54`) is gone,
  along with any hidraw-related udev rules.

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
