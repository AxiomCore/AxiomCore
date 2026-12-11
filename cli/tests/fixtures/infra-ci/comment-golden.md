<!-- axiom-infra:shop.infra:preview -->
<!-- axiom-infra-change:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef -->
### Infrastructure: `shop.infra` · `preview` · `pr-7`

Step: **apply** · change set `0123456789ab` · plan base: state serial 3

Applied (4 resource change(s)).

#### Resource changes

| Action | Resource | Changed | Risks |
| --- | --- | --- | --- |
| create | `bucket.uploads` |  |  |
| update | `queue.orders` | visibility |  |
| delete | `secret.old` |  | destroy |
| update | `bucket.site` | access | exposure |

1 resource(s) unchanged.

#### Authority

| Workload | Change | Grant | Cloud action | On |
| --- | --- | --- | --- | --- |
| `workload.api` | add | `files.put` | `s3:PutObject` | `bucket.uploads/*` |
| `workload.api` | add | `orders.send` |  |  |

Provider grants (known after apply):

| Resource | Change | Role | Service |
| --- | --- | --- | --- |
| `queue.orders` | keep | `sqs:SendMessage` | events.amazonaws.com |

#### Reachability

Reachability analysis is not available in this version; exposure risks are shown instead.

Exposure: `bucket.site`

#### Risks

| Class | Resource | Flag |
| --- | --- | --- |
| exposure | `bucket.site` | `--allow-exposure` |
| destroy | `secret.old` | `--allow-destroy` |

Needs: `--allow-destroy` `--allow-exposure`

#### Cost (estimate)

Monthly (USD, priced as its live equivalent): before 16.000000 → after 361.610000 (delta 345.610000).

| Resource | Status | Before | After | Delta |
| --- | --- | --- | --- | --- |
| `sqlDatabase.main` | priced | 0.000000 | 157.500000 | 157.500000 |
| `workload.api` | priced | 0.000000 | 140.160000 | 140.160000 |
| `network.$managed` | priced | 0.000000 | 32.850000 | 32.850000 |
| `cache.sessions` | priced | 14.600000 | 29.200000 | 14.600000 |
| `hostname.api` | priced | 0.000000 | 0.500000 | 0.500000 |
| `bucket.uploads` | priced | 0.000000 | 0.000000 | 0.000000 |
| `encryptionKey.data` | priced | 1.000000 | 1.000000 | 0.000000 |
| `queue.jobs` | priced | 0.000000 | 0.000000 | 0.000000 |
| `secret.apiKey` | priced | 0.400000 | 0.400000 | 0.000000 |

Excludes usage-based charges: apiCalls, backupStorage, egress, io, natDataProcessing, queries, requests, storage.

---
Instance 'preview~pr-7' expires at 2026-12-18T00:00:00Z.
