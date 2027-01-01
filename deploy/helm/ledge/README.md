# ledge Helm chart

[ledge-rs](https://github.com/guarapiche-labs/ledge-rs) is Git-style version control for data lakes: branch, commit, diff and merge over object storage. This chart runs `ledge-server`, a stateless HTTP service (REST API, web UI, Prometheus metrics). All of its state lives in your bucket (S3, S3-compatible, or Azure Blob / ADLS Gen2), so there is no database or StatefulSet.

```sh
helm install ledge oci://ghcr.io/guarapiche-labs/charts/ledge \
  --set storage=s3://my-bucket/ledge \
  --set workloadIdentity.aws.roleArn=arn:aws:iam::123456789012:role/ledge \
  --set auth.oidc.issuers='{https://accounts.example.com}' --set auth.oidc.audience=ledge
```

The full guide is [docs/deploying.md](https://github.com/guarapiche-labs/ledge-rs/blob/main/docs/deploying.md). It covers prerequisites, workload identity on EKS and AKS, the first admin, roles, monitoring, integrity keys and signed commits. Lock the bucket down as described in [docs/securing-storage.md](https://github.com/guarapiche-labs/ledge-rs/blob/main/docs/securing-storage.md).

## Main values

`values.schema.json` validates every value, and `values.yaml` documents each one. The ones most installs set:

| Value | Default | |
| --- | --- | --- |
| `storage` | (required) | `s3://bucket/prefix` or `az://container/prefix` |
| `s3.endpoint`, `s3.region`, `s3.existingSecret` | AWS, `us-east-1`, none | S3-compatible stores; static keys only without workload identity |
| `azure.account`, `azure.existingSecret` | | Azure storage account |
| `workloadIdentity.aws.roleArn`, `workloadIdentity.azure.clientId` | | IRSA / EKS Pod Identity, Azure Workload Identity (only ledge-server's pods are federated) |
| `auth.mode` | `on` | `none` only for local experiments |
| `auth.oidc.issuers`, `auth.oidc.audience` | | Sign-in with your identity provider |
| `auth.bootstrapAdmin.existingSecret` | | The first admin's access key (`key-id`, `secret`) |
| `auth.defaultRole` | | Role every authenticated principal gets (`reader`, …) |
| `integrity.existingSecret` | | MAC key for principals, role bindings and the `_ledge/audit/` storage log (recommended) |
| `audit.*` | both sinks on | `audit.log` (stdout) and `audit.storage.*` (`flushSeconds: 5`, `sync: false`, `reads: true`, `trustedProxies: []`) |
| `signing.existingSecret` | | Ed25519 key that signs every commit (recommended) |
| `cacheMiB` | `128` | Shared cache for tree nodes and commits; keep it below `resources.limits.memory` |
| `mergeQueue.*` | 256 / 1M paths waiting, 30 s, batches of 32 or 100k paths | Merge queue limits (design 0019); refusals answer `503 concurrent-update` |
| `routing.enabled` | `true` | With several replicas, route each branch's merges to one replica (a headless `-peers` Service) |
| `replicaCount`, `autoscaling.*`, `podDisruptionBudget.*` | 2, off, `minAvailable: 1` | Replicas are interchangeable |
| `gc.*`, `fsck.*` | off | CronJobs for garbage collection and integrity checks |
| `gc.recoveryWindowDays` | `7` | Days a deleted branch or tag stays recoverable, in new repositories (0: not at all) |
| `monitoring.serviceMonitor`, `.prometheusRule`, `.dashboard` | off | Prometheus Operator resources and a Grafana dashboard |
| `ingress.*` | off | Expose the API and the web UI (`/ui`) |

## License

MIT OR Apache-2.0. ledge-rs is an independent, clean-room project; "lakeFS-compatible" describes behaviour only.
