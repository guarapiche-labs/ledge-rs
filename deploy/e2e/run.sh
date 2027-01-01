#!/usr/bin/env bash
# End-to-end test on a Kubernetes cluster (kind in CI).
#
# Expects: kubectl pointing at the cluster, the image $IMAGE already loaded
# into it, and a `ledge` CLI at $LEDGE (copied out of that same image).
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
IMAGE="${IMAGE:?set IMAGE, e.g. ghcr.io/guarapiche-labs/ledge-rs:e2e}"
LEDGE="${LEDGE:?path to the ledge CLI}"
ADMIN_ID=LKE2EADMIN0000000001
ADMIN_SECRET="$(head -c 24 /dev/urandom | base64 | tr -d '/+=')"
step() { printf '\n=== %s\n' "$*"; }

step "S3 store (RustFS) and bucket"
kubectl apply -f "$here/rustfs.yaml"
kubectl rollout status deploy/rustfs --timeout=180s
kubectl wait --for=condition=complete job/create-bucket --timeout=180s

step "ledge (Helm chart, 2 replicas, auth on, signed commits, GC CronJob)"
kubectl create secret generic ledge-admin --from-literal=key-id="$ADMIN_ID" --from-literal=secret="$ADMIN_SECRET"
# signed commits (ADR 0009): a fresh Ed25519 key, as the docs tell operators to make one
openssl genpkey -algorithm ed25519 -out /tmp/signing-key.pem
kubectl create secret generic ledge-signing --from-file=signing-key.pem=/tmp/signing-key.pem
helm install ledge "$here/../helm/ledge" --wait --timeout 5m \
  --set image.repository="${IMAGE%:*}" --set image.tag="${IMAGE##*:}" --set image.pullPolicy=Never \
  --set storage=s3://ledge/ledge \
  --set s3.endpoint=http://rustfs:9000 --set s3.allowHttp=true --set s3.existingSecret=s3-creds \
  --set auth.bootstrapAdmin.existingSecret=ledge-admin \
  --set gc.enabled=true --set 'gc.repositories={e2e}' --set gc.grace=0s --set gc.recoveryWindowDays=0 \
  --set fsck.enabled=true --set 'fsck.repositories={e2e}' --set fsck.sample=1 \
  --set signing.existingSecret=ledge-signing \
  --set 'auth.oidc.issuers={https://kubernetes.default.svc.cluster.local}' \
  --set auth.oidc.audience=ledge --set auth.oidc.kubernetesDiscovery=true
kubectl get pods -l app.kubernetes.io/name=ledge -o wide

kubectl port-forward svc/ledge 18080:8080 >/tmp/pf.log 2>&1 &
pf=$!
trap 'kill $pf 2>/dev/null || true' EXIT
for _ in $(seq 1 30); do curl -sf localhost:18080/readyz >/dev/null && break; sleep 1; done

export LEDGE_REPO=http://localhost:18080/e2e LEDGE_ACCESS_KEY_ID="$ADMIN_ID" LEDGE_SECRET_ACCESS_KEY="$ADMIN_SECRET"

step "admin creates a CI service principal"
curl -sf -u "$ADMIN_ID:$ADMIN_SECRET" -XPOST localhost:18080/api/v1/principals -H 'content-type: application/json' -d '{"name":"ci"}' >/dev/null
key="$(curl -sf -u "$ADMIN_ID:$ADMIN_SECRET" -XPOST localhost:18080/api/v1/principals/ci/keys)"
CI_ID="$(printf '%s' "$key" | python3 -c 'import json,sys; print(json.load(sys.stdin)["access_key_id"])')"
CI_SECRET="$(printf '%s' "$key" | python3 -c 'import json,sys; print(json.load(sys.stdin)["secret"])')"

