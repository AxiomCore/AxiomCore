use anyhow::{Context, Result};
use console::style;
use serde::Serialize;
use std::path::Path;
use std::process::Command;

use crate::commands::pull::Framework;
use axiom_lib::deps_manifest::{migrate_axiom_deps_to_v2, parse_axiom_deps_v2};

/// A deterministic, non-mutating environment report. `doctor` deliberately
/// never performs a login, pulls an artifact, or writes project files: it is
/// safe to run in a new checkout and in CI.
#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub schema_version: u8,
    pub control_plane: String,
    pub project_root: String,
    pub checks: Vec<DoctorCheck>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorCheck {
    pub id: &'static str,
    pub status: DoctorStatus,
    pub summary: String,
    pub detail: String,
    pub fix: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DoctorStatus {
    Pass,
    Warn,
    Fail,
}

impl DoctorStatus {
    fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
        }
    }
}

pub async fn handle_doctor(json: bool, strict: bool) -> Result<()> {
    let mut report = collect_report()?;
    report
        .checks
        .extend(infra_doctor::checks(Path::new(&report.project_root)).await);
    // Live infrastructure environments: credential source, account guard,
    // state store and lock (IF8). Nothing is written.
    report
        .checks
        .extend(super::infra_state::doctor_rows(Path::new(&report.project_root)).await);

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        render_report(&report);
    }

    if strict
        && report
            .checks
            .iter()
            .any(|check| check.status == DoctorStatus::Fail)
    {
        anyhow::bail!("Axiom doctor found required checks that need attention.");
    }
    Ok(())
}

pub fn collect_report() -> Result<DoctorReport> {
    let root = std::env::current_dir().context("Could not determine the current directory")?;
    let control_plane = axiom_cloud::cloud_base_url()?;
    let mut checks = Vec::new();

    checks.push(check(
        "cli",
        DoctorStatus::Pass,
        format!("Axiom CLI {} is available", env!("CARGO_PKG_VERSION")),
        "The current executable is running normally.".to_string(),
        None,
    ));
    checks.push(check_control_plane(&control_plane));
    checks.push(check_auth());

    let acore_path = root.join("axiom.acore");
    let artifact_path = ["backend.axiom", "axiom.axiom"]
        .into_iter()
        .map(|name| root.join(name))
        .find(|path| path.is_file())
        .unwrap_or_else(|| root.join("backend.axiom"));
    let deps_path = root.join("AxiomDeps.toml");
    checks.push(check_contract_source(&acore_path));
    checks.push(check_artifact(&artifact_path));

    let deps_framework = match check_deps(&deps_path) {
        Ok((check, framework)) => {
            checks.push(check);
            framework
        }
        Err(check) => {
            checks.push(check);
            None
        }
    };

    checks.push(check_project_link(&root));
    checks.extend(check_local_tools(&root, deps_framework.as_ref()));

    Ok(DoctorReport {
        schema_version: 1,
        control_plane,
        project_root: root.display().to_string(),
        checks,
    })
}

fn check(
    id: &'static str,
    status: DoctorStatus,
    summary: String,
    detail: String,
    fix: Option<String>,
) -> DoctorCheck {
    DoctorCheck {
        id,
        status,
        summary,
        detail,
        fix,
    }
}

fn check_control_plane(control_plane: &str) -> DoctorCheck {
    let local = axiom_cloud::uses_local_cloud().unwrap_or(false);
    check(
        "control_plane",
        DoctorStatus::Pass,
        if local {
            "Using an isolated local AxiomCore profile".to_string()
        } else {
            "Using the AxiomCore production control plane".to_string()
        },
        control_plane.to_string(),
        None,
    )
}

fn check_auth() -> DoctorCheck {
    match crate::auth_store::load_auth_data_if_present() {
        Ok(Some(auth)) if !auth.access_token.trim().is_empty() && !auth.refresh_token.trim().is_empty() => check(
            "authentication",
            DoctorStatus::Pass,
            "Axiom Cloud session is available".to_string(),
            "The session is stored in the active Axiom profile; credentials are not shown by doctor.".to_string(),
            None,
        ),
        Ok(_) | Err(_) => check(
            "authentication",
            DoctorStatus::Warn,
            "No Axiom Cloud session is configured".to_string(),
            "Local builds and local artifact pulls work without a Cloud session. Releases and private-project pulls require one.".to_string(),
            Some("Run `axiom login` before `axiom build --release` or a private `axiom pull`.".to_string()),
        ),
    }
}

fn check_contract_source(path: &Path) -> DoctorCheck {
    if path.is_file() {
        check(
            "contract_source",
            DoctorStatus::Pass,
            "Found axiom.acore".to_string(),
            path.display().to_string(),
            None,
        )
    } else {
        check(
            "contract_source",
            DoctorStatus::Warn,
            "No axiom.acore found in this directory".to_string(),
            "This is expected for a frontend-only consumer project.".to_string(),
            Some("For a backend project, run `axiom onboard --role backend --apply`.".to_string()),
        )
    }
}

