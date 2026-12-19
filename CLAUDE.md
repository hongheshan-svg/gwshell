# CLAUDE.md

GWShell is a Tauri 2 desktop SSH/terminal client: React + TypeScript frontend in `src/`, Rust backend in `src-tauri/src/`. The two sides talk only through Tauri `invoke()` commands and backend-emitted events (`pty-data-{id}`, `ssh-data-{id}`, `serial-data-{id}`, `*-exit-{id}`, `sftp-progress-{id}`, `server-metrics-{id}`, `remote-event-{id}`, `remote-exit-{id}`, `remote-windows-{id}`, `remote-note-{display}`). Frontend and backend directory guides are in `src/CLAUDE.md` and `src-tauri/CLAUDE.md`; they load automatically when a session works under those directories. `AGENTS.md` is the longer guide for other agents. Keep it consistent when you change facts recorded here.

## Commands

- `npm run ci:check`: mirrors the CI frontend job (build → smoke → lint → format check → node tests). Run it before committing.
- Backend CI runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` from `src-tauri/` on Ubuntu, macOS and Windows. `cargo audit` runs separately in `.github/workflows/security.yml`.
- **Run `npm run build` before `cargo check`/`cargo test` on a fresh checkout.** Tauri's `build.rs` needs `../dist` to exist.
- `npm run smoke:check` statically verifies that every frontend `invoke("x")` has a matching `#[tauri::command]` registered in `generate_handler!` in `src-tauri/src/lib.rs`. A new IPC command fails CI unless both sides are wired.
- Single tests:
  - Rust: `cd src-tauri && cargo test --lib <name_substring>`
  - Migrations: `cargo test --test migrations`
  - Frontend: each test is a standalone Node script, e.g. `node scripts/test-keymap.mjs`. There is no Jest/Vitest. The scripts transpile TS in memory, so no build is needed. `npm run test:node` runs the list in `package.json`.
- `crypto::tests` keyring tests can take minutes on macOS (Keychain access). This is not a hang.
- `.npmrc` must keep `legacy-peer-deps=true` (xterm 6 addon betas have mismatched peer deps) and the pinned npmjs registry. Never regenerate `package-lock.json` through a personal or CN mirror: it breaks CI on US runners.

Prerequisites: Node.js 20+, Rust 1.92+, plus the platform Tauri v2 prerequisites (C++ build tools on Windows, webkit2gtk on Linux). On x86-64 Windows and Linux also NASM for release builds: without it the software video encoder (`openh264`) silently builds without its fast code. After installing it, run `cargo clean -p openh264-sys2`.

## Database migrations

Schema changes use refinery with embedded SQL in `src-tauri/migrations/V0NN__description.sql`. **Never edit an existing migration**: checksums are embedded at build time, so an edited migration fails with `DivergentVersion`. Always add a new file. Do not touch `Database::migrate_to_v001_baseline` either; it is the one-shot v0.5.5 → v0.6.0 bootstrap. Full procedure: `AGENTS.md` § Database migrations.

## Responsiveness rules (UI freeze history)

Several releases fixed whole-app input freezes. Keep these invariants:

- A non-`async` `#[tauri::command] fn` runs on the main/UI thread. Commands that do I/O, take contended locks or wait on anything must be `async` and push blocking work into `tokio::task::spawn_blocking`.
- `state.sessions` is a sync lock that `save_session` holds across SQLite + OS-keyring I/O, and keyring calls can wait on a macOS access prompt. Look up sessions through `state::find_session` (it uses `spawn_blocking`). Never hold that lock or the `SshManager` maps across an `.await`. Bind the result to a variable first: Rust 2021 keeps `if let` scrutinee temporaries, including lock guards, alive for the whole block.
- Terminal input and resize never wait on the network: SSH, PTY and serial use `try_send` and return a retryable "buffer full" error. The frontend write queue (`lib/terminalSessionController.ts`) retries only on that error and never resends after its watchdog fires, which would duplicate keystrokes.
- Backend output is coalesced (8 ms / 64 KiB, first chunk after idle emitted immediately) for SSH (`ssh/session.rs`) and local PTY (`pty.rs`). macOS PTY reads are ≤1 KiB, so emitting per read floods the WebView.
- Every network await reachable from a command needs a timeout (SFTP open, exec, metrics probes and remote forwards already have one).

## Secrets

Saved secrets are encrypted with an OS-keyring master key before they reach SQLite (`crypto.rs`, `vault.rs`). When no keyring is available they are dropped (stored empty), never written in plaintext, and the frontend warns via `secret_storage_available`. The frontend only ever receives redacted sessions (`redacted_sessions_for_frontend`). Asset JSON/CSV exports strip every secret. The only exception is the opt-in full backup (`commands/full_backup.rs`): it bundles secrets and private-key file contents, sealed with a key built into this public repo, so treat that file as plaintext-equivalent.

## Conventions

Releases follow the `release` skill (`.claude/skills/release/SKILL.md`). Commits follow Conventional Commits (`feat(scope): …`, `fix: …`, `chore(release): …`).
