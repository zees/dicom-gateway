# Plan 31 — Client onboarding: one page per connecting client

> *Status: plan written 2026-09-29; all questions answered the same day. Built 2026-09-29: all phases (1–6, 2a, 5a). Verified live on scratch instances (verification items 1, 2, 3, 4, 6, 7, 8; item 5 and the expired token by unit test only; a browser import of `client.p12` not tried).*
>
> *Deviations: the PKI folder is `pki/<instance>/` next to the configuration, because several instances share one folder. The CRL path is an explicit `[frontend] tls_crl`. A certificate CN is compared with the token for every certificate, not only those from the gateway CA. The bundle is embedded in the response page as a `data:` link, because the save restarts the instance before a second request could fetch it. `[auth]` is switched on only with the operator's explicit consent on the form.*

## Motivation

To let one more client connect, an operator now edits up to five places:

| What | Where today | Stored as |
|---|---|---|
| JWT | Config editor, clients table (`render_clients`, action `generate-token`). The token is shown once in a notice | `[[auth.clients]]` `ae_title`, `description`, `token_hash` |
| Move destination | Config editor, DIMSE frontend tab (`render_move_destinations`) | `[[move_destinations]]` |
| Allowed caller | Config editor, archive tab (`render_allowed_callers`), only used with `accept_any_aet = false` | `[[archive.allowed_callers]]` `aet`, `ip` |
| Client certificate | **Nowhere.** The gateway verifies against `[frontend] tls_client_ca`, a CA bundle the operator must bring. It has no CA of its own and cannot issue certificates | — |
| Server certificate for the client to trust | Tray cert dialog (`pki::self_signed`), then copied to the client by hand | `[frontend] tls_cert` / `tls_key` |

These steps have to agree with each other (the AE title in four places), and
the operator sends the client its material by hand. The operator also has to
tell the client the gateway's connection parameters by hand.

Target: a **Clients** page in the admin UI. The operator describes the client
once, and one action creates everything and gives back one download.

## What exists and is reused

- `auth::generate_secret_key`, `generate_token`, `hash_token`. The JWT `sub`
  is the AE title.
- `pki.rs` (rcgen 0.14): self-signed only. rcgen 0.14 can also build a CA,
  sign leaf certificates with it (`CertifiedIssuer`, used in
  `frontend_tls.rs` tests), and build CRLs.
- `frontend_tls::build_server_tls`: `WebPkiClientVerifier` with the CA from
  `tls_client_ca`. The verifier builder accepts CRLs (`with_crls`).
- The config draft / Save / restart path (`config_edit::draft`,
  `config_routes::post_config`). Saving restarts the instance on Linux and,
  since eab438d, on Windows.

## Gaps found while reading the code

1. **The admin UI shares the client CA.** `admin/mod.rs` verifies admin
   client certificates against `frontend.tls_client_ca`. A certificate issued
   to a modality would pass the admin UI's mTLS check. The password login
   still applies, but mTLS on the admin UI would no longer mean "operator
   device".
2. **No revocation.** When a client is removed, its token hash can be deleted,
   but a certificate from the configured CA stays valid until it expires.
3. **Identities are not bound together.** `GatewayAccessControl::check_access`
   ignores the calling AE title. Any valid JWT is accepted from any AE, and the
   certificate subject is not compared with anything.
4. **The JWT is enforced only with the archive backend.** The DICOMweb
   frontend uses `with_enforce_auth(is_archive)`. Proxy backends relay the
   token and do not check it. A token issued by the gateway therefore means
   nothing in proxy mode, unless the backend trusts the same key.

## Decisions (proposed)

