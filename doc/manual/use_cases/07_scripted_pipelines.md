# Scenario 7 — Fixing up instances on the way to a target

A target refuses, or mis-files, instances that lack attributes it relies on, and the senders cannot be changed. A pipeline AE title on the gateway adds or updates those attributes before the instances are forwarded. Senders that do not need it keep using the gateway's normal AE title.

**Typical use**: a PACS or archive that requires Institution Name, Accession Number or a Referring Physician; a test system that should see where data came from; any adjustment that would otherwise mean touching every sender.

---

## Architecture

```mermaid
flowchart LR
    sender["Modality / workstation<br/>(C-STORE sender)"]

    subgraph gateway["dicom-gateway"]
        scp["DIMSE SCP<br/>DICOM-GATEWAY · FILL-IN"]
        script["Pipeline script<br/>(FILL-IN only)"]
        be["Backend<br/>(DIMSE · DICOMweb · archive)"]
        scp -->|"DICOM-GATEWAY: as is"| be
        scp -->|"FILL-IN"| script
        script -->|"changed instance"| be
    end

    sender -->|"C-STORE"| scp
    be --> target["Target PACS"]
```

---

## Configuration

```toml
[frontend]
mode = "dimse"

[frontend.scp]
ae_title = "DICOM-GATEWAY"
port     = 11112

[[frontend.scp.pipelines]]
ae_title = "FILL-IN"
script   = "pipelines/examples/add_missing_attributes.rhai"
[frontend.scp.pipelines.params.defaults]
InstitutionName        = "Example Hospital"
ReferringPhysicianName = "UNKNOWN"

[backend]
mode = "dimse"

[dimse_client]
host             = "pacs.example.org"
port             = 104
calling_ae_title = "GATEWAY"
called_ae_title  = "PACS"
```

Senders that need the fix-up call `FILL-IN` instead of `DICOM-GATEWAY`; host and port stay the same. The startup log names each pipeline, and the Associations view shows the called AE title of every association.

[`add_missing_attributes.rhai`](../../../pipelines/examples/add_missing_attributes.rhai) sets each attribute of `defaults` that an instance lacks or has empty, and leaves present values alone. If it changes nothing, the instance is forwarded byte for byte as it arrived.

---

## Before switching senders over

Run the script over a few real instances without sending anything:

```bash
dicom-gateway --config config.toml pipeline-test --ae FILL-IN --out check/ sample-study/
```

`check/forwarded/` then holds the instances as the target would get them.

---

## Notes

- A script error in `on_receive` fails that C-STORE, so the sender sees the problem and can retry, rather than the target getting an instance that was meant to be fixed.
- The script may change any attribute except SOP Class and SOP Instance UID.
- A pipeline can also create instances of its own and send them to the target; see [Pipelines](../11_pipelines.md).

[← Use cases](index.md)
