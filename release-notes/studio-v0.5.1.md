# Axiom Studio v0.5.1 (macOS Apple Silicon)

Reliability, real-time visual preview, UI/UX overhaul, and native desktop authentication release of **Axiom Studio** for macOS Apple Silicon (`arm64`, macOS 13+).

## Downloads

- **Installer DMG (Recommended):** `Axiom-Studio-0.5.1-macos-arm64.dmg` (42 MiB)
- **Tarball Archive:** `Axiom-Studio-0.5.1-macos-arm64.app.tar.gz` (40 MiB)
- **Checksums:** `SHA256SUMS.txt`

```text
fc588f4d7dfbe30b17e6222b3251edbd39cf100d2af1799611800cdd15530694  Axiom-Studio-0.5.1-macos-arm64.dmg
319caa3048810a2df9482de8364abdb772cfaf230f7c26caf471faaf55f47b2f  Axiom-Studio-0.5.1-macos-arm64.app.tar.gz
```

## Installing on macOS (Ad-Hoc Signed Build)

This alpha release is **ad-hoc signed** (not notarized with an Apple Developer ID yet). On first launch, macOS Gatekeeper may warn that the app cannot be verified.

1. Open `Axiom-Studio-0.5.1-macos-arm64.dmg` and drag **Axiom Studio.app** into **Applications**.
2. Clear the download quarantine attribute once in Terminal:
   ```bash
   xattr -cr "/Applications/Axiom Studio.app"
   ```
   *(Or right-click **Axiom Studio.app** in Applications → **Open** → **Open**.)*
3. Launch **Axiom Studio**. The app automatically starts its embedded Rust `studio-native` engine on a private `127.0.0.1` loopback port secured with a fresh 32-byte per-launch Bearer token.

## What's New in v0.5.1

### Agent Run Reliability & Speed
- **Fixed Antigravity `task.spawn` `null` argument crash:** Switched Antigravity structured tool-call schema in both Go and Rust to `arguments_json` (strict JSON-string encoding with object validation and legacy fallback), eliminating multi-child `null` spawn failures.
- **Conversation Session Reuse & Quota Fail-Fast:** Reuses Antigravity `--conversation <id>` cursors across turns with bounded LRU caching and automatic full-transcript fallback, fails fast on locked subscription quota windows instead of stalling, and streams live backoff status updates.
- **Zero Spurious Asset/Budget Pauses:** Static assets under `assets/*.{svg,png,jpg,jpeg,webp,gif,ico}` are now treated as routine frontend assets without forcing Major Change approval; unbilled local subscription runs use a 10× effective USD ceiling with clean `$0.50` raise increments and zero compounding on raise.

### Real-Time Visual Preview & Code Mode Power-Ups
- **Live Agent Draft Preview:** Visual mode now tracks `run_draft` targets cleanly, refreshes the App Map live on `run.draft_updated`, displays active agent actions, and wires active run context into Board thumbnails and the Right Panel.
- **Code Mode Component Preview & Middle-Click Tabs:** Added middle-click tab close and a lazy-loaded split Component Preview pane supporting interactive primitive state/prop mock controls (`String`, `Int`, `Float`, `Bool`) backed by scoped `kind: "component"` rendering.

### UI/UX Overhaul & Native Desktop Auth
- **Streamlined Navigation & Composer:** Clickable Axiom Studio brand logo, top-level Project Picker, `⌘K` search badge, bottom-right Notifications bell with human-readable channel titles, 4-column Board lanes, clean Decisions filtering (`exclude_task_issues`), unconditional `appearance-none` composer pickers, live monospace token count pills, and Team Chat model/reasoning picker + Settings default.
- **Desktop Local Mode & Native Cloud Sign-In:** Fixed local desktop service routing and SSE subscription lifecycle, added Bearer-authenticated `/v1/me` & `/v1/projects`, SSRF-hardened `/v1/auth/cloud/{send,verify,github/exchange}` proxy, and native Email+OTP + external-browser GitHub OAuth (with ephemeral loopback callback, constant-time `state` verification, and fail-closed token exchange).
- **Platform Note:** macOS Apple Silicon (`arm64`) is available in this release. Windows builds remain paused for a later release.
