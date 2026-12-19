# Deploying ledge on Kubernetes

ledge-server is stateless: all state lives in object storage (an S3 bucket or an Azure Blob Storage container), so it runs as a plain Deployment. It needs no database and no StatefulSet. Design: [design note 0002](design/0002-service.md).

## 1. Prerequisites
- An S3 bucket (AWS S3, or an S3-compatible store with conditional writes such as RustFS; see [ADR 0004](adr/0004-metadata-in-object-storage.md)), **or** an Azure Blob Storage / ADLS Gen2 container (see [Azure (AKS)](#azure-aks-with-workload-identity) below).
- Credentials for that storage. Prefer workload identity (IRSA, EKS Pod Identity, GKE Workload Identity, Azure workload identity) via `serviceAccount.annotations`. Otherwise use a Secret with `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` (S3) or `AZURE_STORAGE_ACCOUNT_KEY` (Azure).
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
  --set serviceAccount.annotations."eks\.amazonaws\.com/role-arn"=arn:aws:iam::123456789012:role/ledge
```
Until the first release, install from a checkout: `helm install ledge deploy/helm/ledge …`, with `image.tag=main` (or `sha-<commit>`).

**Common values:**

| Value | Default | |
| --- | --- | --- |
| `storage` | (required) | `s3://bucket/prefix` or `az://container/prefix` |
| `s3.endpoint`, `s3.allowHttp`, `s3.existingSecret` | AWS | For S3-compatible stores and static keys |
| `azure.account`, `azure.existingSecret` | none | Azure storage account name; optional account-key Secret |
| `auth.mode` | `on` | `none` is for local development only |
| `auth.oidc.issuers`, `auth.oidc.audience`, `auth.admins` | none | OIDC login; `admins` lists OIDC names with admin rights |
| `auth.bootstrapAdmin.existingSecret` | none | First admin; also the identity the GC CronJob uses |
| `replicaCount`, `autoscaling.*`, `podDisruptionBudget.*` | 2, off, minAvailable 1 | |
| `ingress.*` | off | Expose `/api/v1` |
| `gc.enabled`, `gc.repositories`, `gc.schedule`, `gc.grace` | off | Nightly garbage collection per repository |
| `fsck.enabled`, `fsck.repositories`, `fsck.schedule`, `fsck.sample` | off | Nightly integrity check per repository (below) |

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
3. Federate the identity to ledge's ServiceAccount (namespace `ledge`, ServiceAccount `ledge` here). Only that ServiceAccount can then use the identity:
   ```sh
   az identity federated-credential create -g RG --identity-name ledge --name ledge-k8s \
     --issuer "$ISSUER" --subject system:serviceaccount:ledge:ledge --audiences api://AzureADTokenExchange
   ```
4. Install. The workload identity webhook injects the token file and `AZURE_CLIENT_ID` / `AZURE_TENANT_ID` / `AZURE_FEDERATED_TOKEN_FILE`, which ledge reads:
   ```sh
   helm install ledge oci://ghcr.io/guarapiche-labs/charts/ledge --version <x.y.z> -n ledge \
     --set storage=az://ledge/repos \
     --set azure.account=ACCOUNT \
     --set auth.bootstrapAdmin.existingSecret=ledge-admin \
     --set serviceAccount.annotations."azure\.workload\.identity/client-id"="$CLIENT_ID" \
     --set-string podLabels."azure\.workload\.identity/use"=true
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

```yaml
- alert: LedgeIntegrityProblems
  expr: max by (repo) (ledge_fsck_problems) > 0
- alert: LedgeFsckNotRunning
  expr: time() - max by (repo) (ledge_fsck_last_run_timestamp_seconds) > 2 * 86400
```

The gauges live in the replica that served the check. Aggregate them with `max by (repo)`, as above. After a restart they reappear with the next run.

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

## How this is tested
Every push to `main`, and every PR that changes packaging, runs `deploy/e2e/run.sh` on a kind cluster (`.github/workflows/k8s.yml`):
1. **Storage:** RustFS runs as the S3 store, and the chart installs with 2 replicas and auth on.
2. **Identities:** the admin creates a `ci` service principal.
3. **Workflow:** `ci` runs the run-branch workflow with the CLI shipped in the image. The test checks that protection blocks direct writes to `main`.
4. **Resilience:** **a replica is killed mid-test**, and the merge and reads still work.
5. **Maintenance:** the GC CronJob collects a deleted branch's data, and metrics are scraped.
