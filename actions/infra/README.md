# Axiom infrastructure action

A composite GitHub Action for infrastructure review and per-pull-request
previews with the Axiom CLI (IF14, DC14-14 to DC14-19). All the logic is in
the CLI. The action:

1. installs a pinned CLI;
2. runs `axiom infra ci run`;
3. uploads the change set, cost report, comment and summary as a workflow
   artifact;
4. runs `axiom infra ci comment`.

| Event | Step |
| --- | --- |
| `pull_request` opened, reopened, synchronize | apply instance `pr-<n>` of `environment` |
| `pull_request` closed (merged or not) | destroy `pr-<n>`, then check nothing is left (by list) |
| `pull_request` from a fork | plan only: no cloud identity, no comment (the token is read-only); the comment goes in the job summary |
| any other pull-request event (such as `_target`) | refused by the CLI; the action also withholds the cloud identity |
| `schedule` | `instance sweep` of `environment` |
| `workflow_dispatch` | plan only (`instance`, else the event's `inputs.instance`) |
| `push` to the default branch | plan of `push-environment` only |

A template that uses Cloudflare is never applied from CI. Its runs are plan
only, and the comment says so.

## Permissions

```yaml
permissions:
  contents: read
  id-token: write       # the cloud identity (OIDC), exchanged by the CLI
  pull-requests: write  # the one review comment
  issues: write         # the comment is posted through the issues API
```

- **Cloud credentials.** They come only from the job's OIDC token (AWS web
  identity, GCP external account, Axiom Cloud token exchange). There is no
  secret to configure.
- **`GITHUB_TOKEN`.** The `github-token` input is given only to
  `ci comment`. The `ci run` step blanks and unsets `GITHUB_TOKEN` and
  `GH_TOKEN`, and the CLI withholds them from the engine as well.
- **Checkout.** Use `persist-credentials: false`, so that the token is not
  left in `.git/config`, where the engine runs.

## Inputs

| Input | Default | Meaning |
| --- | --- | --- |
| `environment` | | The instance template (`--env`). |
| `push-environment` | | The environment a push to the default branch plans. |
| `instance` | | The instance a `workflow_dispatch` run plans. |
| `working-directory` | `.` | The infrastructure project. |
| `version` | the pinned release | The exact CLI version (`x.y.z`). Anything else is refused. |
| `cli-path` | | Use an installed binary instead of downloading one. Its version must still match. |
| `comment` | `true` | Post or update the pull request's comment. |
| `github-token` | `github.token` | Used for the comment only. |
| `upload-artifact` | `true` | Upload the work folder as a workflow artifact. |
| `artifact-name` | `axiom-infra-ci` | Name of that artifact. |

**Outputs:**
- `summary`: path of `summary.json`;
- `comment`: path of `comment.md`.

## Examples

- [`examples/preview.yml`](examples/preview.yml): previews on pull requests.
  It uses the concurrency group `axiom-infra-<pr>` and never cancels a run
  in progress. The state lock is the real guard.
- [`examples/sweep.yml`](examples/sweep.yml): a nightly sweep of expired
  instances.

## Tests

`cli/tests/infra_ci_action.rs` (C14-13) covers:
- the structure checks and the snapshot (`UPDATE_SNAPSHOTS=1` rewrites it);
- the example workflows;
- a run of the action's steps for every fixture in
  `cli/tests/fixtures/github-events`, through a small composite runner
  against the real CLI (`ci run` as a dry run) and a loopback GitHub.

None of these tests needs `act`, Docker or GitHub.

Publishing this action (repository, Marketplace listing, tags) is an owner
release decision (L14-2). The examples refer to it by a placeholder commit.
