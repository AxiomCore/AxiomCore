#!/usr/bin/env python3
"""Release acceptance for Acore infrastructure (Experimental).

Runs a CLI binary against the committed fixtures and compares what it
produces with the expected digests and goldens:

* the shop example: `infra check --json` and `infra build --json`, the
  contract and package digests, and the plan digest without the compiler
  identity;
* `axiom diff --format infra` between the shop's two committed plans;
* `axiom security check --json` on the shop (clean) and on a project with a
  public bucket (AXSEC-201, with a stable finding id);
* `axiom infra import report --json` on the terraform-first example.

The offline stage needs no network, no credentials and no emulator. It runs
`--runs` times (default 2), each in a fresh copy, and fails unless every
run gives the same digest. The digest covers the normalised outputs, not
the binary, so two releases that compile the same way give the same digest.

`--sandbox` adds a stage that installs the emulator (download plus pinned
digest, done by the CLI), runs `infra sandbox up` and `infra apply` on the
shop's emulated `dev` environment, reads the bucket back, then runs
`infra destroy`, `sandbox down` and `sandbox destroy`. It fails if any process
is left, or any file other than what the language keeps on purpose: the data
folder of a retained database and the retired state record, both inside the
project copy, which the script then removes. It is meant for Linux; other
systems need `--sandbox-any-os`.

Needs only Python 3.9+ and the binary. Nothing outside `--work-dir` is
written, except the engine cache when `--engine-dir` is given.

    python3 validation/infrastructure/acceptance.py --binary /path/to/axiom
    python3 validation/infrastructure/acceptance.py --binary /path/to/axiom \\
        --sandbox --report /path/to/report.json
"""
from __future__ import annotations

import argparse
import difflib
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
FIXTURES = HERE / "fixtures"
PROJECTS = FIXTURES / "projects"
GOLDENS = FIXTURES / "goldens"
EXPECTED = FIXTURES / "expected.json"

SHOP = "infrastructure-shop"
TERRAFORM_FIRST = "infrastructure-terraform-first"
PUBLIC_BUCKET = "security-public-bucket"

# Environment variables that could reach a real cloud or a real account.
# They are removed from every command this script runs, so a check that would
# need one fails instead of using it.
CREDENTIAL_PREFIXES = ("AWS_", "GOOGLE_", "GCLOUD_", "CLOUDSDK_", "AZURE_", "ARM_",
                       "TF_VAR_", "TF_CLI_", "AXIOM_TOKEN", "AXIOM_API_KEY", "AXIOM_SESSION")
# Terraform evidence ages after 30 days (AIN448, a warning). The committed
# evidence was captured on a fixed date, so that warning depends on the day the
# script runs. It is set aside before comparing and reported on its own.
AGE_CODES = {"AIN448"}


class Failure(Exception):
    pass


# --------------------------------------------------------------------------
# helpers

def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    return sha256_bytes(path.read_bytes())


def canonical(value) -> bytes:
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode()


def replace_paths(value, root: str):
    """Replace the run's work folder with `<root>` in every string."""
    if isinstance(value, str):
        return value.replace(root, "<root>")
    if isinstance(value, list):
        return [replace_paths(item, root) for item in value]
    if isinstance(value, dict):
        return {key: replace_paths(item, root) for key, item in value.items()}
    return value


def drop_age(diagnostics: list) -> tuple[list, list]:
    kept = [d for d in diagnostics if d.get("code") not in AGE_CODES]
    aged = [d.get("code") for d in diagnostics if d.get("code") in AGE_CODES]
    return kept, aged


