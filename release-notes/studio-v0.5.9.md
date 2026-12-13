# Axiom Studio v0.5.9 (macOS Apple Silicon)

Real-time SSE event sync fix for desktop local mode — fixes `openSocket` in `apps/studio/src/api/local.ts` so every `studio-native` SSE `event:<kind>` frame (`task.updated`, `thread.updated`, `run.updated`, `agent.updated`, `intent.updated`, `run.draft_updated`) is dispatched immediately to `LiveClient` instead of being silently dropped, and honors `watch` `include_children` so child agent `run.delta` frames stream live. Verified against the expanded **16/16 real-binary E2E release gate** (`arm64`, macOS 13+, `--features custom-protocol` embedded UI).

## Downloads

- **Installer DMG (Recommended):** `Axiom-Studio-0.5.9-macos-arm64.dmg` (42 MiB)
- **Tarball Archive:** `Axiom-Studio-0.5.9-macos-arm64.app.tar.gz` (40 MiB)
- **Checksums:** `SHA256SUMS.txt`

```text
cddb5062583dac8ef8d181af5ed8ef9e55ca35611d4d1d5796f995abdf00340c  Axiom-Studio-0.5.9-macos-arm64.dmg
f2d49086cbfb0efdb863333933eede7a138753de05e4846a869131ced62eadef  Axiom-Studio-0.5.9-macos-arm64.app.tar.gz
```

## Installing on macOS (Ad-Hoc Signed Build)

This alpha release is **ad-hoc signed** (not notarized with an Apple Developer ID yet). On first launch, macOS Gatekeeper may warn that the app cannot be verified.

1. Open `Axiom-Studio-0.5.9-macos-arm64.dmg` and drag **Axiom Studio.app** into **Applications**.
2. Clear the download quarantine attribute once in Terminal:
   ```bash
   xattr -cr "/Applications/Axiom Studio.app"
   ```
   *(Or right-click **Axiom Studio.app** in Applications → **Open** → **Open**.)*
3. Launch **Axiom Studio**.

## Fixes in v0.5.9

- **Live SSE `event:<kind>` Dispatch (`apps/studio/src/api/local.ts`):** `studio-native` emits SSE events with `event: task.updated`, `event: thread.updated`, `event: run.updated`, etc. Previously `openSocket` only accepted `event: event` / `event: message` and pre-advanced `cursor`, silently dropping all live sidebar, thread, board, and code updates. `openSocket` now dispatches all `StudioEvent` payloads cleanly without pre-advancing `cursor`.
- **Child Task `run.delta` Streaming (`include_children`):** `openSocket` now honors `watch` entries with `thread.include_children: true` so spawned child agents' `run.delta` and `thread.frames` stream into the lead thread and Code multi-cursor view while keeping empty `watch: { tasks: [] }` strictly fail-closed.
- **16/16 Real-Binary E2E Release Gate:** Added Test 16 (`apps/studio/test/desktop/live-native-e2e.test.ts`) asserting `connectLive` with `localClient.openSocket` receives live `task.updated` events over SSE within milliseconds of `task.create` against the compiled `studio-native` binary.
