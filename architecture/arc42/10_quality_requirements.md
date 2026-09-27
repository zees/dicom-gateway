# 10 — Quality Requirements

## Quality Tree

```
dicom-gateway
├── Correctness / interoperability
│   ├── Protocol translation produces spec-compliant DICOM, DICOMweb and FHIR
│   ├── Partial failures (per instance) are reported accurately to the client
│   ├── Every SOP class a PACS holds can be retrieved, private ones included
│   └── Non-standard behaviour is opt-in and labelled
├── Transparency
│   ├── Live associations, HTTP requests, transfers and logs in TUI / admin UI
│   ├── Per-operation timing broken down into receive / backend / deliver
│   └── Negotiation outcomes (proposed, refused, learned SOP classes) visible
├── Security
│   ├── TLS on every network path; mTLS fails closed
│   ├── Archive access control; transparent relay for gateway backends
│   ├── Per-client limits so one client cannot starve others
│   ├── Local-only surfaces (observe, admin, browser) default to owner / loopback
│   └── No PHI written to logs
├── Performance
│   ├── Gateway hop adds little over the backend's own cost
│   ├── Memory bounded by a byte budget, not by study size
│   └── Large studies retrieved in parallel
├── Reliability
│   ├── Service restarts automatically on failure (systemd / SCM)
│   ├── Transient backend overload retried or passed on as 503
│   └── Archive index self-heals from the files on disk
└── Operability
    ├── One config file per instance, editable from GUI and browser
    ├── Several instances per host, managed from the tray
    ├── Bounded logs (rotation + retention)
    └── Standard service lifecycle on Linux and Windows
```

## Quality Scenarios

| # | Scenario | Stimulus | Expected response | Goal |
|---|---|---|---|---|
| Q1 | Concurrent queries | 20 concurrent C-FIND requests | All complete within 2× single-request latency | Performance |
| Q2 | Backend overloaded | DICOMweb server answers 503 / 429 | The gateway retries. If the server keeps shedding: HTTP 503 + `Retry-After` / DIMSE `0xC000`; the association stays open | Reliability |
| Q3 | Backend unreachable | PACS refuses TCP or never answers A-ASSOCIATE | 502 or 504 with the underlying error in the body; the failure is logged with peer and phase | Transparency |
| Q4 | PACS at its association limit | PACS rejects with A-ASSOCIATE-RJ (transient) | The gateway retries the association; the request succeeds without client involvement | Reliability |
| Q5 | Greedy client | One IP opens more associations / requests than `max_*_per_peer` | Excess refused immediately (RJ / 503); other clients unaffected | Security |
| Q6 | TLS misconfiguration | mTLS mode `required` without a CA configured | Gateway refuses to start and names the key | Security / operability |
| Q7 | Large study retrieve | C-GET / WADO-RS for a 1000-instance study | All instances forwarded, several in parallel; memory stays within the readahead budget | Performance / correctness |
| Q8 | Large RT object | RT Dose of several hundred MB | Streamed through, not buffered; memory stays bounded | Performance |
| Q9 | Unknown SOP class in a study | PACS holds a private or unlisted storage class | The first retrieve recovers the missing instances; later retrieves propose the class up front | Interoperability |
| Q10 | Lost archive index | SQLite file deleted, files still on disk | Gateway starts, serves requests immediately, and the background reconcile restores the index | Reliability |
| Q11 | Slow request investigation | Operator sees a slow WADO-RS | The Performance tab shows the time split between receive, backend (connect / TLS / TTFB / transfer) and deliver | Transparency |
| Q12 | Config edit in the browser | Operator saves a changed setting | Invalid config rejected before writing; a valid one written atomically with `.bak`; instance restarts; page returns after restart | Operability |
| Q13 | Two instances claim a port | Both enable the admin UI on the default port | The tray warns in advance; the second instance keeps serving DICOM without a UI | Operability |
| Q14 | Service crash | Process exits unexpectedly | systemd / SCM restarts it within 5 s | Reliability |
| Q15 | Disk filling with logs | Instance at `debug` for weeks | Logs capped by `max_file_size` × `max_files` (≈ 1 GB by default) and `retain_days` | Operability |
| Q16 | Response latency floor | Small C-FIND / QIDO response | No Nagle / delayed-ACK stall (≈ 40 ms) on either protocol (`TCP_NODELAY`) | Performance |