class Runner:
    def __init__(self, binary: Path, work: Path, home: Path, engine_dir: Path | None):
        self.binary = binary
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(CREDENTIAL_PREFIXES)}
        tmp = work / "tmp"
        tmp.mkdir(parents=True, exist_ok=True)
        home.mkdir(parents=True, exist_ok=True)
        self.env.update({
            "HOME": str(home),
            "TMPDIR": str(tmp),
            "CI": "1",
            "NO_COLOR": "1",
            # Compilation is local; this selects the CLI's local profile, as the
            # examples verifier does. Nothing is sent to it.
            "AXIOM_CLOUD_URL": "http://127.0.0.1:8000",
        })
        if engine_dir is not None:
            self.env["AXIOM_INFRA_ENGINE_DIR"] = str(engine_dir)
        else:
            self.env.pop("AXIOM_INFRA_ENGINE_DIR", None)
        self.log: list[dict] = []

    def run(self, cwd: Path, *args: str, ok: bool | None = True, timeout: int = 300,
            extra_env: dict | None = None) -> subprocess.CompletedProcess:
        env = dict(self.env)
        env.update(extra_env or {})
        started = time.monotonic()
        try:
            result = subprocess.run([str(self.binary), *args], cwd=cwd, env=env, text=True,
                                    stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                    timeout=timeout, check=False)
        except subprocess.TimeoutExpired as error:
            raise Failure(f"axiom {' '.join(args)} timed out after {timeout}s") from error
        self.log.append({"args": list(args), "exit": result.returncode,
                         "seconds": round(time.monotonic() - started, 2)})
        if ok is not None and (result.returncode == 0) != ok:
            raise Failure(f"axiom {' '.join(args)} exited {result.returncode} (expected "
                          f"{'0' if ok else 'non-zero'})\nstdout: {result.stdout[-3000:]}\n"
                          f"stderr: {result.stderr[-3000:]}")
        return result

    def json(self, cwd: Path, *args: str, ok: bool | None = True, timeout: int = 300) -> dict:
        result = self.run(cwd, *args, ok=ok, timeout=timeout)
        try:
            return json.loads(result.stdout)
        except json.JSONDecodeError as error:
            raise Failure(f"axiom {' '.join(args)} did not print JSON: {result.stdout[:500]!r} "
                          f"{result.stderr[-1500:]!r}") from error


def copy_project(name: str, into: Path) -> Path:
    target = into / name
    shutil.copytree(PROJECTS / name, target, ignore=shutil.ignore_patterns("__pycache__"))
    return target


# --------------------------------------------------------------------------
# offline stage

def build_observation(runner: Runner, project: Path, root: str, label: str) -> dict:
    """`infra check --json` and `infra build --json`, normalised and checked."""
    check = runner.json(project, "infra", "check", "--json")
    check_diags, check_aged = drop_age(check.get("diagnostics", []))
    if not check.get("valid") or check.get("errors"):
        raise Failure(f"{label}: infra check is not valid: {check}")
    build = runner.json(project, "infra", "build", "--json")
    build_diags, build_aged = drop_age(build.get("diagnostics", []))

    package = Path(build["package"])
    plan_path = Path(build["plan"])
    if sha256_file(package) != build["packageSha256"]:
        raise Failure(f"{label}: packageSha256 does not match the file written")
    if sha256_file(plan_path) != build["planSha256"]:
        raise Failure(f"{label}: planSha256 does not match the file written")
    plan = json.loads(plan_path.read_text())
    if plan.get("contractSha256") != build["contractSha256"]:
        raise Failure(f"{label}: the plan names another contract than the build reported")
    identity = plan.pop("compilerIdentity", None)
    if not identity:
        raise Failure(f"{label}: the plan has no compilerIdentity")

    # A second build over unchanged sources must write the same bytes.
    again = runner.json(project, "infra", "build", "--json")
    for key in ("contractSha256", "packageSha256", "planSha256"):
        if again[key] != build[key]:
            raise Failure(f"{label}: rebuilding changed {key}")

    return {
        "check": {
            "valid": check["valid"],
            "errors": check["errors"],
            "warnings": sum(1 for d in check_diags if d.get("severity") == "warning"),
            "diagnostics": replace_paths(check_diags, root),
        },
        "build": {
            "diagnostics": replace_paths(build_diags, root),
            "package": replace_paths(build["package"], root),
            "plan": replace_paths(build["plan"], root),
        },
        "contractSha256": build["contractSha256"],
        "packageSha256": build["packageSha256"],
        # The plan records the compiler identity, which changes with every CLI
        # build. Everything else in the plan is compared.
        "planSha256WithoutCompilerIdentity": sha256_bytes(canonical(plan)),
        "_aged": sorted(set(check_aged + build_aged)),
        "_compilerIdentity": identity,
    }


