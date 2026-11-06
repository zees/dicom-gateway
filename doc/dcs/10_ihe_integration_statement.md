# 10 IHE Integration Statement

| | |
|---|---|
| Vendor | IHE-RO Tooling Group |
| Product | DICOM Gateway |
| Version | As on the cover page |
| Date | 2026-11 |

This statement lists the IHE profiles, actors and options the DICOM Gateway implements. The DICOM services behind them are described in sections 5 to 8.

## 10.1 Profiles, actors and options

| Integration profile | Actor | Options | IHE Technical Framework |
|---|---|---|---|
| Audit Trail and Node Authentication (ATNA) | Secure Application | STX: TLS 1.2 Floor using BCP195; ATX: TLS Syslog; ATX: UDP Syslog | IT Infrastructure (ITI) |
| Audit Trail and Node Authentication (ATNA) | Audit Record Repository | ATX: TLS Syslog; ATX: UDP Syslog | IT Infrastructure (ITI) |

## 10.2 Notes

- **Secure Application, not Secure Node.** The gateway audits its own actions. Operating-system events on its host are outside its scope (8.9).
- **Authenticate Node [ITI-19]** is met when `[atna] enforce = true` is set; the gateway then refuses any configuration in which a connection carrying patient data is not mutually authenticated TLS (8.9.2). Without it, mutual TLS is available per connection but not enforced as a whole.
- **Record Audit Event [ITI-20]** is sent when `[atna.audit]` is configured, over TLS (RFC 5425) or UDP (RFC 5426) (6.6). The audited events are in 8.9.1.
- **TLS** is 1.2 or 1.3 with ECDHE and AES-GCM or ChaCha20-Poly1305 cipher suites (8.4.2). `TLS_RSA_WITH_AES_128_CBC_SHA` is not offered, so peers limited to that suite cannot connect.
- **Consistent Time [ITI-1]** is provided by the host's operating system. The gateway is not a Time Client actor; the host must run an NTP client (8.2).
- **Audit Record Repository** receives Record Audit Event [ITI-20] when `[atna.repository] listen_tls` (and optionally `listen_udp`) is configured (6.6). It stores every message received, parsed or not, and authenticates TLS senders by client certificate. Records are searched in the admin UI; Retrieve ATNA Audit Event [ITI-81] and the FHIR feed are not implemented, so no RESTful ATNA option is claimed.
- The actor and options were claimed from ITI TF-1 §9 and ITI TF-2 §3.19 / §3.20 as known when the feature was built; they have not yet been tested at a Connectathon or re-checked against the current Technical Framework release.