| # | Decision | Proposal |
|---|---|---|
| 1 | Where | New top-level admin page `/clients` with a list and a "New client" form. It is separate from `/config` because it produces a download and has per-client actions. It writes through the same draft/Save/restart path. The old clients table in the config editor becomes read-only and links to `/clients` |
| 2 | Identity / join key | The **AE title**. The JWT `sub` is already the AE title. A move destination, an allowed caller and the certificate CN use the same AE title. DICOMweb-only clients get an AE-title-shaped identifier too |
| 3 | Where the client record lives | Extend `[[auth.clients]]` with optional fields `cert_serial`, `cert_fingerprint`, `cert_not_after` and `created`. The runtime keeps reading `[[move_destinations]]` and `[[archive.allowed_callers]]` unchanged. The page groups these entries by AE title. No second copy of the data |
| 4 | Gateway CA | New `[pki]` section: `ca_cert` and `ca_key`, by default `<instance>/pki/ca.pem` and `ca.key` (0600). Created on the first onboarding and never overwritten. ECDSA P-256, 10-year validity |
| 5 | Frontend trust | When `tls_client_ca` is empty, set it to the gateway CA. When it names an operator CA, write `<instance>/pki/client-ca-bundle.pem` (operator CA + gateway CA) and point `tls_client_ca` at it. Both kinds of client keep working |
| 6 | Admin separation (gap 1) | New `[admin] tls_client_ca`. When it is unset, it falls back to the operator's original CA and never to the gateway CA or the bundle. Certificates issued to clients do not open the admin UI |
| 7 | Key generation | Two ways, chosen per client. **Generate** (default): the gateway generates the key pair, puts it in the bundle and does not keep it. The download is offered once. **Upload CSR**: the operator uploads a PEM CSR. The gateway checks its signature and key type and signs it, ignoring the CSR's subject and extensions: CN = AE title, SANs from the form, client-auth EKU only. The bundle then has no key and no `.p12` |
| 7a | Key type | ECDSA P-256 by default. RSA 2048 per client (a form option) for toolkits without ECDSA. A CSR keeps its own key type if it is P-256, P-384 or RSA ≥ 2048; other types are refused. The gateway CA is always P-256. RSA clients can verify it; only the client's own key type matters to them |
| 8 | Bundle | A ZIP: `client.crt.pem`, `client.key.pem`, `client.p12` (password shown on screen once; generated keys only), `ca.pem` (the gateway CA), `server.crt.pem` (the configured `tls_cert` chain), `token.jwt` and `connection.txt`. `connection.txt` lists the gateway's AE title, host, DIMSE port, DICOMweb URL (`public_url`), TLS on/off and required/optional, the client's own AE title and move destination, and how to present the JWT (DIMSE User Identity type JWT, or `Authorization: Bearer`) |
| 9 | Revocation (gap 2) | Remove / "revoke certificate" adds the serial to `<instance>/pki/crl.pem`, signed by the gateway CA, and `build_server_tls` loads it with `with_crls`. Remove also deletes the token hash, the move destination and the allowed caller. The restart on Save applies it |
| 10 | Re-issue | Per-client actions: "New token" (replaces the hash), "New certificate" (revokes the old serial) and "New bundle" (both). Each gives a new download |
| 11 | Existing clients | Rows in `[[auth.clients]]` with no certificate are listed with "Add certificate". Move destinations and allowed callers that match no client are listed as "unlinked", with "Adopt" (creates the client record) |
| 12 | Guarding the download | The bundle holds a private key and a bearer token. It is served only over an HTTPS admin listener or a loopback one. Otherwise the button is disabled and the reason is shown. It is never logged. Issuing is logged (user, AE title, serial) |
| 12a | Server certificate from the gateway CA | The gateway CA can also issue the frontend server certificate (`tls_cert`/`tls_key`). Clients then trust `ca.pem` alone, and renewing the server certificate needs no new client material. There are two entry points: an option "Issue from the gateway CA" in the tray cert dialog, which works on a stopped instance because the CA is a file in the instance directory, and "Reissue server certificate" on `/clients`. With a CA-issued server certificate the bundle still contains `server.crt.pem`, for clients that pin |
| 12b | Token lifetime | Onboarded tokens get `exp` = the certificate's `not_after` (with the default validity, 1 year, when no certificate is issued). `validate_token` then decodes and verifies the JWT with the `[auth]` key, checks `exp`, and still requires the hash to match. Tokens issued before this plan have no `exp` and keep working. "New bundle" renews both together |
| 13 | Warnings on the form | The page shows what the new client will actually get: TLS off on a listener (the certificate is not checked); client auth `off` (offer to set `optional`); a proxy backend (gap 4: the JWT is not checked, and the gateway will not start checking it; warning only); `accept_any_aet = true` (no allowed-caller entry needed) |

## The form

- **Identity:** AE title (required, 16 chars, validated), description,
  certificate validity (default 1 year).
- **Key:** generate (ECDSA P-256 or RSA 2048), or upload a CSR.
- **Access:** DIMSE, DICOMweb (either or both). This only decides what
  `connection.txt` describes and which warnings apply.
- **Network:** the client's IP address or host name. It is used for the move
  destination host, the allowed caller `ip` (optional) and a certificate SAN
  (optional).
- **Retrieve (C-MOVE), shown when the DIMSE frontend is active:**
  "Create move destination": port (defaults from the `RET<port>` AE
  convention), optional STOW-RS URL, `max_associations`, and whether the
  client's own SCP uses TLS (server name and CA).
- **Archive, shown when `accept_any_aet = false`:** "Add to allowed callers",
  on by default.
- **Browser client (optional):** its origin is added to
  `cors_allowed_origins`.