def security_observation(runner: Runner, project: Path, root: str, *, clean: bool) -> dict:
    manifest = runner.json(project, "security", "check", ".", "--json", ok=None)
    for finding in manifest.get("findings", []):
        if finding.get("severity") == "error" and clean:
            raise Failure(f"{project.name}: unexpected security finding {finding}")
    strict = runner.run(project, "security", "check", ".", "--fail-on-warning", ok=None)
    if clean and strict.returncode != 0:
        raise Failure(f"{project.name}: security check --fail-on-warning failed: {strict.stdout}{strict.stderr}")
    if not clean and strict.returncode == 0:
        raise Failure(f"{project.name}: security check passed though a rule should fire")
    again = runner.json(project, "security", "check", ".", "--json", ok=None)
    if [f.get("id") for f in again.get("findings", [])] != [f.get("id") for f in manifest.get("findings", [])]:
        raise Failure(f"{project.name}: finding ids changed between two runs")
    if again.get("hash") != manifest.get("hash"):
        raise Failure(f"{project.name}: the security manifest hash changed between two runs")
    return replace_paths(manifest, root)


def import_report_observation(runner: Runner, project: Path, root: str) -> tuple[dict, dict]:
    report = runner.json(project, "infra", "import", "report", "--json")
    age = {}
    for entry in report.get("roots", []):
        state = entry.pop("evidenceState", {})
        age[entry.get("root", "?")] = state
        if state.get("state") != "fresh" or set(state.get("flags", [])) - {"aged"}:
            raise Failure(f"terraform-first: evidence for {entry.get('root')} is not usable: {state}")
        entry["findings"] = [f for f in entry.get("findings", []) if f.get("code") not in AGE_CODES]
    return replace_paths(report, root), age


def offline_run(runner: Runner, work: Path) -> tuple[dict, dict]:
    root = str(work)
    shop = copy_project(SHOP, work)
    first = copy_project(TERRAFORM_FIRST, work)
    public = copy_project(PUBLIC_BUCKET, work)

    observed: dict = {}
    notes: dict = {}

    shop_build = build_observation(runner, shop / "infra", root, "shop")
    notes["shopCompilerIdentity"] = shop_build.pop("_compilerIdentity")
    shop_build.pop("_aged")
    observed["shop"] = shop_build
    runner.run(shop / "infra", "infra", "fmt", "--check")

    diff = runner.run(shop / "review", "diff", "plan-before.json", "plan-after.json", "--format", "infra")
    observed["shopDiffInfra"] = diff.stdout

    observed["shopSecurity"] = security_observation(runner, shop / "infra", root, clean=True)
    observed["publicBucketSecurity"] = security_observation(runner, public, root, clean=False)

    first_build = build_observation(runner, first / "infra", root, "terraform-first")
    notes["terraformFirstCompilerIdentity"] = first_build.pop("_compilerIdentity")
    notes["terraformFirstAgedCodes"] = first_build.pop("_aged")
    observed["terraformFirst"] = first_build
    observed["terraformFirstImportReport"], notes["terraformFirstEvidence"] = \
        import_report_observation(runner, first / "infra", root)
    return observed, notes


# --------------------------------------------------------------------------
# expected values

GOLDEN_FILES = {
    "shopDiffInfra": "shop-diff-infra.txt",
    "shopSecurity": "shop-security.json",
    "publicBucketSecurity": "security-public-bucket.json",
    "terraformFirstImportReport": "terraform-first-import-report.json",
    "shop": "shop-build.json",
    "terraformFirst": "terraform-first-build.json",
}


