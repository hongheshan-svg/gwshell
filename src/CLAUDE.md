# Frontend (`src/`)

- **`stores/appStore.ts`** — most state mutations also fire backend `invoke()` calls as side effects (e.g. `addSession` saves to SQLite).
- **`components/Terminal/TerminalView.tsx`** — xterm.js terminal. Per-tab state lives in module-level maps outside React so terminal instances survive re-renders and split-mode transitions: `terminalInstances` in `components/Terminal/terminalRegistry.ts`; `tabListenerCleanups`, `connectedTabs` and `cleanupTabListeners()` in `lib/terminalLifecycle.ts`. A tab id may have only one set of event listeners: call `cleanupTabListeners()` before re-attaching, otherwise the tab ends up with duplicate listeners.

## Split-Pane Architecture

Tabs not currently in a grid slot stay mounted but hidden so their xterm instances survive layout changes. Split state is session-only (not persisted), and temporary clone sessions (`_temporary: true`) are never persisted to SQLite.

## i18n Rule

Every user-facing string goes through i18next. `gwshell.en.json` and `gwshell.zh.json` must stay key-for-key identical — add/remove keys in both files together.

## Remote Desktop

Live sessions are kept outside React in `lib/remoteDesktop/session.ts`, and each owns its canvas, so layout changes never reconnect. Its file transfers (`transfers.ts`) outlast a lost connection too. Other displays and the mini window are separate Tauri windows that load `main.tsx` without `App` (`view.ts`, `RemoteViewWindow.tsx`; `NotesOverlay.tsx` for drawings on this computer): they only take part in the main window's connection, so never start a session or a store there. `destroyTerminal` closes them. While an element with `data-remote-input` has focus, app shortcuts are off (`keymap/dispatch.ts`): every key belongs to the other machine, except the session shortcuts (`lib/remoteDesktop/shortcuts.ts`, handled in `RemoteStage.tsx`).

- **Phone** (`components/Mobile/`, chosen in `main.tsx` by `isPhone`, `?mobile` in development): controls other computers only, never loads `App`. Gestures are the pure state machine in `touch.ts`. There is no phone build yet.
- **File drops**: use `useFileDrop` (`lib/remoteDesktop/drop.ts`) for new drop targets. On macOS Tauri reports drop positions in CSS pixels, although typed as physical ones, so `toLogical()` is wrong there.
