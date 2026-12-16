# AGENTS.md — mingdot

Public, open-source repository for local Echo voice satellites (`Echo Dot 2nd gen / biscuit` and `Echo Show 5 2nd gen / cronos`) paired with Home Assistant and Gaoming API.

## Core rules
- **Public repo hygiene:** Never commit secrets, encryption keys, Wi-Fi credentials, device serials, MACs, private IPs, or personal test logs. Keep all private state, backups, and runtime configs under `.local/` (gitignored).
- **Verify before claiming done:** Run `cargo test` (for Rust changes) and `gitleaks detect` before pushing. Pass raw command outputs and SHAs, not summaries.
- **Ship to production and test there:** Deploying a finished change to the live bridge, Dot or Show, restarting the bridge, and live test calls need no owner approval. Land the change, deploy it, verify it on the live system with raw evidence (logs, timings, calls), and keep a one-command rollback (previous binary or commit) ready. Ask first only for the hardware-safety cases below, for spending money, or for anything that cannot be undone within about an hour. Deploy from the branch the live service was built from, so a deploy never drops running code.
- **Hardware safety:** Never write blindly to bootloader/critical partitions (`lk`, `preloader`, `tee`, `tz`). Require explicit off-device backup + checksum verification before flashing any device.
- **Keep instructions minimal:** Prefer tests, scripts, and clear docs in `docs/` over growing this file.

## Repo layout & boundaries
- `src/`, `tests/`, `scripts/` — Rust satellite bridge, audio/voice pipeline, and verification scripts.
- `docs/` — Architecture, Gaoming API client guide (`docs/GAOMING.md`), stability diagnostics, and device specs (`docs/issues/`).
- `.local/` — Private runtime state, backups, and device keys (never committed).
- Host/infra provisioning and Home Assistant deployment live outside this repo (e.g., `d3ming/mars`, `gaoming-home`).
