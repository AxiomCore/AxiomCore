# Axiom Studio v0.5.7 (macOS Apple Silicon)

Major stability & real-time sync release fixing the `change.accept` same-thread deadlock, `"1 item could not be shown."` / empty Board on SVG assets, live thinking & streaming over SSE, Code mode revision archive + live multi-cursor syncing, and full Visual mode + in-process Live Preview — verified against the expanded **15/15 real-binary E2E release gate** for **Axiom Studio** (`arm64`, macOS 13+).

## Downloads

- **Installer DMG (Recommended):** `Axiom-Studio-0.5.7-macos-arm64.dmg` (41 MiB)
- **Tarball Archive:** `Axiom-Studio-0.5.7-macos-arm64.app.tar.gz` (39 MiB)
- **Checksums:** `SHA256SUMS.txt`

```text
3eb2b33df6b698ca999da17a60dde070271951dfe3e782a9c19a65d822861529  Axiom-Studio-0.5.7-macos-arm64.dmg
5f1ce01cc2a6e6343dd77ebd11edfa3abde28d94eb40fe60f03a30fe7f4614be  Axiom-Studio-0.5.7-macos-arm64.app.tar.gz
```

## Installing on macOS (Ad-Hoc Signed Build)

This alpha release is **ad-hoc signed** (not notarized with an Apple Developer ID yet). On first launch, macOS Gatekeeper may warn that the app cannot be verified.

1. Open `Axiom-Studio-0.5.7-macos-arm64.dmg` and drag **Axiom Studio.app** into **Applications**.
2. Clear the download quarantine attribute once in Terminal:
   ```bash
   xattr -cr "/Applications/Axiom Studio.app"
   ```
   *(Or right-click **Axiom Studio.app** in Applications → **Open** → **Open**.)*
3. Launch **Axiom Studio**.

## Fixes in v0.5.7

- **[P0] Eliminated `change.accept` Same-Thread Deadlock:** Made `studio_semantic::host::BlobStore` `Send + Sync` so `AcoreHost` is natively `Send + Sync`, and removed the redundant outer `std::sync::Mutex` wrapper in `engine/native/src/semantic.rs` (`SyncAcore`). Previously, `change.accept -> diff_files -> hold -> read` re-locked `SyncAcore` on the same thread, freezing agents when committing changes to `head`.
- **[P0] Board & Sidebar Sync on SVG Assets (`assets/*.svg`):** Updated `BRIEF_PATH_RE` and `briefPath` in `@axiomcore/studio-protocol` to accept safe relative `assets/*.svg` paths alongside `.acore` and `.acss` (rejecting `.`, `..`, empty stems, and hidden segments). Spawned tasks creating SVG assets now decode cleanly with zero dropped rows (`"1 item could not be shown."` eliminated) and appear live on the Board and in Code mode's `SHOWING` dropdown.
- **[P1] Real-Time Thinking, Streaming & Live Multi-Cursors over SSE:** Added a bounded per-project `RunDeltaHub` in `studio-engine` / `studio-native` broadcasting live `reasoning_text`, `content_text`, `tool_call_start`, `tool_call_args`, `tool_call_end`, `finish`, `retry`, `reset`, and `abort` deltas over `GET /v1/projects/{pid}/events/stream`. Wired a local authenticated SSE `LiveSocket` adapter (`openSocket`) in `apps/studio/src/api/local.ts` + `main.tsx` and auto-expanded in-flight thinking blocks in `Threads` so users see live thinking within seconds and live multi-cursor agent activity in `Code`.
- **[P1] Code Mode Full Revision Sync:** Implemented `GET /v1/projects/{pid}/revisions/{rev|head}/archive` (supporting `?check=1` `204` + `X-Studio-Revision` and deterministic PKZIP archive downloads) in `studio-native`, and enabled `httpRevisionSource` with authenticated loopback `authedFetch` in local desktop mode so every file in `head` and active agent drafts opens cleanly.
- **[P1] Visual Mode & In-Process Live Preview:** Implemented `visual.map`, `visual.node`, `element.resolve`, `visual.impact`, `human_draft.node`, `human_draft.visual_edit`, `preview.start`, `preview.get`, `preview.stop`, `preview.source`, and a loopback-only in-process preview app server (`/v1/preview-app/<id>/...`, zero Chrome/Node required) with strict CSP, path-traversal protection, and Tauri iframe embedding support.
- **15/15 Real-Binary E2E Release Gate:** Expanded `apps/studio/test/desktop/live-native-e2e.test.ts` with Tests 13–15 verifying SVG brief decoding, revision archive download/unpacking, and strict `visual.*` + `preview.*` decoding against the compiled `studio-native` binary, and made Test 11 (`run.cancel`) deterministic on a fresh run.
