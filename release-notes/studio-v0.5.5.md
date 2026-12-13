# Axiom Studio v0.5.5 (macOS Apple Silicon)

Patch release fixing the **`thread.get: HTTP 501`** error when opening running or completed threads, wiring all remaining lazy-loaded Thread, Tree, Code, History, Checks, Drafts, and Workspace read routes in standalone `studio-native`, adding resilient one-shot recovery for malformed Antigravity CLI tool-call JSON, and expanding the permanent real-binary desktop E2E release gate to **11/11 passing** for **Axiom Studio** (`arm64`, macOS 13+).

## Downloads

- **Installer DMG (Recommended):** `Axiom-Studio-0.5.5-macos-arm64.dmg` (46 MiB)
- **Tarball Archive:** `Axiom-Studio-0.5.5-macos-arm64.app.tar.gz` (40 MiB)
- **Checksums:** `SHA256SUMS.txt`

```text
f2341ca9a21516af459784b41282b6e5451b05db2a03f9f9c5e8bdec417ad19b  Axiom-Studio-0.5.5-macos-arm64.dmg
3d14e7a5af3d4f3f48edac86eacb409660739167a0a744103e95d09f5f37b976  Axiom-Studio-0.5.5-macos-arm64.app.tar.gz
```

## Installing on macOS (Ad-Hoc Signed Build)

This alpha release is **ad-hoc signed** (not notarized with an Apple Developer ID yet). On first launch, macOS Gatekeeper may warn that the app cannot be verified.

1. Open `Axiom-Studio-0.5.5-macos-arm64.dmg` and drag **Axiom Studio.app** into **Applications**.
2. Clear the download quarantine attribute once in Terminal:
   ```bash
   xattr -cr "/Applications/Axiom Studio.app"
   ```
   *(Or right-click **Axiom Studio.app** in Applications → **Open** → **Open**.)*
3. Launch **Axiom Studio**.

## Fixes in v0.5.5

- **Live Thread View (`thread.get`, `thread.frames`, `task.tree`):** Implemented reader-authenticated, project-scoped `GET /v1/projects/{pid}/tasks/{tid}/thread`, `/thread/frames`, and `/tree` handlers in `studio-bridge` (`engine/bridge/src/workspace_routes.rs`) and wired all 20 lazy-loaded GET routes in `apps/studio/src/api/local.ts`. Opening any running or completed thread now streams live agent steps, tool calls, and spawned child-task trees cleanly instead of returning `HTTP 501`.
- **Full Code, History, Checks & Sidebar Route Parity:** Added strict `studio/v1`-compliant `examples.list`, `checks.get`, `task.diff`, `task.undo.get`, `task.footprint`, `lead_plan.{get,list,actual}`, `revision.files`, `run.draft.get`, `history.graph`, `agent.get`, `human_draft.list`, `intent.list`, `invite.list`, `projection.status`, and `task_issue.get` handlers across `studio-bridge` and `local.ts`.
- **Resilient Antigravity Tool-Call JSON Recovery:** Added a bounded one-shot correction retry on the same `conversation_id` in `engine/models/src/antigravity_cli.rs` when `agy` returns malformed JSON inside `arguments_json`, and mapped exhausted parse failures to `ModelError::MalformedResponse` instead of blaming `"Antigravity CLI couldn't be started"`.
- **Expanded 11/11 Real-Binary E2E Release Gate:** Extended `apps/studio/test/desktop/live-native-e2e.test.ts` (`pnpm --filter @axiomcore/studio test:desktop-live`) with Tests 10 and 11 verifying live thread reads, frames, task tree, checks, diff, undo, examples, lead plans, agent details, `history.graph`, `revision.files`, sidebar lists, and `run.cancel` directly against the compiled `studio-native` binary before packaging.
