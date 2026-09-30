# Onboarding clients

The admin UI's **Clients** page connects one more modality, workstation or viewer to the gateway. You describe the client once. The page then issues its token and its certificate, creates its C-MOVE destination and allowed-caller entry, and gives you one ZIP file for the client's operator.

Open it from the dashboard's **Clients** link, or at `/clients` on the instance's admin UI.

> _**[Screenshot needed]** — Admin UI, Clients page: the client list with one row's Actions open, and the New client form below._

---

## What one client consists of

A client is joined across the configuration by its **AE title**:

| Part | Stored as |
|---|---|
| Bearer token (JWT, `sub` = AE title) | `[[auth.clients]]` `token_hash` — only the hash is stored |
| Client certificate (CN = AE title), issued by the gateway CA | `[[auth.clients]]` `cert_serial`, `cert_fingerprint`, `cert_not_after` |
| C-MOVE destination | `[[move_destinations]]` with the same `ae_title` |
| Allowed caller (archive with `accept_any_aet = false`) | `[[archive.allowed_callers]]` with the same `aet` |
| Browser origin | an entry in `[frontend.dicomweb] cors_allowed_origins` |

The page groups these by AE title. There is no second copy of the data: the gateway reads the same tables as before. DICOMweb-only clients get an AE title too, because it is the token's subject and the certificate's name.

---

## The gateway CA

Each instance has its own certificate authority. It is created the first time you create a client, or when you issue a server certificate from it, and it is **never overwritten**:

| File | Default location |
|---|---|
| CA certificate | `pki/<instance>/ca.pem` next to the configuration |
| CA private key | `pki/<instance>/ca.key`, readable by its owner only |
| Revocation list | `pki/<instance>/crl.pem` |
| Client CA bundle | `pki/<instance>/client-ca-bundle.pem` (only when you already had a client CA) |

`<instance>` is the configuration file's name without `.toml`. The locations can be changed in `[pki]` (see the [configuration reference](03_configuration_reference.md#pki--gateway-ca)). The CA is ECDSA P-256 and valid for ten years.

**Back up the `pki/<instance>/` folder.** Every client certificate chains to the key in it. If the key is lost, every client needs a new bundle.

### How the frontend comes to trust it

When the first certificate is issued, the page changes `[frontend]`:

- `tls_client_ca` empty → it becomes the gateway CA.
- `tls_client_ca` names a CA of your own → the page writes `client-ca-bundle.pem` (your CA followed by the gateway CA) and points `tls_client_ca` at it. Clients with certificates from your CA keep working.
- `tls_crl` empty → it becomes the gateway CA's CRL.

The admin UI never trusts the gateway CA. When the page moves the frontend off your own CA, it also writes `[admin] tls_client_ca` = your CA, so `require_client_cert` on the admin UI keeps meaning "an operator's certificate". A certificate issued to a modality does not open the admin UI.

---

## Creating a client

Fill in the **New client** form and press **Create client and download bundle**.

| Section | Field | Notes |
|---|---|---|
| Identity | AE title | Up to 16 characters, no backslash. Required and unique |
| | Description | Free text |
| | Certificate valid for | Days, default 365. **The token expires with the certificate** |
| Key | Generate ECDSA P-256 | The default |
| | Generate RSA 2048 | For toolkits without ECDSA |
| | Sign the client's CSR | Paste the PEM, or choose the file. See below |
| Access | DIMSE / DICOMweb | Decides what `connection.txt` describes |
| Network | Client IP address or host name | Used for the move destination's host, and optionally for the allowed-caller address and a certificate SAN |
| | Gateway host | How clients reach the gateway. Prefilled from `public_url`, the SCP host, or this machine's name |
| Retrieve (C-MOVE) | Create a move destination | Shown when the DIMSE frontend is active. A blank port is taken from a `RET<port>` AE title. Optional STOW-RS URL, C-MOVE associations, and TLS to the client's own SCP |
| Archive | Add to the allowed callers | Shown when the archive does not accept any AE title. Optionally restricted to the client's IP address |
| Browser client | Origin | Added to the DICOMweb frontend's CORS origins |
| Changes to the gateway | Switch on token authentication | Shown when `[auth]` is off. **Every other client then needs a token too**, so the page asks first |
| | Set client certificates to optional | Shown when a listener with TLS does not request client certificates. Without it, the certificate is issued but not checked |

The page validates everything first, then changes the configuration in one step, saves it and restarts the instance. The bundle is offered on the page that follows. If the save fails, the certificate and token are discarded and nothing is written.

### Warnings

The page lists what the new client will actually get before you create it:

