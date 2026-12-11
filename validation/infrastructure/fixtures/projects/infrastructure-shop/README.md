# Infrastructure shop

**Status: Experimental.** Needs a CLI with the infrastructure commands.

A shop described as three sibling projects:

| Folder | Type | Holds |
| --- | --- | --- |
| `infra/` | infrastructure | A bucket, a queue fed by a topic, a collection, a secret, the PostgreSQL database and the `api` workload, on AWS. The comment at the top of `main.acore` says what changes for GCP; [`infrastructure-terraform-first`](../infrastructure-terraform-first) is a GCP project. |
| `backend/` | backend | Tasks in PostgreSQL, file uploads to the bucket, orders sent to the queue, and a payment call that uses the secret. It imports `infra` as a package and declares the bucket and queue with `from:`. |
| `database/` | database | The `app.tasks` table, its grants and row security. |

The environments are `dev` (emulated, runs on your machine), `staging` (live)
and `production` (live, protected). The live environments use placeholder
account and project values: replace them before any live use. No secret value
is in source; the sandbox gets one from `infra/seeds/`.

## Offline checks

```sh
cd infra
axiom infra check
axiom infra build
axiom infra fmt --check
axiom infra link --env production --dry-run   # the authority the backend needs, derived
axiom security check . --fail-on-warning      # Security Mode, expected clean

cd ../backend
axiom packages resolve
axiom check main.acore

cd ../review
axiom diff plan-before.json plan-after.json --format infra
```

`review/` holds two committed plans. `plan-after.json` was built from the
source with the change in `review/after.diff`: one new bucket, `invoices`, and
a longer visibility timeout on the `orders` queue. The diff shows both, keyed
by resource id. Plans record the compiler identity, so rebuilding them with
another CLI changes that field only.

## Run it on a sandbox

```sh
cd backend
export APP_PAYMENTS_ORIGIN="http://127.0.0.1:9"   # the payment provider (no suite calls it)
export APP_PAYMENTS_ALLOW_LOOPBACK="true"
export APP_PAYMENTS_IDEMPOTENCY_SUPPORTED="false"
axiom test main.acore --sandbox --env dev         # the suites in testConfig
```

`axiom test --sandbox` starts a sandbox of the emulated `dev` environment
(emulators, PostgreSQL, the seeds in `infra/seeds/`), runs the suites against
it and removes it afterwards. For a sandbox that stays up while you work, run
`axiom infra sandbox up` in `infra/`.
