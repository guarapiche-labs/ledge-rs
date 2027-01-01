//! Record integrity (#31, design 0004 layer 4): principals and role bindings
//! written straight into storage, or altered there, are ignored.

use std::collections::HashSet;
use std::sync::Arc;

use argon2::PasswordHasher;
use base64::Engine;
use ledge_rs_server::access::{Role, Subject, SubjectKind};
use ledge_rs_server::identity::Authenticator;
use ledge_rs_server::integrity::Integrity;
use ledge_rs_server::principals::PrincipalStore;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt, PutPayload};

const ADMIN_ID: &str = "LKINTEGRITYADMIN0001";
const ADMIN_SECRET: &str = "integrity-test-admin-secret";
const KEY: &str = "an-integrity-key-of-at-least-32-characters";
const OLD_KEY: &str = "the-previous-integrity-key-32-characters!!";

fn basic(id: &str, secret: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{id}:{secret}"))
    )
}

#[allow(clippy::unnecessary_wraps)] // always passed where an Option is expected
fn integrity(key: &str, previous: Option<&str>) -> Option<Arc<Integrity>> {
    Some(Arc::new(Integrity::new(key, previous).unwrap()))
}

async fn auth(store: &Arc<dyn ObjectStore>, i: Option<Arc<Integrity>>) -> Authenticator {
    let principals = PrincipalStore::new(store.clone(), "lake").with_integrity(i);
    principals
        .bootstrap_admin("admin", ADMIN_ID, ADMIN_SECRET)
        .await
        .unwrap();
    Authenticator::new(principals, None, HashSet::new())
}

async fn raw_get(store: &Arc<dyn ObjectStore>, key: &str) -> serde_json::Value {
    let b = store
        .get(&Path::from(key))
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    serde_json::from_slice(&b).unwrap()
}

async fn raw_put(store: &Arc<dyn ObjectStore>, key: &str, v: &serde_json::Value) {
    store
        .put(
            &Path::from(key),
            PutPayload::from(serde_json::to_vec(v).unwrap()),
        )
        .await
        .unwrap();
}

fn service(name: &str) -> Subject {
    Subject {
        kind: SubjectKind::Service,
        name: name.into(),
    }
}

