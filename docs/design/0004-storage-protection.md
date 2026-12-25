# 0004: Protecting the storage ("the outer layer")

- **Status:** Mostly implemented. Layers 1–3: the storage guide (#33), workload identity in the chart (#34), `fsck` (#35), backup and restore (#64) and isolation levels (#91). Layer 4: signed commits (#111), MACs on principal and role-binding records (#112), and the audit log, both its stdout sink (#31, #177) and its storage sink (#153, #182). Pending: Object Lock (#36, v0.2).
- **Date:** 2026-12-18
- **Crates:** none yet. Later: `ledge-rs-core` (fsck, lock-aware GC, signed commits), `ledge-rs-server` (principal integrity, audit log), Helm chart

## Problem

ledge enforces who may do what **through ledge**. Everything it stores (data, commits, trees, refs, staging, and the service principals in `_ledge-server/`) is ordinary objects in a bucket or ADLS container. Anyone with data-plane rights on that storage bypasses ledge entirely. That includes a storage admin, a mis-scoped pipeline role, or a leaked key. They can:

1. **Delete or overwrite data** (`data/…`): files vanish or change under committed history.
2. **Rewrite history:** commits and trees are content-addressed, so anyone can write a *valid* commit with any author and committer and point a branch ref at it. The new history is internally consistent.
3. **Become a ledge admin:** write a service-principal record with `admin: true` and a secret hash they know.
4. **Read everything.**

The question (Gian, 2026-12-18): does lakeFS protect against this, and should ledge make its files accessible only to its own identity?

**lakeFS, from its public docs:** its AWS installation guide has you attach a bucket policy that *allows* the lakeFS role. It offers a "minimal permissions" variant where lakeFS only touches its `_lakefs/` metadata and clients move data with presigned URLs. As far as those docs go, protection against other principals is left to the cloud's IAM. We found nothing about guarding against storage administrators. So this is about deployment practice plus a few features, not about catching up with lakeFS.

## Design

### Principle: one identity talks to storage

Inside ledge, people and pipelines have their own identities (OIDC, service principals), and soon RBAC. **Towards storage, only one identity exists: ledge's workload identity** (an IRSA role or EKS Pod Identity on AWS, a workload-identity-federated managed identity on Azure). Consequences:

- **Author and committer** in commits are the only record of *who* acted. Cloud audit logs only ever show ledge's role. Attribution is a ledge responsibility, so commits need to be tamper-evident (layer 4).
- **Least privilege for ledge itself:** object read, write, delete and list on its prefix only. No bucket administration (policy, lifecycle, versioning, Object Lock configuration).
- Presigned URLs (backlog) keep this property: they are signed by ledge's identity, short-lived, scoped to one key, and only issued after ledge's own authorization.

### Layer 1: isolation (no one else has data-plane access)

Ledge's data plane is **exclusive to ledge**. How much of the surrounding storage is also ledge's is a choice of **isolation level** (decided 2026-12-18, Gian), because enterprises often can't dedicate a whole account:

| Level | AWS | Azure | Residual risk |
| --- | --- | --- | --- |
| A. Dedicated account | own account and bucket | own subscription and storage account | break-glass and the organization's management account only |
| B. Dedicated container | own **bucket** in a shared account | own **container** in a shared storage account (data role scoped to the container; shared keys off; other data roles conditioned away from it) | the account's administrators, who can change policies or role assignments |
| C. Dedicated prefix | a prefix in a shared bucket (prefix-scoped Deny, ledge's own KMS key per request) | (B suffices) | the bucket's administrators; other bucket readers may list object names |

Azure's container corresponds to an AWS bucket (both are where data-plane permissions attach), so level B is "a bucket of its own" on AWS. ledge needs no bucket- or account-level permissions at any level. The how-to, with policies, is [securing-storage.md](../securing-storage.md). The text below describes level A; levels B and C keep the same data-plane rules and accept that the account or bucket administrators remain trusted, which immutability (layer 2) then limits.

**AWS S3**
- A bucket policy that *allows* the ledge role and **explicitly denies everyone else** on data-plane actions. An explicit Deny beats any Allow from identity policies, including broad `s3:*` grants to admin roles:
  ```json
  {
    "Version": "2012-10-17",
    "Statement": [
      {
        "Sid": "LedgeOnly",
        "Effect": "Deny",
        "Principal": "*",
        "Action": ["s3:GetObject*", "s3:PutObject*", "s3:DeleteObject*", "s3:ListBucket*", "s3:RestoreObject"],
        "Resource": ["arn:aws:s3:::LEDGE_BUCKET", "arn:aws:s3:::LEDGE_BUCKET/*"],
        "Condition": {"ArnNotEquals": {"aws:PrincipalArn": [
          "arn:aws:iam::ACCOUNT:role/ledge-server",
          "arn:aws:iam::ACCOUNT:role/ledge-breakglass"
        ]}}
      }
    ]
  }
  ```
- Block Public Access on. Default encryption with a **customer-managed KMS key whose key policy also allows only the ledge role**. That is a second, independent gate: someone who can read the bucket still can't decrypt.
- **Who can still get in:** anyone who can edit the bucket policy (`s3:PutBucketPolicy`), and the account root user. Close this with an **SCP in AWS Organizations** that denies `s3:PutBucketPolicy`, `s3:DeleteBucketPolicy`, `s3:PutBucketObjectLockConfiguration`, `s3:PutLifecycleConfiguration` and `kms:PutKeyPolicy` on these resources to everyone except a break-glass role. Use a **dedicated account** for the lake, so the people who run that account are a deliberately small set.

**Azure (ADLS Gen2 / Blob)**
- A dedicated storage account. **Shared-key access disabled** (`allowSharedKeyAccess=false`), so only Entra ID identities work. That removes account keys and SAS tokens signed with them.
- Data-plane role (*Storage Blob Data Contributor*) **only** for ledge's managed identity, scoped to the container. Humans get control-plane roles at most.
- **Who can still get in:** *Owner* and *User Access Administrator* can grant themselves data roles. Constrain them with a **deny assignment** (through a managed application or Deployment Stacks with `denySettings`) or Azure Policy, keep those roles in a separate, small group, and use PIM (just-in-time elevation, with alerts).
- Customer-managed key in Key Vault, accessible only to ledge's identity (a second gate, as on AWS).

**Kubernetes:** only ledge's ServiceAccount is federated to that cloud identity. Other workloads in the cluster can't assume it; use the IRSA trust condition on `sub`, or a federated credential scoped to `system:serviceaccount:<ns>:ledge`.

### Layer 2: immutability (protection even from admins)

Isolation stops other identities. It does not stop the account owner, and it does not stop a compromised ledge. **Write-once storage** does: S3 **Object Lock in compliance mode** (no one, root included, can delete or shorten retention until it expires), or **Azure immutable storage** (time-based retention policy, locked; or version-level immutability).

ledge's layout suits this, because almost everything is written once:

| Prefix | Written | Lockable? |
| --- | --- | --- |
| `data/<xx>/<ulid>` | once (unique key) | **yes** |
| `_ledge/commits/…`, `_ledge/nodes/…` | once (content-addressed) | **yes** |
| `_ledge/refs/tags/…` | once | **yes** |
| `_ledge/refs/branches/…`, `_ledge/repo.json` | replaced by compare-and-swap | no (needs versioning, see below) |
| `_ledge/staging/…`, `_ledge/gc/…` | overwritten, deleted | no |
| `_ledge-server/…` (principals) | replaced | no |

Plan:
- **Default retention** (e.g. 30–90 days, compliance mode) on the bucket. S3 applies default retention to every new object *version*. On a versioned bucket, overwriting a mutable key (refs, staging) still works, but every old version is then kept for the whole retention period, which costs storage for busy staging areas. So either accept that cost (simplest; to be measured in #36), or:
  - (a) split into two buckets: an *immutable* one for `data/`, `commits/`, `nodes/` and `tags/`, and a versioned *mutable* one for refs, staging and principals; or
  - (b) one bucket **without** default retention, where ledge sets per-object retention (`x-amz-object-lock-*` headers) on write for the lockable prefixes.

  (b) is simpler to operate and needs a small core change: an `ObjectOptions` attribute that the store adapter maps to the lock headers. On Azure, version-level immutability policies per blob give the same effect.
- **Mutable keys** are protected by **versioning** plus a **lifecycle rule** that keeps noncurrent versions for the retention period (and Azure soft delete). An attacker can move a branch ref, but the previous ref versions survive, and the commits they point to are locked. Recovery is `reset --hard <previous commit>`.
- **GC becomes retention-aware:** deleting a locked object fails with `AccessDenied`, so GC must skip locked objects and retry them in a later run. Data only becomes deletable after retention expires.
- **Cost:** uncommitted uploads that never get committed are kept until retention ends. This is bounded by the retention period; documented as a trade-off.

### Layer 3: detection (`ledge fsck`)

Merkle structure makes tampering detectable:
- recompute each commit's id from its bytes, and each tree node's id from its bytes;
- check that every entry's `data/…` object exists, and optionally re-hash it against the stored BLAKE3 checksum (expensive; can be sampled);
- report refs that point at unknown commits, and history rewrites (a ref whose new commit doesn't descend from the previous ref version, using bucket versioning).

Run it as a Kubernetes CronJob with a metric and alert (`ledge_fsck_problems`). **Implemented:** [design 0007](0007-fsck.md). History-rewrite detection is deferred there, because `object_store` can't list object versions.

### Layer 4: tamper-evident attribution (signed commits and an audit log)

Because storage only ever sees ledge's identity, **who did what** lives only in ledge's records. To make that trustworthy against someone who can write the bucket:
- **Signed commits:** ledge-server signs each commit with a key kept *outside* the storage (a Kubernetes Secret now; KMS later). The signature goes in the commit, so it is part of the id. `ledge verify` (and later `fsck`) and clients check it. A forged commit is valid content but has no valid signature. **Implemented:** [ADR 0009](../adr/0009-signed-commits.md), which pins the scheme: Ed25519, the signed message format, and the rule that an unsigned commit must not follow a signed one.
- **Principal integrity:** service-principal records get a MAC keyed by a server secret that is not in the bucket. A principal written straight into storage is then ignored. This closes item 3 in the Problem section. **Implemented** for principals and the role-binding document. The MAC is BLAKE3, keyed by a key derived from `LEDGE_INTEGRITY_KEY`, over the storage key and the record's canonical JSON, so a valid record copied elsewhere is rejected too. Records with no valid MAC are ignored, failing closed. A startup pass reseals records MAC'd with `LEDGE_INTEGRITY_KEY_PREVIOUS` and, only with `LEDGE_INTEGRITY_ADOPT_UNSEALED`, seals records that have no MAC yet. See [deploying.md](../deploying.md#record-integrity-principals-and-role-bindings).
- **Audit log:** an append-only stream of operations (who, what, ref before/after, request id) written to locked objects (or shipped to the cluster's log pipeline). It complements the cloud audit logs, which only show ledge's role.

### Layer 5: recovery

- **Cross-account replication** (S3 Replication / Azure object replication) to a bucket in a separate account, with its own Object Lock. A compromise of the primary account can't erase the copy.
- A backup and restore runbook (already in the backlog) that uses ref versions and replicated objects.

## What ships when

| Step | What | Size |
| --- | --- | --- |
| 1 | `docs/securing-storage.md`: layers 1, 2 and 5 as a guide, with the S3 and Azure policies above, the SCP, and a Terraform/Bicep snippet | S |
| 2 | Chart: values for IRSA / Azure workload identity annotations (exist partially), and doc links | S |
| 3 | `ledge fsck` (layer 3) + CronJob template | M |
| 4 | Per-object retention on write (option (b)) + retention-aware GC; tested against RustFS with Object Lock | M |
| 5 | Signed commits + principal MAC + audit log (layer 4); goes with RBAC (see the RBAC plan) | M–L |

Steps 1–2 can land any time. Steps 3–5 are features with their own design notes and tests.

## Alternatives considered

- **Encrypt data client-side in ledge** (envelope encryption, keys in KMS). This protects *confidentiality* against storage admins, but not *availability* (they can still delete) or *integrity* beyond what signatures give. It also breaks presigned direct reads and the planned S3 gateway's pass-through. It could be an option later for sensitive repositories.
- **A database for refs** (as some systems use) instead of objects. That moves the "admin can rewrite" problem to the database admins; it doesn't remove it. ADR 0004 keeps metadata in object storage.
- **POSIX-style ownership.** Object stores have no file owners. Access is policy-based (IAM, bucket policies, Entra RBAC, ACLs on ADLS). Layers 1 and 2 are the equivalent.

## Sources

| Source | Accessed | What it informed |
| --- | --- | --- |
| <https://docs.lakefs.io/admin/install/aws/> | 2026-12-18 | lakeFS relies on a bucket policy that *allows* its role; "minimal permissions" with presigned URLs. Used only to answer "does lakeFS protect against storage admins". |
| AWS documentation: S3 Object Lock, bucket policies and policy evaluation (explicit deny), SCPs, KMS key policies | 2026-12-18 (general knowledge) | Layers 1, 2 and 5 on AWS |
| Azure documentation: immutable storage for Blob, `allowSharedKeyAccess`, deny assignments, PIM | 2026-12-18 (general knowledge) | Layers 1 and 2 on Azure |

- [x] I did not consult lakeFS source code (any version) for this design.
