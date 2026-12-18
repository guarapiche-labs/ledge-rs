# Securing the storage

ledge's access control (roles, [ADR 0008](adr/0008-rbac-roles-and-scopes.md)) only applies to requests that go **through ledge**. Everything ledge stores is ordinary objects in a bucket: data, commits, trees, refs, and the service principals and role bindings in `_ledge-server/`. Anyone who can write that bucket directly can delete data, forge history or make themselves a ledge admin.

This guide closes that gap. The reasoning is in [design 0004](design/0004-storage-protection.md); this page is the how-to.

> **Principle:** exactly **one identity talks to the storage: ledge's**. People and pipelines get access through ledge (RBAC), never to the bucket.
> As a consequence, a commit's *author* and *committer* are the only record of who did what. Storage audit logs only ever show ledge's role.

| Layer | Protects against | Status |
| --- | --- | --- |
| 1. Isolation | other identities reading or writing the bucket | **do it now** (this page) |
| 2. Immutability | admins and a compromised ledge destroying history | planned: #36 (validate before relying on it) |
| 3. Detection (`ledge fsck`) | silent tampering or loss | planned: #35 |
| 4. Tamper-evident attribution | forged commits, planted principals | planned: #31 |
| 5. Recovery | loss of the primary account | **do it now** (this page) |

Supported storage today: **S3 and S3-compatible stores** (AWS, RustFS). Azure Blob / ADLS Gen2 is not supported yet ([#81](https://github.com/gfvioli/ledge-rs/issues/81)); the Azure notes below are for when it is.

## Checklist (AWS)

- [ ] A **dedicated bucket** (ideally a **dedicated account**) for ledge. No other workloads.
- [ ] **Block Public Access** on (account and bucket).
- [ ] A **bucket policy** that denies data access to every principal except ledge's role and a break-glass role (below).
- [ ] **SSE-KMS** with a customer-managed key whose **key policy** allows only ledge's role (and the break-glass role) to use it.
- [ ] **Versioning** on, with a lifecycle rule that keeps noncurrent versions for your recovery window (e.g. 30 days).
- [ ] An **SCP** (AWS Organizations) that stops anyone except break-glass from changing the bucket policy, Object Lock, lifecycle or the key policy.
- [ ] Ledge's role is **only assumable by ledge's Kubernetes ServiceAccount** (IRSA trust condition on `sub`, or EKS Pod Identity association).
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
- A restore runbook is tracked in #64.

## 2. Immutability (planned, #36)

Isolation stops other identities. It doesn't stop the account owner or a compromised ledge. **S3 Object Lock in compliance mode** does: nobody, root included, can delete a locked object version or shorten its retention.

ledge writes most objects once (data, commits, trees, tags), which suits Object Lock. Branch refs and staging records are overwritten. On a versioned bucket, an overwrite creates a new version, so a lock keeps old versions instead of blocking writes, at the cost of storage for every version during the retention period. Before recommending a setup, #36 will validate:
- ledge's conditional writes and multipart uploads on a bucket with default retention (uploads with retention need a checksum header);
- garbage collection that skips locked objects;
- the storage overhead of retaining staging and ref versions.

Until then, enable Object Lock **on the bucket** (it must be on for retention to be used later), but don't set a default retention.

## Azure Blob / ADLS Gen2 (when supported, #81)

The same layers, with Azure's tools:
- **A dedicated storage account** with `allowSharedKeyAccess: false`, so only Entra ID identities work (no account keys, no SAS signed with them), and public network access restricted.
- A **data-plane role** (*Storage Blob Data Contributor*) for **ledge's managed identity only**, federated to its Kubernetes ServiceAccount (workload identity). Humans get no data roles.
- **Owner** and **User Access Administrator** can grant themselves data roles. Keep those roles in a small group under **PIM** (just-in-time, with approval and alerts), and use Azure Policy and resource locks to stop configuration changes.
- **Customer-managed keys** in Key Vault, usable only by ledge's identity.
- **Immutability:** use **version-level immutability** with blob versioning. Overwrites then create new versions, which ledge's ref updates need. A container-level locked time-based policy would block them.
- **Recovery:** soft delete, versioning, and object replication to a storage account in another subscription.

## Checking your setup

- **From a non-ledge identity** (e.g. an admin), `aws s3 ls s3://LEDGE_BUCKET` and `aws s3 cp` should be denied, and `ledge` through the server should still work.
- **CloudTrail:** data events for the bucket should show only ledge's role (plus replication).
- **Policies:** try to change the bucket policy as an account admin; the SCP should deny it.
