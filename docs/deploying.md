# Deploying ledge on Kubernetes

ledge-server is stateless: all state lives in object storage (an S3 bucket or an Azure Blob Storage container), so it runs as a plain Deployment. It needs no database and no StatefulSet. Design: [design note 0002](design/0002-service.md).

## 1. Prerequisites
- An S3 bucket (AWS S3, or an S3-compatible store with conditional writes such as RustFS; see [ADR 0004](adr/0004-metadata-in-object-storage.md)), **or** an Azure Blob Storage / ADLS Gen2 container (see [Azure (AKS)](#azure-aks-with-workload-identity) below).
- Credentials for that storage. Prefer [workload identity](#workload-identity) (IRSA, EKS Pod Identity, Azure workload identity). Otherwise use a Secret with `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` (S3) or `AZURE_STORAGE_ACCOUNT_KEY` (Azure).
- The bootstrap admin's access key, in a Secret you create yourself:
  ```sh
  kubectl create secret generic ledge-admin \
    --from-literal=key-id=LK$(head -c 12 /dev/urandom | base32 | tr -d '=' | head -c 18) \
    --from-literal=secret="$(head -c 30 /dev/urandom | base64)"
  ```

## 2. Install
```sh
helm install ledge oci://ghcr.io/guarapiche-labs/charts/ledge --version <x.y.z> \
  --set storage=s3://my-bucket/ledge \
  --set auth.bootstrapAdmin.existingSecret=ledge-admin \
  --set workloadIdentity.aws.roleArn=arn:aws:iam::123456789012:role/ledge
```
Until the first release, install from a checkout: `helm install ledge deploy/helm/ledge …`, with `image.tag=main` (or `sha-<commit>`).

**Common values:**

| Value | Default | |
| --- | --- | --- |
| `storage` | (required) | `s3://bucket/prefix` or `az://container/prefix` |
| `s3.endpoint`, `s3.allowHttp`, `s3.existingSecret` | AWS | For S3-compatible stores and static keys |
| `azure.account`, `azure.existingSecret` | none | Azure storage account name; optional account-key Secret |
| `workloadIdentity.aws.roleArn`, `workloadIdentity.azure.clientId`, `.tenantId` | none | [Workload identity](#workload-identity) for ledge-server's ServiceAccount |
| `auth.mode` | `on` | `none` is for local development only |
| `auth.oidc.issuers`, `auth.oidc.audience`, `auth.admins` | none | OIDC login; `admins` lists OIDC names with admin rights |
| `auth.bootstrapAdmin.existingSecret` | none | First admin; also the identity the GC CronJob uses |
| `replicaCount`, `autoscaling.*`, `podDisruptionBudget.*` | 2, off, minAvailable 1 | |
| `ingress.*` | off | Expose `/api/v1` |
| `gc.enabled`, `gc.repositories`, `gc.schedule`, `gc.grace` | off | Nightly garbage collection per repository |
| `fsck.enabled`, `fsck.repositories`, `fsck.schedule`, `fsck.sample` | off | Nightly integrity check per repository (below) |
| `mergeQueue.*` | 256 merges and 1,000,000 paths waiting per branch, 30 s, batches of 32 merges or 100,000 paths | [Merge queue](#merge-throughput) limits |
| `routing.enabled` | on (with more than one replica) | Route each branch's merges to one replica ([routing](#merge-throughput)) |

### Workload identity
Storage credentials should belong to **ledge-server's ServiceAccount only**: storage then only ever sees ledge's identity ([securing the storage](securing-storage.md)). The chart sets this up from `workloadIdentity.*`. It annotates the ServiceAccount it creates (named after the release: `ledge` for a release called `ledge`; `serviceAccount.name` overrides it) and, for Azure, labels ledge-server's pods for the webhook.

The GC and fsck CronJobs only call ledge-server's API, so they run under a **separate ServiceAccount** (`ledge-jobs` for a release called `ledge`) that is never federated. Their pods can't reach storage directly even if they're compromised. If you bring your own ServiceAccount (`serviceAccount.create=false`), annotate it yourself; the CronJobs then use it too.

In every case, restrict the cloud identity's trust to the one subject `system:serviceaccount:<namespace>:<serviceaccount>`.

**AWS: IRSA.** Create an IAM role with the permissions in [securing the storage](securing-storage.md#ledges-role-the-only-data-plane-identity), trusted by the cluster's OIDC provider for ledge's ServiceAccount only:
```json
{
  "Effect": "Allow",
  "Principal": {"Federated": "arn:aws:iam::ACCOUNT:oidc-provider/oidc.eks.REGION.amazonaws.com/id/CLUSTER"},
  "Action": "sts:AssumeRoleWithWebIdentity",
  "Condition": {"StringEquals": {
    "oidc.eks.REGION.amazonaws.com/id/CLUSTER:sub": "system:serviceaccount:ledge:ledge",
    "oidc.eks.REGION.amazonaws.com/id/CLUSTER:aud": "sts.amazonaws.com"
  }}
}
```
Then `--set workloadIdentity.aws.roleArn=arn:aws:iam::ACCOUNT:role/ledge`. Use `StringEquals` on `sub`, never `StringLike` with wildcards.

**AWS: EKS Pod Identity.** There are no chart values. Associate the role with the ServiceAccount, and the association is the restriction:
```sh
aws eks create-pod-identity-association --cluster-name CLUSTER --namespace ledge \
  --service-account ledge --role-arn arn:aws:iam::ACCOUNT:role/ledge
```
The role trusts `pods.eks.amazonaws.com` (`sts:AssumeRole`, `sts:TagSession`). To pin it further, add conditions on the session tags `aws:RequestTag/kubernetes-namespace` and `aws:RequestTag/kubernetes-service-account`.

**Azure: workload identity.** See the next section: `--set workloadIdentity.azure.clientId=<client id>`.

### Azure (AKS) with workload identity
ledge reads and writes Azure Blob Storage through the Blob API, so it works with plain storage accounts and with ADLS Gen2 (hierarchical namespace) accounts. Locations: `az://<container>/<prefix>`, or `abfss://<container>@<account>.dfs.core.windows.net/<prefix>`. Other `AZURE_*` variables (client secret, SAS, managed identity) work too, via `extraEnv`.

1. Enable the OIDC issuer and workload identity on the cluster:
   ```sh
   az aks update -g RG -n CLUSTER --enable-oidc-issuer --enable-workload-identity
   ISSUER=$(az aks show -g RG -n CLUSTER --query oidcIssuerProfile.issuerUrl -o tsv)
   ```
2. Create a user-assigned managed identity for ledge, and give it *Storage Blob Data Contributor* **on the container only** (see [Securing the storage](securing-storage.md#azure-blob--adls-gen2)):
   ```sh
   az identity create -g RG -n ledge
   CLIENT_ID=$(az identity show -g RG -n ledge --query clientId -o tsv)
   az role assignment create --assignee "$CLIENT_ID" --role "Storage Blob Data Contributor" \
     --scope "$(az storage account show -g RG -n ACCOUNT --query id -o tsv)/blobServices/default/containers/ledge"
   ```
3. Federate the identity to ledge's ServiceAccount (namespace `ledge`; for a release called `ledge`, the ServiceAccount is `ledge`). Only that ServiceAccount can then use the identity:
   ```sh
   az identity federated-credential create -g RG --identity-name ledge --name ledge-k8s \
     --issuer "$ISSUER" --subject system:serviceaccount:ledge:ledge --audiences api://AzureADTokenExchange
   ```
4. Install. The chart annotates the ServiceAccount and labels ledge-server's pods; the workload identity webhook then injects the token file and `AZURE_CLIENT_ID` / `AZURE_TENANT_ID` / `AZURE_FEDERATED_TOKEN_FILE`, which ledge reads:
   ```sh
   helm install ledge oci://ghcr.io/guarapiche-labs/charts/ledge --version <x.y.z> -n ledge \
     --set storage=az://ledge/repos \
     --set azure.account=ACCOUNT \
     --set auth.bootstrapAdmin.existingSecret=ledge-admin \
     --set workloadIdentity.azure.clientId="$CLIENT_ID"
   ```

**Security defaults:** non-root, read-only root filesystem, all capabilities dropped, `RuntimeDefault` seccomp, no service-account token mounted. Metrics are served on their own port (9090) and Service port; probes are `/healthz` and `/readyz`.

## 3. First steps
```sh
kubectl port-forward svc/ledge 8080:8080
export LEDGE_ACCESS_KEY_ID=… LEDGE_SECRET_ACCESS_KEY=…           # from the ledge-admin Secret
curl -u "$LEDGE_ACCESS_KEY_ID:$LEDGE_SECRET_ACCESS_KEY" -XPOST localhost:8080/api/v1/principals \
  -H 'content-type: application/json' -d '{"name":"ci"}'
curl -u "$LEDGE_ACCESS_KEY_ID:$LEDGE_SECRET_ACCESS_KEY" -XPOST localhost:8080/api/v1/principals/ci/keys   # secret shown once
LEDGE_REPO=http://localhost:8080/sales ledge init
```

The API is described by an OpenAPI 3.1 document at `GET /api/v1/openapi.json` (no credentials needed; snapshot: [docs/api/openapi.json](api/openapi.json)). Use it to generate clients or browse the API in any OpenAPI viewer.

### Service-principal keys and rotation

Access keys have no expiry by default, and the bootstrap admin key never expires ([design 0029](design/0029-key-rotation.md)). To create a key with an optional expiry, pass either `expires_in_seconds` or `expires_ms` (Unix milliseconds; mutually exclusive and strictly in the future):

```sh
curl -u "$LEDGE_ACCESS_KEY_ID:$LEDGE_SECRET_ACCESS_KEY" \
  -XPOST localhost:8080/api/v1/principals/ci/keys \
  -H 'content-type: application/json' -d '{"expires_in_seconds":2592000}'
```

An expiry date cannot be changed after creation: rotate by creating a new key and revoking the old one.

Global admins can inspect stale, expiring, or expired keys across all principals with `GET /api/v1/keys`:

```sh
curl -u "$LEDGE_ACCESS_KEY_ID:$LEDGE_SECRET_ACCESS_KEY" 'localhost:8080/api/v1/keys?unused_for=90d'
curl -u "$LEDGE_ACCESS_KEY_ID:$LEDGE_SECRET_ACCESS_KEY" 'localhost:8080/api/v1/keys?expiring_within=14d'
curl -u "$LEDGE_ACCESS_KEY_ID:$LEDGE_SECRET_ACCESS_KEY" 'localhost:8080/api/v1/keys?expired=true'
```

`last_used_ms` is recorded separately under `_ledge-server/key-usage/`, throttled to about once per hour per key per pod, and is informational only. Expired keys are rejected with the same `401 invalid access key` error as a wrong secret.

When a key expiring within **14 days** is used, ledge emits a throttled warning log, increments `ledge_auth_expiring_key_uses_total{principal, key}`, triggers the `LedgeKeyExpiringSoon` alert (when `monitoring.prometheusRule.enabled` is true), and shows a warning banner in the Web UI to users signed in with that key. Browser sessions created with an access key after upgrading end immediately when the key expires or is revoked.

> **Upgrade and rollback warning:** Older servers do not know the `expires_ms` field on `AccessKey`. With record integrity enabled (`LEDGE_INTEGRITY_KEY`), an older server **rejects the entire principal record, including its other (non-expiring) keys** because the MAC does not match. With record integrity disabled, an older server **keeps accepting keys after they expire**. Upgrade every server replica before creating any expiring key, and revoke all expiring keys before rolling back to an older version.

### Access control (RBAC)
Roles are granted per repository ([ADR 0008](adr/0008-rbac-roles-and-scopes.md)). A principal with no binding can authenticate, but sees no repositories.

| Role | Can |
| --- | --- |
| `reader` | read everything, use the web UI |
| `writer` | change **unprotected** branches; create branches and tags |
| `maintainer` | also merge into, reset, revert and delete **protected** branches; delete tags |
| `admin` | repository settings, GC, deletion. At scope `*`: principals, bindings, creating repositories |

Admins (the bootstrap admin, `admin: true` principals, `LEDGE_ADMINS`) grant roles to users, OIDC groups or service principals, for one repository or a glob:

```sh
export LEDGE_SERVER=https://ledge.example.com LEDGE_ACCESS_KEY_ID=… LEDGE_SECRET_ACCESS_KEY=…
ledge access grant writer service:ci --scope 'bronze-*'        # pipelines write bronze
ledge access grant maintainer group:data-eng --scope silver     # reviewers merge silver
ledge access grant reader user:alice@example.com                # read everything
ledge access list
ledge access revoke <id>
```

**Workloads in the same cluster** can sign in with their own service-account tokens: no secret to distribute, and the principal is `system:serviceaccount:<namespace>:<name>` (#20). List the cluster's issuer, require an audience of your choice, and let ledge fetch the cluster's keys:

```sh
helm upgrade ledge … \
  --set 'auth.oidc.issuers={https://kubernetes.default.svc.cluster.local}' \
  --set auth.oidc.audience=ledge --set auth.oidc.kubernetesDiscovery=true
```

`kubernetesDiscovery` mounts the cluster CA (`kube-root-ca.crt`) and a short-lived token of ledge's own service account, used only for issuer discovery and keys, because the API server serves those only to authenticated callers. Outside the chart, the same settings are `LEDGE_OIDC_CA_FILE` and `LEDGE_OIDC_DISCOVERY_TOKEN_FILE`. The issuer must match the tokens' `iss`: check it with `kubectl get --raw /.well-known/openid-configuration`. On EKS, GKE and AKS it is a public URL that needs neither setting. Client pods mount a projected token with that audience and send it as a bearer token (for example `LEDGE_TOKEN_FILE` for the CLI and the Rust client):

```yaml
volumes:
  - name: ledge-token
    projected:
      sources:
        - serviceAccountToken: {path: token, audience: ledge, expirationSeconds: 3600}
```

Grant roles to `system:serviceaccount:<namespace>:<name>` like any other user. A token with another audience, such as the pod's default API token, is refused. The `kind` end-to-end test checks both cases.

**Groups** come from the OIDC token's groups claim: `groups` by default, set with `LEDGE_OIDC_GROUPS_CLAIM` (chart: `auth.oidc.groupsClaim`; `""` turns it off). The claim may be a list of strings or one string. Bind the names exactly as the identity provider sends them; Microsoft Entra, for example, sends group object ids unless configured otherwise. `GET /api/v1/whoami` shows the groups the server saw. Web UI sessions keep the groups that had bindings at sign-in, so a group binding added later applies to the UI from the next sign-in (sessions last 8 h); the API applies it at once.

Changes apply at once on the pod that served them, and within 10 s on the others. `LEDGE_DEFAULT_ROLE` (chart: `auth.defaultRole`) gives every authenticated principal a role everywhere, e.g. `reader`.

### Web UI
The UI is served at `/ui` (design note [0003](design/0003-web-ui.md)). It is read-only: browse, diff, and SQL over tabular files. Sign in with an access key or an OIDC token.

| Variable | Default | Meaning |
| --- | --- | --- |
| `LEDGE_UI` | `true` | Serve the UI |
| `LEDGE_SESSION_KEY` | random | Signs session cookies. **Set the same value on every replica** (from a Secret), or sessions end on restart and fail across pods. |
| `LEDGE_UI_SECURE_COOKIES` | `true` | `Secure` cookies (HTTPS only). Set `false` only for plain-HTTP port-forwards from hosts other than localhost. |

Locally, without a server: `ledge --repo ./lake ui` (one repository or a catalog directory). A step-by-step walkthrough, including the demo notebook and sign-in with roles, is in [quickstart.md](quickstart.md).

### Integrity checks (`ledge fsck`)
`ledge fsck` re-reads everything reachable from the refs (commits, tree nodes, uncommitted records) and checks it against its content hash and structure. It also checks that every referenced data object exists with the right size; `--sample 0.01` or `--verify-data` additionally re-hashes data. Design: [0007](design/0007-fsck.md). It is read-only, needs `admin`, and exits with code **7** when it finds problems.

With `fsck.enabled`, a CronJob runs it nightly through the server, which exports two gauges per repository:
- `ledge_fsck_problems{repo}`: alert when it is > 0;
- `ledge_fsck_last_run_timestamp_seconds{repo}`: alert when it is older than about two schedule periods, i.e. when the check stopped running.

The chart's alerts ([Monitoring](#monitoring)) cover both. The gauges live in the replica that served the check, so aggregate them with `max by (repo)`. After a restart they reappear with the next run.

### Audit log (`ledge::audit` and `_ledge/audit/`)
ledge-server records three kinds of events ([design 0012](design/0012-audit-log.md)): `ref` (every branch or tag CAS move, with before/after commits and up to `audit.maxPaths` changed paths), `request` (every API and UI request, reads included by default, plus failed authentications), and `admin` (principals, keys, role bindings, repository creation/deletion and settings — never secrets).

Both sinks are enabled by default:
1. **Stdout (`audit.log=true`):** one JSON line per event on the `ledge::audit` tracing target for cluster log shipping.
2. **Object storage (`audit.storage.enabled=true`):** authoritative MAC-chained JSONL batches at `_ledge/audit/<yyyy-mm-dd>/<replica>/<seq>.jsonl`, anchored by the MAC-sealed replica manifest `_ledge/audit/streams.json` so modifying a batch, deleting an intermediate batch, or deleting an entire replica's prefix is detected. Requires `integrity.existingSecret` (`LEDGE_INTEGRITY_KEY`); without it, the server starts with the storage sink disabled, logs a warning, and exports `ledge_audit_storage_enabled 0`.

**Durability window:** by default, each replica flushes at most once every `audit.storage.flushSeconds` (5 s) or every 1,000 events (plus on graceful shutdown), so **an abrupt crash or `SIGKILL` can lose up to 5 s of buffered storage audit events** (exported as `ledge_audit_flush_window_seconds`). Set `audit.storage.sync=true` (`LEDGE_AUDIT_STORAGE_SYNC=true`) to flush synchronously before every HTTP response (`0 s` window) when completeness outweighs write latency. Garbage collection never touches `_ledge/audit/`; apply an object-storage lifecycle rule (and Object Lock where available) for retention.

Global admins can query and verify the storage log:
```sh
ledge audit --server https://ledge.example.com log --since 24h --repository sales
LEDGE_INTEGRITY_KEY=… ledge --repo s3://my-bucket/ledge audit verify   # exit 7 on tampering or gaps
```

### Monitoring
ledge-server exports Prometheus metrics on the `metrics` port (9090, `/metrics`):

| Metric | Labels | |
| --- | --- | --- |
| `ledge_http_requests_total` | `method`, `route` (template), `status` | Every API and UI request |
| `ledge_http_request_duration_seconds` | same | Histogram |
| `ledge_authz_denied_total` | `needed` (the role that was missing) | Requests refused by RBAC |
| `ledge_auth_expiring_key_uses_total` | `principal`, `key` | Authentications with a key expiring within 14 days ([key rotation](#service-principal-keys-and-rotation)) |
| `ledge_fsck_problems`, `ledge_fsck_last_run_timestamp_seconds` | `repo` | From the fsck CronJob (above) |
| `ledge_audit_storage_enabled`, `ledge_audit_flush_window_seconds` | | `1` when `_ledge/audit/` MAC-chained batches are active (`0` without `LEDGE_INTEGRITY_KEY`), and the configured crash window (`0` with `sync=true`) |
| `ledge_audit_batches_written_total`, `ledge_audit_flush_errors_total` | | Storage audit sink writes and errors |
| `ledge_cache_bytes`, `ledge_cache_max_bytes`, `ledge_cache_entries`, `ledge_cache_hits_total`, `ledge_cache_misses_total` | | The tree-node and commit cache shared by all repositories |
| `ledge_merge_queue_waiting` | `repo` | Merges waiting to be published, over all branches ([below](#merge-throughput)) |
| `ledge_merge_batch_size`, `ledge_merge_queue_wait_seconds` | `repo` | Histograms: merges per compare-and-swap, and time from queued to published |
| `ledge_merge_queue_rejected_total` | `repo`, `reason` (`full`, `paths`, `deadline`) | Merges the queue refused with `503 concurrent-update` |
| `ledge_ref_cas_retries_total` | `repo`, `op` (`merge`) | Lost compare-and-swaps on a branch, retried |
| `ledge_merge_turns_requested_total`, `ledge_merge_yield_seconds` | `repo` | A batch kept losing to another replica or process and asked for a turn; and a histogram of the time spent leaving the branch to one ([design 0025](design/0025-fair-publishers.md)). On a cluster, a rising rate means that routing isn't working: check `ledge_peers` |
| `ledge_merge_forwarded_total`, `ledge_peers` | `result` | Merges forwarded to their branch's owner, and the size of the peer set ([routing](#merge-throughput)) |

**Memory.** Tree nodes and commits are cached in one budget for all repositories, `LEDGE_CACHE_MIB` (chart: `cacheMiB`, default 128). Entries are weighed by their size in memory, and the least useful ones are evicted first. Keep the budget well below `resources.limits.memory` (512 Mi by default) and raise both together. A low hit ratio (`ledge_cache_hits_total` against `ledge_cache_misses_total`) under steady load means the budget is too small for the working set.

<a id="merge-throughput"></a>**Merge throughput.** Concurrent merges into one branch wait in a per-branch queue in each replica and are published in batches: one commit per merge, one compare-and-swap per batch ([design 0019](design/0019-merge-queue.md)). On one machine with local disk, a branch took about 460 merges/s in bursts of 50 ([measurements](verification/2026-12-24-merge-queue-local.md)). On an S3-like store, a burst of 50 merges had a p99 of 0.4 s, and 50 merges/s sustained had a p99 of 0.44 s. The limits are flags (chart: `mergeQueue.*`):
- **`maxWaiting`** and **`maxWaitingPaths`** bound each branch's queue (count, and memory: about 200 bytes per waiting path). A merge past them gets `503 concurrent-update`, and nothing changed.
- **`maxWaitSeconds`** (30) is how long a merge may wait for its batch. Keep it below your ingress or load balancer's timeout (often 60 s), so callers get the answer rather than a gateway error.
- **`batchMaxMerges`** and **`batchMaxPaths`** bound one batch; a larger merge is published alone.

`ledge_merge_batch_size` shows the queue at work: it grows with the load.

**Several replicas: routing.** Each replica has its own queue. With more than one replica (or the autoscaler), the chart also routes each branch's merges to one replica, its **owner**, so a single queue batches them all (`routing.enabled`, on by default; design 0019, "Several replicas"). Measured with two replicas on one machine, routing keeps a busy branch's p99 under 1 s, where without it one replica's merges waited up to 11 s behind the other's ([measurements](verification/2026-12-25-merge-queue-two-replicas.md)):
- A headless Service, `<release>-peers`, lists the ready pods. Each replica resolves it every 5 s (`LEDGE_PEERS`) and knows its own address from the downward API (`LEDGE_POD_IP`). It needs no Kubernetes API access.
- The owner of a branch is chosen by rendezvous hashing over the pods. When a pod joins or leaves, only its own branches change owner.
- A replica that receives a merge for a branch it doesn't own forwards the raw request to the owner, inside the cluster, on port 8080. **The owner authenticates and authorizes it again; replicas never trust each other's view of the caller.** It forwards the caller's credentials on the same network path the Service already uses; if traffic inside the cluster must be encrypted, that's the service mesh's job.
- The owner records the original client in the audit log (from `X-Forwarded-For`, believed from peers only).
- If the owner can't be reached within 1 s, the receiving replica merges it itself. That is correct, just not batched.
- If the connection fails after the request was sent, the answer is `502 storage-error`, because the merge may have landed.
- **NetworkPolicies** must allow ledge pods to reach each other on port 8080.
- Metrics: `ledge_merge_forwarded_total{result}` (`forwarded`, `owner-unreachable`, `failed-after-send`) and `ledge_peers`, the size of the peer set.

With the Prometheus Operator (e.g. kube-prometheus-stack), the chart ships the rest:

```sh
helm upgrade ledge … \
  --set monitoring.serviceMonitor.enabled=true --set monitoring.serviceMonitor.labels.release=kube-prometheus-stack \
  --set monitoring.prometheusRule.enabled=true --set monitoring.prometheusRule.labels.release=kube-prometheus-stack \
  --set monitoring.dashboard.enabled=true
```

- **ServiceMonitor:** scrapes the `metrics` port. Set `labels` to whatever your Prometheus selects.
- **PrometheusRule:**

  | Alert | Severity | Fires when |
  | --- | --- | --- |
  | `LedgeDown` | critical | No pod has been scraped successfully for 5 min |
  | `LedgeHighErrorRate` | warning | More than `errorRatio` (5%) of requests got a 5xx over 10 min |
  | `LedgeSlowRequests` | warning | The p99 of a route has stayed above `p99Seconds` (5 s) for 15 min |
  | `LedgeKeyExpiringSoon` | warning | A service principal authenticated with an access key expiring within 14 days |
  | `LedgeFsckProblems` | critical | The last integrity check found problems |
  | `LedgeFsckStale` | warning | No check for `fsckMaxAgeHours` (48 h); only with `fsck.enabled` |

  Set a threshold to `""` to drop that alert, and add your own rules with `extraRules`.
- **Grafana dashboard:** a ConfigMap with the `grafana_dashboard: "1"` label, which the Grafana sidecar picks up. It has overview stats, traffic by route and status, latency quantiles and p99 by route, authorization denials, and fsck problems and age, with namespace and service variables. Without the Operator, import [`deploy/helm/ledge/dashboards/ledge.json`](https://github.com/guarapiche-labs/ledge-rs/blob/main/deploy/helm/ledge/dashboards/ledge.json) directly.

The rules and the dashboard's queries are checked with `promtool`, and the chart CI validates the resources against the Operator's CRD schemas.

### Audit log

Every request and every change is logged as one JSON line on the `ledge::audit` log target (stdout), so the cluster's log pipeline ships it ([design 0012](design/0012-audit-log.md)). Filter on that target, or on `"kind":` in the line, to route these events to your SIEM. Each event has `v` (schema version), `kind` and `time` (Unix ms):

| `kind` | When | Main fields |
| --- | --- | --- |
| `ref` | A branch or tag moved (`op`: `create`, `delete`, `commit`, `merge`, `revert`, `reset`, `reset-hard`) | `repo`, `ref`, `before`, `after`, `committer`, `author`, `context` (`request_id`, `principal_kind`, `admin`), `paths` (up to `LEDGE_AUDIT_MAX_PATHS`, default 100) or `changed` + `paths_truncated` |
| `request` | Every API and UI request (reads too, unless `LEDGE_AUDIT_READS=false`) and every failed authentication | `request_id`, `principal` (`name`, `kind`, `admin`; absent if authentication failed), `method`, `route` (template), `path`, `repo`, `status`, `duration_ms`, `client` |
| `admin` | A successful change to principals, keys, role bindings, repositories or settings | `request_id`, `principal`, `action` (`principal.create`, `binding.grant`, `settings.update`, …), `subject` |

Secrets and object contents are never logged. Health checks, metrics and the stylesheet aren't logged either. Chart: `audit.reads`, `audit.maxPaths`.

The stdout log is only as tamper-resistant as your log pipeline. The audit log inside the bucket (MAC-chained batches that show no other identity changed the lake) comes with #153.

### Record integrity (principals and role bindings)
Service principals and role bindings are stored in the bucket. Without protection, anyone who can write the bucket can plant an admin principal or grant themselves a role. With `LEDGE_INTEGRITY_KEY` (chart: `integrity.existingSecret`), every such record carries a MAC keyed by that secret, which never goes into storage. **Records without a valid MAC are ignored.** A planted principal can't log in. A tampered role-binding document counts as empty (fail closed) until an admin grants again through ledge. A warning is logged each time, and `ledge_integrity_rejected_total{kind}` counts it: alert on any increase.

```sh
kubectl create secret generic ledge-integrity --from-literal=integrity-key="$(head -c 48 /dev/urandom | base64)"
helm upgrade ledge … --set integrity.existingSecret=ledge-integrity --set integrity.adoptUnsealed=true   # first time only
helm upgrade ledge … --set integrity.existingSecret=ledge-integrity                                     # from then on
```

- **First time on an existing deployment:** existing records have no MAC yet. With `adoptUnsealed=true`, the server seals them at startup, so only do this while you trust the bucket's contents. Without it, they are ignored. The bootstrap admin always works, because it comes from configuration and re-creates its own record.
- **Rotation:** put the old secret in `integrity-key-previous` and the new one in `integrity-key`. At startup, records with the old MAC are accepted and resealed with the new one. Then remove the old secret.
- Key-index objects (`_ledge-server/keys/…`) need no MAC: a key only authenticates if the principal's MAC'd record lists it.

### Signed commits
With a signing key, ledge-server signs every commit it creates (commit, merge, revert, repository creation) with Ed25519 ([ADR 0009](adr/0009-signed-commits.md)). The key stays outside storage, so someone who can write the bucket can no longer add commits to signed history unnoticed.

```sh
openssl genpkey -algorithm ed25519 -out signing-key.pem
kubectl create secret generic ledge-signing --from-file=signing-key.pem
helm upgrade ledge … --set signing.existingSecret=ledge-signing
```

- `ledge verify [ref]` (or `GET /api/v1/repos/{repo}/refs/{ref}/verify`) checks a history. Signed commits must verify with a trusted key, and no unsigned commit may follow a signed one. It exits with 7 on problems.
- `GET /api/v1/signing-keys` publishes the key id and the trusted public keys (PEM), for offline checks: `LEDGE_TRUSTED_KEYS_FILE=keys.pem ledge --repo s3://… verify`.
- **Rotation:** create a new key, put the old **public** key (`openssl pkey -in old.pem -pubout`) in `signing.trustedKeys`, or in a ConfigMap you manage (key `trusted-keys.pem`) named by `signing.trustedKeysConfigMap`, then switch `signing.existingSecret`. Old commits keep verifying.
- Enabling signing on an existing repository is fine: older commits are unsigned ancestors. From then on, **all writes must go through the server**. An embedded writer (CLI or Python straight on storage) without the key creates unsigned commits, which `verify` reports.

## Securing the storage
ledge's access control only covers requests that go through ledge. **Lock the bucket down so that only ledge's identity can use it**: [securing-storage.md](securing-storage.md) has the bucket policy, KMS, SCP, versioning and replication setup.

**Backups:** all state is objects in the bucket; [backup-restore.md](backup-restore.md) has the copy order and the restore runbooks.

## Direct reads

By default, `ledge-server` issues short-lived presigned `GET` URLs from `POST /api/v1/repos/{repo}/refs/{ref}/locations` ([design 0028](design/0028-direct-reads.md)) so clients read objects of 1 MiB or more directly from object storage:

| Helm value / Env var | Default | What it does |
| --- | --- | --- |
| `directReads.enabled` / `LEDGE_DIRECT_READS` | `true` | Enable presigned `GET` URLs (local disk and in-memory backends return `409 direct-reads-unavailable`). |
| `directReads.ttlMinutes` / `LEDGE_DIRECT_READS_TTL` | `15` | Signed URL lifetime, from `1` to `60` minutes. |
| `directReads.allowPlain` / `LEDGE_DIRECT_READS_ALLOW_PLAIN` | `false` | Allow callers passing `plain: true` to receive raw `s3://` / `az://` URIs. **Security warning:** this relaxes [design 0004](design/0004-storage-protection.md); clients with bucket credentials read directly without expiry, authorization, or audit logging by ledge. |

- **Azure:** signing uses a user delegation SAS key scoped to the storage **account**. In addition to *Storage Blob Data Contributor* on the container, grant ledge's managed identity ***Storage Blob Delegator*** on the storage account.
- **Clients:** Rust (`Client::with_direct_reads`), CLI (`--direct-reads` / `LEDGE_DIRECT_READ_MODE`), and Python (`connect(..., direct=...)`) default to `auto` (direct for `>= 1 MiB`, automatic 10-minute fallback to the server if the bucket is unreachable or rejects a fresh URL with `403`).
- **Metrics:** `ledge_direct_read_urls_total{repo}` and `ledge_direct_reads_unavailable_total{reason}`.

## Request limits

`ledge-server` limits requests per replica, in memory ([design 0014](design/0014-request-limits.md)). The limits apply only with authentication on, and `0` turns any of them off:

| Setting | Default | What it does |
| --- | --- | --- |
| `LEDGE_RATE_LIMIT_RPS`, `LEDGE_RATE_LIMIT_BURST` | 200, 1000 | Requests per second per principal, after a burst. Past the limit: `429` with `Retry-After`. |
| `LEDGE_RATE_LIMIT_EXEMPT` | none | Principals that are never limited (e.g. a bulk importer). |
| `LEDGE_AUTH_FAILURES_PER_MINUTE` | 30 | Failed authentications per minute per client IP (per /64 for IPv6). Past the limit, the address only gets the cheap checks: keys verified in the last minute, and tokens signed by keys already fetched. Anything else gets `429` **before** it is checked, so bogus keys can't make the server run Argon2, read storage or call the issuer. |
| `LEDGE_MAX_JSON_BODY_MIB` | 2 | Largest JSON or form body (`413`). |
| `LEDGE_MAX_OBJECT_MIB` | 0 (unlimited) | Largest uploaded object (`413`; nothing is staged). |

Things to know:
- **Limits are per replica.** With N replicas behind a load balancer, a principal gets up to N times the rate. There is no shared state.
- **Behind an ingress, set `LEDGE_AUDIT_TRUSTED_PROXIES`** (`audit.trustedProxies`) to the ingress addresses; the chart warns at install when it's missing. Otherwise every request seems to come from the ingress, and one client's failed logins count against everybody: past the limit, only keys and tokens checked in the last minute still work. The audit log uses the same setting for the client IP.
- **Concurrent key checks are capped** at the number of CPUs (at least 2) whatever the settings, so Argon2's memory (about 19 MiB per check) stays bounded. `ledge_auth_verifications_waiting` shows the queue.
- **Metrics:** `ledge_http_rate_limited_total{limit="principal"|"auth_failures"}` and `ledge_http_body_too_large_total{kind}`. A limited principal or address is logged once a minute.

## How this is tested
A nightly run on `main`, every release tag, and every PR that changes packaging run `deploy/e2e/run.sh` on a kind cluster (`.github/workflows/k8s.yml`; it ran on every push to `main` until v0.1.0, #114). A PR that changes only the chart, the e2e harness or workflows tests against `main`'s published image instead of rebuilding it:
1. **Storage:** RustFS runs as the S3 store, and the chart installs with 2 replicas and auth on.
2. **Identities:** the admin creates a `ci` service principal.
3. **Workflow:** `ci` runs the run-branch workflow with the CLI shipped in the image. The test checks that protection blocks direct writes to `main`.
4. **Resilience:** **a replica is killed mid-test**, and the merge and reads still work.
5. **Maintenance:** the GC CronJob collects a deleted branch's data, and metrics are scraped.
