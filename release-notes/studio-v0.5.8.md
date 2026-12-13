# Axiom Studio v0.5.8 (macOS Apple Silicon)

Hotfix release superseding `v0.5.7` — fixes the macOS desktop shell build to embed the bundled `frontendDist` assets (`--features custom-protocol`, `11.53 MiB` desktop shell binary) instead of falling back to `devUrl` (`127.0.0.1:5173`), and adds a compile-time `compile_error!` guard so `--release` builds can never be packaged without `custom-protocol` again. Includes every stability, real-time streaming, Code archive, and Visual/Live Preview fix from `v0.5.7`, verified against the **15/15 real-binary E2E release gate** (`arm64`, macOS 13+).

## Downloads

- **Installer DMG (Recommended):** `Axiom-Studio-0.5.8-macos-arm64.dmg` (42 MiB)
- **Tarball Archive:** `Axiom-Studio-0.5.8-macos-arm64.app.tar.gz` (40 MiB)
- **Checksums:** `SHA256SUMS.txt`

```text
7c009a372793f4a8ce683dd95e5f6010edf1b67f0b7982c4bb17da9d4648a88b  Axiom-Studio-0.5.8-macos-arm64.dmg
0c7837c786bfcfa82ce0863e90157137cb8f0fee30227d0e11ba98b7b1c25a05  Axiom-Studio-0.5.8-macos-arm64.app.tar.gz
```

## Installing on macOS (Ad-Hoc Signed Build)

This alpha release is **ad-hoc signed** (not notarized with an Apple Developer ID yet). On first launch, macOS Gatekeeper may warn that the app cannot be verified.

1. Open `Axiom-Studio-0.5.8-macos-arm64.dmg` and drag **Axiom Studio.app** into **Applications**.
2. Clear the download quarantine attribute once in Terminal:
   ```bash
   xattr -cr "/Applications/Axiom Studio.app"
   ```
   *(Or right-click **Axiom Studio.app** in Applications → **Open** → **Open**.)*
3. Launch **Axiom Studio**.

## Fixes Included in v0.5.8

- **[P0] Embedded Desktop UI + Compile-Time `custom-protocol` Guard:** Defined `custom-protocol = ["tauri/custom-protocol"]` in `apps/studio-desktop/src-tauri/Cargo.toml` and added `#[cfg(all(not(debug_assertions), not(feature = "custom-protocol")))] compile_error!(...)` in `src/main.rs` so release builds always embed the compiled Studio UI instead of loading `devUrl`.
- **[P0] Eliminated `change.accept` Same-Thread Deadlock:** Made `studio_semantic::host::BlobStore` `Send + Sync` and removed the redundant outer `Mutex` in `SyncAcore`, fixing agent freezes when committing changes to `head`.
- **[P0] Board & Sidebar Sync on SVG Assets (`assets/*.svg`):** Allowed safe relative `assets/*.svg` paths in `@axiomcore/studio-protocol` `briefPath`, eliminating `"1 item could not be shown."` and keeping Board, Sidebar, and Code `SHOWING` in sync.
- **[P1] Real-Time Thinking, Streaming & Live Multi-Cursors over SSE:** Added bounded per-project `RunDeltaHub` (`run.delta` SSE frames) + local authenticated SSE `LiveSocket` adapter (`openSocket`) + auto-expanded live thinking blocks in Threads and live multi-cursor activity in Code.
- **[P1] Code Mode Revision Archive & Visual / In-Process Live Preview:** Added `GET /v1/projects/{pid}/revisions/{rev|head}/archive`, authenticated `httpRevisionSource` in local mode, `visual.{map,node,impact}`, `element.resolve`, `human_draft.{node,visual_edit}`, and loopback in-process `preview.{start,get,stop,source}` (zero Chrome/Node required).
