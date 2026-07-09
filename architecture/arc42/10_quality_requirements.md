# 10 — Quality Requirements

## Quality Tree

```
dicom-gateway
├── Correctness
│   ├── Protocol translation produces spec-compliant DICOM on both sides
│   └── Partial failures (per-instance) are reported accurately
├── Reliability
│   ├── Service restarts automatically on failure (systemd / SCM)
│   └── Concurrent associations do not interfere with each other
├── Security
│   ├── All network paths support TLS
│   └── No PHI written to logs
├── Observability
│   ├── Live TUI shows active associations and recent transfers
│   └── Structured log output at configurable verbosity
└── Operability
    ├── Single config file, no recompilation for configuration changes
    └── Standard service lifecycle on both Linux and Windows
```

## Quality Scenarios

| Scenario | Stimulus | Response | Goal |
|---|---|---|---|
| High query load | 20 concurrent C-FIND requests | All complete within 2× single-request latency | Reliability / concurrency |
| Backend unavailable | DICOMWeb server returns 503 | Gateway returns DICOM failure status; association stays open | Reliability |
| TLS misconfiguration | Wrong CA cert configured | Association rejected with clear log message | Security / operability |
| Large study retrieve | C-GET for 1000-instance study | All instances forwarded, memory stays bounded | Correctness |
| Service crash | Process exits unexpectedly | systemd restarts within 5 s | Reliability |
