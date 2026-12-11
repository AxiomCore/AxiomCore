# GitHub event fixtures (IF14 `axiom infra ci run`)

Trimmed GitHub Actions event payloads (the file `GITHUB_EVENT_PATH` names).
The event name is not in the payload: pass it with `--event-name` (as
`GITHUB_EVENT_NAME` does in Actions).

| File | `--event-name` | Expected step |
| --- | --- | --- |
| opened.json | pull_request | apply `pr-7` |
| synchronize.json | pull_request | apply `pr-7` (same comment updated) |
| closed-merged.json | pull_request | destroy `pr-7` |
| closed-unmerged.json | pull_request | destroy `pr-7` |
| fork.json | pull_request | plan only, no OIDC |
| pull_request_target.json | pull_request_target | refused |
| schedule.json | schedule | instance sweep |
| workflow_dispatch.json | workflow_dispatch | plan only (`inputs.instance`) |
| push-default.json | push | plan of `--push-env` only |