#[tokio::test]
async fn planted_and_altered_records_are_ignored() {
    let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let a = auth(&store, integrity(KEY, None)).await;
    let ci = a.principals.create("ci", false).await.unwrap();
    let key = a.principals.create_key("ci").await.unwrap();
    a.access
        .grant(service("ci"), Role::Writer, "sales", "admin")
        .await
        .unwrap();
    let ci_auth = basic(&key.access_key_id, &key.secret);
    let p = a.authenticate(Some(&ci_auth)).await.unwrap();
    assert_eq!(p.name, ci.name);
    assert_eq!(
        a.access.role(&p, "sales").await.unwrap(),
        Some(Role::Writer)
    );

    // 1. A planted admin principal with a key whose secret the attacker knows.
    let hash = argon2::Argon2::default()
        .hash_password(b"attacker-secret")
        .unwrap()
        .to_string();
    let evil_id = "LKEVILEVILEVILEVIL01";
    raw_put(
        &store,
        "lake/_ledge-server/principals/evil.json",
        &serde_json::json!({"name": "evil", "admin": true, "created_ms": 0,
            "keys": [{"id": evil_id, "secret_hash": hash, "created_ms": 0}]}),
    )
    .await;
    raw_put(
        &store,
        &format!("lake/_ledge-server/keys/{evil_id}"),
        &serde_json::json!({"principal": "evil"}),
    )
    .await;
    assert!(
        a.authenticate(Some(&basic(evil_id, "attacker-secret")))
            .await
            .is_err()
    );
    let names: Vec<String> = a
        .principals
        .list()
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.name)
        .collect();
    assert_eq!(names, ["admin", "ci"]);

    // 2. A copy of a valid record under another name.
    let ci_rec = raw_get(&store, "lake/_ledge-server/principals/ci.json").await;
    raw_put(&store, "lake/_ledge-server/principals/ci2.json", &ci_rec).await;
    assert!(a.principals.get("ci2").await.is_err());

    // 3. Granting ourselves admin in the stored bindings: the whole document
    //    is ignored (fail closed) until an admin grants again through ledge.
    let mut doc = raw_get(&store, "lake/_ledge-server/access/bindings.json").await;
    doc["bindings"][0]["role"] = "admin".into();
    raw_put(&store, "lake/_ledge-server/access/bindings.json", &doc).await;
    let fresh = Authenticator::new(
        PrincipalStore::new(store.clone(), "lake").with_integrity(integrity(KEY, None)),
        None,
        HashSet::new(),
    ); // no cached bindings
    let p = fresh.authenticate(Some(&ci_auth)).await.unwrap();
    assert_eq!(fresh.access.role(&p, "sales").await.unwrap(), None);
    fresh
        .access
        .grant(service("ci"), Role::Reader, "sales", "admin")
        .await
        .unwrap();
    assert_eq!(
        fresh.access.role(&p, "sales").await.unwrap(),
        Some(Role::Reader)
    );
    assert_eq!(
        fresh.access.list().await.unwrap().len(),
        1,
        "the tampered binding is gone"
    );

    // 4. Making an existing principal an admin in storage disables it.
    let mut rec = raw_get(&store, "lake/_ledge-server/principals/ci.json").await;
    rec["admin"] = true.into();
    raw_put(&store, "lake/_ledge-server/principals/ci.json", &rec).await;
    let fresh = Authenticator::new(
        PrincipalStore::new(store.clone(), "lake").with_integrity(integrity(KEY, None)),
        None,
        HashSet::new(),
    );
    assert!(fresh.authenticate(Some(&ci_auth)).await.is_err());
    // ...and an admin can clean it up.
    fresh.principals.delete("ci").await.unwrap();
    assert!(fresh.principals.get("ci").await.is_err());
}

/// Turning integrity on for an existing deployment, and rotating the key.
#[tokio::test]
async fn adopting_and_rotating() {
    let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let plain = auth(&store, None).await;
    plain.principals.create("ci", false).await.unwrap();
    let key = plain.principals.create_key("ci").await.unwrap();
    plain
        .access
        .grant(service("ci"), Role::Writer, "*", "admin")
        .await
        .unwrap();
    let ci_auth = basic(&key.access_key_id, &key.secret);

    // Integrity on, without adopting: unsealed records are ignored, but the
    // bootstrap admin (from configuration) still gets in.
    let strict = auth(&store, integrity(KEY, None)).await;
    assert!(strict.authenticate(Some(&ci_auth)).await.is_err());
    assert!(
        strict
            .authenticate(Some(&basic(ADMIN_ID, ADMIN_SECRET)))
            .await
            .unwrap()
            .admin
    );
    assert_eq!(
        strict.access.reseal(false).await.unwrap(),
        Some("ignored (no valid MAC)")
    );

    // Adopting seals what is there (the operator vouches for it once).
    let adopted = strict.principals.reseal(true).await.unwrap();
    assert_eq!(adopted, [("ci".to_owned(), "adopted (was unsealed)")]);
    assert_eq!(
        strict.access.reseal(true).await.unwrap(),
        Some("adopted (was unsealed)")
    );
    let fresh = auth(&store, integrity(KEY, None)).await;
    let p = fresh.authenticate(Some(&ci_auth)).await.unwrap();
    assert_eq!(
        fresh.access.role(&p, "x").await.unwrap(),
        Some(Role::Writer)
    );

    // Rotation: the old key is accepted as "previous" and resealed.
    let rotated =
        PrincipalStore::new(store.clone(), "lake").with_integrity(integrity(OLD_KEY, Some(KEY)));
    let resealed = rotated.reseal(false).await.unwrap();
    assert_eq!(resealed.len(), 2, "admin and ci: {resealed:?}");
    assert!(
        resealed
            .iter()
            .all(|(_, w)| *w == "resealed (previous key)")
    );
    let only_new = auth(&store, integrity(OLD_KEY, None)).await;
    assert!(only_new.authenticate(Some(&ci_auth)).await.is_ok());
}