def render(key: str, value) -> str:
    if isinstance(value, str):
        return value
    return json.dumps(value, indent=2, sort_keys=True, ensure_ascii=False) + "\n"


def compare(observed: dict) -> list[str]:
    problems = []
    expected = json.loads(EXPECTED.read_text())
    for key, name in GOLDEN_FILES.items():
        golden = (GOLDENS / name).read_text()
        actual = render(key, observed[key])
        if golden != actual:
            delta = "".join(difflib.unified_diff(golden.splitlines(True), actual.splitlines(True),
                                                 f"fixtures/goldens/{name}", "observed", n=2))
            problems.append(f"{name} differs:\n{delta[:4000]}")
    for project in ("shop", "terraformFirst"):
        for field in ("contractSha256", "packageSha256", "planSha256WithoutCompilerIdentity"):
            want = expected[project][field]
            got = observed[project][field]
            if want != got:
                problems.append(f"{project}.{field}: expected {want}, got {got}")
    return problems


def write_fixtures(observed: dict, binary_note: dict) -> None:
    GOLDENS.mkdir(parents=True, exist_ok=True)
    for key, name in GOLDEN_FILES.items():
        (GOLDENS / name).write_text(render(key, observed[key]))
    expected = {
        "format": "axiom-infrastructure-acceptance-fixtures/v1",
        "blessedWith": binary_note,
        **{project: {field: observed[project][field] for field in
                     ("contractSha256", "packageSha256", "planSha256WithoutCompilerIdentity")}
           for project in ("shop", "terraformFirst")},
    }
    EXPECTED.write_text(json.dumps(expected, indent=2, sort_keys=True) + "\n")


# --------------------------------------------------------------------------
# sandbox stage

def processes_mentioning(text: str) -> list[str]:
    """Processes whose command line or working folder is inside `text`."""
    found = []
    try:
        listing = subprocess.run(["ps", "-axo", "pid=,command="], capture_output=True, text=True,
                                 check=False).stdout
    except OSError:
        return found
    me = str(os.getpid())
    for line in listing.splitlines():
        pid, _, command = line.strip().partition(" ")
        if pid == me or "acceptance.py" in command:
            continue
        if text in command:
            found.append(line.strip())
            continue
        cwd = Path(f"/proc/{pid}/cwd")
        try:
            if cwd.exists() and str(cwd.resolve()).startswith(text):
                found.append(line.strip())
        except OSError:
            pass
    return found


def pid_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def collect_pids(value) -> set[int]:
    pids: set[int] = set()
    if isinstance(value, dict):
        for key, item in value.items():
            if key.lower() in ("pid", "processid") and isinstance(item, int) and item > 1:
                pids.add(item)
            else:
                pids |= collect_pids(item)
    elif isinstance(value, list):
        for item in value:
            pids |= collect_pids(item)
    return pids