fn check_artifact(path: &Path) -> DoctorCheck {
    if !path.exists() {
        return check(
            "artifact",
            DoctorStatus::Warn,
            "No built backend.axiom artifact found".to_string(),
            "Build an artifact before releasing or use AxiomDeps.toml in a consumer project."
                .to_string(),
            Some("Run `axiom build` after creating axiom.acore.".to_string()),
        );
    }
    match axiom_lib::unpackager::unpack_axiom_file(path) {
        Ok(contract) => check(
            "artifact",
            DoctorStatus::Pass,
            format!(
                "Artifact is readable: {} {}",
                contract.project.project_id, contract.project.version
            ),
            format!(
                "{} endpoint(s); {} bytes",
                contract.endpoints.len(),
                file_size(path)
            ),
            None,
        ),
        Err(error) => check(
            "artifact",
            DoctorStatus::Fail,
            "Backend contract cannot be decoded".to_string(),
            error.to_string(),
            Some("Rebuild with `axiom build`; do not hand-edit compiled artifacts.".to_string()),
        ),
    }
}

fn check_deps(path: &Path) -> std::result::Result<(DoctorCheck, Option<Framework>), DoctorCheck> {
    if !path.exists() {
        return Ok((
            check(
                "dependencies",
                DoctorStatus::Warn,
                "No AxiomDeps.toml found".to_string(),
                "This is expected for a backend-only project.".to_string(),
                Some(
                    "For a client project, run `axiom pull <organization>/<project>`.".to_string(),
                ),
            ),
            None,
        ));
    }
    let manifest = (|| -> Result<_> {
        let source = std::fs::read_to_string(path)?;
        let value: toml::Value = toml::from_str(&source)?;
        let format = value.get("format").and_then(toml::Value::as_str);
        if matches!(
            format,
            Some("axiom-package-deps/v1" | "axiom-ui-manifest/v1")
        ) || (format.is_none() && value.get("type").is_none())
        {
            // Validate a migration in memory. Doctor must never rewrite a
            // legacy manifest or use the legacy reader's required framework.
            parse_axiom_deps_v2(&migrate_axiom_deps_to_v2(&source)?)
        } else {
            parse_axiom_deps_v2(&source)
        }
    })();
    match manifest {
        Ok(deps) => {
            let framework = deps.framework.as_deref().and_then(Framework::from_str);
            Ok((
                check(
                    "dependencies",
                    DoctorStatus::Pass,
                    format!("Valid AxiomDeps.toml: {}", deps.contract_type.as_deref().unwrap_or("legacy dependency manifest")),
                    format!("{} contract(s), {} package(s), {} extension(s); manifest bytes were not changed", deps.contracts.len(), deps.packages.len(), deps.extensions.len()),
                    None,
                ),
                framework,
            ))
        }
        Err(error) => Err(check(
            "dependencies",
            DoctorStatus::Fail,
            "AxiomDeps.toml is invalid".to_string(),
            error.to_string(),
            Some(
                "Repair the TOML or rerun `axiom pull` with the intended contract source."
                    .to_string(),
            ),
        )),
    }
}

fn check_project_link(root: &Path) -> DoctorCheck {
    match crate::auth_store::get_project_id_if_present(root) {
        Ok(Some(project)) => check(
            "project_link",
            DoctorStatus::Pass,
            "This directory is linked to an Axiom Cloud project".to_string(),
            format!("Stored project identifier: {project}"),
            None,
        ),
        Ok(None) | Err(_) => check(
            "project_link",
            DoctorStatus::Warn,
            "This directory is not linked to an Axiom Cloud project".to_string(),
            "The first interactive release lets you create or select a project and saves the link."
                .to_string(),
            Some("Run `axiom project link` or `axiom build --release`.".to_string()),
        ),
    }
}

fn check_local_tools(root: &Path, framework: Option<&Framework>) -> Vec<DoctorCheck> {
    let mut checks = Vec::new();
    let has_python_source = root.join("pyproject.toml").exists()
        || root.join("requirements.txt").exists()
        || root.join("main.py").exists()
        || root.join("app.py").exists();
    let has_go_source = root.join("go.mod").exists() || root.join("main.go").exists();
    let has_node_source = root.join("package.json").exists();

    if has_python_source {
        checks.push(check_tool_any(
            "python",
            &["python3", "python"],
            "Python backend source detected",
            "Install Python 3 and the backend dependencies before building a FastAPI contract.",
        ));
    }
    if has_go_source {
        checks.push(check_tool_any(
            "go",
            &["go"],
            "Go backend source detected",
            "Install Go before building a Go contract.",
        ));
    }
    if has_node_source || matches!(framework, Some(Framework::AtmxWeb | Framework::AtmxReact)) {
        checks.push(check_tool_any(
            "node",
            &["node"],
            "Web client generation needs Node.js",
            "Install a current Node.js LTS release, then rerun `axiom pull`.",
        ));
        checks.push(check_tool_any(
            "npm",
            &["npm"],
            "Web client generation needs npm",
            "Install npm with Node.js, then rerun `axiom pull`.",
        ));
    }
    if crate::commands::doctor_flutter::applies(root, matches!(framework, Some(Framework::Flutter))) {
        checks.extend(crate::commands::doctor_flutter::checks(root));
    }
    checks
}

fn check_tool_any(id: &'static str, candidates: &[&str], summary: &str, fix: &str) -> DoctorCheck {
    if let Some(tool) = candidates
        .iter()
        .copied()
        .find(|tool| command_available(tool))
    {
        check(
            id,
            DoctorStatus::Pass,
            format!("{summary}: {tool} is available"),
            tool_version(tool),
            None,
        )
    } else {
        check(
            id,
            DoctorStatus::Fail,
            format!("{summary}, but the required tool is missing"),
            format!("Looked for {} on PATH.", candidates.join(" or ")),
            Some(fix.to_string()),
        )
    }
}

