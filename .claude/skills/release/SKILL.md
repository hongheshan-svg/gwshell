---
name: release
description: Cut a GWShell release (version bump, CHANGELOG, tag, publish the draft GitHub release). Use when asked to release, bump the version, tag, or publish a vX.Y.Z build.
---

# Release flow

`npm version` runs the `version` lifecycle script, which writes the new version into `src-tauri/Cargo.toml` and stages it. `tauri.conf.json` has no version field; it inherits from Cargo.toml.

1. Add a `## vX.Y.Z - YYYY-MM-DD` section to `CHANGELOG.md` (Chinese). The release workflow extracts the notes by that exact heading.
2. Run `npm version X.Y.Z --no-git-tag-version`, then `cargo check` in `src-tauri/` to refresh `Cargo.lock`.
3. Commit `chore(release): vX.Y.Z` on `main`, push, then push a lightweight tag `vX.Y.Z`.
4. `release.yml` builds Windows, macOS arm64 and Linux and creates a **draft** release (`releaseDraft: true`). After all assets are present, publish with `gh release edit vX.Y.Z --draft=false --latest`. The updater feed (`latest.json`) only goes live then.
