# Infrastructure acceptance fixtures

Read by `../acceptance.py`. Nothing here holds a secret, an account id or a
real project name.

| Path | What it is |
| --- | --- |
| `projects/infrastructure-shop/` | The shop example, copied from the examples repository (`infrastructure-shop/`, commit `23e14f0`), committed files only. |
| `projects/infrastructure-terraform-first/` | The terraform-first example from the same commit, with its committed, sanitised Terraform evidence. |
| `projects/security-public-bucket/` | A publicly readable bucket with a protected live environment. AXSEC-201 must fire. |
| `expected.json` | Contract, package and plan digests for the shop and terraform-first. The plan digest leaves out `compilerIdentity`, which changes with every CLI build. |
| `goldens/shop-build.json`, `goldens/terraform-first-build.json` | `infra check --json` and `infra build --json`, with the work folder written as `<root>`. |
| `goldens/shop-diff-infra.txt` | `axiom diff plan-before.json plan-after.json --format infra` in the shop's `review/`. |
| `goldens/shop-security.json`, `goldens/security-public-bucket.json` | `axiom security check . --json`. |
| `goldens/terraform-first-import-report.json` | `axiom infra import report --json`, without `evidenceState`. |

**Evidence age.** The terraform-first evidence was captured on 10 Dec 2026.
After 30 days the CLI adds an `AIN448` warning (aged evidence). The script
drops `AIN448` and `evidenceState` before comparing, and reports them
separately. Any other change still fails.

**When the examples change**, copy them again and check them with
`acceptance.py --examples <examples checkout>`, which fails on any difference.

**When a CLI legitimately changes an output** (a new rule-set version, or a
plan field), rewrite the fixtures and review the diff before committing it:

```sh
python3 validation/infrastructure/acceptance.py --binary <axiom> --update-fixtures
git diff validation/infrastructure/fixtures
```
