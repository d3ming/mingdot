# AGENTS.md — mingdot

Public, open-source repository for local Echo voice satellites (`Echo Dot 2nd gen / biscuit` and `Echo Show 5 2nd gen / cronos`) paired with Home Assistant and Gaoming API.

## Core rules
- **Public repo hygiene:** Never commit secrets, encryption keys, Wi-Fi credentials, device serials, MACs, private IPs, or personal test logs. Keep all private state, backups, and runtime configs under `.local/` (gitignored).
- **Verify before claiming done:** Run `cargo test` (for Rust changes) and `gitleaks detect` before pushing. Pass raw command outputs and SHAs, not summaries.
- **Hardware safety:** Never write blindly to bootloader/critical partitions (`lk`, `preloader`, `tee`, `tz`). Require explicit off-device backup + checksum verification before flashing any device.
- **Keep instructions minimal:** Prefer tests, scripts, and clear docs in `docs/` over growing this file.

## Repo layout & boundaries
- `src/`, `tests/`, `scripts/` — Rust satellite bridge, audio/voice pipeline, and verification scripts.
- `docs/` — Architecture, Gaoming API client guide (`docs/GAOMING.md`), stability diagnostics, and device specs (`docs/issues/`).
- `.local/` — Private runtime state, backups, and device keys (never committed).
- Host/infra provisioning and Home Assistant deployment live outside this repo (e.g., `d3ming/mars`, `gaoming-home`).
