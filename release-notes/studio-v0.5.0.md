# Axiom Studio v0.5.0 (macOS Apple Silicon)

First public standalone desktop release of **Axiom Studio** for macOS Apple Silicon (`arm64`, macOS 13+).

## Downloads

- **Installer DMG (Recommended):** `Axiom-Studio-0.5.0-macos-arm64.dmg` (41 MB)
- **Tarball Archive:** `Axiom-Studio-0.5.0-macos-arm64.tar.gz` (36 MB)
- **Checksums:** `SHA256SUMS.txt`

```text
07836b9316535128c51152e25c593fbcb4370288c2c277d79f2d48e3d1ab39fd  Axiom-Studio-0.5.0-macos-arm64.dmg
efb87b2cdefe2675b270909fae5801a1279cf44a30b022c3a6a2154cd6d169d9  Axiom-Studio-0.5.0-macos-arm64.tar.gz
```

## Installing on macOS (Ad-Hoc Signed Build)

This alpha release is **ad-hoc signed** (not notarized with an Apple Developer ID yet). On first launch, macOS Gatekeeper may warn that the app cannot be verified.

1. Open `Axiom-Studio-0.5.0-macos-arm64.dmg` and drag **Axiom Studio.app** into **Applications**.
2. Clear the download quarantine attribute once in Terminal:
   ```bash
   xattr -cr "/Applications/Axiom Studio.app"
   ```
   *(Or right-click **Axiom Studio.app** in Applications → **Open** → **Open**.)*
3. Launch **Axiom Studio**. The app automatically starts its embedded Rust `studio-native` engine on a private `127.0.0.1` loopback port secured with a fresh 32-byte per-launch Bearer token.

## Highlights

- **Single Embedded Rust Engine:** Standalone `studio-native` sidecar (`aarch64-apple-darwin`) combining SQLite persistence, in-process Acore semantic engine, in-process Stylo/Taffy/Parley + QuickJS renderer (~1.2–1.8 ms warm render latency), and loopback HTTP/SSE API.
- **Infrastructure Authoring & Deployment UX:** Author `.acore` infrastructure contracts, preview in Axiom Sandbox, review hashed plan + derived IAM diff + cost cards, and connect Axiom Cloud, Cloudflare, AWS, GCP, SaaS, or Terraform/OpenTofu targets.
- **Visual Workspace & Offline Resilience:** Viewport canvas, component/theme catalog, route flows, `.fig` bridge, pins & co-editing, IndexedDB offline cache, and full Git/CLI/MCP integration.
- **Platform Note:** macOS Apple Silicon (`arm64`) is available in this release. Windows builds are paused for a later release.
