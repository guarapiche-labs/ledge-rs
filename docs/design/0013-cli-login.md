# `ledge login`: OIDC device flow for people using the CLI

- **Status:** Draft, for review (no code yet)
- **Date:** 2026-12-19
- **Crates:** `ledge-rs-server` (one public endpoint), `ledge-rs-client` (device flow, token cache), `ledge-rs-cli` (`login`, `logout`), later `ledge-rs-py`

## Problem

People reach a ledge-server with OIDC (design 0002). Today the CLI takes a token from `LEDGE_TOKEN`, so someone has to obtain a JWT elsewhere and paste it: awkward, and it leaks tokens into shell history (#44). The **OAuth 2.0 Device Authorization Grant** (RFC 8628) is the standard fix for CLIs. The CLI shows a short code and a URL, the person signs in with their browser (with MFA and SSO, as usual), and the CLI receives tokens.

## Design

### 1. The server says how to log in

A new **public** endpoint (no credentials, like `/api/v1/openapi.json`):

```http
GET /api/v1/auth/oidc
{"issuer": "https://login.example.com/realms/data", "client_id": "ledge-cli", "scopes": ["openid", "profile", "email", "offline_access"]}
```

It is configured with `--oidc-cli-client-id` / `LEDGE_OIDC_CLI_CLIENT_ID` (chart `auth.oidc.cliClientId`), with the first configured issuer by default. It returns 404 when OIDC or the CLI client isn't configured. People then need only the server URL: `ledge --repo https://ledge.example.com/sales login`.

### 2. Which token

The CLI sends the **ID token** as the bearer token. ID tokens are always JWTs, with `aud` = the client id, on every IdP (Entra ID, Keycloak, Google, Okta, Dex). Access-token formats vary: some are opaque, others have an IdP-specific audience. kubectl's OIDC login does the same. So the server's `--oidc-audience` must accept the CLI's client id:
- **Proposed:** `--oidc-audience` becomes repeatable (e.g. `ledge` for workloads, `ledge-cli` for people). Each issuer may still have one name and groups claim configuration.

The client is a **public client**: no secret, as RFC 8628 intends for devices. It is registered in the IdP with the device grant enabled, and with refresh tokens (`offline_access`) if sessions should outlive the ID token (typically 1 h).

> **Security requirement (dedicated `client_id`):** Because `ledge-server` accepts any valid ID token from a trusted issuer whose `aud` matches one of the configured `--oidc-audience` values, the CLI's `client_id` **must be registered exclusively for `ledge`**—never shared with another application in the same IdP realm or tenant. Otherwise an ID token minted for that other application would also satisfy `ledge-server`'s audience check (`docs/deploying.md` must call this out explicitly).

### 3. The flow (client crate, so Python can reuse it)

1. Fetch `/api/v1/auth/oidc`, then the issuer's discovery document; it must list a `device_authorization_endpoint`.
2. `POST device_authorization_endpoint` (`client_id`, `scope`) returns `device_code`, `user_code`, `verification_uri[_complete]`, `interval`, `expires_in`.
3. Print the code and URL, and open the browser unless `--no-browser` is given or there is no display. Then poll the token endpoint with `grant_type=urn:ietf:params:oauth:grant-type:device_code`, honouring `interval`, `slow_down` (+5 s) and `authorization_pending`, until `expires_in` runs out.
4. Check the ID token's `iss`, `aud` and `exp` before saving. That is a sanity check only, without a signature check: the server verifies every request anyway. Print who logged in.

### 4. Token cache

- **Where:** `$XDG_CONFIG_HOME/ledge/credentials.json` (`~/.config/ledge/…`; `%APPDATA%\ledge\…` on Windows), overridable with `LEDGE_CREDENTIALS_FILE`.
- **What:** one entry per server base URL: issuer, client id, ID token, refresh token and expiry. No passwords; the access token is not stored, since it isn't used.
- **Protection:** created `0600` in a `0700` directory, rewritten atomically (temp file and rename). It refuses to read a file that other users can read on Unix (like `ssh` with keys). The OS keychain is a possible later improvement.
- **Use:** `Credentials::from_env()` keeps its order (`LEDGE_TOKEN`, `LEDGE_TOKEN_FILE`, access keys), then falls back to the cache entry for the server being called. An ID token that expires within 60 s is **refreshed** with the refresh token (`grant_type=refresh_token`), and the cache is updated. If refreshing fails, the error says "run `ledge login`".
- `ledge logout` removes the server's entry. It also revokes the refresh token at the IdP's `revocation_endpoint` when there is one.

### 5. Surfaces

- `ledge login [--no-browser] [--issuer URL --client-id ID]` (the flags skip discovery from the server, for servers that don't publish it), `ledge logout`, and `ledge whoami` shows the cached identity and its expiry.
- Python (`Catalog.connect(url)` with no credentials) uses the same cache through the client crate. That is a follow-up once the CLI version has settled.

### 6. Tests

The fake issuer in `tests/auth.rs` grows a device endpoint and a token endpoint (pending, then success; `slow_down`; refresh). An end-to-end CLI test logs in against a server that trusts that issuer, runs `whoami`, lets the token expire and checks the refresh, then logs out. Unit tests cover the cache file's permissions and the atomic rewrite.

## Alternatives considered

- **Authorization code + PKCE with a localhost redirect:** smoother on a desktop, but it fails over SSH and in containers. The device flow works everywhere, and the UI's browser login is #50 anyway.
- **Using access tokens:** their format and audience differ per IdP, and Google's are opaque.
- **Storing tokens in the OS keychain now:** it adds platform-specific dependencies; the file cache with strict permissions is what kubectl and the cloud CLIs do by default.

## Open questions (for Gian)

1. Several audiences on the server (proposed), or require the CLI client id to equal the workload audience?
2. Should the IdP setup guide (Keycloak, Entra ID, Dex) ship in `docs/deploying.md` with the feature?
3. Keychain storage: never, or as an opt-in follow-up?

## Sources

| Source | Accessed | What it informed |
| --- | --- | --- |
| RFC 8628, OAuth 2.0 Device Authorization Grant | not re-read for this draft (standard protocol); to be checked before implementation | The flow, polling, `slow_down` |
| OpenID Connect Core 1.0 and Discovery 1.0 | as above | ID token claims, discovery document |

- [x] I did not consult lakeFS source code (any version) for this design.