def sandbox_stage(runner: Runner, work: Path, timeout: int, result: dict) -> dict:
    shop = copy_project(SHOP, work)
    infra = shop / "infra"
    sandbox_root = infra / ".axiom" / "infrastructure" / ".sandbox"
    pids: set[int] = set()
    try:
        up = runner.json(infra, "infra", "sandbox", "up", "--env", "dev", "--json", timeout=timeout)
        pids |= collect_pids(up)
        result["upFields"] = sorted(up)
        status = runner.json(infra, "infra", "sandbox", "status", "--env", "dev", "--json")
        pids |= collect_pids(status)
        text = json.dumps(status).lower()
        if "running" not in text:
            raise Failure(f"sandbox status does not report a running sandbox: {status}")
        # `up` starts the emulator; `apply` realises the project in it.
        applied = runner.json(infra, "infra", "apply", "--env", "dev", "--json", ok=None, timeout=timeout)
        result["applyExit"] = applied.get("exitCode")
        if applied.get("ok") is False or applied.get("exitCode") not in (0, None):
            raise Failure(f"infra apply --env dev failed: {json.dumps(applied)[:3000]}")
        # The project was applied: its bucket exists in the sandbox.
        show = runner.run(infra, "infra", "sandbox", "show", "bucket.uploads", "--env", "dev", ok=None)
        result["showBucketExit"] = show.returncode
        if show.returncode != 0:
            raise Failure(f"sandbox show bucket.uploads failed: {show.stdout}{show.stderr}")
        if not pids:
            pids = {int(line.split()[0]) for line in processes_mentioning(str(work))}
        result["processesWhileUp"] = len(pids)
        if not pids:
            raise Failure("no sandbox process found while the sandbox was up")

        # Delete what apply created. Resources with `removal: retain` (the
        # shop's database) stay, with their data, as the language promises.
        gone = runner.json(infra, "infra", "destroy", "--env", "dev", "--allow-destroy",
                           "--allow-data-loss", "--json", ok=None, timeout=timeout)
        result["destroyComplete"] = gone.get("complete")
        result["destroyRetained"] = len(gone.get("localStopped") or [])
        if gone.get("ok") is False or gone.get("complete") is not True:
            raise Failure(f"infra destroy --env dev did not complete: {json.dumps(gone)[:3000]}")

        runner.run(infra, "infra", "sandbox", "down", "--env", "dev", "--json", timeout=timeout)
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline and any(pid_alive(p) for p in pids):
            time.sleep(0.5)
        alive = sorted(p for p in pids if pid_alive(p))
        if alive:
            raise Failure(f"processes still running after `sandbox down`: {alive}")
        result["afterDownProcesses"] = processes_mentioning(str(work))
        if result["afterDownProcesses"]:
            raise Failure(f"processes left after `sandbox down`: {result['afterDownProcesses']}")

        runner.run(infra, "infra", "sandbox", "destroy", "--env", "dev", "--json", timeout=timeout)
        state_root = infra / ".axiom" / "infrastructure"
        files = sorted(p.relative_to(state_root) for p in state_root.rglob("*") if not p.is_dir()) \
            if state_root.exists() else []
        # Retained local databases keep their data folder by design; it lives in
        # the project copy, which this script removes. Anything else is a leak.
        # `sandbox destroy` also retires the environment's state to
        # `state/<env>.state.json.retired-<n>`, a record kept on purpose, and
        # M10 `apply` relinks workloads into `<env>/<workload>/*.{json,toml}`.
        retained = [f for f in files if f.parts[:2] == ("local-engine", "sqlDatabase")]
        retired = [f for f in files if len(f.parts) == 2 and f.parts[0] == "state"
                   and re.fullmatch(r"dev\.state\.json\.retired-\d+", f.parts[1])]
        relinked = [f for f in files if len(f.parts) == 3 and f.parts[0] == "dev"
                    and f.parts[2] in {"deployment.json", "link.json", "outputs.json", "secrets.toml"}]
        left = [str(f) for f in files if f not in retained and f not in retired and f not in relinked]
        result["retainedDataFolders"] = sorted({str(Path(*f.parts[:3])) for f in retained})
        result["retiredStateFiles"] = len(retired)
        result["relinkedWorkloadFiles"] = sorted(str(f) for f in relinked)
        if left:
            raise Failure(f"`sandbox destroy` left files behind: {left[:20]}")
        if (sandbox_root / "dev").exists():
            raise Failure("`sandbox destroy` left the environment's sandbox folder behind")
        # Empty parent folders may remain inside the project's `.axiom`; they hold
        # nothing and go with the project copy. Reported, not failed.
        result["emptyFoldersAfterDestroy"] = sorted(
            str(p.relative_to(infra)) for p in state_root.rglob("*")
            if p.is_dir() and "local-engine" not in p.relative_to(state_root).parts
            and not any(q.is_file() for q in p.rglob("*"))) if state_root.exists() else []
    finally:
        # Never leave a sandbox running, even when a step failed.
        if sandbox_root.exists():
            runner.run(infra, "infra", "sandbox", "destroy", "--env", "dev", "--json", ok=None, timeout=timeout)
        for pid in pids:
            if pid_alive(pid):
                try:
                    os.kill(pid, 9)
                except OSError:
                    pass
    return result


