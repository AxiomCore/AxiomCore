# Axiom Studio v0.5.3 (macOS Apple Silicon)

Patch release fixing the desktop composer model selector, autonomy mode chip, project switcher name, and Finder-launch CLI discovery for **Axiom Studio** (`arm64`, macOS 13+).

## Downloads

- **Installer DMG (Recommended):** `Axiom-Studio-0.5.3-macos-arm64.dmg` (45 MiB)
- **Tarball Archive:** `Axiom-Studio-0.5.3-macos-arm64.app.tar.gz` (40 MiB)
- **Checksums:** `SHA256SUMS.txt`

```text
bf9a011f0234ddb27ad1ba44d33c09f3606313b500f1ff6a7ba214c4c73d74dd  Axiom-Studio-0.5.3-macos-arm64.dmg
5b04f452a72a7351d7b6633abe9dbaeb0fc6564f0ada9097b6d1eb2c14bd715f  Axiom-Studio-0.5.3-macos-arm64.app.tar.gz
```

## Installing on macOS (Ad-Hoc Signed Build)

This alpha release is **ad-hoc signed** (not notarized with an Apple Developer ID yet). On first launch, macOS Gatekeeper may warn that the app cannot be verified.

1. Open `Axiom-Studio-0.5.3-macos-arm64.dmg` and drag **Axiom Studio.app** into **Applications**.
2. Clear the download quarantine attribute once in Terminal:
   ```bash
   xattr -cr "/Applications/Axiom Studio.app"
   ```
   *(Or right-click **Axiom Studio.app** in Applications → **Open** → **Open**.)*
3. Launch **Axiom Studio**.

## Fixes in v0.5.3

- **Model Selector & Local CLI Auto-Discovery:** Routed `fetchModelCatalogue`, `fetchModelSettings`, and `fetchPreflight` through the authenticated loopback desktop bridge (`/v1/models`, `/v1/projects/{pid}/model-settings`, `/v1/preflight`) with `credentials: "omit"` and augmented `studio-native`'s `PATH` on Finder launch (`~/.local/bin`, `/opt/homebrew/bin`, `/usr/local/bin`, `~/.cargo/bin`) so locally installed `agy` (Antigravity) and `claude` CLIs are automatically detected, enabled, and ready in the composer model selector with `--slots 4`.
- **WKWebView Loopback CORS Credentials:** Added `Access-Control-Allow-Credentials: true` strictly for exact loopback desktop origins (`tauri://localhost`, `http://tauri.localhost`) across preflight, JSON, and SSE responses, fixing `Mode unavailable · Retry` on the autonomy chip and loading the real project name (`Local Workspace`) in the switcher.
- **Honest Isoquant Availability:** `GET /v1/models` now marks `isoquant:deepseek-v4.1-flash` unavailable (`no_key`) when no Isoquant API key is configured while keeping enabled local Antigravity and Claude CLI models available.
