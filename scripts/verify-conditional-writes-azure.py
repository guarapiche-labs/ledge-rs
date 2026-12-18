#!/usr/bin/env python3
"""Check that Azure Blob Storage (or Azurite) supports atomic conditional writes.

    uv run --with azure-storage-blob scripts/verify-conditional-writes-azure.py

The Azure counterpart of verify-conditional-writes.py (ADR 0004): the same
checks, as raw status codes, with the Blob service's `If-None-Match: *` and
`If-Match: <etag>` on Put Blob.

Environment: AZURE_STORAGE_CONNECTION_STRING (default: the Azurite
development account on 127.0.0.1:10000), AZURE_CONTAINER (default
ledge-cw-verify; created). `--create-only` just creates the container
(CI uses it for the test container). Exits non-zero if any check fails. Record results
in docs/verification/.
"""

import concurrent.futures as cf
import os
import sys

from azure.core import MatchConditions
from azure.core.exceptions import HttpResponseError, ResourceExistsError
from azure.storage.blob import BlobServiceClient

AZURITE = (
    "DefaultEndpointsProtocol=http;AccountName=devstoreaccount1;"
    "AccountKey=Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==;"
    "BlobEndpoint=http://127.0.0.1:10000/devstoreaccount1;"
)
svc = BlobServiceClient.from_connection_string(os.environ.get("AZURE_STORAGE_CONNECTION_STRING", AZURITE))
C = os.environ.get("AZURE_CONTAINER", "ledge-cw-verify")
container = svc.get_container_client(C)
failed = 0


def status(fn):
    try:
        fn()
        return 200
    except HttpResponseError as e:
        return int(e.status_code)


def check(name, got, want):
    global failed
    ok = got in want if isinstance(want, tuple) else got == want
    failed += not ok
    print(f"{'PASS' if ok else 'FAIL'}  {name}: got {got}, want {want}")


def put(key, body, **cond):
    container.get_blob_client(key).upload_blob(body, overwrite=True, **cond)


def create(key, body):
    # If-None-Match: *
    container.get_blob_client(key).upload_blob(body, overwrite=True, etag="*", match_condition=MatchConditions.IfModified)


def cas(key, body, etag):
    put(key, body, etag=etag, match_condition=MatchConditions.IfNotModified)


try:
    container.create_container()
except ResourceExistsError:
    pass
if "--create-only" in sys.argv:
    sys.exit(0)
container.get_blob_client("ref").delete_blob() if container.get_blob_client("ref").exists() else None

# Azure answers a failed If-None-Match: * on Put Blob with 409 BlobAlreadyExists
# (S3: 412); object_store maps both to AlreadyExists, which ledge treats as "exists".
check("create-only, new key", status(lambda: create("ref", b"1")), 200)
check("create-only, existing key", status(lambda: create("ref", b"2")), (409, 412))
etag = container.get_blob_client("ref").get_blob_properties().etag
check("CAS, current etag", status(lambda: cas("ref", b"3", etag)), 200)
check("CAS, stale etag", status(lambda: cas("ref", b"4", etag)), 412)
check("CAS, missing key", status(lambda: cas("absent", b"x", etag)), (404, 412))

for trial in range(5):
    etag = container.get_blob_client("ref").get_blob_properties().etag
    with cf.ThreadPoolExecutor(32) as ex:
        res = list(ex.map(lambda i: status(lambda: cas("ref", f"{trial}-{i}".encode(), etag)), range(32)))
    check(f"CAS race {trial}: winners", res.count(200), 1)
    check(f"CAS race {trial}: others rejected", sum(r in (409, 412) for r in res), 31)

for trial in range(3):
    key = f"create-race-{trial}"
    b = container.get_blob_client(key)
    if b.exists():
        b.delete_blob()
    with cf.ThreadPoolExecutor(32) as ex:
        res = list(ex.map(lambda i: status(lambda: create(key, str(i).encode())), range(32)))
    check(f"create race {trial}: winners", res.count(200), 1)

sys.exit(1 if failed else 0)