# --------------------------------------------------------------------------
# examples drift

def examples_drift(examples: Path) -> list[str]:
    """Files that differ between the vendored projects and an examples checkout."""
    problems = []
    for name in (SHOP, TERRAFORM_FIRST):
        ours = {p.relative_to(PROJECTS / name) for p in (PROJECTS / name).rglob("*") if p.is_file()}
        theirs = set()
        for p in (examples / name).rglob("*"):
            if not p.is_file():
                continue
            rel = p.relative_to(examples / name)
            parts = rel.parts
            if ".axiom" in parts and "terraform" not in parts[parts.index(".axiom") + 1:parts.index(".axiom") + 2]:
                continue  # build outputs, links and sandbox state are not committed
            if p.name in (".DS_Store",) or ".terraform" in parts:
                continue
            theirs.add(rel)
        for rel in sorted(ours ^ theirs):
            problems.append(f"{name}/{rel}: only in {'fixtures' if rel in ours else 'examples'}")
        for rel in sorted(ours & theirs):
            if (PROJECTS / name / rel).read_bytes() != (examples / name / rel).read_bytes():
                problems.append(f"{name}/{rel}: differs from the examples checkout")
    return problems


# --------------------------------------------------------------------------

def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0],
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--binary", type=Path, required=True, help="the axiom CLI to qualify")
    parser.add_argument("--runs", type=int, default=2, help="offline runs that must agree (default 2)")
    parser.add_argument("--report", type=Path, help="write a JSON report here")
    parser.add_argument("--work-dir", type=Path,
                        help="parent folder for disposable copies (default: the system temporary folder)")
    parser.add_argument("--sandbox", action="store_true", help="also run the sandbox stage")
    parser.add_argument("--sandbox-any-os", action="store_true",
                        help="run the sandbox stage on a system other than Linux")
    parser.add_argument("--engine-dir", type=Path,
                        help="engine cache for the sandbox stage (default: a fresh folder that is removed)")
    parser.add_argument("--sandbox-timeout", type=int, default=1200,
                        help="seconds allowed for `sandbox up` (includes the first install)")
    parser.add_argument("--examples", type=Path,
                        help="an examples checkout: fail if the vendored projects differ from it")
    parser.add_argument("--update-fixtures", action="store_true",
                        help="rewrite expected.json and the goldens from this binary (review the diff)")
    args = parser.parse_args()

    binary = args.binary.resolve()
    if not binary.is_file() or not os.access(binary, os.X_OK):
        print(f"FAIL: {binary} is not an executable file", file=sys.stderr)
        return 2
    if args.runs < 1:
        parser.error("--runs must be at least 1")
    if args.engine_dir is not None and not args.engine_dir.is_absolute():
        parser.error("--engine-dir must be absolute")

    version = subprocess.run([str(binary), "--version"], capture_output=True, text=True,
                             check=False).stdout.strip()
    binary_note = {"version": version, "sha256": sha256_file(binary)}
    report: dict = {"format": "axiom-infrastructure-acceptance/v1", "binary": binary_note,
                    "platform": f"{platform.system()} {platform.machine()}", "checks": [],
                    "pending": [], "passed": False}
    checks = report["checks"]
    if args.work_dir is not None:
        args.work_dir.mkdir(parents=True, exist_ok=True)
    parent = tempfile.mkdtemp(prefix="axiom-infra-acceptance-",
                              dir=str(args.work_dir.resolve()) if args.work_dir else None)
    parent_path = Path(parent).resolve()
    failures: list[str] = []
    try:
        if args.examples is not None:
            drift = examples_drift(args.examples.resolve())
            if drift:
                failures.append("vendored projects differ from the examples checkout:\n  " + "\n  ".join(drift))
            else:
                checks.append("Vendored projects match the examples checkout")

        digests = []
        observed_first = None
        for index in range(args.runs):
            work = parent_path / f"run-{index + 1}"
            work.mkdir()
            runner = Runner(binary, work, work / "home", None)
            try:
                observed, notes = offline_run(runner, work)
            except Failure as error:
                failures.append(f"offline run {index + 1}: {error}")
                break
            digest = sha256_bytes(canonical(observed))
            digests.append(digest)
            print(f"offline run {index + 1}: digest {digest}", flush=True)
            if observed_first is None:
                observed_first = observed
                report["notes"] = notes
                report["commands"] = runner.log
            shutil.rmtree(work)
        report["digests"] = digests
        if digests and len(set(digests)) != 1:
            failures.append(f"offline runs disagree: {digests}")
        elif len(digests) == args.runs:
            checks.append(f"{args.runs} offline run(s) in fresh copies give one digest")
            report["digest"] = digests[0]

        if observed_first is not None and not failures:
            if args.update_fixtures:
                write_fixtures(observed_first, binary_note)
                checks.append("Fixtures rewritten from this binary; review the diff before committing")
            else:
                problems = compare(observed_first)
                if problems:
                    failures.extend(problems)
                else:
                    checks.extend([
                        "Shop: infra check and build match; contract, package and plan digests as expected",
                        "Shop: build is byte-identical when repeated; digests match the files written",
                        "Shop: diff --format infra matches the golden",
                        "Shop: Security Mode is clean, also with --fail-on-warning",
                        "Public bucket: AXSEC-201 fires with the expected, stable finding id",
                        "Terraform-first: infra check and build match; import report matches the golden",
                    ])
            aged = (report.get("notes") or {}).get("terraformFirstAgedCodes")
            if aged:
                checks.append(f"Terraform-first evidence has aged ({', '.join(aged)}); set aside, as designed")

        if args.sandbox:
            if platform.system() != "Linux" and not args.sandbox_any_os:
                failures.append("--sandbox runs on Linux; pass --sandbox-any-os to try it here")
            else:
                work = parent_path / "sandbox"
                work.mkdir()
                engine_dir = args.engine_dir or (work / "engines")
                runner = Runner(binary, work, work / "home", engine_dir)
                stage: dict = {}
                report["sandbox"] = stage
                try:
                    sandbox_stage(runner, work, args.sandbox_timeout, stage)
                    checks.append("Sandbox: up and apply realised the shop's dev environment (bucket read back); "
                                  "down stopped every process; destroy removed the sandbox folder")
                except Failure as error:
                    failures.append(f"sandbox: {error}")
                report["sandboxCommands"] = runner.log
                shutil.rmtree(work, ignore_errors=True)
                left = processes_mentioning(str(work))
                if left:
                    failures.append(f"sandbox: processes left behind: {left}")
                elif work.exists():
                    failures.append(f"sandbox: {work} could not be removed")
                else:
                    checks.append("Sandbox: no process and no folder left behind")
    finally:
        shutil.rmtree(parent_path, ignore_errors=True)
        if parent_path.exists():
            failures.append(f"work folder {parent_path} could not be removed")
        left = processes_mentioning(str(parent_path))
        if left:
            failures.append(f"processes left behind: {left}")

    report["failures"] = failures
    report["passed"] = not failures
    for line in checks:
        print(f"PASS {line}")
    for line in failures:
        print(f"FAIL {line}")
    if report.get("digest"):
        print(f"digest {report['digest']}")
    if args.report:
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n")
    print("Infrastructure acceptance: " + ("passed" if not failures else f"{len(failures)} failure(s)"))
    return 0 if not failures else 1


if __name__ == "__main__":
    sys.exit(main())
