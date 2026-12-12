# Axiom Studio v0.5.2 (macOS Apple Silicon)

Patch release fixing the standalone desktop first-launch Sign-In & Onboarding flow and fresh-database local workspace bootstrap for **Axiom Studio** (`arm64`, macOS 13+).

## Downloads

- **Installer DMG (Recommended):** `Axiom-Studio-0.5.2-macos-arm64.dmg` (45 MiB)
- **Tarball Archive:** `Axiom-Studio-0.5.2-macos-arm64.app.tar.gz` (40 MiB)
- **Checksums:** `SHA256SUMS.txt`

```text
7ba9a7dafa7c2ee9ecd7762fc8e4cda13f7c8ee234ddb4c2dd8978bcc4554d32  Axiom-Studio-0.5.2-macos-arm64.dmg
0d1281fbabfd35f4e4df983d1dcc9c5c2bef3516cb772d2675d7d7e65925754b  Axiom-Studio-0.5.2-macos-arm64.app.tar.gz
```

## Installing on macOS (Ad-Hoc Signed Build)

This alpha release is **ad-hoc signed** (not notarized with an Apple Developer ID yet). On first launch, macOS Gatekeeper may warn that the app cannot be verified.

1. Open `Axiom-Studio-0.5.2-macos-arm64.dmg` and drag **Axiom Studio.app** into **Applications**.
2. Clear the download quarantine attribute once in Terminal:
   ```bash
   xattr -cr "/Applications/Axiom Studio.app"
   ```
   *(Or right-click **Axiom Studio.app** in Applications → **Open** → **Open**.)*
3. Launch **Axiom Studio**. First launch opens directly into the native Sign-In & Onboarding flow (Email + 6-digit OTP, Continue with GitHub via external browser, or Continue offline without an account).

## Fixes in v0.5.2

- **First-Launch Desktop Sign-In & Onboarding Gate:** Standalone desktop mode (`studio-native`) now opens into the full-screen Welcome & Sign-In screen (`Email + 6-digit OTP`, `Continue with GitHub`, or `Continue offline without an account`) instead of jumping directly into an unauthenticated workspace shell. Offline users also get a one-click **Sign in to Axiom Cloud** entry in the bottom-left footer.
- **Fresh-DB Auto-Bootstrap & Full Local API Parity:** `studio-native serve` now idempotently bootstraps a default local owner, `Local Workspace` project, and membership on a fresh SQLite database, resolves `local`/`local-user` cleanly, and serves `GET /v1/projects/{pid}/me`, `/settings`, `/channels`, `/members`, `/notifications`, `/agents`, `/task-issues`, and `/settings/models` — eliminating the `OFFLINE` / `Checking your access...` / `Mode unavailable · Retry` boot state.