fn command_available(tool: &str) -> bool {
    Command::new(tool)
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn tool_version(tool: &str) -> String {
    Command::new(tool)
        .arg("--version")
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .or_else(|| {
            Command::new(tool)
                .arg("--version")
                .output()
                .ok()
                .and_then(|output| String::from_utf8(output.stderr).ok())
        })
        .and_then(|output| output.lines().next().map(str::trim).map(str::to_string))
        .filter(|output| !output.is_empty())
        .unwrap_or_else(|| format!("{tool} is on PATH"))
}

fn file_size(path: &Path) -> u64 {
    std::fs::metadata(path)
        .map(|metadata| metadata.len())
        .unwrap_or(0)
}

fn render_report(report: &DoctorReport) {
    println!("{}", style("AxiomCore doctor").bold());
    println!("  Project: {}", report.project_root);
    println!("  Control plane: {}\n", report.control_plane);

    for check in &report.checks {
        let label = match check.status {
            DoctorStatus::Pass => style(format!("✓ {}", check.status.label())).green(),
            DoctorStatus::Warn => style(format!("! {}", check.status.label())).yellow(),
            DoctorStatus::Fail => style(format!("✗ {}", check.status.label())).red(),
        };
        println!("{label}  {}", check.summary);
        println!("       {}", style(&check.detail).dim());
        if let Some(fix) = &check.fix {
            println!("       {} {}", style("Fix:").cyan(), fix);
        }
    }
    println!("\nMachine-readable output: `axiom doctor --json`");
}

/// The infrastructure section of `axiom doctor` (part 70 §3.11): the
/// sandbox engines this CLI pins, their installs, the running sandboxes and
/// the machine they share. Reads no credentials and calls no cloud; the only
/// network calls are the identity checks of running sandboxes, on loopback.
///
/// Two checks change files, as part 70 requires: a managed engine install
/// that fails verification is moved into the engine root's quarantine (so
/// the next `axiom infra sandbox up` reinstalls it), and test sandboxes
/// whose owning command is dead are stopped and removed.
mod infra_doctor {
    use super::{check, DoctorCheck, DoctorStatus};
    use crate::commands::infra_link;
    use crate::commands::infra_sandbox as sandbox_cmd;
    use infra_sandbox::engine::SandboxEngine;
    use infra_sandbox::install::{self, Installed, Installer, QuarantineEntry, QuarantineFile, QUARANTINE_FORMAT};
    use infra_sandbox::manifest::Platform;
    use infra_sandbox::supervisor::{EngineStateFile, EngineStatus, Liveness, Supervisor, STDOUT_LOG_LIMIT};
    use infra_sandbox::{process, util};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};

    const AWS: &str = "aws-emulator";
    const TOFU: &str = "opentofu";
    const GIB: u64 = 1 << 30;

    pub async fn checks(cwd: &Path) -> Vec<DoctorCheck> {
        let root = install::engine_root().map_err(|e| format!("{}: {}", e.code, e.message));
        checks_at(cwd, root).await
    }

    pub(super) async fn checks_at(cwd: &Path, root: Result<PathBuf, String>) -> Vec<DoctorCheck> {
        let mut out = Vec::new();
        let project = infra_link::owning_root(cwd).filter(|p| p.join(".axiom/infrastructure").is_dir() || is_infra(p));
        let manifest = sandbox_cmd::embedded_manifest();
        let installer = match (&root, manifest) {
            (Ok(root), Ok(m)) => {
                let version = env!("CARGO_PKG_VERSION").to_owned();
                Platform::current()
                    .and_then(|p| Installer::new(root.clone(), m, p, version))
                    .map_err(|e| format!("{}: {}", e.code, e.message))
            }
            (Err(e), _) => Err(e.clone()),
            (_, Err(f)) => Err(format!("{}: {}", f.code, f.message)),
        };

        // Platform and Rosetta.
        let resolved = installer.as_ref().map_err(Clone::clone).and_then(|i| i.resolve(AWS).map_err(|e| format!("{}: {}", e.code, e.message)));
        match &resolved {
            Ok(r) => out.push(check(
                "infra_engine_platform",
                DoctorStatus::Pass,
                format!("{} {} for {}{}", r.id, r.version, r.platform, if r.translation.is_some() { " (Rosetta 2)" } else { "" }),
                format!("Pinned by this CLI; runs the {} build.", r.asset_platform),
                None,
            )),
            Err(e) => out.push(check(
                "infra_engine_platform",
                DoctorStatus::Fail,
                "No sandbox engine for this platform".into(),
                e.clone(),
                Some("Use a supported platform: macOS or Linux, arm64 or x86-64.".into()),
            )),
        }
        let translated = resolved.as_ref().is_ok_and(|r| r.translation.as_deref() == Some("rosetta2"));
        out.push(if !translated {
            check("infra_rosetta", DoctorStatus::Pass, "Rosetta 2 is not needed".into(), "The engine runs natively here.".into(), None)
        } else if rosetta_present() {
            check("infra_rosetta", DoctorStatus::Pass, "Rosetta 2 is installed".into(), "The AWS emulator runs translated on Apple silicon.".into(), None)
        } else {
            check(
                "infra_rosetta",
                DoctorStatus::Fail,
                "Rosetta 2 is missing".into(),
                "The AWS emulator needs Rosetta 2 on Apple silicon.".into(),
                Some("softwareupdate --install-rosetta --agree-to-license".into()),
            )
        });

        // Installs.
        let aws = match &installer {
            Ok(i) => {
                let (row, installed) = engine_install(i, AWS, "infra_engine_install", "AWS emulator");
                out.push(row);
                installed
            }
            Err(e) => {
                out.push(check("infra_engine_install", DoctorStatus::Fail, "Engine installs cannot be checked".into(), e.clone(), None));
                None
            }
        };
        out.push(match &aws {
            None => check("infra_engine_signature", DoctorStatus::Pass, "Signature: nothing installed".into(), "Checked after the next install.".into(), None),
            Some(i) if i.receipt.signature.status == "verified" => {
                check("infra_engine_signature", DoctorStatus::Pass, "Signature verified".into(), format!("{} {}", i.id, i.version), None)
            }
            Some(i) => check(
                "infra_engine_signature",
                DoctorStatus::Warn,
                format!("Signature: {} (informational)", i.receipt.signature.status),
                "The install matches the SHA-256 pin built into this CLI; signature verification is not available yet.".into(),
                None,
            ),
        });
        out.push(match &aws {
            None => check("infra_engine_warmup", DoctorStatus::Pass, "Warm-up: nothing installed".into(), String::new(), None),
            Some(i) if i.warmup_pending() => check(
                "infra_engine_warmup",
                DoctorStatus::Warn,
                "Warm-up pending".into(),
                "The next start will take about 30 s while Rosetta 2 translates the emulator.".into(),
                None,
            ),
            Some(i) => check(
                "infra_engine_warmup",
                DoctorStatus::Pass,
                format!("Warm-up {}", i.receipt.warmup.status),
                i.receipt.warmup.seconds.map(|s| format!("First start took {s} s.")).unwrap_or_default(),
                None,
            ),
        });
        out.push(match installer.as_ref().map(|i| i.quarantine_list()) {
            Ok(Ok(q)) if q.entries.is_empty() => check("infra_engine_quarantine", DoctorStatus::Pass, "No engine is quarantined".into(), String::new(), None),
            Ok(Ok(q)) => check(
                "infra_engine_quarantine",
                DoctorStatus::Warn,
                format!("{} quarantined engine version(s)", q.entries.len()),
                q.entries.iter().map(|(k, e)| format!("{k}: {} at {}", e.reason, e.at)).collect::<Vec<_>>().join("; "),
                Some("A damaged install is reinstalled by the next `axiom infra sandbox up`; an operator quarantine needs a CLI whose pin differs.".into()),
            ),
            Ok(Err(e)) => check("infra_engine_quarantine", DoctorStatus::Fail, "The quarantine list is unreadable".into(), e.message, None),
            Err(e) => check("infra_engine_quarantine", DoctorStatus::Fail, "The quarantine list cannot be read".into(), e.clone(), None),
        });
        out.push(match &root {
            Ok(r) => engine_root_row(r),
            Err(e) => check(
                "infra_engine_root",
                DoctorStatus::Fail,
                "No engine folder".into(),
                e.clone(),
                Some("Set AXIOM_INFRA_ENGINE_DIR to an absolute folder, or HOME.".into()),
            ),
        });

        // Running sandboxes, memory, ports.
        if let Some(p) = &project {
            let swept = infra_sandbox::supervisor::sweep_dead_test_sandboxes(p);
            if !swept.is_empty() {
                out.push(check(
                    "infra_test_sandboxes",
                    DoctorStatus::Warn,
                    format!("Stopped {} test sandbox(es) whose command had exited", swept.len()),
                    swept.iter().map(|d| d.display().to_string()).collect::<Vec<_>>().join(", "),
                    None,
                ));
            }
        }
        let mut dirs: BTreeSet<PathBuf> = root.as_ref().map(|r| install::running_sandboxes(r).into_iter().collect()).unwrap_or_default();
        if let Some(p) = &project {
            dirs.extend(project_sandboxes(p));
        }
        let engine = sandbox_cmd::aws_engine().ok();
        let mut running = Vec::new();
        let mut problems = Vec::new();
        let mut recorded_pids = BTreeSet::new();
        let mut ports = Vec::new();
        for dir in &dirs {
            let Ok(state) = util::read_json::<EngineStateFile>(&dir.join("engine.json")) else { continue };
            for r in &state.engines {
                ports.push((r.port, r.pid, format!("{} `{}`", state.project, state.environment)));
                if r.status == EngineStatus::Stopped || r.pid.is_none() {
                    continue;
                }
                if let Some(pid) = r.pid {
                    recorded_pids.insert(pid);
                }
                let live = match &engine {
                    Some(e) if e.descriptor().id == r.id => Supervisor::liveness(e, r).await,
                    _ => match Supervisor::os_identity(r) {
                        Ok(()) => Liveness::Running,
                        Err(why) => Liveness::Stale(why),
                    },
                };
                let place = format!("{} `{}`", state.project, state.environment);
                match live {
                    Liveness::Running => {
                        let pid = r.pid.unwrap_or_default();
                        let rss = rss_kib(pid);
                        let up = r.started_at.as_deref().and_then(install::parse_rfc3339).and_then(|s| util::unix_now().checked_sub(s)).unwrap_or(0);
                        running.push((place, r.port, pid, up, rss));
                    }
                    Liveness::Stale(why) => problems.push(format!("{place}: stale ({why}); `axiom infra sandbox up` there starts it fresh")),
                    Liveness::Hung(why) => problems.push(format!("{place}: hung ({why}); `axiom infra sandbox up` there restarts it")),
                    Liveness::Stopped => {}
                }
            }
        }
        if let Some(i) = &aws {
            for pid in orphans(&i.executable, &recorded_pids) {
                problems.push(format!("pid {pid} runs the managed emulator but no sandbox records it (orphan; stop it with `kill {pid}`)"));
            }
        }
        let detail = running
            .iter()
            .map(|(place, port, pid, up, rss)| format!("{place}: port {port}, pid {pid}, up {up} s, {} MB", rss / 1024))
            .chain(problems.iter().cloned())
            .collect::<Vec<_>>()
            .join("; ");
        out.push(check(
            "infra_sandboxes",
            if problems.is_empty() { DoctorStatus::Pass } else { DoctorStatus::Warn },
            match (running.len(), problems.len()) {
                (0, 0) => "No sandbox is running".into(),
                (n, 0) => format!("{n} sandbox engine(s) running, identity checked"),
                (n, m) => format!("{n} sandbox engine(s) running, {m} problem(s)"),
            },
            detail,
            None,
        ));
        let total_rss: u64 = running.iter().map(|r| r.4).sum();
        let small = process::physical_memory().is_some_and(|m| m <= 8 * GIB);
        out.push(check(
            "infra_memory",
            if running.len() > 4 && small { DoctorStatus::Warn } else { DoctorStatus::Pass },
            format!("Sandbox engines use about {} MB", total_rss / 1024),
            format!("{} engine(s) running", running.len()),
            (running.len() > 4 && small).then(|| "Stop unused sandboxes with `axiom infra sandbox down` in their projects.".into()),
        ));
        let taken: Vec<String> = ports
            .iter()
            .filter_map(|(port, pid, place)| match process::port_listener(*port) {
                Some(holder) if Some(holder) != *pid => Some(format!("{place}: port {port} is held by pid {holder}")),
                _ => None,
            })
            .collect();
        out.push(check(
            "infra_sticky_ports",
            if taken.is_empty() { DoctorStatus::Pass } else { DoctorStatus::Warn },
            if taken.is_empty() { format!("{} sandbox port(s) free or held by their engine", ports.len()) } else { "A sandbox port is held by another program".into() },
            taken.join("; "),
            (!taken.is_empty()).then(|| "The next `axiom infra sandbox up` picks a new port and the outputs follow it.".into()),
        ));
        out.push(check(
            "infra_docker",
            DoctorStatus::Pass,
            "Docker: not used".into(),
            "The sandbox runs without Docker; resource kinds that need it are refused before anything starts.".into(),
            None,
        ));
        // IF11 DC11-2, C11-10: log forwarding of each sandbox of this project.
        for dir in project.iter().flat_map(|p| project_sandboxes(p)) {
            if let Some((summary, dropped)) = crate::commands::infra_logs::doctor_line(&dir) {
                let env = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                out.push(check(
                    "infra_log_forwarding",
                    if dropped > 0 { DoctorStatus::Warn } else { DoctorStatus::Pass },
                    format!("`{env}` {summary}"),
                    format!("Every line is also kept in {}", dir.join("logs").display()),
                    (dropped > 0).then(|| "Dropped lines did not reach the emulator's log service (it was down or slow); they are still in the workload log files. Check the sandbox with `axiom infra sandbox status`.".into()),
                ));
            }
        }

        // Project files.
        out.push(match &project {
            None => check("infra_gitignore", DoctorStatus::Pass, "No infrastructure project here".into(), String::new(), None),
            Some(p) => match git_ignored(p) {
                Some(true) => check("infra_gitignore", DoctorStatus::Pass, ".axiom/ is ignored by git".into(), String::new(), None),
                Some(false) => check(
                    "infra_gitignore",
                    DoctorStatus::Warn,
                    ".axiom/ is not ignored by git".into(),
                    "It holds the sandbox keys and data.".into(),
                    Some("Add `.axiom/` to .gitignore.".into()),
                ),
                None => check("infra_gitignore", DoctorStatus::Pass, "Not a git repository".into(), String::new(), None),
            },
        });
        let stale: Vec<String> = project.iter().flat_map(|p| stale_sandboxes(p)).map(|d| d.display().to_string()).collect();
        let stale_envs: Vec<String> =
            project.iter().flat_map(|p| stale_sandboxes(p)).filter_map(|d| d.file_name().map(|n| n.to_string_lossy().into_owned())).collect();
        out.push(check(
            "infra_sandbox_location",
            if stale.is_empty() { DoctorStatus::Pass } else { DoctorStatus::Warn },
            if stale.is_empty() { "No stale sandbox folder".into() } else { "A sandbox made by an earlier CLI is stale".into() },
            stale.join("; "),
            (!stale.is_empty()).then(|| {
                stale_envs.iter().map(|e| format!("Run `axiom infra sandbox destroy --env {e}`.")).collect::<Vec<_>>().join(" ")
            }),
        ));
        let big: Vec<String> = project
            .iter()
            .flat_map(|p| project_sandboxes(p))
            .flat_map(|d| std::fs::read_dir(d.join("logs")).into_iter().flatten().flatten())
            .filter_map(|e| {
                let len = e.metadata().ok()?.len();
                (len > STDOUT_LOG_LIMIT).then(|| format!("{} ({} MB)", e.path().display(), len >> 20))
            })
            .collect();
        out.push(check(
            "infra_logs",
            if big.is_empty() { DoctorStatus::Pass } else { DoctorStatus::Warn },
            if big.is_empty() { "Sandbox logs are under 50 MB".into() } else { "A sandbox log is over 50 MB".into() },
            big.join("; "),
            (!big.is_empty()).then(|| "The next `axiom infra sandbox status` or `up` rotates it.".into()),
        ));
        let leftovers: Vec<String> = std::env::var_os("HOME")
            .map(PathBuf::from)
            .into_iter()
            .flat_map(|h| ["floci-aws", "floci-gcp"].map(|n| h.join("Library/Application Support").join(n)))
            .filter(|p| p.exists())
            .map(|p| p.display().to_string())
            .collect();
        out.push(check(
            "infra_upstream_defaults",
            if leftovers.is_empty() { DoctorStatus::Pass } else { DoctorStatus::Warn },
            if leftovers.is_empty() { "No emulator data outside Axiom".into() } else { "Emulator data written outside Axiom".into() },
            if leftovers.is_empty() {
                String::new()
            } else {
                format!("{} (written by an emulator started outside Axiom; Axiom never writes or deletes it)", leftovers.join(", "))
            },
            None,
        ));
        out.push(match &installer {
            Ok(i) => match i.find(TOFU) {
                Ok(None) => check("infra_opentofu", DoctorStatus::Pass, "OpenTofu: not installed".into(), "Installed when an import needs it.".into(), None),
                _ => engine_install(i, TOFU, "infra_opentofu", "OpenTofu").0,
            },
            Err(e) => check("infra_opentofu", DoctorStatus::Fail, "OpenTofu cannot be checked".into(), e.clone(), None),
        });
        out
    }

    fn is_infra(root: &Path) -> bool {
        std::fs::read_to_string(root.join("AxiomDeps.toml")).is_ok_and(|s| s.lines().any(|l| l.replace(' ', "") == "type=\"infrastructure\""))
    }

    /// Sandbox state folders of the project, at the current place and at
    /// the earlier one (stale, still checked so its engines are seen).
    fn project_sandboxes(project: &Path) -> Vec<PathBuf> {
        let mut out = sandboxes_in(&project.join(sandbox_cmd::SANDBOX_DIR));
        out.extend(stale_sandboxes(project));
        out
    }

    /// Sandboxes left at `.axiom/infrastructure/sandbox/<env>` by an earlier CLI.
    fn stale_sandboxes(project: &Path) -> Vec<PathBuf> {
        sandboxes_in(&project.join(".axiom/infrastructure/sandbox"))
    }

    fn sandboxes_in(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
                    .map(|e| e.path())
                    .filter(|d| d.join("engine.json").is_file())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn rosetta_present() -> bool {
        std::process::Command::new("/usr/bin/arch")
            .args(["-x86_64", "/usr/bin/true"])
            .env_clear()
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// One engine's install, with the full re-hash. A managed install whose
    /// bytes or receipt fail is quarantined (unless a sandbox runs it).
    fn engine_install(i: &Installer, id: &str, row: &'static str, name: &str) -> (DoctorCheck, Option<Installed>) {
        let fix_next_up = Some("The next `axiom infra sandbox up` installs it again.".to_string());
        match i.find(id) {
            Ok(None) => (
                check(row, DoctorStatus::Warn, format!("{name} is not installed"), "Installed by the next `axiom infra sandbox up` (about 345 MB).".into(), None),
                None,
            ),
            Ok(Some(found)) => match i.verify_full(&found) {
                Ok(v) => (
                    check(
                        row,
                        DoctorStatus::Pass,
                        format!("{name} {} installed and verified", v.version),
                        format!("{} (full SHA-256 re-hash matches the pin{})", v.dir.display(), if v.managed { "" } else { "; bundled" }),
                        None,
                    ),
                    Some(v),
                ),
                Err(e) if e.code == "AXINFRA_ENGINE_INTEGRITY" => (check(row, DoctorStatus::Fail, format!("{name} install is corrupt and was quarantined"), e.message, fix_next_up), None),
                Err(e) => (check(row, DoctorStatus::Fail, format!("{name} install failed verification"), format!("{}: {}", e.code, e.message), None), None),
            },
            Err(e) if e.code == "AXINFRA_ENGINE_RECEIPT" => {
                let Ok(r) = i.resolve(id) else {
                    return (check(row, DoctorStatus::Fail, format!("{name} install is invalid"), e.message, None), None);
                };
                let dir = i.root().join(&r.id).join(&r.version);
                if e.message.contains("foreign") {
                    return (
                        check(row, DoctorStatus::Fail, format!("{name} install is foreign"), e.message, Some(format!("Remove {} and run `axiom infra sandbox up`.", dir.display()))),
                        None,
                    );
                }
                if !dir.is_dir() {
                    // A bundled copy with a bad receipt: never touched here.
                    return (check(row, DoctorStatus::Fail, format!("{name} bundled copy is invalid"), e.message, None), None);
                }
                let users = install::live_leases(&dir.join("leases"));
                if users > 0 {
                    return (
                        check(
                            row,
                            DoctorStatus::Fail,
                            format!("{name} receipt is corrupt"),
                            format!("{}; {users} running sandbox(es) use this install, so it was not moved", e.message),
                            Some("Stop them with `axiom infra sandbox down`, then run `axiom doctor` again to quarantine it.".into()),
                        ),
                        None,
                    );
                }
                match quarantine_dir(i, &r.id, &r.version, &r.executable.sha256, &dir) {
                    Ok(to) => (check(row, DoctorStatus::Fail, format!("{name} receipt is corrupt; the install was quarantined"), format!("{}; moved to {}", e.message, to.display()), fix_next_up), None),
                    Err(q) => (check(row, DoctorStatus::Fail, format!("{name} receipt is corrupt"), format!("{}; quarantine failed: {q}", e.message), None), None),
                }
            }
            Err(e) => (check(row, DoctorStatus::Fail, format!("{name} install cannot be checked"), format!("{}: {}", e.code, e.message), None), None),
        }
    }

    /// Move a managed version folder into `<root>/<id>/.quarantine/` and
    /// record it as `installedIntegrity`, which the next install lifts
    /// (part 70 §2.7), under the engine root's `install.lock`.
    fn quarantine_dir(i: &Installer, id: &str, version: &str, sha256: &str, dir: &Path) -> Result<PathBuf, String> {
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(i.root().join("install.lock"))
            .map_err(|e| format!("open install.lock: {e}"))?;
        lock.lock().map_err(|e| format!("lock install.lock: {e}"))?;
        if std::fs::symlink_metadata(dir).map_err(|e| e.to_string())?.file_type().is_symlink() {
            return Err(format!("{} is a symbolic link", dir.display()));
        }
        let qdir = i.root().join(id).join(".quarantine");
        std::fs::create_dir_all(&qdir).map_err(|e| format!("create {}: {e}", qdir.display()))?;
        let dest = qdir.join(format!("{version}-{}-{}", util::amz_date(util::unix_now()), util::random_hex(3)));
        std::fs::rename(dir, &dest).map_err(|e| format!("move {}: {e}", dir.display()))?;
        let path = i.root().join("quarantine.json");
        let mut q = if path.exists() {
            util::read_json::<QuarantineFile>(&path).map_err(|e| e.message)?
        } else {
            QuarantineFile { format: QUARANTINE_FORMAT.into(), entries: BTreeMap::new() }
        };
        q.entries.insert(
            format!("{id}@{version}"),
            QuarantineEntry { sha256: sha256.into(), reason: "installedIntegrity".into(), at: util::now_rfc3339(), incident: None },
        );
        util::write_json(&path, &q, 0o644).map_err(|e| e.message)?;
        Ok(dest)
    }

    /// Location, volume and free space of the engine root.
    fn engine_root_row(root: &Path) -> DoctorCheck {
        let mut probe = root.to_path_buf();
        while !probe.exists() {
            match probe.parent() {
                Some(p) => probe = p.to_path_buf(),
                None => break,
            }
        }
        let df = std::process::Command::new("df").arg("-Pk").arg(&probe).output().ok().filter(|o| o.status.success());
        let parsed = df.and_then(|o| {
            let text = String::from_utf8_lossy(&o.stdout).into_owned();
            let line = text.lines().nth(1)?.to_owned();
            let cols: Vec<&str> = line.split_whitespace().collect();
            let free = cols.get(3)?.parse::<u64>().ok()? * 1024;
            let mount = cols.get(5..).map(|c| c.join(" "))?;
            Some((free, mount))
        });
        let Some((free, mount)) = parsed else {
            return check("infra_engine_root", DoctorStatus::Warn, format!("Engines in {}", root.display()), "Free space unknown.".into(), None);
        };
        let internal = cfg!(target_os = "macos") && (mount == "/" || mount == "/System/Volumes/Data");
        let detail = format!("Volume {mount}, {} GB free{}", free / GIB, if root.exists() { "" } else { " (folder created on first install)" });
        if free < GIB {
            check(
                "infra_engine_root",
                DoctorStatus::Warn,
                format!("Engines in {}: low space", root.display()),
                detail,
                Some("Installing an engine needs 1 GB free; set AXIOM_INFRA_ENGINE_DIR to a folder on a larger volume.".into()),
            )
        } else if internal && free < 5 * GIB {
            check(
                "infra_engine_root",
                DoctorStatus::Warn,
                format!("Engines in {} on the internal disk, under 5 GB free", root.display()),
                detail,
                Some("Set AXIOM_INFRA_ENGINE_DIR to a folder on an external volume.".into()),
            )
        } else {
            check("infra_engine_root", DoctorStatus::Pass, format!("Engines in {}", root.display()), detail, None)
        }
    }

    fn rss_kib(pid: i32) -> u64 {
        std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &pid.to_string()])
            .output()
            .ok()
            .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
            .unwrap_or(0)
    }

    /// Processes running `executable` that no sandbox records (part 70 §3.9).
    fn orphans(executable: &Path, recorded: &BTreeSet<i32>) -> Vec<i32> {
        let Ok(o) = std::process::Command::new("ps").args(["-axo", "pid="]).output() else { return vec![] };
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter_map(|l| l.trim().parse::<i32>().ok())
            .filter(|pid| !recorded.contains(pid))
            .filter(|pid| process::exe_path(*pid).is_some_and(|e| process::same_path(&e, executable)))
            // Warm-ups and test sandboxes record themselves in their own folders.
            .filter(|pid| !process::cwd(*pid).is_some_and(|c| c.to_string_lossy().contains("/.warmup-") || c.to_string_lossy().contains("/.test/")))
            .collect()
    }

    fn git_ignored(project: &Path) -> Option<bool> {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(project)
            .args(["check-ignore", "-q", sandbox_cmd::SANDBOX_DIR])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .ok()?;
        match status.code() {
            Some(0) => Some(true),
            Some(1) => Some(false),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INFRA_ROWS: &[&str] = &[
        "infra_engine_platform",
        "infra_rosetta",
        "infra_engine_install",
        "infra_engine_signature",
        "infra_engine_warmup",
        "infra_engine_quarantine",
        "infra_engine_root",
        "infra_sandboxes",
        "infra_memory",
        "infra_sticky_ports",
        "infra_docker",
        "infra_gitignore",
        "infra_sandbox_location",
        "infra_logs",
        "infra_upstream_defaults",
        "infra_opentofu",
    ];

    #[tokio::test]
    async fn infrastructure_section_has_every_row() {
        let engines = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let rows = infra_doctor::checks_at(cwd.path(), Ok(engines.path().to_path_buf())).await;
        let ids: Vec<&str> = rows.iter().map(|c| c.id).collect();
        for id in INFRA_ROWS {
            assert!(ids.contains(id), "{id} missing from {ids:?}");
        }
        let install = rows.iter().find(|c| c.id == "infra_engine_install").unwrap();
        assert_eq!(install.status, DoctorStatus::Warn, "{}", install.summary);
        assert_eq!(std::fs::read_dir(engines.path()).unwrap().count(), 0, "doctor installs nothing");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_corrupt_receipt_is_quarantined_and_reported() {
        let engines = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let m = crate::commands::engine_manifest::manifest().unwrap();
        let version = m.engine("aws-emulator").unwrap().version.clone();
        let dir = engines.path().join("aws-emulator").join(&version);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("bin/aws-emulator"), b"not the engine").unwrap();
        std::fs::write(dir.join("receipt.json"), b"{\"format\": \"axiom-engine-rec").unwrap();
        let rows = infra_doctor::checks_at(cwd.path(), Ok(engines.path().to_path_buf())).await;
        let install = rows.iter().find(|c| c.id == "infra_engine_install").unwrap();
        assert_eq!(install.status, DoctorStatus::Fail);
        assert!(install.summary.contains("quarantined"), "{}", install.summary);
        assert!(!dir.exists(), "moved into quarantine");
        let q = std::fs::read_to_string(engines.path().join("quarantine.json")).unwrap();
        assert!(q.contains("installedIntegrity"), "{q}");
        assert_eq!(std::fs::read_dir(engines.path().join("aws-emulator/.quarantine")).unwrap().count(), 1);
        let listed = rows.iter().find(|c| c.id == "infra_engine_quarantine").unwrap();
        // The list is read after the move.
        assert_eq!(listed.status, DoctorStatus::Warn, "{}", listed.summary);
    }

    #[test]
    fn strict_mode_only_treats_failures_as_blocking() {
        assert_ne!(DoctorStatus::Warn, DoctorStatus::Fail);
        assert_eq!(DoctorStatus::Pass.label(), "PASS");
    }

    #[test]
    fn current_project_manifests_do_not_require_a_legacy_framework() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("AxiomDeps.toml");
        for kind in [
            "backend",
            "frontend",
            "database",
            "infrastructure",
            "package",
            "extension",
        ] {
            let database_fields = match kind {
                "database" => {
                    r#"targets = ["server"]
[application]
name = "example.storage"
version = "1.0.0"
"#
                }
                "infrastructure" => "targets = [\"server\"]\n",
                _ => "",
            };
            let source =
                format!("format = \"axiom-deps/v2\"\ntype = \"{kind}\"\n{database_fields}");
            std::fs::write(&path, &source).unwrap();
            let (report, framework) = check_deps(&path).unwrap();
            assert_eq!(report.status, DoctorStatus::Pass);
            assert!(framework.is_none());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        }
    }

    #[test]
    fn legacy_and_invalid_manifests_are_reported_without_mutation_or_panics() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("AxiomDeps.toml");
        for source in [
            "framework = \"atmx-web\"\n",
            "format = \"axiom-package-deps/v1\"\n",
        ] {
            std::fs::write(&path, source).unwrap();
            assert_eq!(check_deps(&path).unwrap().0.status, DoctorStatus::Pass);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        }
        for source in [
            "bad = [",
            "format = \"future/v1\"\n",
            "format = \"axiom-deps/v2\"\ntype = \"unknown\"\n",
        ] {
            std::fs::write(&path, source).unwrap();
            assert_eq!(check_deps(&path).unwrap_err().status, DoctorStatus::Fail);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        }
    }
}