/// Replicas starting together, the first time integrity is on, over an
/// unsealed bootstrap-admin record: all converge and the admin can log in.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_bootstrap_over_an_unsealed_admin() {
    let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    auth(&store, None).await; // unsealed admin record with its key
    let starts = (0..4).map(|_| {
        let store = store.clone();
        tokio::spawn(async move {
            PrincipalStore::new(store, "lake")
                .with_integrity(integrity(KEY, None))
                .bootstrap_admin("admin", ADMIN_ID, ADMIN_SECRET)
                .await
        })
    });
    for s in futures::future::join_all(starts).await {
        s.unwrap().unwrap();
    }
    let a = Authenticator::new(
        PrincipalStore::new(store.clone(), "lake").with_integrity(integrity(KEY, None)),
        None,
        HashSet::new(),
    );
    assert!(
        a.authenticate(Some(&basic(ADMIN_ID, ADMIN_SECRET)))
            .await
            .unwrap()
            .admin
    );
}

#[tokio::test]
async fn legacy_records_keep_mac_and_expiry_tampering_is_rejected() {
    #[derive(serde::Serialize)]
    struct LegacyKey {
        id: &'static str,
        secret_hash: String,
        created_ms: i64,
    }
    #[derive(serde::Serialize)]
    struct LegacyPrincipal {
        name: &'static str,
        admin: bool,
        created_ms: i64,
        keys: Vec<LegacyKey>,
    }

    let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let i = Integrity::new(KEY, None).unwrap();

    // 1. A legacy MAC'd principal record written WITHOUT the `expires_ms` field
    //    must still verify after deserialization and re-serialization.
    let hash = argon2::Argon2::default()
        .hash_password(b"legacy-secret-0123456789")
        .unwrap()
        .to_string();
    let legacy_id = "LKLEGACYKEY000000001";
    let legacy_struct = LegacyPrincipal {
        name: "legacy",
        admin: false,
        created_ms: 1000,
        keys: vec![LegacyKey {
            id: legacy_id,
            secret_hash: hash,
            created_ms: 1000,
        }],
    };
    let loc = "principals/legacy.json";
    let body = serde_json::to_vec(&legacy_struct).unwrap();
    let mut legacy: serde_json::Value = serde_json::from_slice(&body).unwrap();
    legacy["mac"] = serde_json::Value::String(i.seal(loc, &body));
    raw_put(&store, "lake/_ledge-server/principals/legacy.json", &legacy).await;
    raw_put(
        &store,
        &format!("lake/_ledge-server/keys/{legacy_id}"),
        &serde_json::json!({"principal": "legacy"}),
    )
    .await;

    let a = auth(&store, integrity(KEY, None)).await;
    let p = a
        .authenticate(Some(&basic(legacy_id, "legacy-secret-0123456789")))
        .await
        .unwrap();
    assert_eq!(p.name, "legacy");
    assert_eq!(p.key_expires_ms, None);

    // 2. Tampering with `expires_ms` on a sealed expiring key invalidates the MAC.
    a.principals.create("svc", false).await.unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    let exp = now + 86_400_000;
    let k = a
        .principals
        .create_key_expiring("svc", Some(exp))
        .await
        .unwrap();
    let svc_auth = basic(&k.access_key_id, &k.secret);
    assert!(a.authenticate(Some(&svc_auth)).await.is_ok());

    let mut rec = raw_get(&store, "lake/_ledge-server/principals/svc.json").await;
    rec["keys"][0]["expires_ms"] = serde_json::json!(exp + 10 * 86_400_000);
    raw_put(&store, "lake/_ledge-server/principals/svc.json", &rec).await;

    let fresh = Authenticator::new(
        PrincipalStore::new(store.clone(), "lake").with_integrity(integrity(KEY, None)),
        None,
        HashSet::new(),
    );
    assert!(fresh.authenticate(Some(&svc_auth)).await.is_err());
}
