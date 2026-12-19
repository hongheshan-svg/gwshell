# AGENTS.md

Compact guide for OpenCode sessions working in this repo. For deeper architecture, see `CLAUDE.md` (kept in sync) and `README.md`.

## Stack

Tauri 2 desktop app: React 19 + TypeScript 5.8 + Vite 7 frontend, Rust backend. Frontend in `src/`, backend in `src-tauri/src/`. The two sides communicate only via Tauri `invoke()` IPC and backend-emitted events.

## Commands & verification order

CI (`.github/workflows/ci.yml`) runs these steps plus the lint, format and test steps below; `npm run ci:check` reproduces the whole frontend job locally:

1. `npm ci` — install. **Requires `.npmrc`**: `legacy-peer-deps=true` (xterm 6 + addon betas have mismatched peer deps) and a pinned `registry=https://registry.npmjs.org/`. Do not regenerate the lockfile with a personal mirror — a previous lockfile pinned a CN mirror and broke CI on US runners.
2. `npm run build` — `tsc` strict typecheck + `vite build`, emits `../dist`. **`cargo check` will fail without this**, because tauri's `build.rs` requires `../dist` to exist.
3. `npm run smoke:check` — static wiring check: every frontend `invoke("x")` must have a matching `#[tauri::command] fn x` registered in `generate_handler!` in `src-tauri/src/lib.rs`. Also asserts `settingsStore` exports + persistence calls, `ServerPanel` cleanup invokes `stop_server_metrics`, and `metrics.rs` wraps polling in a 5s timeout. Adding an IPC command without wiring both sides fails here.
4. `cargo check` (run from `src-tauri/`) — backend type/borrow check. Run `cargo fmt` before submitting.

Other:

- `npm run dev` — frontend-only Vite dev server (port 1420, `strictPort`).
- `npm run tauri dev` — full desktop app with hot reload (runs `npm run dev` for you via `beforeDevCommand`).
- `npm run tauri build` — production packages.
- `npm version <x>` — runs the `version` lifecycle script, which rewrites the new version into `src-tauri/Cargo.toml` and stages it. Do not edit `Cargo.toml` version by hand.

## Linting & formatting

Project uses ESLint (strict, type-checked), Prettier, rustfmt, and Clippy. Run
before every commit:

- `npm run lint` — ESLint on `src/`, `--max-warnings 0`.
- `npm run format:check` — Prettier check (CI fails if unformatted).
- `cd src-tauri && cargo fmt --check` — Rust formatting check.
- `cd src-tauri && cargo clippy --all-targets -- -D warnings` — Clippy strict, test code included.

Auto-fix locally with `npm run lint:fix`, `npm run format`, `cargo fmt`.

`.git-blame-ignore-revs` skips the bulk-reformat commit (PR1) in `git blame`.
Enable locally: `git config blame.ignoreRevsFile .git-blame-ignore-revs`.

## Tests

There is no Vitest/Jest runner. Tests are standalone Node scripts in `scripts/`; `npm run test:node` runs all of them (its definition in `package.json` is the list). The `test-*.mjs` scripts transpile TS in-memory via the `typescript` package, so no build step is needed.

Rust unit/integration tests: `cd src-tauri && cargo test`. Integration tests live in `src-tauri/tests/` (e.g. `tests/migrations.rs` exercises the refinery migration path).

## Database migrations

