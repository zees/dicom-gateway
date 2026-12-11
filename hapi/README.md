# HAPI FHIR test environment

Test target for the gateway's **remote** FHIR integration (`[fhir] mode =
"remote"`): on every DICOM ingest the gateway pushes Patient / ImagingStudy
resources to this HAPI server, and the downstream client is then pointed at
HAPI instead of the gateway's local FHIR frontend.

Not production ready — plaintext credentials, no TLS, anonymous access.

## Run

```bash
cd hapi
docker compose up -d
curl http://localhost:8080/fhir/metadata   # ready when this returns JSON
```

First startup takes a minute or two (schema migration into Postgres). Data
survives restarts in the `hapi-db-data` volume; `docker compose down -v`
wipes it.

## Point the gateway at it

Replace the `[fhir]` section of the gateway config (`mode = "local"` and
`mode = "remote"` are mutually exclusive):

```toml
[fhir]
mode = "remote"
endpoint = "http://localhost:8080/fhir"
# oauth / tls_ca_cert not needed for this test setup
```

Then ingest something (C-STORE / STOW) and verify the push:

```bash
curl 'http://localhost:8080/fhir/Patient?identifier=urn:dicom:patient-id|<PatientID>'
curl 'http://localhost:8080/fhir/ImagingStudy?identifier=urn:oid:<StudyInstanceUID>'
```

## Client subscriptions against HAPI

Rest-hook subscriptions are enabled (`HAPI_FHIR_SUBSCRIPTION_RESTHOOK_ENABLED`),
so the client can `POST /fhir/Subscription` on HAPI and receive webhook
notifications when the gateway's pushes create or update matching resources.
Note HAPI runs inside Docker: a webhook endpoint on this host must be
reachable as `http://host.docker.internal:<port>/...` (or the host's LAN IP),
not `http://localhost:<port>/...`.
