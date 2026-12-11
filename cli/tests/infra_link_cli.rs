//! IF2 unit CLILINK: the link step on disk (design contract §2.3, B6 native,
//! B9 server-deployment part, B10 refusal part, B17).
//!
//! Synthetic projects are made from the acore fixtures
//! `tests/fixtures/infrastructure/imports/valid/shop-full` (infrastructure,
//! with workload `api`) and `tests/fixtures/backend_infrastructure/valid/shop`
//! (a backend whose `files` and `orders` come from the infrastructure
//! package). Nothing here needs a database or the network: every refusal
//! under test happens before a database is touched.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BACKEND_MANIFEST: &str = "type = \"backend\"\ntargets = [\"server\"]\n\n[packages.infra]\nartifact = \"../infra/.axiom/contracts/infra.axiom\"\nname = \"shop.infra\"\nkind = \"infrastructure\"\nversion = \"1.0.0\"\n";

/// The shop-full workload binds `files`, `orders`, `sessions` and `avatars`
/// to infrastructure resources; `bind` takes hand-written resources that fit
/// the interface (one operation each is enough).
const SHOP_FULL_BACKEND: &str = include_str!("support/shop_full_backend.acore");

fn acore_fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../acore/tests/fixtures")
}

fn fixture(path: &str) -> String {
    let p = acore_fixtures().join(path);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

fn axiom(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    // Outside the project folders, so trees under test never include it.
    let home = dir.parent().unwrap().join(".home");
    std::fs::create_dir_all(&home).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_axiom-cli"));
    cmd.current_dir(dir)
        .args(args)
        .env("CI", "true")
        .env("HOME", &home)
        .env("NO_COLOR", "1")
        .env("AXIOM_TELEMETRY", "0")
        .env("AXIOM_NO_UPDATE_CHECK", "1")
        .env("AXIOM_CLOUD_URL", "http://invalid.invalid")
        .env_remove("DATABASE_URL");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

fn text(o: &Output) -> String {
    format!("status: {}\nstdout:\n{}\nstderr:\n{}", o.status, String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

struct Shop {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Shop {
    fn infra(&self) -> PathBuf {
        self.root.join("infra")
    }
    fn backend(&self) -> PathBuf {
        self.root.join("backend")
    }
    fn generated(&self) -> PathBuf {
        self.infra().join(".axiom/infrastructure")
    }

    /// `infra/` from an infrastructure source, `backend/` from a backend
    /// source, `database/` as an empty database project.
    fn new(infra_source: &str, backend_source: &str) -> Shop {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let infra = root.join("infra");
        let backend = root.join("backend");
        let database = root.join("database");
        for d in [&infra, &backend, &database] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(infra.join("AxiomDeps.toml"), fixture("infrastructure/imports/valid/shop-full/AxiomDeps.toml")).unwrap();
        std::fs::write(infra.join("main.acore"), infra_source).unwrap();
        std::fs::write(backend.join("AxiomDeps.toml"), BACKEND_MANIFEST).unwrap();
        std::fs::write(backend.join("main.acore"), backend_source).unwrap();
        std::fs::write(database.join("AxiomDeps.toml"), "type = \"database\"\ntargets = [\"server\"]\n").unwrap();
        Shop { _dir: dir, root }
    }

    fn shop_full() -> Shop {
        Shop::new(&fixture("infrastructure/imports/valid/shop-full/main.acore"), SHOP_FULL_BACKEND)
    }

    /// shop-full without its workload, and the backend fixture whose
    /// resources come from the package (`files` from `Buckets.uploads`).
    fn bucket_variant() -> Shop {
        let infra = fixture("infrastructure/imports/valid/shop-full/main.acore");
        let start = infra.find("workload api(").unwrap();
        let end = start + infra[start..].find("\n}\n").unwrap() + 3;
        let infra = format!("{}{}", &infra[..start], &infra[end..]);
        // The fixture's actions are native, which the development host
        // cannot run (AIN361); the same calls as a managed action.
        let backend = fixture("backend_infrastructure/valid/shop/main.acore");
        let backend = format!(
            "{}{}",
            &backend[..backend.find("action attach(").unwrap()],
            "action attach(kind: ActionKind.command, input: Models.Attach, output: Models.FileRef) {\n  errors(Failures.forbidden, Failures.invalidKey, Failures.preconditionFailed, Failures.throttled, Failures.tooLarge, Failures.unavailable)\n  managed {\n    let stored = await Resources.files.put(input: {key: Input.key, body: Input.body})\n    await Resources.orders.send(input: {body: {orderId: Input.orderId, file: stored.key}})\n    return {key: stored.key}\n  }\n}\n"
        );
        Shop::new(&infra, &backend)
    }

    /// The bucket variant plus a cache bound to the backend: the cloud
    /// cache families have no core in this server yet.
    fn cache_variant() -> Shop {
        let bucket = Shop::bucket_variant();
        let infra = std::fs::read_to_string(bucket.infra().join("main.acore")).unwrap();
        let backend = std::fs::read_to_string(bucket.backend().join("main.acore")).unwrap();
        let infra = format!("{infra}\ncache hot(memory: 1Gi)\n");
        let at = backend.find("resource orders(").unwrap();
        let backend = format!("{}resource hot(from: Infra.Caches.hot)\n{}", &backend[..at], &backend[at..]);
        Shop::new(&infra, &backend)
    }

    fn link(&self, args: &[&str]) -> Output {
        let mut all = vec!["infra", "link"];
        all.extend_from_slice(args);
        axiom(&self.infra(), &all, &[])
    }
}

/// Every file under `dir`, relative path → bytes.
fn tree(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    if !dir.exists() {
        return out;
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.insert(p.strip_prefix(dir).unwrap().display().to_string(), std::fs::read(&p).unwrap());
            }
        }
    }
    out
}

fn mode(p: &Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

// --------------------------------------------------------------------- B6

#[test]
fn b6_link_twice_is_byte_identical_and_owner_only() {
    let shop = Shop::shop_full();
    let first = shop.link(&["--env", "sandbox"]);
    assert!(first.status.success(), "{}", text(&first));
    let a = tree(&shop.generated());
    let dir = shop.generated().join("sandbox/api");
    for name in ["deployment.json", "link.json"] {
        assert!(a.contains_key(&format!("sandbox/api/{name}")), "{name} missing: {:?}", a.keys().collect::<Vec<_>>());
    }
    // Owner-only files and folders.
    for name in a.keys() {
        assert_eq!(mode(&shop.generated().join(name)), 0o600, "{name}");
    }
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&shop.generated().join("sandbox")), 0o700);

    let second = shop.link(&["--env", "sandbox"]);
    assert!(second.status.success(), "{}", text(&second));
    assert_eq!(a, tree(&shop.generated()), "second link differs");
    assert!(!String::from_utf8_lossy(&second.stderr).contains("AIN384"), "{}", text(&second));

    // Default environment (the single emulated one) and an explicit workload give the same bytes.
    let third = shop.link(&["--workload", "api"]);
    assert!(third.status.success(), "{}", text(&third));
    assert_eq!(a, tree(&shop.generated()));
}

#[test]
fn b6_reordered_sources_give_the_same_deployment() {
    let shop = Shop::shop_full();
    let first = shop.link(&["--env", "sandbox"]);
    assert!(first.status.success(), "{}", text(&first));
    let a = tree(&shop.generated());

    // The same project with its top-level resource declarations reversed
    // (the plan's resource order). The backend package lock is not reordered
    // here: the link step rewrites it, and the projects lock refuses unsorted
    // rows (AIN302), so neither is an order input.
    let other = Shop::shop_full();
    let source = fixture("infrastructure/imports/valid/shop-full/main.acore");
    let start = source.find("bucket uploads(").unwrap();
    let end = source.find("kind UploadPipeline").unwrap();
    let blocks: Vec<&str> = source[start..end].split("\n\n").filter(|b| !b.trim().is_empty()).collect();
    let mut reversed = blocks.clone();
    reversed.reverse();
    let reordered = format!("{}{}\n\n{}", &source[..start], reversed.join("\n\n").trim_end(), &source[end..]);
    assert_ne!(reordered, source);
    std::fs::write(other.infra().join("main.acore"), &reordered).unwrap();
    let out = other.link(&["--env", "sandbox"]);
    assert!(out.status.success(), "{}", text(&out));
    let b = tree(&other.generated());

    assert_eq!(a.keys().collect::<Vec<_>>(), b.keys().collect::<Vec<_>>());
    let mut link_files = 0;
    for (name, bytes) in &a {
        if name.ends_with("link.json") {
            // Lead ruling (INT2 F1): link.json records the plan file's
            // digest, which legitimately follows the plan's source order.
            // Everything else in it must be the same.
            let normal = |bytes: &[u8], root: &Path| {
                let text = String::from_utf8(bytes.to_vec()).unwrap().replace(&root.display().to_string(), "<root>");
                let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
                let digest = value["infrastructure"]["planSha256"].take();
                assert!(digest.is_string(), "{name}: no infrastructure.planSha256");
                (value, digest)
            };
            let (left, left_digest) = normal(bytes, &shop.root);
            let (right, right_digest) = normal(&b[name], &other.root);
            assert_eq!(left, right, "{name} differs beyond infrastructure.planSha256");
            assert_ne!(left_digest, right_digest, "{name}: the reordered plan should have another digest");
            link_files += 1;
            continue;
        }
        // deployment.json and secrets.toml are byte-identical.
        assert_eq!(bytes, &b[name], "{name} differs");
    }
    assert!(link_files > 0);
    assert!(a.keys().any(|n| n.ends_with("deployment.json")) && a.keys().any(|n| n.ends_with("secrets.toml")));
}

/// B6 native half (lead ruling INT2 (6)): the playground's
/// `preview::link_json`, given the same inputs `axiom infra link` read from
/// disk, returns the same file texts the CLI wrote.
#[test]
fn b6_preview_link_json_equals_the_native_link_for_the_shop() {
    let shop = Shop::shop_full();
    let out = shop.link(&["--env", "sandbox"]);
    assert!(out.status.success(), "{}", text(&out));
    let read = |p: PathBuf| std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    let json = |p: PathBuf| serde_json::from_slice::<serde_json::Value>(&read(p)).unwrap();
    let contracts = shop.infra().join(".axiom/contracts");
    let package = read(contracts.join("infra.axiom"));
    let contract = axiom_lib::infrastructure::contract::contract_from_package_value(&serde_json::from_slice(&package).unwrap()).unwrap();
    let backend_plan = json(shop.backend().join(".axiom/contracts/backend.server.json"));
    let lock = json(shop.backend().join(".axiom/AxiomPackages.lock"));
    let request = serde_json::json!({
        "format": acore::infrastructure::preview::LINK_REQUEST_FORMAT,
        "infrastructurePlan": json(contracts.join("infra.plan.json")),
        "contract": contract,
        "artifactSha256": axiom_lib::infrastructure::Sha256Digest::of(&package).to_hex(),
        "environment": "sandbox",
        "workload": "workload.api",
        "backend": {
            "alias": "backend",
            "contractSha256": backend_plan["contractSha256"],
            "plan": backend_plan,
            "contract": json(shop.backend().join(".axiom/contracts/backend.axiom")),
            "lockEntry": lock["packages"]["infra"],
        },
        // The sibling directory relative to the backend, as the CLI passes it;
        // the shop-full backend uses no storage, so no database contract.
        "siblings": [{"alias": "database", "directory": "../database"}],
        "target": "development",
        "approval": "auto",
    });
    let reply: serde_json::Value =
        serde_json::from_str(&acore::infrastructure::preview::link_json(&request.to_string())).unwrap();
    assert_eq!(reply["ok"], true, "{reply:#}");
    let dir = shop.generated().join("sandbox/api");
    let mut compared = 0;
    for (field, file) in [
        ("deployment", "deployment.json"),
        ("delivery", "delivery.json"),
        ("secrets", "secrets.toml"),
        ("outputs", "outputs.json"),
        ("record", "link.json"),
    ] {
        let on_disk = std::fs::read_to_string(dir.join(file)).ok();
        assert_eq!(reply[field].as_str(), on_disk.as_deref(), "{file}");
        compared += on_disk.is_some() as usize;
    }
    assert!(compared >= 3, "deployment.json, secrets.toml and link.json at least");
}

#[test]
fn dry_run_and_failures_write_nothing() {
    let shop = Shop::shop_full();
    // Nothing built yet: a dry run cannot compile the backend against a
    // package it may not write.
    let fresh = shop.link(&["--env", "sandbox", "--dry-run"]);
    assert!(!fresh.status.success());
    assert!(String::from_utf8_lossy(&fresh.stderr).contains("AIN302"), "{}", text(&fresh));
    assert!(!shop.infra().join(".axiom").exists());
    assert!(!shop.backend().join(".axiom").exists());

    // After a link, a dry run (also of the live environment) changes nothing.
    assert!(shop.link(&[]).status.success());
    let before = (tree(&shop.infra()), tree(&shop.backend()));
    for env in ["sandbox", "production"] {
        let dry = shop.link(&["--env", env, "--dry-run"]);
        assert!(dry.status.success(), "{}", text(&dry));
        assert!(String::from_utf8_lossy(&dry.stdout).contains("dry run"), "{}", text(&dry));
        assert_eq!((tree(&shop.infra()), tree(&shop.backend())), before, "--dry-run --env {env} wrote");
    }
    std::fs::remove_dir_all(shop.generated()).unwrap();

    let unknown = shop.link(&["--workload", "nope"]);
    assert!(!unknown.status.success());
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("AIN306"), "{}", text(&unknown));
    assert!(tree(&shop.generated()).is_empty());

    // A live environment with no live apply yet: nothing to link against.
    let live = shop.link(&["--env", "production"]);
    assert!(!live.status.success());
    assert!(String::from_utf8_lossy(&live.stderr).contains("AIN350"), "{}", text(&live));
    assert!(tree(&shop.generated()).is_empty());

    let undeclared = shop.link(&["--env", "staging"]);
    assert!(!undeclared.status.success());
    assert!(String::from_utf8_lossy(&undeclared.stderr).contains("AIN310"), "{}", text(&undeclared));
    assert!(tree(&shop.generated()).is_empty());
}

#[test]
fn hand_edit_of_a_generated_file_is_ain384_and_regenerated() {
    let shop = Shop::shop_full();
    assert!(shop.link(&[]).status.success());
    let deployment = shop.generated().join("sandbox/api/deployment.json");
    let original = std::fs::read(&deployment).unwrap();
    std::fs::write(&deployment, b"{}\n").unwrap();
    let out = shop.link(&[]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(String::from_utf8_lossy(&out.stderr).contains("AIN384"), "{}", text(&out));
    assert_eq!(std::fs::read(&deployment).unwrap(), original);
}

#[test]
fn json_output_lists_the_files() {
    let shop = Shop::shop_full();
    let out = shop.link(&["--json"]);
    assert!(out.status.success(), "{}", text(&out));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["dryRun"], false);
    assert_eq!(v["links"][0]["environment"], "sandbox");
    assert!(v["links"][0]["files"].as_array().unwrap().iter().any(|f| f.as_str().unwrap().ends_with("sandbox/api/deployment.json")));
}

// ------------------------------------------------------------------ lock

#[test]
fn infra_lock_pins_built_siblings_owner_only() {
    let shop = Shop::shop_full();
    // Nothing built yet: the backend has no artifact.
    let out = axiom(&shop.infra(), &["infra", "lock"], &[]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("AIN302"), "{}", text(&out));
    assert!(!shop.infra().join(".axiom/AxiomProjects.lock").exists());

    // The link builds the backend; the database project is still unbuilt.
    assert!(shop.link(&[]).status.success());
    let out = axiom(&shop.infra(), &["infra", "lock"], &[]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("database"), "{}", text(&out));
}

impl Shop {
    /// shop-full with only the backend sibling (no database project).
    fn backend_only() -> Shop {
        let shop = Shop::shop_full();
        std::fs::write(
            shop.infra().join("AxiomDeps.toml"),
            "type = \"infrastructure\"\ntargets = [\"server\"]\n\n[projects.backend]\npath = \"../backend\"\nkind = \"backend\"\n",
        )
        .unwrap();
        let source = fixture("infrastructure/imports/valid/shop-full/main.acore")
            .replace("sqlDatabase main(project: \"database\", engine: SqlEngine.postgres17)\n", "")
            .replace("  override sqlDatabase SqlDatabases.main(size: SqlSize.small, highAvailability: true)\n", "");
        std::fs::write(shop.infra().join("main.acore"), source).unwrap();
        shop
    }
}

#[test]
fn infra_lock_writes_the_backend_row() {
    // An infrastructure project with only the backend sibling.
    let shop = Shop::backend_only();
    let linked = shop.link(&[]);
    assert!(linked.status.success(), "{}", text(&linked));
    let out = axiom(&shop.infra(), &["infra", "lock", "--json"], &[]);
    assert!(out.status.success(), "{}", text(&out));
    let lock = shop.infra().join(".axiom/AxiomProjects.lock");
    assert_eq!(mode(&lock), 0o600);
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&lock).unwrap()).unwrap();
    assert_eq!(v["projects"][0]["alias"], "backend");
    assert_eq!(v["projects"][0]["artifact"], "../backend/.axiom/contracts/backend.axiom");
    let again = std::fs::read(&lock).unwrap();
    assert!(axiom(&shop.infra(), &["infra", "lock"], &[]).status.success());
    assert_eq!(std::fs::read(&lock).unwrap(), again, "lock is not deterministic");
}

