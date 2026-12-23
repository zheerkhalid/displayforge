# Changelog

## [1.1.0] - 2026-12-23

### Added

- **Hotkeys for any preset and for monitor inputs.** Settings > Hotkeys has an Add button: choose another preset, or an input of a monitor (for example HDMI 1) to switch to it with a key. Useful when two PCs share one screen.
- **Brightness changed elsewhere is noticed.** After using the laptop's brightness keys, the monitor's own buttons or another program, the slider shows the real value, and the hotkeys and the mouse wheel go on from there instead of jumping back. "Look for monitors again" now also reads contrast, volume and input again.

### Fixed

- Closing the window left an empty, frozen window that Windows called "Not responding" while DisplayForge went on in the notification area.
- DisplayForge could stop right away when it started with Windows less than a minute after the PC was switched on.
- When the PC was shut down, or DisplayForge was closed, while the screens were dimmed because you were away or an app profile was active, they stayed that way and the next start took it for your own setting. Your brightness and contrast are now put back first.
- A monitor that did not tell its brightness at start (still waking up) was set to 100 %. It is now left alone and asked again.
- A brightness change that a sleeping monitor refused is tried again when the monitor is awake.
- The brightness hotkeys, sliders and night light did nothing while an app profile was active. They now work, until the profile ends.
- Going straight from one app with a contrast profile to another left the first app's contrast on the monitor afterwards.
- "Only the monitor the app is on" did not follow the app to another screen.
- Pressing Revert, or closing the window, while Windows was still changing a resolution kept the change without asking. It is now undone.
- A damaged settings file was silently replaced by standard settings. It is now kept as `settings.damaged.json`, the last good copy is used, and DisplayForge tells you.
- Importing a JSON file that has nothing to do with DisplayForge reset all settings. It is refused now, and an import keeps the previous settings as `settings.before-import.json`.
- Renaming or removing a preset broke the hotkeys and schedule points that used it.
- Messages about problems looked like confirmations.
- The tray icon appears even if the taskbar was not ready when DisplayForge started.
- `--preset` with an unknown name reported success when DisplayForge was running, and `--brightness` without a running DisplayForge briefly changed the screen colours when night light was on.
- Clicking the tray icon while the quick panel is open closes the panel.

## [1.0.1] - 2026-12-19

- Updated dependencies: security fixes (serde_json RUSTSEC-2026-0649, RUSTSEC-2026-0650, RUSTSEC-2026-0659; yanked serde, serde_core, serde_derive, pin-project-lite and owned_ttf_parser replaced)
- The release build now uses the exact versions in Cargo.lock (`cargo build --release --locked`)
- No change in behaviour

## [1.0.0] - 2026-11-23

- First release of DisplayForge, monitor control for Windows
