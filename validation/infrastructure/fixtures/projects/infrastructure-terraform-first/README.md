# Terraform first

**Status: Experimental.** Needs a CLI with the infrastructure commands.

A team that keeps its Terraform and extends it in Acore.

| Path | Holds |
| --- | --- |
| `terraform/platform/` | The team's existing Terraform root (GCP): a bucket, a secret, a service account with a bucket grant, and a Pub/Sub topic. Synthetic, with placeholder values. |
| `infra/` | The infrastructure project. It reads the root with `amends`, promotes the bucket and the secret to Acore kinds, adds a queue, and sends the bucket's new-object events to it. |
| `infra/.axiom/terraform/` | Committed, sanitised plan evidence and its lock. |
| `AxiomWorkspace.toml` | Marks the folder that holds both, so the compiler may read the root. |

Terraform stays the owner of what it declares (`ownership: reference`): Axiom
reads it and never writes to it.

## Offline checks

```sh
cd infra
axiom infra check                 # reads the source plus the pinned evidence
axiom infra build
axiom infra fmt --check
axiom infra import status         # fresh
axiom infra import report         # promoted / unpromoted / principal / grant
axiom security check .
```

`AIN475` warnings say the Google provider's schemas are not in the CLI's
catalog, so those resources are carried untyped; that is expected. After 30
days the evidence also gets the `AIN448` warning (aged). Neither fails a check.

## Refresh the evidence

In your own pipeline, with your own tool and credentials:

```sh
tofu -chdir=terraform/platform plan -var-file=example.tfvars -out plan.bin
tofu -chdir=terraform/platform show -json plan.bin > plan.json
cd infra
axiom infra import capture --from-json ../plan.json --kind plan \
  --tool opentofu --tool-version 1.13.11 --var-file ../terraform/platform/example.tfvars
```

`capture` withholds secrets before it writes anything and never copies
`plan.json`; commit `infra/.axiom/terraform/` and nothing else. The committed
evidence here was captured from a synthetic plan with the same resource
addresses, so it carries no real identifiers.