#[test]
fn link_without_a_projects_lock_builds_from_source() {
    // Part 50 §5.2: a development link builds the siblings from source, so
    // a missing projects lock is not an error.
    let shop = Shop::backend_only();
    assert!(!shop.infra().join(".axiom/AxiomProjects.lock").exists());
    let out = shop.link(&[]);
    assert!(out.status.success(), "{}", text(&out));
    let out = shop.link(&["--dry-run"]);
    assert!(out.status.success(), "{}", text(&out));
}

#[test]
fn link_refuses_siblings_that_differ_from_the_projects_lock() {
    let shop = Shop::backend_only();
    assert!(shop.link(&[]).status.success());
    assert!(axiom(&shop.infra(), &["infra", "lock"], &[]).status.success());
    // Unchanged siblings: the link and its dry run pass the lock.
    let out = shop.link(&[]);
    assert!(out.status.success(), "{}", text(&out));
    let out = shop.link(&["--dry-run"]);
    assert!(out.status.success(), "{}", text(&out));
    let linked = tree(&shop.generated());

    // The backend changes after the lock: AIN302, and no link file changes.
    let main = shop.backend().join("main.acore");
    let source = std::fs::read_to_string(&main).unwrap();
    std::fs::write(&main, source.replace("model Ack { ok: Bool }", "model Ack { ok: Bool }\nmodel Note { text: String }")).unwrap();
    for args in [&[][..], &["--dry-run"][..]] {
        let out = shop.link(args);
        assert!(!out.status.success(), "{args:?}: {}", text(&out));
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("AIN302") && err.contains("project `backend` changed") && err.contains("axiom infra lock"), "{args:?}: {}", text(&out));
    }
    assert_eq!(tree(&shop.generated()), linked, "a refused link wrote files");

    // Locking again accepts the new backend.
    assert!(axiom(&shop.infra(), &["infra", "lock"], &[]).status.success());
    let out = shop.link(&[]);
    assert!(out.status.success(), "{}", text(&out));
}

