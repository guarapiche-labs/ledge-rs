# Securing the storage

ledge's access control (roles, [ADR 0008](adr/0008-rbac-roles-and-scopes.md)) only applies to requests that go **through ledge**. Everything ledge stores is ordinary objects in a bucket: data, commits, trees, refs, and the service principals and role bindings in `_ledge-server/`. Anyone who can write that bucket directly can delete data, forge history or make themselves a ledge admin.

This guide closes that gap. The reasoning is in [design 0004](design/0004-storage-protection.md); this page is the how-to.

> **Principle:** exactly **one identity talks to the storage: ledge's**. People and pipelines get access through ledge (RBAC), never to the bucket.
> As a consequence, a commit's *author* and *committer* are the only record of who did what. Storage audit logs only ever show ledge's role.

| Layer | Protects against | Status |
| --- | --- | --- |
| 1. Isolation | other identities reading or writing the bucket | **do it now** (this page) |
| 2. Immutability | admins and a compromised ledge destroying history | planned: #36 (validate before relying on it) |
| 3. Detection (`ledge fsck`) | silent tampering or loss | **available**: `ledge fsck` and the chart's `fsck` CronJob ([deploying.md](deploying.md#integrity-checks-ledge-fsck), [design 0007](design/0007-fsck.md)) |
| 4. Tamper-evident attribution | forged commits, planted principals | **signed commits** ([deploying.md](deploying.md#signed-commits), [ADR 0009](adr/0009-signed-commits.md)) and **principal and role-binding MACs** ([deploying.md](deploying.md#record-integrity-principals-and-role-bindings)) available; the audit log: #31 |
| 5. Recovery | loss of the primary account | **do it now** (this page) |

Supported storage: **S3 and S3-compatible stores** (AWS, RustFS) and **Azure Blob Storage / ADLS Gen2** (`az://container/prefix`; deployment on AKS with workload identity in [deploying.md](deploying.md#azure-aks-with-workload-identity)).

## Choose an isolation level

How exclusively ledge owns its storage is a trade-off between protection and what an enterprise can provision. Pick the strongest level you can get. Each level keeps the **data plane** exclusive to ledge; what changes is **who else administers the surrounding storage**, and so who could undo the isolation.

| Level | AWS | Azure | Who else can still undo the isolation |
| --- | --- | --- | --- |
| **A. Dedicated account** (strongest) | its own AWS account, bucket, KMS key | its own subscription (or resource group) and storage account | only the break-glass role and the organization's management account (SCP) |
| **B. Dedicated container in shared storage** | its own **bucket** in a shared account | its own **container** in a shared storage account | the account's administrators: anyone who can change the bucket policy (AWS) or role assignments and account settings (Azure) |
| **C. Dedicated prefix in a shared bucket** | a **prefix** (`s3://shared/ledge/`) in a shared bucket | (not needed: B already gives per-container isolation) | the bucket's administrators; and other readers of the bucket may see ledge's object **names** |

How the clouds line up: an Azure **storage account** is the management boundary (keys, network rules, versioning, encryption defaults). An Azure **container** is the unit that data-plane role assignments can target. On AWS, the bucket is both: bucket policies, versioning, Object Lock and default encryption are per bucket. So Azure's container-level setup (level B) corresponds to a **dedicated bucket** on AWS. A prefix in a shared bucket (level C) is the weaker case that AWS adds.

Level B is common in enterprises where a platform team owns the storage account or AWS account and its administrator identity can't be removed. That is acceptable if those administrators are few, use just-in-time access, and are audited. Layer 2 (immutability, #36) then protects history even from them.

ledge works the same at every level: it takes a location (`s3://bucket/prefix` or `az://container/prefix`) and never needs bucket- or account-level permissions.

## Checklist (AWS)

- [ ] A **dedicated bucket** (level B), ideally in a **dedicated account** (level A). For level C, see [a prefix in a shared bucket](#level-c-a-prefix-in-a-shared-bucket-aws).
- [ ] **Block Public Access** on (account and bucket).
- [ ] A **bucket policy** that denies data access to every principal except ledge's role and a break-glass role (below).
- [ ] **SSE-KMS** with a customer-managed key whose **key policy** allows only ledge's role (and the break-glass role) to use it.
- [ ] **Versioning** on, with a lifecycle rule that keeps noncurrent versions for your recovery window (e.g. 30 days).
- [ ] An **SCP** (AWS Organizations) that stops anyone except break-glass from changing the bucket policy, Object Lock, lifecycle or the key policy.
- [ ] Ledge's role is **only assumable by ledge's Kubernetes ServiceAccount** (IRSA trust condition on `sub`, or EKS Pod Identity association; chart values in [deploying.md](deploying.md#workload-identity)).
- [ ] **Cross-account replication** to a backup bucket in another account.
- [ ] **CloudTrail data events** for the bucket, alerting on any principal other than ledge's role.

## 1. Isolation

### Ledge's role: the only data-plane identity

Ledge needs these actions on its prefix, and nothing else (no bucket administration):

```text
s3:GetObject  s3:PutObject  s3:DeleteObject  s3:ListBucket
s3:AbortMultipartUpload  s3:ListMultipartUploadParts
kms:Encrypt  kms:Decrypt  kms:GenerateDataKey   (on the bucket's key)
```

On EKS, bind it to the ServiceAccount only, e.g. with IRSA:

```json
"Condition": {
  "StringEquals": {
    "oidc.eks.REGION.amazonaws.com/id/CLUSTER:sub": "system:serviceaccount:ledge:ledge",
    "oidc.eks.REGION.amazonaws.com/id/CLUSTER:aud": "sts.amazonaws.com"
  }
}
```

### Bucket policy: deny everyone else

An explicit **Deny** wins over any **Allow**, including `s3:*` grants to administrator roles in the same account:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Sid": "OnlyLedge",
      "Effect": "Deny",
      "Principal": "*",
      "Action": ["s3:GetObject*", "s3:PutObject*", "s3:DeleteObject*", "s3:ListBucket*",
                 "s3:RestoreObject", "s3:ReplicateObject", "s3:ReplicateDelete"],
      "Resource": ["arn:aws:s3:::LEDGE_BUCKET", "arn:aws:s3:::LEDGE_BUCKET/*"],
      "Condition": {
        "ArnNotEquals": {"aws:PrincipalArn": [
          "arn:aws:iam::ACCOUNT:role/ledge-server",
          "arn:aws:iam::ACCOUNT:role/ledge-replication",
          "arn:aws:iam::ACCOUNT:role/ledge-breakglass"
        ]}
      }
    },
    {
      "Sid": "TLSOnly",
      "Effect": "Deny",
      "Principal": "*",
      "Action": "s3:*",
      "Resource": ["arn:aws:s3:::LEDGE_BUCKET", "arn:aws:s3:::LEDGE_BUCKET/*"],
      "Condition": {"Bool": {"aws:SecureTransport": "false"}}
    }
  ]
}
```

Notes:
- `aws:PrincipalArn` is the **role** ARN for assumed-role sessions, so every session of `ledge-server` matches.
- The replication role only needs to be listed if you replicate (layer 5).
- The console, S3 Inventory and similar tools stop working for everyone else. That is the point; use the break-glass role, with alerting, if you must look.

### KMS: a second, independent gate

With SSE-KMS and a key policy that allows only ledge's role (and break-glass) to decrypt, someone who gets read access to the bucket still can't read the data. Keep the key's administrators separate from the bucket's.

### Who can still get in, and how to stop them

- **Anyone who can edit the bucket policy** (`s3:PutBucketPolicy`) can remove the Deny. **Anyone who can edit the key policy** can grant themselves decrypt.
- **The account root user** can do both.

Close this at the organization level with a **service control policy** on the lake account:

```json
{
  "Version": "2012-10-17",
  "Statement": [{
    "Sid": "ProtectLedgeBucket",
    "Effect": "Deny",
    "Action": [
      "s3:PutBucketPolicy", "s3:DeleteBucketPolicy",
      "s3:PutBucketObjectLockConfiguration", "s3:PutLifecycleConfiguration",
      "s3:PutBucketVersioning", "s3:PutReplicationConfiguration", "s3:DeleteBucket",
      "kms:PutKeyPolicy", "kms:ScheduleKeyDeletion", "kms:DisableKey"
    ],
    "Resource": "*",
    "Condition": {
      "ArnNotLike": {"aws:PrincipalArn": "arn:aws:iam::*:role/ledge-breakglass"}
    }
  }]
}
```

SCPs apply to a member account's root user too, but **not to the organization's management account**. So keep the lake in a **member account**, and keep the management account (the only one that can change SCPs) separate, with few people and MFA.

### Level C: a prefix in a shared bucket (AWS)

When ledge must share a bucket, give it a prefix such as `ledge/` (`LEDGE_STORAGE=s3://shared-bucket/ledge`) and make the prefix exclusive:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Sid": "OnlyLedgeInItsPrefix",
      "Effect": "Deny",
      "Principal": "*",
      "Action": ["s3:GetObject*", "s3:PutObject*", "s3:DeleteObject*", "s3:RestoreObject"],
      "Resource": "arn:aws:s3:::SHARED_BUCKET/ledge/*",
      "Condition": {"ArnNotEquals": {"aws:PrincipalArn": [
        "arn:aws:iam::ACCOUNT:role/ledge-server", "arn:aws:iam::ACCOUNT:role/ledge-breakglass"
      ]}}
    },
    {
      "Sid": "LedgeListsOnlyItsPrefix",
      "Effect": "Deny",
      "Principal": {"AWS": "arn:aws:iam::ACCOUNT:role/ledge-server"},
      "Action": "s3:ListBucket",
      "Resource": "arn:aws:s3:::SHARED_BUCKET",
      "Condition": {"StringNotLike": {"s3:prefix": ["ledge/*", "ledge"]}}
    },
    {
      "Sid": "LedgeKeyOnly",
      "Effect": "Deny",
      "Principal": "*",
      "Action": "s3:PutObject",
      "Resource": "arn:aws:s3:::SHARED_BUCKET/ledge/*",
      "Condition": {"StringNotEqualsIfExists": {
        "s3:x-amz-server-side-encryption-aws-kms-key-id": "arn:aws:kms:REGION:ACCOUNT:key/LEDGE_KEY"
      }}
    }
  ]
}
```

What you give up, compared with a dedicated bucket:
- **Object names may be visible.** `s3:ListBucket` is a bucket-level permission. Anyone else allowed to list the bucket without a prefix condition sees ledge's keys (`ledge/data/…`, and branch names under `ledge/_ledge/refs/…`), though not their contents. Restrict other teams' `ListBucket` grants with `s3:prefix` conditions if names matter.
- **Bucket-wide settings are shared:** versioning, Object Lock enablement, default encryption, Block Public Access, and the bucket policy itself. Whoever can edit the bucket policy can remove the Deny, so treat the bucket's administrators as trusted (and audit them).
- **Encryption with ledge's own key:** the bucket's default key is shared, so set ledge's key per request with `AWS_SERVER_SIDE_ENCRYPTION=aws:kms` and `AWS_SSE_KMS_KEY_ID=<ledge key ARN>` in ledge's environment. The `LedgeKeyOnly` statement rejects writes to the prefix that name **another** key. It uses `…IfExists` because multipart `UploadPart` requests carry no encryption header (the key is fixed when the upload starts); a write with no header at all falls back to the bucket's default key, so make sure ledge's environment sets both variables. The key policy should allow only ledge's role, as in level A. (Validating this setup end to end is part of #36.)
- **Prefix-filtered rules still work:** lifecycle rules (noncurrent versions) and replication rules can filter on `ledge/`. Object Lock **default** retention is bucket-wide, so immutability at level C relies on per-object retention set by ledge (#36).

### Terraform sketch

```hcl
resource "aws_s3_bucket" "ledge" {
  bucket              = "acme-ledge"
  object_lock_enabled = true # optional now; needed for layer 2 later
}

resource "aws_s3_bucket_public_access_block" "ledge" {
  bucket                  = aws_s3_bucket.ledge.id
  block_public_acls       = true
  block_public_policy     = true
  ignore_public_acls      = true
  restrict_public_buckets = true
}

resource "aws_s3_bucket_versioning" "ledge" {
  bucket = aws_s3_bucket.ledge.id
  versioning_configuration { status = "Enabled" }
}

resource "aws_s3_bucket_server_side_encryption_configuration" "ledge" {
  bucket = aws_s3_bucket.ledge.id
  rule {
    apply_server_side_encryption_by_default {
      sse_algorithm     = "aws:kms"
      kms_master_key_id = aws_kms_key.ledge.arn
    }
    bucket_key_enabled = true
  }
}

resource "aws_s3_bucket_lifecycle_configuration" "ledge" {
  bucket = aws_s3_bucket.ledge.id
  rule {
    id     = "keep-noncurrent-30d"
    status = "Enabled"
    filter {}
    noncurrent_version_expiration { noncurrent_days = 30 }
    abort_incomplete_multipart_upload { days_after_initiation = 2 }
  }
}

resource "aws_s3_bucket_policy" "ledge" {
  bucket = aws_s3_bucket.ledge.id
  policy = file("ledge-bucket-policy.json") # the policy above
}
```

## 5. Recovery

- **Versioning plus a noncurrent-version lifecycle rule** (above) lets you undo deletes and overwrites within the window. For ledge that includes branch refs: an attacker can move a branch, but its previous versions survive, and `ledge reset --hard <previous commit>` restores it.
- **Cross-account replication** (S3 Replication of all objects, with delete-marker replication **off**) to a bucket in a **separate account**, ideally with its own Object Lock. A compromise of the primary account can then not erase the copy.
- Backups and restores (what to copy, in which order, and how to recover a moved branch, a deleted repository or a lost account): [backup-restore.md](backup-restore.md).

## 2. Immutability (planned, #36)

Isolation stops other identities. It doesn't stop the account owner or a compromised ledge. **S3 Object Lock in compliance mode** does: nobody, root included, can delete a locked object version or shorten its retention.

ledge writes most objects once (data, commits, trees, tags), which suits Object Lock. Branch refs and staging records are overwritten. On a versioned bucket, an overwrite creates a new version, so a lock keeps old versions instead of blocking writes, at the cost of storage for every version during the retention period. Before recommending a setup, #36 will validate:
- ledge's conditional writes and multipart uploads on a bucket with default retention (uploads with retention need a checksum header);
- garbage collection that skips locked objects;
- the storage overhead of retaining staging and ref versions.

Until then, enable Object Lock **on the bucket** (it must be on for retention to be used later), but don't set a default retention.

## Azure Blob / ADLS Gen2

The same layers, with Azure's tools. At **level A**, the storage account (and ideally its subscription) is ledge's. At **level B**, ledge gets **one container** in a shared storage account:
- **Data role at container scope:** assign *Storage Blob Data Contributor* to ledge's managed identity on the **container** (`…/storageAccounts/<account>/blobServices/default/containers/<container>`), not on the account. Federate the identity to ledge's Kubernetes ServiceAccount (workload identity).
- **Direct reads ([design 0028](design/0028-direct-reads.md)):** to sign user delegation SAS URLs for clients, also assign *Storage Blob Delegator* to ledge's managed identity at the storage **account** scope (it allows only requesting a delegation key, not direct blob access outside ledge's data role). Leave `LEDGE_DIRECT_READS_ALLOW_PLAIN=false` unless you intentionally accept relaxing single-identity isolation so clients with their own bucket credentials can read raw `az://` / `s3://` URIs without ledge authorization or audit logging.
- **Nobody else has data roles that reach the container.** Data roles assigned at the account, resource-group, subscription or management-group scope include every container. Remove them, or add an **ABAC condition** to them that excludes ledge's container, e.g. `@Resource[Microsoft.Storage/storageAccounts/blobServices/containers:name] StringNotEquals 'ledge'`. ADLS Gen2 **ACLs can't** restrict someone who holds a data role: RBAC is checked first, and a matching role grants access without consulting ACLs.
- **Shared keys off for the whole account** (`allowSharedKeyAccess: false`). Account keys, and SAS tokens signed with them, reach every container. Anyone with the `listKeys` action (e.g. *Contributor* on the account) could otherwise bypass the container scope. If the shared account must keep keys for other workloads, container-level exclusivity doesn't hold against key holders; use level A.
- **Encryption with ledge's own key:** an **encryption scope** backed by a customer-managed key in Key Vault, set as the container's default with `denyEncryptionScopeOverride: true`.
- **What stays account-wide:** network rules and private endpoints, versioning and soft delete, and the account's administrators. *Owner* and *User Access Administrator* (at any scope above the container) can grant themselves data roles. Keep those roles in a small group under **PIM** (just-in-time, with approval and alerts), and use Azure Policy and resource locks to stop configuration changes.

At both levels:
- **Humans get no data roles** on ledge's container.
- **Owner** and **User Access Administrator** can grant themselves data roles. Keep those roles in a small group under **PIM** (just-in-time, with approval and alerts), and use Azure Policy and resource locks to stop configuration changes.
- **Customer-managed keys** in Key Vault, usable only by ledge's identity (level A: the account's key; level B: the container's encryption scope).
- **Immutability:** use **version-level immutability** with blob versioning; it can be enabled per container. Overwrites then create new versions, which ledge's ref updates need. A container-level locked time-based policy would block them.
- **Recovery:** soft delete, versioning, and object replication (per container) to a storage account in another subscription.

## Checking your setup

- **From a non-ledge identity** (e.g. an admin), `aws s3 ls s3://LEDGE_BUCKET` and `aws s3 cp` should be denied, and `ledge` through the server should still work.
- **CloudTrail:** data events for the bucket should show only ledge's role (plus replication).
- **Policies:** try to change the bucket policy as an account admin; the SCP should deny it.