Schema changes use [`refinery`](https://crates.io/crates/refinery) (embedded SQL files in `src-tauri/migrations/`). The current schema baseline is captured in `V001__initial.sql`. refinery tracks applied versions in a `refinery_schema_history` table (columns: `version`, `name`, `applied_on`, `checksum`) that it owns - do not edit it by hand.

To add a schema change:

1. Create `src-tauri/migrations/V0NN__description.sql` (zero-padded version, double-underscore separator, snake_case name).
2. If the change has a migration-relevant regression case, add a fixture under `src-tauri/tests/fixtures/` and a test in `src-tauri/tests/migrations.rs`.
3. Run `cd src-tauri && cargo test --test migrations` to verify both the from-scratch and upgrade paths.
4. Commit the migration + test together.

Never edit an existing migration file - always add a new one. refinery checksums each file at build time via `embed_migrations!`; editing an applied migration triggers a `DivergentVersion` error because the on-disk row's checksum no longer matches.

The `Database::migrate_to_v001_baseline` helper in `database.rs` handles the one-time upgrade of pre-refinery (v0.5.5) databases: it detects databases that have a `sessions` table but no `refinery_schema_history`, inserts a V001 row with the exact checksum refinery would compute, and lets refinery skip V001 (treating it as already applied). Do not modify it - it is a one-shot bootstrap for the v0.5.5 -> v0.6.0 upgrade path and never runs on databases created by v0.6.0 or later.

## Architecture notes (not obvious from filenames)

- **IPC contract**: frontend `invoke(name)` ↔ backend `#[tauri::command] fn name` registered in `lib.rs` `generate_handler!`. Backend pushes events: `pty-data-{id}`, `ssh-data-{id}`, `serial-data-{id}`, `*-exit-{id}`, `sftp-progress-{id}`, `server-metrics-{id}`, `remote-event-{id}`, `remote-exit-{id}`, `remote-windows-{id}`, `remote-note-{display}`.
- **`components/Terminal/TerminalView.tsx`**: xterm instances live in module-level maps outside React so they survive re-renders and split changes. Invariant: only one listener set per tab id — call `cleanupTabListeners()` before re-attaching, or you get duplicate listeners.
- **Split-pane**: `splitCount` ∈ {1,2,4,6,8} (1×1, 2×1, 2×2, 2×3, 2×4). Pure slot helpers in `src/lib/splitLayout.ts` (`buildSplitPanes`/`clearSlot`/`fillFirstEmpty`). Split state is session-only, not persisted.
- **Session types**: `ssh | localshell | docker | serial | remotedesktop`. SFTP is a side panel on an SSH tab, not a session type. Terminal tabs are reorderable via `@dnd-kit`; the asset-list home tab is pinned first.
- **State**: `stores/appStore.ts` (sessions, tabs, split, modals, theme, locale) and `stores/settingsStore.ts` (preferences, persisted via `save_app_settings`/`load_app_settings`). Many store mutations fire backend `invoke()` side effects (e.g. `addSession` writes SQLite).
- **i18n**: `i18n/locales/gwshell.{en,zh}.json`, namespace `gwshell`. Both locale files must stay key-for-key identical — add/remove keys in both at once. Every user-facing string goes through i18next.
- **Backend layout** (`src-tauri/src/`): `lib.rs` (entry point, command handlers, tray, quake dropdown window, global shortcuts), `ssh/` (russh-based: connect/auth/transport/session/sftp/forward/exec/known_hosts), `pty.rs` (local shells via portable_pty), `serial.rs`, `docker.rs`, `remote/` (remote desktop, both controller and controlled host), `metrics.rs` (server panel poller), `database.rs` (rusqlite, stored in `%LOCALAPPDATA%/gwshell/`), `crypto.rs`/`vault.rs` (keyring-encrypted secrets + Argon2id app lock), `agent/` (AI runtime: provider/policy/redaction/tools — newer module).

## Style

- TS strict with `noUnusedLocals` + `noUnusedParameters` — remove unused code or mark intentional. Two-space indent, named exports, PascalCase component files (`TerminalView.tsx`), `useX` hooks, `xStore.ts` stores, shared types in `src/types`.
- Rust snake_case modules, run `cargo fmt`.

## Conventions

- Conventional Commits: `feat:`, `fix:`, `refactor:`, `perf:`, `chore:`, `docs:`, with optional scope (`fix(ui): ...`). Imperative subject.
- Note platform-specific behavior (Windows/macOS/Linux, SSH, serial, packaging) in PR descriptions for relevant changes.

## Security

- Never commit real SSH credentials, private keys, tokens, or local SQLite DB files.
- Tauri capabilities live in `src-tauri/capabilities/default.json` (scoped to the `main` window). Keep IPC permissions narrow; review changes here carefully.
- Secrets are encrypted at rest via an OS-keyring master key (`crypto.rs`/`vault.rs`). Asset JSON/CSV exports never include passwords; the opt-in full backup (`commands/full_backup.rs`) does, sealed with a key built into this public repo, so treat it as plaintext-equivalent.