#[test]
fn link_refuses_a_projects_lock_that_does_not_match_the_manifest() {
    let shop = Shop::backend_only();
    assert!(shop.link(&[]).status.success());
    assert!(axiom(&shop.infra(), &["infra", "lock"], &[]).status.success());
    let lock = shop.infra().join(".axiom/AxiomProjects.lock");
    // A row for a project the manifest no longer declares.
    let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&lock).unwrap()).unwrap();
    let mut extra = v["projects"][0].clone();
    extra["alias"] = "zzz".into();
    extra["artifact"] = "../zzz/.axiom/contracts/backend.axiom".into();
    v["projects"].as_array_mut().unwrap().push(extra);
    // Compact, sorted keys: still canonical (JCS) bytes.
    std::fs::write(&lock, serde_json::to_vec(&v).unwrap()).unwrap();
    let out = shop.link(&[]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("AIN302") && err.contains("zzz"), "{}", text(&out));

    // Bytes that are not a projects lock.
    std::fs::write(&lock, b"{}").unwrap();
    let out = shop.link(&[]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("AIN302"), "{}", text(&out));
}

// ---------------------------------------------------- server deployment

#[test]
fn b17_hosted_deployment_of_the_bucket_variant_is_ain372_and_writes_nothing() {
    let shop = Shop::bucket_variant();
    // Build the infrastructure package and the backend through the
    // development link, then remove its files.
    let dev = shop.link(&[]);
    assert!(dev.status.success(), "{}", text(&dev));
    std::fs::remove_dir_all(shop.generated()).unwrap();

    let out = axiom(
        &shop.backend(),
        &["server", "deployment", ".axiom/contracts/backend.axiom", ".axiom/contracts/backend.server.json", "--target", "hosted"],
        &[],
    );
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("AIN372") && err.contains("files"), "{}", text(&out));
    assert!(tree(&shop.generated()).is_empty(), "{:?}", tree(&shop.generated()).keys().collect::<Vec<_>>());
}

