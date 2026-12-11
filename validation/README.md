# Local validation and release

Builds, checks and artifact uploads are owned by the local release cycle.
GitHub Actions is reserved for SDK publication; push, pull-request, scheduled
and release-tag CI jobs are disabled.

Run release operations from the sibling private `Axiom-release-plane` checkout:

```sh
just release containers
just release web
```

Useful repository checks:

```sh
python3 scripts/check-public-boundary.py
# CLI, docs and server acceptance run through the local release controller.
```

`former-github-actions/` preserves the previous command recipes for reference;
these files are outside GitHub's workflow directory and cannot start Actions.
Setup steps and GitHub expressions in those recipes are historical, not a
local execution interface. Use the commands above and the controller's operator guide. Native/editor acceptance on this Mac covers macOS ARM64;
Windows and other host-platform qualification must run on those platforms.
Upstream Lynx qualification remains available through the private controller's
qualification scripts when evaluating a new engine version.

The SDK publication workflow retained under `.github/workflows/` keeps its
existing repository identity, protected publication environment and OIDC trust.


## Database developer workflow acceptance

`database-dx-acceptance.py` executes the installed CLI against isolated SQLite files and a real terminal. It covers source/artifact run, version prompts/CI preparation, frozen multi-target promotion, history/comparison, drift/trust rejection, populated migration/rollback, exact adoption, concurrent apply, source journal recovery and the native SQL console. It never changes an existing project/database:

```sh
python3 validation/database-dx-acceptance.py --cli /path/to/axiom --report /path/to/acceptance.json
```

`database-dx.Dockerfile` packages a Linux native qualification environment with PostgreSQL 17/18. Run `database-dx-linux.py` after compiling the CLI with the maintainer-only `axiom-database/test-faults` feature to exercise real commit interruption. Standard builds do not expose crash controls. Artifact bundling is performed through `cli/scripts/bundle-database-runtime.py`, with qualified PostgreSQL prefixes and an optional matching web-host cache. These are maintainer tools; developers running the example do not invoke PostgreSQL tools or write JSON bindings.

### Database endpoint-handler acceptance

`database-dx-fullstack.py` also checks native update/delete, repeated deletion, browser deletion and persistence after reload on both supported engines. `database-handlers-acceptance.py` copies the three playground database projects to disposable directories, supplies disposable targets and seeds, and proves their downloaded handlers run natively with a working frontend and hidden generated state:

```sh
python3 validation/database-handlers-acceptance.py --cli /absolute/path/to/axiom --report /temporary/path/handlers.json
```

Maintainer PostgreSQL provisioning uses the qualified managed validator assets. Developers follow each example README and use Axiom commands with their connection URL. Neither suite targets user databases.

## Infrastructure release acceptance (Experimental)

`infrastructure/acceptance.py` checks a CLI binary against committed fixtures. The fixtures are copies of the examples repository's `infrastructure-shop` and `infrastructure-terraform-first`, plus expected digests and goldens. It covers `infra check` and `infra build` (the contract, package and plan digests), `diff --format infra`, Security Mode for infrastructure (clean on the shop; AXSEC-201 with a stable finding id on a public bucket) and `infra import report`. The offline stage needs only Python 3 and the binary. It uses no network, no credentials and no emulator, and removes cloud credential variables from every command it runs. It runs twice by default, each time in a fresh copy, and fails unless both runs give the same digest:

```sh
python3 validation/infrastructure/acceptance.py --binary /path/to/axiom --report /path/to/report.json
```

`--sandbox` adds a stage meant for Linux; other systems need `--sandbox-any-os`. The CLI installs the emulator and verifies it against its pins, into a fresh folder unless you pass `--engine-dir`. The stage then runs `infra sandbox up` and `infra apply` on the shop's emulated `dev` environment, reads a bucket back, and runs `infra destroy`, `sandbox down` and `sandbox destroy`. It fails if any process is left, or any file other than a retained database's data folder and the retired state record. Both of those stay inside the disposable project copy, which the script removes. `--examples <examples checkout>` fails when the copied projects differ from the examples repository. `--update-fixtures` rewrites the expected values from a binary; review that diff before you commit it. See `infrastructure/fixtures/README.md`.