- TLS is off on a listener: the certificate is not checked there.
- Client certificates are `off` on a listener: the certificate is not checked there.
- The backend is a proxy (DICOMweb or DIMSE): the gateway relays the token and does not check it. The token only means something if the backend trusts this gateway's signing key. See [Gateway mode](04_authentication.md#gateway-mode--transparent-credential-relay).
- The archive accepts any AE title: no allowed-caller entry is needed.
- Identity binding is off.

### Signing a CSR

With **Sign the client's CSR** the client keeps its private key. The gateway checks the request's signature and key type, and signs it with these rules:

- Only the CSR's public key is used. Its subject and extensions are ignored.
- The certificate's CN is the AE title, its SANs come from the form, and it is valid for client authentication only.
- Accepted keys: ECDSA P-256 or P-384, or RSA with at least 2048 bits. Anything else is refused.

The bundle then has no `client.key.pem` and no `client.p12`.

---

## The bundle

The download is a ZIP with a folder named after the AE title:

| File | Content |
|---|---|
| `client.crt.pem` | The client certificate |
| `client.key.pem` | Its private key (generated keys only). The gateway keeps no copy |
| `client.p12` | Key, certificate and CA as PKCS#12 (generated keys only), for browsers and Windows |
| `ca.pem` | The gateway CA |
| `server.crt.pem` | The configured frontend certificate chain, for clients that pin it |
| `token.jwt` | The bearer token |
| `connection.txt` | The gateway's AE title, host, DIMSE port, DICOMweb URL, TLS and client-certificate modes, the client's own AE title and move destination, and how to present the token |

The password of `client.p12` is shown once on the page, above the download. It is in neither the bundle nor the configuration.

The ZIP is embedded in the page itself. The instance restarts a moment after the page is sent, and the download keeps working during the restart. Reloading does not bring the bundle back: download it before you leave the page.

**Guarding the download.** The bundle holds a private key and a bearer token. It is only issued when the admin UI is served over HTTPS or on a loopback address. Otherwise the issuing buttons are disabled and the page says why. Issuing is logged with the user, the AE title and the certificate serial. The token and the key are never logged.

---

## Using the bundle

**DIMSE.** The client calls the gateway's AE title with its own AE title as the calling AE title, over DICOM-TLS with `client.key.pem` and `client.crt.pem`, trusting `ca.pem` (or `server.crt.pem`). It sends the contents of `token.jwt` as User Identity Negotiation, identity type 5 (JWT).

**DICOMweb.**

```bash
curl --cert client.crt.pem --key client.key.pem --cacert server.crt.pem \
     -H "Authorization: Bearer $(cat token.jwt)" \
     "https://gateway.example.org:8080/dicomweb/studies?limit=1"
```

A browser imports `client.p12` with the password from the page.

---

## Actions on a client

Each row has an **Actions** menu:

| Action | Effect |
|---|---|
| New bundle | A new certificate and a new token. The old certificate is revoked |
| New token | A new token; the certificate stays. The old token stops working |
| New certificate / Add certificate | A new certificate; the token stays. The old certificate is revoked |
| Revoke certificate | Adds the certificate's serial to the CRL. The token stays |
| Remove | Revokes the certificate, and deletes the token, the move destination and the allowed-caller entries |

The key options, validity and SAN in the menu apply to the actions that issue a certificate. Each issuing action gives a new download.

Every action saves the configuration, and the restart that follows applies it. A revoked certificate fails the TLS handshake from then on.

### Existing clients

- Clients in `[[auth.clients]]` from before this page are listed with **Add certificate**. Their tokens carry no expiry and keep working.
- Move destinations and allowed callers that belong to no client are listed under **Unlinked entries**. **Adopt** creates the client record, which can then be issued a token and a certificate.

The Configuration page's Authentication tab lists the clients read-only and links here.

---

## Identity binding

With `[auth] bind_identity = true` (the default):

- On DIMSE, the calling AE title must equal the AE title the token was issued for. Otherwise the association is rejected (A-ASSOCIATE-RJ, calling AE title not recognized).
- On DIMSE and DICOMweb, when the client presents a certificate, its CN must equal that AE title as well. A mismatch aborts the association, or answers the HTTP request with `403 Forbidden`.

Each refusal is logged with its reason.

`bind_identity = false` restores the behaviour before this page existed: any registered token is accepted from any AE title and with any certificate.

---

## Server certificate from the gateway CA

The gateway CA can also issue the frontend's own server certificate. Clients then trust `ca.pem` alone, and renewing the server certificate needs no new client material.

- On the Clients page, **Gateway CA → Issue server certificate** writes `pki/<instance>/server.pem` (the certificate followed by the CA) and `server.key`, and points `[frontend] tls_cert`/`tls_key` at them.
- In the tray, **Certificate → Frontend listeners…** has the option **Issue from the gateway CA**. It works on a stopped instance and creates the CA if there is none yet.

Clients that pinned the old certificate need the new `server.crt.pem`.