step "run-branch workflow as ci"
"$LEDGE" init
if LEDGE_ACCESS_KEY_ID="$CI_ID" LEDGE_SECRET_ACCESS_KEY="$CI_SECRET" "$LEDGE" branch; then echo "FAIL: ci has no role yet"; exit 1; fi
"$LEDGE" access grant maintainer service:ci --scope e2e   # RBAC (ADR 0008): ci merges into protected main
export LEDGE_ACCESS_KEY_ID="$CI_ID" LEDGE_SECRET_ACCESS_KEY="$CI_SECRET"
"$LEDGE" branch run-1
printf 'a,b\n1,2\n' | "$LEDGE" put run-1 - out/2026/part-0.csv --content-type text/csv
"$LEDGE" commit run-1 -m "run 1 outputs" --author alice@example.com
if printf 'x' | "$LEDGE" put main - direct.txt; then echo "FAIL: main should be protected"; exit 1; fi

step "kill a replica mid-test: the service must keep serving"
victim="$(kubectl get pods -l app.kubernetes.io/name=ledge -o jsonpath='{.items[0].metadata.name}')"
kubectl delete pod "$victim" --wait=false
kill "$pf" 2>/dev/null || true  # the port-forward exits by itself if its pod was the victim
sleep 1
kubectl port-forward svc/ledge 18080:8080 >/tmp/pf.log 2>&1 &
pf=$!
for _ in $(seq 1 30); do curl -sf localhost:18080/readyz >/dev/null && break; sleep 1; done

"$LEDGE" merge run-1 main
test "$("$LEDGE" cat main out/2026/part-0.csv)" = "$(printf 'a,b\n1,2\n')"
log="$("$LEDGE" log run-1 -n 1)"
grep -q "Author: alice@example.com" <<<"$log"
grep -q "Commit: ci" <<<"$log"
"$LEDGE" --json log -n 5 | python3 -c 'import json,sys; c=json.load(sys.stdin); assert len(c[0]["commit"]["parents"]) == 2, c'

step "every commit made through the server is signed and verifies"
log="$("$LEDGE" log main -n 1)"  # not `| grep -q` under pipefail (#95)
grep -q '^Signed: ed25519 key ' <<<"$log"
"$LEDGE" verify main

step "garbage collection CronJob (as admin)"
export LEDGE_ACCESS_KEY_ID="$ADMIN_ID" LEDGE_SECRET_ACCESS_KEY="$ADMIN_SECRET"
"$LEDGE" branch scratch
printf 'junk' | "$LEDGE" put scratch - junk.bin
"$LEDGE" commit scratch -m junk
"$LEDGE" branch -d scratch
kubectl create job --from=cronjob/ledge-gc gc-now
kubectl wait --for=condition=complete job/gc-now --timeout=180s
kubectl logs job/gc-now | tee /tmp/gc.json
python3 -c 'import json; r=json.load(open("/tmp/gc.json")); assert r["data_deleted"] >= 1 and not r["dry_run"], r'
test "$("$LEDGE" cat main out/2026/part-0.csv)" = "$(printf 'a,b\n1,2\n')"

step "integrity check CronJob (fsck, re-hashing all data)"
kubectl create job --from=cronjob/ledge-fsck fsck-now
kubectl wait --for=condition=complete job/fsck-now --timeout=180s
kubectl logs job/fsck-now | tee /tmp/fsck.json
python3 -c 'import json; r=json.load(open("/tmp/fsck.json")); assert r["problems"] == [] and r["commits"] > 1 and r["data_verified"] >= 1, r'

