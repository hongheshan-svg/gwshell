# Backend (`src-tauri/src/`)

- **Reverse (-R) port forwarding** is handled in `ssh/handler.rs` and `ssh/mod.rs`, not in `ssh/forward.rs`.
- **AI agent safety**: `agent/risk.rs` (`classify_tool_call`) rates each command the assistant proposes, and `should_auto_execute_agent_action_with_policy` in `lib.rs` decides which ones run without confirmation. Security-sensitive; review changes there carefully.
- **Remote desktop** (`remote/`): own protocol over iroh QUIC, not compatible with other tools. `protocol.rs` `VideoHeader` and the audio framing in `manager.rs` are parsed by hand in `src/lib/remoteDesktop/`: change both sides together. Skip pictures _before_ encoding (the `Gate`), never encoded frames, which later frames depend on. Hosting and file access are opt-in. Security-sensitive: `auth.rs`, `bulk.rs`.