#[test]
fn server_deployment_of_an_infra_backend_links_and_refuses_output() {
    let shop = Shop::bucket_variant();
    assert!(shop.link(&[]).status.success());
    let linked = tree(&shop.generated());

    let refused = axiom(
        &shop.backend(),
        &["server", "deployment", ".axiom/contracts/backend.axiom", ".axiom/contracts/backend.server.json", "--output", "d.json"],
        &[],
    );
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("drop --output"), "{}", text(&refused));
    assert!(!shop.backend().join("d.json").exists());

    std::fs::remove_dir_all(shop.generated()).unwrap();
    let out = axiom(
        &shop.backend(),
        &["server", "deployment", ".axiom/contracts/backend.axiom", ".axiom/contracts/backend.server.json", "--environment", "sandbox"],
        &[],
    );
    assert!(out.status.success(), "{}", text(&out));
    assert!(String::from_utf8_lossy(&out.stdout).contains("sandbox/_dev/deployment.json"), "{}", text(&out));
    assert_eq!(tree(&shop.generated()), linked, "server deployment differs from infra link");
}

#[test]
fn server_deployment_of_a_copied_infra_backend_is_refused_with_no_placeholder() {
    // The contract and plan copied out of their backend project: the link
    // step cannot be found from them, and the hand-written path must not
    // write a `reviewRequired` binding for `files` (DC2-7).
    let shop = Shop::bucket_variant();
    assert!(shop.link(&[]).status.success());
    let elsewhere = tempfile::tempdir().unwrap();
    let copy = elsewhere.path().join("copied");
    std::fs::create_dir_all(&copy).unwrap();
    for f in ["backend.axiom", "backend.server.json"] {
        std::fs::copy(shop.backend().join(".axiom/contracts").join(f), copy.join(f)).unwrap();
    }
    let out = axiom(&copy, &["server", "deployment", "backend.axiom", "backend.server.json", "--output", "d.json", "--static-key"], &[]);
    assert!(!out.status.success(), "{}", text(&out));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("AIN301") && err.contains("files") && err.contains("link step"), "{}", text(&out));
    assert!(!copy.join("d.json").exists());
}

#[test]
fn b9_server_deployment_without_infrastructure_keeps_the_hand_written_path() {
    let dir = tempfile::tempdir().unwrap();
    let root = &dir.path().join("plain");
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(root.join("AxiomDeps.toml"), "type = \"backend\"\ntargets = [\"server\"]\n").unwrap();
    std::fs::write(
        root.join("main.acore"),
        "project(id: \"plain.backend\", version: \"1.0.0\")\nmodel Greeting { text: String }\naction hello(kind: ActionKind.query, input: Models.Greeting, output: Models.Greeting) {\n  managed {\n    return Input\n  }\n}\nendpoint hello(method: POST, path: \"/hello\") {\n  request { body(\"text\", type: String) }\n  handle(action: Actions.hello, input: {text: Input.body.text})\n  response(type: Models.Greeting)\n}\n",
    )
    .unwrap();
    let built = axiom(root, &["build", "main.acore", "--out", "backend.axiom"], &[]);
    assert!(built.status.success(), "{}", text(&built));
    let missing = axiom(root, &["server", "deployment", "backend.axiom", "backend.server.json"], &[]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("--output"), "{}", text(&missing));
    let out = axiom(root, &["server", "deployment", "backend.axiom", "backend.server.json", "--output", "deployment.json"], &[]);
    assert!(out.status.success(), "{}", text(&out));
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(root.join("deployment.json")).unwrap()).unwrap();
    assert!(v["planSha256"].is_string(), "{v}");
    assert!(!root.join(".axiom/infrastructure").exists());
}

// ------------------------------------------------------------ axiom run

#[test]
fn b10_run_refuses_a_cache_the_development_host_cannot_serve_before_start() {
    // The bucket and the queue have cores in the development host now
    // (no AIN362 for them). A bound cache has none, and the sandbox cannot
    // realise one either: `axiom run` refuses it before start, naming only
    // the cache. (AIN362 itself: `development_host_tests` in infra_link.rs.)
    let shop = Shop::cache_variant();
    // DATABASE_URL points nowhere: the refusal must come before any database work.
    let out = axiom(
        &shop.backend(),
        &["run", "main.acore", "--port", "1"],
        &[("DATABASE_URL", "postgres://nobody@invalid.invalid/none")],
    );
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("cache.hot"), "{}", text(&out));
    assert!(err.contains("AXINFRA_SANDBOX_CLASS") || err.contains("AIN362"), "{}", text(&out));
    assert!(!err.contains("awsS3") && !err.contains("awsSqs"), "{}", text(&out));
    assert!(!err.contains("invalid.invalid"), "{}", text(&out));
    assert!(tree(&shop.generated()).is_empty());
}

