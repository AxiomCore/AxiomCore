# Axiom Studio v0.5.6 (macOS Apple Silicon)

Patch release fixing local desktop project switching (creating or selecting another project in the switcher now persists cleanly across reloads instead of snapping back to `Local Workspace`), verified against the expanded **12/12 real-binary E2E release gate** for **Axiom Studio** (`arm64`, macOS 13+).

## Downloads

- **Installer DMG (Recommended):** `Axiom-Studio-0.5.6-macos-arm64.dmg` (46 MiB)
- **Tarball Archive:** `Axiom-Studio-0.5.6-macos-arm64.app.tar.gz` (40 MiB)
- **Checksums:** `SHA256SUMS.txt`

```text
6a58b112b30e95ad9e0354f3378e2f6db7d84a37616f47becaeea995c8371ff7  Axiom-Studio-0.5.6-macos-arm64.dmg
b8c21f9a873b52d3f94bce3b15434752269f541fc583718ff4aa87b83ecfa7d5  Axiom-Studio-0.5.6-macos-arm64.app.tar.gz
```

## Installing on macOS (Ad-Hoc Signed Build)

This alpha release is **ad-hoc signed** (not notarized with an Apple Developer ID yet). On first launch, macOS Gatekeeper may warn that the app cannot be verified.

1. Open `Axiom-Studio-0.5.6-macos-arm64.dmg` and drag **Axiom Studio.app** into **Applications**.
2. Clear the download quarantine attribute once in Terminal:
   ```bash
   xattr -cr "/Applications/Axiom Studio.app"
   ```
   *(Or right-click **Axiom Studio.app** in Applications → **Open** → **Open**.)*
3. Launch **Axiom Studio**.

## Fixes in v0.5.6

- **Local Desktop Project Switching (`studio.local.project`):** Fixed a storage-key mismatch between `apps/studio/src/projects/entry.ts` (which read `studio.local.project` in local desktop mode) and `apps/studio/src/projects/startup.ts` (`rememberProject`, `commitSwitch`, `guardChosenProject`, `openProject`, `openProjectHere`, and `pageshow`, which previously wrote/checked `studio.project:<userId>`). Creating a new empty project or switching between local projects now persists cleanly without affecting cloud/web project storage, and falls back to the default project if a deleted project returns `404`.
- **12/12 Real-Binary E2E Release Gate:** Added Test 12 to `apps/studio/test/desktop/live-native-e2e.test.ts` verifying that creating a new local project, switching to it via `commitSwitch(..., { local: true })`, and reloading resolves the new project ID with owner access ready, 0 tasks (empty workspace), and 4 seeded agents against the real compiled `studio-native` binary.
