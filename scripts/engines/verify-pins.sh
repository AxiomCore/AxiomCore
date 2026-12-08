#!/usr/bin/env bash
# Check the sandbox engine pins in cli/engine-manifest.json against the real
# downloads: size and SHA-256 of every source, plus every signature file
# (bundle, certificate, signature, SHA256SUMS). When cosign is installed, also
# verify the sigstore signature; otherwise say so. A skipped signature step is
# never reported as passed.
#
#   scripts/engines/verify-pins.sh [--manifest FILE] [--engine ID] [--platform P] [--offline]
#
# Downloads go to $AXIOM_INFRA_ENGINE_DIR/pin-check (required, absolute), so
# large files never land on a small system disk. Files already there with the
# pinned hash are reused. --offline checks only what is already downloaded.
#
# Exit status: 0 when every reachable source matched, 1 on any mismatch or
# missing file, 2 on bad usage. Unreachable sources are listed and make the
# exit status 1 unless --allow-unreachable is given.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
manifest="$here/../../cli/engine-manifest.json"
only_engine=""
only_platform=""
offline=0
allow_unreachable=0

while [ $# -gt 0 ]; do
  case "$1" in
    --manifest) manifest="$2"; shift 2 ;;
    --engine) only_engine="$2"; shift 2 ;;
    --platform) only_platform="$2"; shift 2 ;;
    --offline) offline=1; shift ;;
    --allow-unreachable) allow_unreachable=1; shift ;;
    -h|--help) sed -n '2,16p' "$0"; exit 0 ;;
    *) echo "verify-pins: unknown argument: $1" >&2; exit 2 ;;
  esac
done