#[test]
fn live_environment_refusals_write_nothing() {
    // `axiom infra link --env <live>` with no live apply refuses before the
    // infrastructure build is written.
    let shop = Shop::shop_full();
    let live = shop.link(&["--env", "production"]);
    assert!(!live.status.success());
    assert!(String::from_utf8_lossy(&live.stderr).contains("AIN350"), "{}", text(&live));
    assert!(!shop.infra().join(".axiom").exists(), "{:?}", tree(&shop.infra()).keys().collect::<Vec<_>>());
    assert!(!shop.backend().join(".axiom").exists());
    // `axiom run --env <live>` is refused for good (AIN231).
    let shop = Shop::bucket_variant();
    let out = axiom(&shop.backend(), &["run", "main.acore", "--env", "production", "--port", "1"], &[]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("AIN231"), "{}", text(&out));
    assert!(!shop.infra().join(".axiom").exists(), "{:?}", tree(&shop.infra()).keys().collect::<Vec<_>>());
    assert!(!shop.backend().join(".axiom").exists());
}

#[test]
fn run_env_alias_names_the_environment() {
    let shop = Shop::bucket_variant();
    let out = axiom(&shop.backend(), &["run", "main.acore", "--env", "staging", "--port", "1"], &[]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("AIN310"), "{}", text(&out));
    let out = axiom(&shop.backend(), &["run", "main.acore", "--env", "production", "--port", "1"], &[]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("AIN231"), "{}", text(&out));
}

/// C8-19 (fake apply): a live link writes the workload's files from the
/// outputs and the approved authority a live apply left; a backend change
/// that asks for more than was approved is `AIN350`, and nothing is written.
#[test]
fn c8_19_live_link_uses_the_applied_authority() {
    use axiom_lib::infrastructure::Plan;
    let shop = Shop::shop_full();
    assert!(shop.link(&[]).status.success());
    // The request a live link would make, from a dry run.
    let dry = shop.link(&["--env", "production", "--dry-run", "--json"]);
    assert!(dry.status.success(), "{}", text(&dry));
    let doc: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
    let record = &doc["links"][0]["record"];
    let workload = record["workload"].as_str().unwrap().to_owned();
    let grants: Vec<String> = record["authorityRequest"]["grants"].as_array().unwrap().iter().map(|g| g.as_str().unwrap().to_owned()).collect();
    assert!(!grants.is_empty(), "{record}");
    let cloud: Vec<serde_json::Value> = record["cloudGrants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| serde_json::json!({"grant": c["grant"], "provider": c["provider"], "action": c["action"], "logicalTarget": c["logicalTarget"]}))
        .collect();
    let mut plan = Plan::from_canonical_bytes(&std::fs::read(shop.infra().join(".axiom/contracts/infra.plan.json")).unwrap()).unwrap();
    plan.normalize();
    // What `axiom infra apply --env production` writes: the outputs, with
    // every attribute the backend's adapters read, and the approved set.
    write_shop_outputs(&shop.infra(), "production", axiom_lib::infrastructure::Mode::Live, "acme-uploads");
    {
        use axiom_lib::infrastructure::outputs::{AttributeValue, Outputs};
        use axiom_lib::infrastructure::TypedValue;
        let path = shop.generated().join("production/outputs.json");
        let mut o = Outputs::from_canonical_bytes(&std::fs::read(&path).unwrap()).unwrap();
        let mut wanted: Vec<(String, String)> = record["configuration"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| Some((c["source"]["resource"].as_str()?.to_owned(), c["source"]["attribute"].as_str()?.to_owned())))
            .collect();
        wanted.sort();
        wanted.dedup();
        o.attributes = wanted.into_iter().map(|(resource, attribute)| AttributeValue { value: TypedValue::String(format!("live-{resource}-{attribute}")), resource, attribute }).collect();
        std::fs::write(&path, o.to_canonical_bytes().unwrap()).unwrap();
    }
    let approved = |grants: &[String]| {
        serde_json::json!({
            "format": "axiom-infrastructure-approved/v1",
            "namespace": plan.namespace,
            "environment": "production",
            "state": {"lineage": "3f2b8c1e-9a4d-4e6f-8b2a-1c3d5e7f9a0b", "serial": "1"},
            "approvedAuthority": [{
                "workload": workload, "grants": grants, "cloudGrants": cloud, "method": "hash",
                "changeSha256": "a".repeat(64), "approvedBy": "approver:alice", "approvedAt": "2026-12-09T10:00:00Z"
            }]
        })
        .to_string()
    };
    let env_dir = shop.generated().join("production");
    std::fs::write(env_dir.join("approved.json"), approved(&grants)).unwrap();
    let live = shop.link(&["--env", "production", "--json"]);
    assert!(live.status.success(), "{}", text(&live));
    let doc: serde_json::Value = serde_json::from_slice(&live.stdout).unwrap();
    let files: Vec<String> = doc["links"][0]["files"].as_array().unwrap().iter().map(|f| f.as_str().unwrap().to_owned()).collect();
    assert!(files.iter().any(|f| f.ends_with("deployment.json")) && files.iter().any(|f| f.ends_with("link.json")), "{files:?}");
    assert_eq!(doc["links"][0]["record"]["approval"]["method"], "hash", "{doc}");
    for f in &files {
        assert!(Path::new(f).starts_with(&env_dir), "{f}");
    }
    // The backend now asks for a grant that was not approved.
    std::fs::write(env_dir.join("approved.json"), approved(&grants[1..])).unwrap();
    let before = tree(&env_dir);
    let widened = shop.link(&["--env", "production"]);
    assert!(!widened.status.success());
    assert!(String::from_utf8_lossy(&widened.stderr).contains("AIN350"), "{}", text(&widened));
    assert_eq!(tree(&env_dir), before, "a refused live link writes nothing");
}

// ----------------------------------------------- frontend --env (B12, D2)

/// The public `uploadsBucket` output of the built shop-full plan, written
/// as `outputs.json` for `environment`, applied from the built plan.
fn write_shop_outputs(infra: &Path, environment: &str, mode: axiom_lib::infrastructure::Mode, value: &str) {
    use axiom_lib::infrastructure::outputs::{OutputValue, Outputs, StateSerialRef};
    use axiom_lib::infrastructure::{Dec, OutputType, Plan, TypedValue, OUTPUTS_FORMAT};
    let mut plan = Plan::from_canonical_bytes(&std::fs::read(infra.join(".axiom/contracts/infra.plan.json")).unwrap()).unwrap();
    plan.normalize();
    let outputs = Outputs {
        format: OUTPUTS_FORMAT.into(),
        namespace: plan.namespace.clone(),
        environment: environment.into(),
        instance: None,
        mode,
        plan_sha256: plan.sha256().unwrap(),
        state: StateSerialRef { lineage: "3f2b8c1e-9a4d-4e6f-8b2a-1c3d5e7f9a0b".into(), serial: Dec(1) },
        outputs: vec![OutputValue { name: "uploadsBucket".into(), ty: OutputType::String, value: TypedValue::String(value.into()) }],
        attributes: vec![],
    };
    let dir = infra.join(".axiom/infrastructure").join(environment);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("outputs.json"), outputs.to_canonical_bytes().unwrap()).unwrap();
}