"Create" = validate, then change the draft (all parts or none), then Save,
then serve the bundle, then restart. The draft is saved before the download is
offered. If saving fails, no key or token exists anywhere.

## Phases

1. **CA and issuing (`pki.rs`).** Add `ensure_ca(dir)`,
   `issue_client_cert(ca, ae_title, sans, validity) -> (cert, key, serial)`,
   `build_crl(ca, revoked)` and `sign_csr(ca, csr_pem, ae_title, sans,
   validity)`, `issue_server_cert(ca, details)`, and a PKCS#12 export (new
   dependency, `p12-keystore` or equivalent). Key type ECDSA P-256 or RSA 2048
   (rcgen with `aws_lc_rs` or `ring` + an RSA key generated by the `rsa`
   crate; check which the build already has). Unit tests: an issued
   certificate verifies against the CA through `WebPkiClientVerifier`, a
   revoked one fails, a CSR's own subject and extensions are replaced, and a
   CSR with a weak key is refused.
2. **Config.** Add the `[pki]` section, the `[admin] tls_client_ca` fallback,
   the new `[[auth.clients]]` fields and `frontend.tls_crl` (or derive the CRL
   path from `[pki]`). `build_server_tls` loads the CRL. Add draft
   round-trip tests, and a test that the admin verifier does not trust the
   gateway CA.
2a. **Token expiry.** `generate_token` takes an optional `exp`, and
   `validate_token` verifies the signature and `exp` when the token has one
   (`jsonwebtoken::decode`), in addition to the hash lookup. Tests: an expired
   token is refused, and an old token without `exp` is still accepted.
3. **Onboarding transaction.** A function in `config_edit` that takes the form
   and the draft and returns an updated draft plus the bundle contents. It is
   pure and testable without HTTP. The ZIP is written in memory (`zip` crate).
4. **`/clients` page.** List, form, per-client actions, the warnings from
   Decision 13, and CSRF like `/config`. The old clients table becomes
   read-only.
5. **Identity binding (gap 3), on by default.** `[auth] bind_identity`,
   default `true`: for DIMSE, the calling AE must equal the JWT `sub`. When a
   client certificate is presented (DIMSE or DICOMweb), its CN must equal the
   `sub`. A refusal is logged with the reason and recorded like other
   refusals (Associations tab / HTTP requests view). **Upgrade impact:** an
   existing client whose calling AE differs from the AE title its token was
   issued for is refused after the upgrade. The release notes say so, and
   `bind_identity = false` restores the old behaviour.
5a. **Tray.** Add "Issue from the gateway CA" to the cert dialog (Decision
   12a).
6. **Docs.** Manual section "Onboarding a client", an arc42 ADR (gateway CA and
   separate admin trust), STRIDE update (CA key on disk, bundle download).

## Verification

1. Onboard `CT1` with DIMSE + C-MOVE on a scratch archive instance. Using only
   the bundle: dcmtk `echoscu`/`findscu`/`movescu` with `--enable-tls` +
   `client.key.pem`/`client.crt.pem` + `ca.pem`/`server.crt.pem` and the JWT.
   The move arrives at `CT1`'s `storescp`.
2. Onboard `WEB1` for DICOMweb only: `curl --cert … --cacert server.crt.pem -H
   "Authorization: Bearer $(cat token.jwt)"` for QIDO. Import `client.p12`
   into a browser and open the same URL.
3. Revoke `CT1`'s certificate. After the restart, the handshake fails. The
   token alone (with TLS client auth `optional`) is still refused once the
   client is removed.
4. `CT1`'s certificate on the admin UI with `require_client_cert = true` is
   refused.
5. With an existing operator CA configured, an old client still connects after
   onboarding (the bundle includes both CAs).
6. Onboard `CT2` from a CSR made with `openssl req`. The client uses its own
   key and connects. The certificate's CN is `CT2` whatever the CSR said.
7. `CT1` calling as `CT9` with its token is refused (identity binding).
   `bind_identity = false` accepts it.
8. Issue the server certificate from the gateway CA in the tray. A client that
   trusts only `ca.pem` connects. A token whose `exp` has passed is refused.

## Decided (2026-09-29)

1. CSR upload is offered next to key generation (Decision 7).
2. Key type: not decided by Christof. Plan: ECDSA P-256 default, RSA 2048 as
   a per-client option (Decision 7a). It costs little and covers old toolkits.
3. The gateway CA also issues the server certificate (Decision 12a).
4. Identity binding is on by default (Phase 5).
5. Proxy backends: warn only (Decision 13).
6. Tray: onboarding is done only in the browser admin UI, which needs a
   running instance. The tray gets only "Issue from the gateway CA" for the
   server certificate (Decision 12a, Phase 5a).
7. Tokens expire with the certificate (Decision 12b).
