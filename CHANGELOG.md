# Changelog

## [1.0.1] - 2026-12-19

- Updated dependencies: security fixes (serde_json RUSTSEC-2026-0649, RUSTSEC-2026-0650, RUSTSEC-2026-0659; yanked serde, serde_core, serde_derive, pin-project-lite and owned_ttf_parser replaced)
- The release build now uses the exact versions in Cargo.lock (`cargo build --release --locked`)
- No change in behaviour

## [1.0.0] - 2026-11-23

- First release of DisplayForge, monitor control for Windows