/// `web/`: a frontend whose contract `shop` takes its base URL from
/// `infra.uploadsBucket`, with a development UI lock that says so.
fn shop_frontend(shop: &Shop) -> PathBuf {
    let web = shop.root.join("web");
    std::fs::create_dir_all(web.join(".axiom")).unwrap();
    std::fs::write(
        web.join("AxiomDeps.toml"),
        "type = \"frontend\"\ntargets = [\"web\"]\n\n[contracts.shop]\nartifact = \"../backend/.axiom/contracts/backend.axiom\"\nbaseUrlFrom = \"infra.uploadsBucket\"\n\n[infrastructure.infra]\nproject = \"../infra\"\n",
    )
    .unwrap();
    std::fs::write(web.join("main.acore"), "module shop.web\n").unwrap();
    let lock = serde_json::json!({
        "format": axiom_lib::ui_contract::UI_LOCK_FORMAT,
        "contracts": {"shop": {
            "artifact": "../backend/.axiom/contracts/backend.axiom",
            "artifactSha256": "0".repeat(64),
            "projectId": "shop.backend",
            "projectVersion": "1.0.0",
            "minRuntimeVersion": 1,
            "baseUrlFrom": "infra.uploadsBucket",
            "audience": "public",
            "operations": [],
        }},
    });
    std::fs::write(web.join(".axiom/axiom.ui.lock.json"), serde_json::to_vec(&lock).unwrap()).unwrap();
    web
}

#[test]
fn b12_frontend_build_env_reaches_the_wiring() {
    use axiom_lib::infrastructure::Mode;
    let shop = Shop::shop_full();
    let built = axiom(&shop.infra(), &["build", "main.acore"], &[]);
    assert!(built.status.success(), "{}", text(&built));
    write_shop_outputs(&shop.infra(), "sandbox", Mode::Emulated, "http://127.0.0.1:8787");
    write_shop_outputs(&shop.infra(), "production", Mode::Live, "http://uploads.shop.example");
    let web = shop_frontend(&shop);
    let lock = ".axiom/axiom.ui.lock.json";
    // `ui build` refuses the helper's non-loopback cloud URL before anything else.
    let cloud = [("AXIOM_CLOUD_URL", "http://127.0.0.1:9")];
    let refused = |args: &[&str], code: &str| {
        let out = axiom(&web, args, &cloud);
        assert!(!out.status.success(), "{args:?}: {}", text(&out));
        assert!(String::from_utf8_lossy(&out.stderr).contains(code), "{args:?} wants {code}: {}", text(&out));
        assert!(!web.join(".axiom/contracts").exists(), "{args:?} wrote a contract");
        assert!(!web.join("dist").exists(), "{args:?} wrote an application");
    };
    // `axiom build` and `axiom ui build` make the same check before anything else.
    for build in [&["build", "main.acore", "--lock", lock][..], &["ui", "build", "main.acore", "--target", "web"][..]] {
        let with = |extra: &[&'static str]| [build, extra].concat();
        refused(&with(&["--env", "staging"]), "AIN310");
        refused(&with(&["--env", "production"]), "AIN392");
        refused(&with(&["--env", "production", "--instance", "pr7"]), "AIN311");
        // The emulated environment's http://127.0.0.1 URL passes the wiring;
        // the build then fails for its own reasons (no real UI source here).
        let out = axiom(&web, &with(&["--env", "sandbox"]), &cloud);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!err.contains("AIN310") && !err.contains("AIN392") && !err.contains("AIN311"), "{build:?}: {}", text(&out));
    }
    // --instance needs --env (clap), and non-frontend builds refuse --env.
    let out = axiom(&web, &["ui", "build", "main.acore", "--instance", "pr7"], &cloud);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    let out = axiom(&shop.infra(), &["build", "main.acore", "--env", "sandbox"], &[]);
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("frontend-only"), "{}", text(&out));
}

// --------------------------------- axiom run --env keeps database flags

fn shop_db(fixture: &str) -> Shop {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/infrastructure").join(fixture);
    for project in ["infra", "backend", "database"] {
        std::fs::create_dir_all(root.join(project)).unwrap();
        for entry in std::fs::read_dir(source.join(project)).unwrap() {
            let p = entry.unwrap().path();
            std::fs::copy(&p, root.join(project).join(p.file_name().unwrap())).unwrap();
        }
    }
    Shop { _dir: dir, root }
}

#[test]
fn run_env_passes_database_flags_to_the_development_database() {
    // Only a sqlDatabase (on aws, realised by the local driver): `axiom run`
    // needs no emulator. Since IF4 it applies the environment first, so
    // without flags the storage would use the environment's local server;
    // explicit database flags still win.
    let shop = shop_db("shop-db-local");
    assert!(axiom(&shop.infra(), &["build", "main.acore"], &[]).status.success());
    let with = axiom(
        &shop.backend(),
        &[
            "run",
            "main.acore",
            "--env",
            "sandbox",
            "--port",
            "1",
            "--database-url",
            "postgres://nobody@127.0.0.1:9/none",
            "--non-interactive",
            "--allow-security-changes",
            "--allow-data-dependent",
        ],
        &[("PGPASSWORD", "not-a-secret")],
    );
    // Whatever happens, no local server is left behind.
    let down = axiom(&shop.infra(), &["infra", "sandbox", "down", "--env", "sandbox"], &[]);
    assert!(down.status.success(), "{}", text(&down));
    assert!(!with.status.success(), "{}", text(&with));
    let err = String::from_utf8_lossy(&with.stderr);
    // --database-url and the policy flags reach the development database:
    // the run fails connecting to the named (closed) port. On a machine
    // without PostgreSQL 17 the local driver refuses first.
    assert!(
        (err.contains("PostgreSQL connection failed") && !err.contains("supply --database-url")) || err.contains("LocalPostgresUnavailable"),
        "{}",
        text(&with)
    );
    // The connection URL (which may hold a password) is never printed.
    assert!(!err.contains("nobody@"), "{}", text(&with));
}