dir="${AXIOM_INFRA_ENGINE_DIR:-}"
case "$dir" in
  /*) ;;
  *) echo "verify-pins: set AXIOM_INFRA_ENGINE_DIR to an absolute directory for downloads" >&2; exit 2 ;;
esac
command -v python3 >/dev/null || { echo "verify-pins: python3 is required" >&2; exit 2; }
[ -f "$manifest" ] || { echo "verify-pins: no manifest at $manifest" >&2; exit 2; }
dl="$dir/pin-check"
mkdir -p "$dl"

sha256() {
  if command -v sha256sum >/dev/null; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi
}
filesize() { wc -c <"$1" | tr -d ' '; }

# One line per file to check, tab separated:
#   engine platform role url sha256 size(or -) sigkind signs issuer subjectRegexp bundleUrl certUrl sigUrl sumsUrl
rows="$(python3 -I - "$manifest" "$only_engine" "$only_platform" <<'PY'
import json, sys
m = json.load(open(sys.argv[1]))
want_e, want_p = sys.argv[2], sys.argv[3]
for e in m["engines"]:
    if want_e and e["id"] != want_e:
        continue
    for p in e["platforms"]:
        if want_p and p["platform"] != want_p:
            continue
        sig = p.get("signature")
        if not sig:
            continue  # translate / unavailable rows pin nothing
        common = [sig.get("kind", ""), sig.get("signs", ""), sig["identity"]["issuer"], sig["identity"]["subjectRegexp"],
                  sig.get("bundleUrl") or "-", sig.get("certificateUrl") or "-", sig.get("signatureUrl") or "-", sig.get("sumsUrl") or "-"]
        out = []
        for s in p.get("sources") or []:
            out.append(["source:" + s["kind"] + ":" + s["encoding"], s["url"], s["sha256"], s["size"]])
        for role in ("bundle", "certificate", "signature", "sums"):
            url = sig.get(role + "Url")
            if url:
                out.append([role, url, sig[role + "Sha256"], "-"])
        for o in out:
            print("\t".join([e["id"], p["platform"]] + o + common))
PY
)"

pass=0; fail=0; unreachable=0; sig_ok=0; sig_fail=0; sig_skipped=0
declare -a seen_sig=()

fetch() { # url dest -> 0 ok, 1 unreachable
  local url="$1" dest="$2"
  [ -f "$dest" ] && return 0
  [ "$offline" = 1 ] && return 1
  curl -fsSL --retry 2 --connect-timeout 20 -o "$dest.part" "$url" 2>/dev/null || { /bin/rm -f "$dest.part"; return 1; }
  mv -f "$dest.part" "$dest"
}

while IFS=$'\t' read -r engine platform role url want_sha want_size kind signs issuer subject bundle cert sigu sums; do
  [ -n "${engine:-}" ] || continue
  name="$(basename "$url")"
  dest="$dl/$engine/$name"
  mkdir -p "$dl/$engine"
  label="$engine $platform $role $name"
  if ! fetch "$url" "$dest"; then
    echo "UNREACHABLE  $label ($url)"
    unreachable=$((unreachable + 1))
    continue
  fi
  got_sha="$(sha256 "$dest")"
  got_size="$(filesize "$dest")"
  if [ "$got_sha" != "$want_sha" ] || { [ "$want_size" != "-" ] && [ "$got_size" != "$want_size" ]; }; then
    echo "MISMATCH     $label: sha256 $got_sha size $got_size (pinned $want_sha size $want_size)"
    fail=$((fail + 1))
    # A bad file must not be reused on the next run.
    mv -f "$dest" "$dest.mismatch"
    continue
  fi
  echo "OK           $label (sha256 and size match)"
  pass=$((pass + 1))
done <<<"$rows"

# Where the signature covers a SHA256SUMS file, that file must list every
# archive source of the row with its pinned hash.
while IFS=$'\t' read -r engine platform role url want_sha want_size kind signs issuer subject bundle cert sigu sums; do
  [ -n "${engine:-}" ] && [ "$kind" = sigstoreBundleOnSums ] || continue
  case "$role" in source:*) ;; *) continue ;; esac
  sums_file="$dl/$engine/$(basename "$sums")"
  [ -f "$sums_file" ] || continue # already reported unreachable or mismatched
  if grep -Eq "^$want_sha[[:space:]]+\*?$(basename "$url")\$" "$sums_file"; then
    echo "OK           $engine $platform sums lists $(basename "$url") with the pinned hash"
    pass=$((pass + 1))
  else
    echo "MISMATCH     $engine $platform: $(basename "$sums") does not list $(basename "$url") with the pinned hash"
    fail=$((fail + 1))
  fi
done <<<"$rows"

# Signature step: once per (engine, platform), after the hashes.
while IFS=$'\t' read -r engine platform role url want_sha want_size kind signs issuer subject bundle cert sigu sums; do
  [ -n "${engine:-}" ] || continue
  key="$engine/$platform"
  case " ${seen_sig[*]-} " in *" $key "*) continue ;; esac
  seen_sig+=("$key")
  if ! command -v cosign >/dev/null; then
    echo "SIGNATURE    $key: skipped: cosign not installed"
    sig_skipped=$((sig_skipped + 1))
    continue
  fi
  d="$dl/$engine"
  case "$kind" in
    sigstoreBundle)
      # The bundle signs the executable, which is the identity source.
      blob="$(python3 -I - "$manifest" "$engine" "$platform" <<'PY'
import json, sys
m = json.load(open(sys.argv[1]))
e = next(e for e in m["engines"] if e["id"] == sys.argv[2])
p = next(p for p in e["platforms"] if p["platform"] == sys.argv[3])
print(next(s["url"] for s in p["sources"] if s["encoding"] == "identity").rsplit("/", 1)[1])
PY
)"
      args=(verify-blob --bundle "$d/$(basename "$bundle")" "$d/$blob") ;;
    sigstoreBundleOnSums)
      args=(verify-blob --certificate "$d/$(basename "$cert")" --signature "$d/$(basename "$sigu")" "$d/$(basename "$sums")") ;;
    *)
      echo "SIGNATURE    $key: skipped: signature kind $kind has nothing to verify"
      sig_skipped=$((sig_skipped + 1))
      continue ;;
  esac
  if cosign "${args[@]}" --certificate-identity-regexp "$subject" --certificate-oidc-issuer "$issuer" >/dev/null 2>&1; then
    echo "SIGNATURE    $key: verified (cosign)"
    sig_ok=$((sig_ok + 1))
  else
    echo "SIGNATURE    $key: FAILED (cosign verify-blob)"
    sig_fail=$((sig_fail + 1))
  fi
done <<<"$rows"

echo
echo "files: $pass ok, $fail mismatched, $unreachable unreachable; signatures: $sig_ok verified, $sig_fail failed, $sig_skipped skipped"
[ "$fail" -eq 0 ] && [ "$sig_fail" -eq 0 ] || exit 1
[ "$unreachable" -eq 0 ] || [ "$allow_unreachable" = 1 ] || exit 1
exit 0
