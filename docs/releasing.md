# Releasing ham-radio-sniffer

## Version bump PR

1. Set `version` in `Cargo.toml` to the new release (for example `0.2.0`).
2. Update only this crate’s entry in `Cargo.lock` (the `name = "ham-radio-sniffer"` / `version` lines). Do not churn dependency versions.
3. Update the `GET /api/health` example in `docs/api.md` so `version` matches.
4. Open a PR titled `chore: release X.Y.Z`.

The binary’s `--version` and `/api/health` both report `CARGO_PKG_VERSION` from `Cargo.toml`; no other Rust changes are required for the version string.

## After merge on `main`

Tag the merge commit and push the tag:

```bash
git tag -a vX.Y.Z <merge-sha> -m "vX.Y.Z"
git push origin vX.Y.Z
```

This repository has no release automation. Pushing a tag does not run GitHub Actions here (`ci.yml` triggers on `main`/`beta` pushes and pull requests only). The tag marks a fixed point in history.

## HamBench (ham-radio-ui)

HamBench bundles the sniffer for local and Raspberry Pi installs. Its `should_replace_local_sniffer` logic only replaces an installed sniffer when the bundled binary is **newer** than what is on disk, so behavioral fixes require a semver bump in this crate.

HamBench’s `release-tauri.yml` is intended to pin the sniffer checkout via `SNIFFER_REF` (for example `v0.2.0`) when cutting a HamBench release. Until that wiring lands in ham-radio-ui, release builds use whatever is on `ham-radio-sniffer` `main` at build time.

## Not the crate version

Capture files use `metadata.version` (`1.0.0` today) as a **capture schema** version. That is independent of the Rust crate version and is not changed for a routine release bump.