// ---------------------------------------------------- hosted egress (IF15 HS-11)

/// A loopback Axiom Cloud that knows one project (`shop`) and answers the sandbox status of
/// environment `sandbox` with `sandbox` (`None`: the environment has no hosted sandbox).
/// Records each request line.
struct FakeCloud {
    url: String,
    seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl FakeCloud {
    fn start(sandbox: Option<serde_json::Value>) -> FakeCloud {
        use std::io::{Read, Write};
        use std::sync::atomic::Ordering;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (log, done) = (seen.clone(), stop.clone());
        let worker = std::thread::spawn(move || {
            while !done.load(Ordering::SeqCst) {
                let mut s = match listener.accept() {
                    Ok((s, _)) => s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                        continue;
                    }
                    Err(e) => panic!("{e}"),
                };
                s.set_nonblocking(false).unwrap();
                s.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
                let mut head = Vec::new();
                let mut b = [0];
                while !head.ends_with(b"\r\n\r\n") && s.read_exact(&mut b).is_ok() {
                    head.push(b[0]);
                }
                let line = String::from_utf8_lossy(&head).lines().next().unwrap_or("").to_owned();
                log.lock().unwrap().push(line.clone());
                let path = line.split(' ').nth(1).unwrap_or("");
                let (status, body) = match path {
                    "/api/v1/projects" => (
                        "200 OK",
                        serde_json::json!([{"id": "p-1", "name": "shop", "slug": "shop", "visibility": "private", "created_at": "2026-12-10T00:00:00Z", "updated_at": "2026-12-10T00:00:00Z"}]).to_string(),
                    ),
                    "/api/v1/projects/shop/infrastructure/environments/sandbox/sandbox" => match &sandbox {
                        Some(v) => ("200 OK", v.to_string()),
                        None => ("404 Not Found", r#"{"code":"AXINFRA_SANDBOX_NOT_FOUND","category":"notFound","message":"No hosted sandbox","retryable":false}"#.to_owned()),
                    },
                    _ => ("404 Not Found", r#"{"code":"AXINFRA_API_NOT_FOUND","category":"notFound","message":"No such route","retryable":false}"#.to_owned()),
                };
                let _ = write!(s, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
        });
        FakeCloud { url, seen, stop, worker: Some(worker) }
    }
}

impl Drop for FakeCloud {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

const SANDBOX_HOST: &str = "sbx-0123456789abcdef0123456789abcdef.sbx.example.test";

fn sandbox_view(status: &str) -> serde_json::Value {
    serde_json::json!({
        "id": "s-1", "environment": "sandbox", "instanceId": "sbx-0123456789abcdef0123456789abcdef", "status": status,
        "endpoint": format!("https://{SANDBOX_HOST}"), "revision": 1, "requestedAt": "2026-12-10T00:00:00Z"
    })
}

/// shop-full without its SQL database (a hosted sandbox serves cloud resources only), signed in
/// to `cloud` with the infrastructure folder linked to project `shop`.
fn hosted_shop(cloud: &str) -> (Shop, Vec<(String, String)>) {
    let infra: String = fixture("infrastructure/imports/valid/shop-full/main.acore").lines().filter(|l| !l.contains("sqlDatabase")).map(|l| format!("{l}\n")).collect();
    let shop = Shop::new(&infra, SHOP_FULL_BACKEND);
    let profile = shop.root.join(".profile");
    std::fs::create_dir_all(&profile).unwrap();
    let auth = serde_json::json!({"access_token": "fake-session", "refresh_token": "fake-refresh", "projects": {shop.infra().to_string_lossy(): "shop"}});
    std::fs::write(profile.join("auth.json"), auth.to_string()).unwrap();
    let p = profile.to_string_lossy().into_owned();
    let env = vec![("AXIOM_CLOUD_URL".into(), cloud.to_owned()), ("HOME".into(), p.clone()), ("AXIOM_LOCAL_PROFILE_DIR".into(), p)];
    (shop, env)
}

fn hosted_link(shop: &Shop, env: &[(String, String)]) -> Output {
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    axiom(&shop.infra(), &["infra", "link", "--env", "sandbox", "--target", "hosted", "--json"], &env)
}

/// F5: with the environment's hosted sandbox live, a hosted link succeeds; its bindings go
/// through the sandbox gateway, attested as the workload (`deployment.json` `egressHosts`).
#[test]
fn hosted_link_goes_through_the_live_hosted_sandbox() {
    for status in ["ready", "resetting"] {
        let cloud = FakeCloud::start(Some(sandbox_view(status)));
        let (shop, env) = hosted_shop(&cloud.url);
        let out = hosted_link(&shop, &env);
        assert!(out.status.success(), "{status}: {}", text(&out));
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let link = &v["links"][0];
        assert_eq!(link["workload"], "workload.api", "{v}");
        assert_eq!(link["egressHosts"], serde_json::json!([{"host": SANDBOX_HOST, "kind": "infraSandbox", "workload": "api"}]), "{v}");
        let dir = PathBuf::from(link["directory"].as_str().unwrap());
        let deployment: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("deployment.json")).unwrap()).unwrap();
        assert_eq!(deployment["egressHosts"], link["egressHosts"]);
        // Only the project list and the status were asked; no credential was fetched.
        let seen = cloud.seen.lock().unwrap().clone();
        assert!(seen.iter().any(|l| l.starts_with("GET /api/v1/projects/shop/infrastructure/environments/sandbox/sandbox ")), "{seen:?}");
        assert!(!seen.iter().any(|l| l.contains("credentials")), "{seen:?}");
    }
}

/// Without a live hosted sandbox (none, or a failed one), or without Cloud, the hosted
/// bindings stay `AIN372` with the `sandbox up --cloud` note, and nothing is written.
#[test]
fn hosted_link_without_a_live_sandbox_stays_ain372() {
    for (case, sandbox) in [("none", None), ("failed", Some(sandbox_view("failed")))] {
        let cloud = FakeCloud::start(sandbox);
        let (shop, env) = hosted_shop(&cloud.url);
        let out = hosted_link(&shop, &env);
        assert!(!out.status.success(), "{case}: {}", text(&out));
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("AIN372") && err.contains("sandbox up --cloud"), "{case}: {}", text(&out));
        assert!(!err.contains("could not ask Axiom Cloud"), "{case}: {}", text(&out));
        assert!(tree(&shop.generated()).is_empty(), "{case}: {:?}", tree(&shop.generated()).keys().collect::<Vec<_>>());
    }
    // Not signed in: the link says why it could not ask, and keeps the refusal.
    let (shop, mut env) = hosted_shop("http://127.0.0.1:9");
    std::fs::remove_file(shop.root.join(".profile/auth.json")).unwrap();
    env.retain(|(k, _)| k != "AXIOM_CLOUD_URL");
    let out = hosted_link(&shop, &env);
    assert!(!out.status.success(), "{}", text(&out));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("could not ask Axiom Cloud") && err.contains("AIN372"), "{}", text(&out));
    // The development target never asks Cloud.
    let cloud = FakeCloud::start(Some(sandbox_view("ready")));
    let (shop, env) = hosted_shop(&cloud.url);
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let out = axiom(&shop.infra(), &["infra", "link", "--env", "sandbox", "--json"], &env);
    assert!(out.status.success(), "{}", text(&out));
    assert!(cloud.seen.lock().unwrap().is_empty(), "{:?}", cloud.seen.lock().unwrap());
}

// ------------------------------------------------ DRV-IAM-01 put conditions

/// shop-full's backend reduced to one managed action that writes `files`
/// (bound to `bucket.uploads`) only if absent; the other bound resources
/// are declared and never called.
pub const DRV_IAM_BACKEND: &str = r#"project(id: "shop.backend", version: "1.0.0")
use infrastructure Infra from "infra"

model Upload { key: String body: Bytes }
model FileRef { key: String }
model ObjectDelete { key: String ifVersion: String? }
model ItemKey { pk: String sk: String? }
model ItemDelete { key: Models.ItemKey ifVersion: String? }
model Order { orderId: String }
model OrderSend { body: Models.Order attributes: Map<String, String>? deduplicationId: String? }
model OrderSent { messageId: String }

resource files(from: Infra.Buckets.uploads)
resource avatars(lifetime: ProviderLifetime.application) {
  operation delete(input: Models.ObjectDelete, output: Void, effect: EffectKind.delete)
}
resource sessions(lifetime: ProviderLifetime.application) {
  operation delete(input: Models.ItemDelete, output: Void, effect: EffectKind.delete)
}
resource orders(lifetime: ProviderLifetime.application) {
  operation send(input: Models.OrderSend, output: Models.OrderSent, effect: EffectKind.publish)
}

action upload(kind: ActionKind.command, input: Models.Upload, output: Models.FileRef) {
  errors(Failures.forbidden, Failures.invalidKey, Failures.preconditionFailed, Failures.throttled, Failures.tooLarge, Failures.unavailable)
  managed {
    let stored = await Resources.files.put(input: {key: Input.key, body: Input.body, condition: {ifAbsent: true}})
    return {key: stored.key}
  }
}
"#;

/// shop-full's infrastructure without `bind(resource: "files")`: the
/// DRV-IAM backend imports `files` with `from:`, which a bind would
/// contradict (AIN325).
pub fn drv_iam_infra() -> String {
    let infra = fixture("infrastructure/imports/valid/shop-full/main.acore");
    let without = infra.replace("  bind(resource: \"files\", to: Buckets.uploads)\n", "");
    assert_ne!(without, infra, "shop-full no longer binds files");
    without
}

/// DRV-IAM-01 through the CLI: the compiler's call site reaches the link
/// record (`authorityRequest.putConditions`), whose cloud grants are what
/// `infra plan`/`apply` hand the engine (`WorkloadAuthority::from_link`):
/// exactly PutObject plus the read-back pair on `bucket.uploads`, nothing
/// on any other bucket, no delete.
#[test]
fn drv_iam_01_link_carries_the_call_site_put_conditions() {
    let shop = Shop::new(&drv_iam_infra(), DRV_IAM_BACKEND);
    // --dry-run links what is already built (AIN302): link once first.
    let first = shop.link(&["--env", "sandbox"]);
    assert!(first.status.success(), "{}", text(&first));
    let dry = shop.link(&["--env", "sandbox", "--dry-run", "--json"]);
    assert!(dry.status.success(), "{}", text(&dry));
    let doc: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
    let record = &doc["links"][0]["record"];
    assert_eq!(record["workload"], "workload.api");
    assert_eq!(record["authorityRequest"]["grants"], serde_json::json!(["files.put"]));
    assert_eq!(record["authorityRequest"]["putConditions"], serde_json::json!({"files.put": "ifAbsentOnly"}));
    let cloud: Vec<(String, String)> = record["cloudGrants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["action"].as_str().unwrap().to_owned(), c["logicalTarget"].as_str().unwrap().to_owned()))
        .collect();
    assert_eq!(
        cloud,
        [
            ("s3:GetObject".to_owned(), "bucket.uploads/*".to_owned()),
            ("s3:ListBucket".to_owned(), "bucket.uploads".to_owned()),
            ("s3:PutObject".to_owned(), "bucket.uploads/*".to_owned()),
        ]
    );
    let human = shop.link(&["--env", "sandbox", "--dry-run"]);
    assert!(human.status.success(), "{}", text(&human));
    assert!(String::from_utf8_lossy(&human.stdout).contains("put conditions: files.put (ifAbsentOnly)"), "{}", text(&human));
    // The written record carries it too.
    let bytes = std::fs::read(shop.generated().join("sandbox/api/link.json")).unwrap();
    let r = axiom_lib::infrastructure::link::LinkRecord::from_canonical_bytes(&bytes).unwrap();
    assert_eq!(r.authority_request.put_conditions.len(), 1);
    // Without the condition the put is an overwrite: PutObject only.
    let plain = Shop::new(
        &drv_iam_infra(),
        &DRV_IAM_BACKEND.replace(", condition: {ifAbsent: true}", ""),
    );
    let first = plain.link(&["--env", "sandbox"]);
    assert!(first.status.success(), "{}", text(&first));
    let dry = plain.link(&["--env", "sandbox", "--dry-run", "--json"]);
    assert!(dry.status.success(), "{}", text(&dry));
    let doc: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
    let record = &doc["links"][0]["record"];
    assert!(record["authorityRequest"].get("putConditions").is_none(), "{record}");
    let actions: Vec<&str> = record["cloudGrants"].as_array().unwrap().iter().map(|c| c["action"].as_str().unwrap()).collect();
    assert_eq!(actions, ["s3:PutObject"]);
}
