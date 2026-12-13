# Axiom Studio v0.5.4 (macOS Apple Silicon)

Patch release fixing the composer **Send** protocol error (`studio/v1: $: expected an object`), fixing `this project` / `OFFLINE` status on boot, auto-seeding runnable local agents and starter `.acore` workspace revisions (with automatic self-healing for existing local databases), and adding a permanent real-binary desktop E2E release gate (`test:desktop-live`, 9/9 passing) for **Axiom Studio** (`arm64`, macOS 13+).

## Downloads

- **Installer DMG (Recommended):** `Axiom-Studio-0.5.4-macos-arm64.dmg` (46 MiB)
- **Tarball Archive:** `Axiom-Studio-0.5.4-macos-arm64.app.tar.gz` (40 MiB)
- **Checksums:** `SHA256SUMS.txt`

```text
5542c3c1a7db0e17a245c4eb7b1749976d69ca4f211a0ab51c661db959621727  Axiom-Studio-0.5.4-macos-arm64.dmg
87c797c66729a47a9ee8b43895ebb1e98fad66e78ead1743a98965fb581b1aec  Axiom-Studio-0.5.4-macos-arm64.app.tar.gz
```

## Installing on macOS (Ad-Hoc Signed Build)

This alpha release is **ad-hoc signed** (not notarized with an Apple Developer ID yet). On first launch, macOS Gatekeeper may warn that the app cannot be verified.

1. Open `Axiom-Studio-0.5.4-macos-arm64.dmg` and drag **Axiom Studio.app** into **Applications**.
2. Clear the download quarantine attribute once in Terminal:
   ```bash
   xattr -cr "/Applications/Axiom Studio.app"
   ```
   *(Or right-click **Axiom Studio.app** in Applications → **Open** → **Open**.)*
3. Launch **Axiom Studio**.

> **Existing v0.5.x installs:** Your existing `~/Library/Application Support/dev.axiomcore.studio/studio.db` is upgraded and self-healed automatically on first launch (seeding default `Lead`, `Builder`, `Styler`, and `Reviewer` agents plus a starter `.acore` revision if missing).

## Fixes in v0.5.4

- **Composer Send (`POST /commands`) Protocol Fix:** Fixed double-encoded JSON string unwrapping on `POST /v1/projects/{pid}/commands` in the local desktop transport (`apps/studio/src/api/local.ts`) and defaulted `RunCaps` in `studio-bridge` when omitted so clicking **Send** creates tasks and immediately enqueues runnable agent runs (`task_id`, `agent_id`, and `run_id`) with zero protocol errors.
- **Online `Local Workspace` Boot (No More `this project` / `OFFLINE`):** Tauri desktop bootstrap now queries `/v1/projects` (bounded to 128 KiB) to inject the real `Local Workspace` UUID (`00000000-0000-4000-8000-000000000002`) instead of legacy `"local"`, eliminating the SSE `event of another project` disconnect loop and migrating saved local project state cleanly.
- **Runnable Local Workspace Bootstrap & Read Route Parity:** Standalone `studio-native` now idempotently seeds default agents (`Lead`, `Builder`, `Styler`, `Reviewer`) and a valid starter `.acore` revision on fresh and existing local databases, implements missing desktop GET routes (`task.run`, `run.summary`, `task.criteria.get`, `check.get`, `channel.get`, `channel_message.list`, `channel_message.get`, `export.status`, `preflight.get`), includes `"evidence": false` on non-`done` `board.get` moves, and wraps bare bridge entity GET responses (`task.get`, `decision.get`, `conflict.get`, `changeset.get`, `policy.get`) into strict `studio/v1` envelopes.
- **Permanent Live Desktop E2E Release Gate:** Added `apps/studio/test/desktop/live-native-e2e.test.ts` (`pnpm --filter @axiomcore/studio test:desktop-live`) that spawns the real compiled `studio-native` binary and verifies all 9 desktop boot, live SSE, model catalogue, composer Send, core read routes, follow-up messaging, project creation, and loopback CORS flows before any release can be packaged.