step "OIDC: a pod signs in with its own service-account token (#20)"
kubectl create serviceaccount e2e-client
kubectl apply -f - <<'YAML'
apiVersion: v1
kind: Pod
metadata: {name: oidc-client}
spec:
  serviceAccountName: e2e-client
  restartPolicy: Never
  containers:
    - name: curl
      image: docker.io/curlimages/curl:8.11.1
      command: [sh, -c]
      args:
        - |
          set -e
          ok=$(curl -s -H "Authorization: Bearer $(cat /tokens/ledge)" http://ledge:8080/api/v1/whoami)
          wrong=$(curl -s -o /dev/null -w '%{http_code}' \
            -H "Authorization: Bearer $(cat /var/run/secrets/kubernetes.io/serviceaccount/token)" \
            http://ledge:8080/api/v1/whoami)
          echo "OK $ok"
          echo "WRONG_AUDIENCE $wrong"
      volumeMounts: [{name: tokens, mountPath: /tokens}]
  volumes:
    - name: tokens
      projected:
        sources:
          - serviceAccountToken: {path: ledge, audience: ledge, expirationSeconds: 600}
YAML
kubectl wait --for=jsonpath='{.status.phase}'=Succeeded pod/oidc-client --timeout=120s
kubectl logs oidc-client | tee /tmp/oidc.txt
# the projected token (aud: ledge) names the service account; the default token (aud: the API server) is refused
grep -q '^OK .*"name":"system:serviceaccount:default:e2e-client"' /tmp/oidc.txt
grep -q '^WRONG_AUDIENCE 401$' /tmp/oidc.txt

step "merges reach their branch's owner through any replica (design 0019)"
# As admin (maintainer of the protected main). The merges go through the
# Service from inside the cluster, so they land on both replicas.
export LEDGE_ACCESS_KEY_ID="$ADMIN_ID" LEDGE_SECRET_ACCESS_KEY="$ADMIN_SECRET"
for i in 1 2 3 4 5 6 7 8; do
  "$LEDGE" branch "burst-$i"
  printf '%s' "$i" | "$LEDGE" put "burst-$i" - "burst/$i.txt"
  "$LEDGE" commit "burst-$i" -m "burst $i"
done
kubectl run merge-burst --image=docker.io/curlimages/curl:8.11.1 --restart=Never \
  --env="ID=$ADMIN_ID" --env="SECRET=$ADMIN_SECRET" --command -- sh -c '
    for i in 1 2 3 4 5 6 7 8; do
      curl -s -o /dev/null -w "%{http_code}\n" -u "$ID:$SECRET" -XPOST \
        -H "content-type: application/json" -d "{\"source\":\"burst-$i\"}" \
        http://ledge:8080/api/v1/repos/e2e/branches/main/merge &
    done
    wait'
kubectl wait --for=jsonpath='{.status.phase}'=Succeeded pod/merge-burst --timeout=120s
kubectl logs merge-burst | tee /tmp/burst.txt
test "$(grep -c '^201$' /tmp/burst.txt)" = 8
for i in 1 2 3 4 5 6 7 8; do test "$("$LEDGE" cat main "burst/$i.txt")" = "$i"; done
forwarded=0
for p in $(kubectl get pods -l app.kubernetes.io/name=ledge -o jsonpath='{.items[*].metadata.name}'); do
  kubectl port-forward "pod/$p" 19091:9090 >/dev/null 2>&1 &
  ppf=$!
  sleep 2
  curl -sf localhost:19091/metrics -o "/tmp/metrics-$p.txt"
  kill $ppf
  grep -q '^ledge_peers 2$' "/tmp/metrics-$p.txt"   # each replica sees both
  n="$(awk '/^ledge_merge_forwarded_total\{result="forwarded"\}/ {print $2}' "/tmp/metrics-$p.txt")"
  forwarded=$((forwarded + ${n:-0}))
done
echo "forwarded merges: $forwarded"
# 8 merges over 2 replicas: all landing on the owner has odds of 1 in 256
test "$forwarded" -ge 1

step "metrics"
kubectl port-forward svc/ledge 19090:9090 >/dev/null 2>&1 &
mpf=$!
sleep 2
# Not `curl | grep -q`: grep exits at the first match, curl then fails writing
# to the closed pipe (exit 23), and pipefail turns that into a failure.
curl -sf localhost:19090/metrics -o /tmp/metrics.txt
grep -q 'ledge_http_requests_total' /tmp/metrics.txt
kill $mpf

step "PASS"
