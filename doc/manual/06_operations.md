# Operations

## Terminal UI

When the gateway runs interactively (`dicom-gateway --config config.toml run`), it displays a live terminal UI (TUI) built with ratatui.

![Gateway TUI](images/gateway_tui.png)

The TUI shows:

- **Active DIMSE associations** — peer AE title, peer IP, current command
- **Activity counters** — HTTP requests, SCU connections, DICOMWeb backend calls, archive operations
- **Transfer log** — last 200 incoming and outgoing instances (study/series/SOP UIDs, transfer syntax)
- **Log tail** — last 1000 log lines with timestamp and level

The TUI refreshes every 2 seconds. Press `Ctrl-C` to stop the gateway.

1[TUI](images\gateway_tui.png)

---

## Browser UI

With `[admin] enabled = true`, an instance serves the same live state as the TUI at its `bind_addr` — useful where there is no terminal to attach one, and the natural view when several instances run side by side, since each serves its own page on its own port.

```toml
[admin]
enabled   = true
bind_addr = "127.0.0.1:8443"
```

The page is organised in tabs:

| Tab | Shows |
|---|---|
| Overview | The instance's shape: frontends on the left, the backend on the right, connected by the routes between them. Live counters sit in each box. |
| Transfers | The last 200 instances in each direction, merged into one list newest-first, filterable to one direction. Click a row for the UIDs and peer. Drag a column edge in the heading to resize it; double-click the edge to reset. |
| Associations | Open DIMSE associations with their current command and age. |
| Performance | Timings of recent operations and associations: summaries, a latency chart and per-request breakdowns. Every column is explained in [Performance Tab](07_performance_tab.md). |
| SOP Classes | Storage SOP classes the DIMSE backend learned and the recoveries behind them, classes the DIMSE frontend refused, and classes C-GET requesters did not propose — greyed out without a DIMSE frontend or a DIMSE backend retrieving by C-GET. See [SOP Classes Tab](08_sop_classes_tab.md). |
| Log | The in-memory log ring, filterable by level. |
| TLS | The frontend certificate — greyed out when none is configured. |
| Subscriptions | FHIR subscriptions — greyed out without the archive backend. |

All six boxes are always drawn — the three frontends and the three backends — so the picture has the same shape on every instance. The ones this deployment does not use are dashed and marked *not configured*, carry no counter, and nothing connects to them.

On the Overview tab the connecting lines follow the data: with the archive backend, the DIMSE and DICOMWeb frontends join at a single point before reaching the archive, because they are two doors into the same store, while FHIR reaches it on its own line. With a DICOMWeb or DIMSE backend, the frontend connects straight through to it. The lines are measured from the boxes, so they follow a resized window; below about 760px the columns stack and the lines are dropped rather than looping back on themselves.

The startup log prints the URL to open, scheme included:

```
INFO Admin UI listening (no TLS — loopback only) url=http://127.0.0.1:8443/
```

It is plain HTTP unless `admin.tls_cert` and `admin.tls_key` are both set — the frontend's certificate is never borrowed for it, so the scheme follows from the `[admin]` section alone.

The page updates about once a second over server-sent events, and reconnects on its own after a restart. It needs no internet access: everything it loads comes from the gateway itself.

Two limits are worth knowing before relying on it:

- **A stopped instance serves no page.** The UI lives inside the gateway process, so first-time setup and repairing an instance that will not start happen in the tray: **New instance…** writes a first configuration with the UI switched on (see [New instance from the tray](#new-instance-from-the-tray)), **Edit** opens the `.toml` in a text editor, and **Certificate** creates the admin UI's own certificate (see [Certificates from the tray](#certificates-from-the-tray)). The log files say why an instance did not start.
- **Leaving loopback has requirements.** A non-loopback `bind_addr` needs `admin.tls_cert`/`admin.tls_key` and at least one `[[admin.users]]` account, or the listener refuses to start; see `[admin]` in the configuration reference. On a closed test network, `allow_network_without_login = true` waives the account and `allow_network_without_tls = true` waives TLS.

### Archive browser

With the archive backend, `[archive] browser_bind_addr` (default `127.0.0.1:8090`) serves the archive browser: search by patient name or ID, and a tree of patients, studies, series and instances. It has no login and no TLS — keep it on loopback.

Click a row to see its queries and attributes. Enter or a double-click expands it, or shows an instance's content. **Send** pushes the entry to a typed target, `AET@host:port` by C-STORE or an `http(s)://` DICOMweb root by STOW-RS. **Create URL** gives the WADO-RS URL of a study, series or instance. With `[archive] allow_delete`, **Delete…** removes it from the archive.

To send or delete several entries at once, tick them:

- Click a row's checkbox, press **Space** on the focused row, or Ctrl-click the row. Shift-click ticks every visible row between the last ticked one and this one. **Ctrl+A** ticks every visible row at the focused row's level.
- **Ticked entries stay ticked across searches**, so studies of several patients can be gathered from several searches and sent in one go. A reload clears them.
- Ticking a patient or study covers what is under it: its rows show as ticked and can't be ticked on their own. Each study is sent or deleted once, however it was ticked.
- While anything is ticked, Send and Delete act on the ticked entries; the bar above the tree says what they are, **Show** lists them (each removable) and **Clear** unticks them all. With nothing ticked they act on the focused row. Create URL always uses the focused row.
- A send keeps the ticked entries, so the same set can go to a second target.
- Delete lists what goes in a confirmation dialog, with totals. A ticked patient is every study stored under its patient ID, not only those the search found. If an entry fails to delete, the rest are still deleted; the failed one stays ticked and the status line says why. Each deleted study writes its own audit record.

At most 1000 entries go in one send or delete.

### Behind a reverse proxy

The admin UI and the archive browser refer to their own pages, scripts and API by relative URLs, so a reverse proxy may serve them under a path prefix it strips — `https://ops.example.org/archive/` forwarded to `http://127.0.0.1:8443/` — without rewriting anything. Redirects are relative too, and the session cookie is scoped to the prefix it was set under, so several instances behind one host keep separate sessions.

The prefix must end in a slash. At `/archive` without one, the browser resolves `assets/style.css` to `/assets/style.css`; have the proxy redirect `/archive` to `/archive/`.

A proxy on the same host reaches the UI over loopback, so the gateway cannot tell its traffic from a local user's. Configure `[[admin.users]]` accounts whenever the proxy is reachable from elsewhere. If the proxy terminates TLS in front of a plain-HTTP listener, the session cookie is sent without `Secure`.

### Finding an instance's UI

Because each instance serves its own page on its own port, something has to keep track of which is which. That is the tray application, which is the only component that sees every configuration in a deployment folder at once.

Each row shows the instance's state beside its name, one line of buttons (service control, Observe, Web UI, log viewer, logs folder, log pruning, Edit, Certificate), and a collapsible **Addresses** section with the autostart checkbox and the instance's listeners, one per line, spelled the way another application wants them: DIMSE as `AET@localhost:port`, DICOMweb as `http(s)://localhost:port/path`, and the web UI and archive browser as links that open in the browser. Each line has a **Copy** button; a wildcard or loopback bind is shown as `localhost`, any other bind address as itself. A **Web UI** button also opens the web UI in the browser. The button is disabled, with the reason in its tooltip, when the instance has no `[admin] enabled = true`, when it is not running, or when its `[admin]` section would be refused at startup — so a configuration that will not come up says so in the tray rather than only in that instance's log.

A wildcard `bind_addr` such as `0.0.0.0:8443` is offered as `http://127.0.0.1:8443/`: a wildcard is an address to listen on, not one to browse to. Note that it still counts as leaving loopback, and so still needs TLS and an account unless those are waived.

### Assigning the ports

The default `bind_addr` is the same in every configuration file, so two instances that both enable the UI will claim the same port. Nothing is lost when they do — the second instance logs one error and carries on serving DICOM — but only one of them gets a UI:

```
ERROR Admin UI could not start — the gateway keeps running. Each instance needs its own [admin] bind_addr. addr=127.0.0.1:8443 error=Address already in use (os error 98)
```

The tray reports this before it happens. Its port check covers every port an instance in the folder binds (DIMSE, DICOMWeb, admin UI, archive browser and the C-MOVE listener) and treats a wildcard address as covering every address on its port. A clash appears as a warning above the list:

```
⚠ Port 8443 is claimed by gateway and archive — only one can bind it.
```

An instance can only ever check its own ports, which is why this check lives in the tray. To fix a clash, click the instance's **Edit** button, which opens its `.toml` in the desktop's default text editor, and give `[admin] bind_addr` a port of its own. The tray rereads the file on **Refresh**, and the **Web UI** button's tooltip names any condition the gateway would refuse the `[admin]` section for.

### New instance from the tray

**New instance…** (window header, tray menu, or the button an empty folder shows) creates a configuration from a role, a name, ports and an archive folder or backend; [Getting started](01_getting_started.md#creating-the-first-instance-with-the-tray) lists the fields. The dialog checks against the same rules as the port warning above, but before the file exists. It uses the gateway's own list of what a configuration binds, including the archive browser and the C-MOVE listener, and the gateway's own collision rule. The dialog also checks:

- **The name.** The service name is derived from the file name alone, so `archive.toml` in two folders maps to one service, `DicomGateway$archive`. The dialog asks the service manager and refuses a name whose service is installed for a file elsewhere, naming that file.
- **The archive folder.** It must not be another instance's archive, lie inside one or contain one. An existing folder must be empty or already hold an archive (`archive.db`); the latter is a warning, since the new instance then serves what is in it.
- **The whole file.** Before **Create** is enabled, the file goes through the same check the gateway runs at startup.

**Create & start** then runs these steps. A failure stops the chain without undoing what was done:

| Step | If it fails |
|---|---|
| Write `<name>.toml` (never over an existing file) and create the archive folder | Nothing is left behind; the dialog stays open with the error |
| Install and start the service | The file stays and shows as a normal *not installed* row with the error, or "cancelled" when the elevation prompt was dismissed |
| Wait up to 30 seconds for the web UI's `/health` | The row says so; the instance's log says why (a port taken by another program, for example) |
| Open the web UI in the browser | — |

### Certificates from the tray

The tray's per-instance **Certificate** menu creates a self-signed certificate and key, or, for the frontend, one issued by the instance's gateway CA. It works while the instance is stopped, which matters for the admin UI: its certificate has to exist before there is a web page to create it from.

| Entry | Writes | Sets |
|---|---|---|
| Frontend listeners… | `<instance>-frontend-selfsigned-cert.pem` and `-key.pem` | `[frontend] tls_cert`/`tls_key`, and TLS on the DIMSE and DICOMWeb listeners ticked in the dialog |
| Admin UI… | `<instance>-admin-selfsigned-cert.pem` and `-key.pem` | `[admin] tls_cert`/`tls_key` |

The dialog is filled in from the configuration: the common name is the instance name, and the listener's bind address is added to `localhost`, `127.0.0.1` and `::1` as a subject alternative name unless it is a wildcard. The certificate is valid for ten years from today. The files go next to the `.toml` and are referenced relative to it. On Linux the key is readable by its owner only.

The configuration is saved through the same code as the browser form, so comments survive, the old file is kept as `.toml.bak`, and a result the gateway would refuse to start with is not written. In that case the certificate files are removed again, or put back if the dialog replaced existing ones. The dialog asks before it overwrites existing files. A running instance restarts itself to pick the change up.

**Issue from the gateway CA** (frontend only) signs the certificate with the instance's gateway CA instead, and creates the CA if there is none yet. The pair is written to `pki/<instance>/server.pem` and `server.key`, the same files the Clients page's **Issue server certificate** writes. Clients onboarded on the Clients page trust `ca.pem`, so they need nothing new when this certificate is renewed. The option is ticked by default once the CA exists. See [Onboarding clients](09_clients.md#server-certificate-from-the-gateway-ca).

**Admin UI…** is only offered when `[admin] enabled = true`.

### Editing the configuration

The **Configuration** link opens a form over the instance's `config.toml`. Normalisation, warnings and the `toml_edit` round-trip live in the library, which the tray's certificate dialog uses too. Comments, key order and tables the gateway does not own survive a save.

The form is organised in two levels, following the two halves a gateway has — what it accepts, and where it sends — with logging left over as its own thing:

| Tab | Sections |
|---|---|
| Frontend | Mode, DIMSE Frontend, DICOMWeb Frontend, FHIR, Authentication, TLS |
| Backend | Mode, DIMSE Backend, DICOMWeb Backend, Archive |
| Logging | — |

Only the top level is a tab strip. Choosing one opens its own area below, with that group's sections listed down the left-hand side and the open one filling the rest — so the second level reads as navigation within the area it controls rather than as a competing row of tabs. On a narrow window the list becomes a scrollable strip above the fields.

A section that does not apply to this instance is greyed out rather than removed, and its tooltip says what would bring it back — an archive gateway greys "DICOMWeb Backend" as *Only when the Backend Mode is "dicom_web"*. Changing a mode updates the list immediately, and a save reopens the section you saved from, its group with it.

Sections share one area, which keeps the height of the largest of them, so the **Save** button below stays where it is instead of moving as you switch between a section with two fields and one with a dozen.

Each group always keeps at least its **Mode** section, so a top-level tab is never a dead control. When a mode change closes the section you are on, the form moves to the next available one *in the same group* rather than throwing you back to the start.

Within a tab, fields that do not apply are hidden: backend certificate paths wait for **Use TLS**, the C-MOVE fields for the `c_move` retrieve method, the signing key for **Enabled**. Nothing is ever *disabled*, so every setting is still saved — switching a mode back and forth never loses what was configured for the other one.

A save:

1. checks that the result is a configuration the gateway can actually start with, and writes nothing if it is not — the message names the table and the field at fault;
2. copies the previous contents to `config.toml.bak`;
3. writes the new file beside the old one and renames it into place.

The gateway watches its own configuration file, so **saving restarts the instance**. Sessions do not survive that, so you sign in again; the page says so before you press Save.

You do not have to reload the page yourself, and should not: the page waits out the restart on its own. It watches the instance's liveness endpoint until a different process answers, then returns to the tab you saved from — which, since the session is gone, means the sign-in page. While the old process waits for open associations to finish, which can take up to 15 minutes by default, the page says what it is waiting for (see [What a stop or restart waits for](#what-a-stop-or-restart-waits-for)). If nothing has answered two minutes after that, it says so and offers a **Reload now** button; a gateway that does not come back has usually refused the new configuration for a reason only its log states, even though the form checked it before writing.

JWT clients are added, removed and issued tokens under **Frontend → Authentication**, C-MOVE destinations are added, edited and removed under **Frontend → DIMSE Frontend**, and the archive's allowed callers under **Backend → Archive**. None of those buttons writes to the file; only Save does. An allowed caller matches on each of AE title and IP that it sets, so a row with both left blank admits every caller; the form warns about one.

The `[admin]` section itself is not in the form. Choosing its port means choosing one no other instance uses, which only the tray can see, so edit it with the tray's **Edit** button.

Set `[admin] allow_config_write = false` to serve the form read-only.

### Testing a connection

Each backend sub-tab has a **Test connection** button, and so does FHIR. It probes the values currently in the form rather than the ones on disk, so a change can be checked before it is saved: a C-ECHO for the DIMSE backend, an OPTIONS/health/HEAD sequence for DICOMWeb, and a metadata request for FHIR.

When a TLS connection fails and no CA certificate is configured for it, the result also shows the certificate the server presents: subject, issuer, validity, names and SHA-256 fingerprint. **Trust & retry** writes that chain next to the configuration as a CA file, puts its name into the section's CA certificate field and runs the test again. For DICOMWeb it also fills in the TLS server name and, when the endpoint is an IP address the certificate does not name, switches the endpoint to a DNS name from the certificate. The gateway fetches the chain again for this and refuses if its fingerprint is no longer the one shown. The CA file is written straight away; the configuration only changes when you Save. The button is not offered when `allow_config_write = false`.

| Section | CA file |
|---|---|
| DIMSE Backend | `dimse-backend-trusted-ca.pem` |
| DICOMWeb Backend | `dicomweb-backend-trusted-ca.pem` |
| FHIR | `fhir-endpoint-trusted-ca.pem` |
| FHIR with OAuth | `fhir-oauth-trusted-ca.pem` (for the token endpoint) |

### Choosing a file

Path fields have a **Browse** button. It lists only the directories this instance already works in — the configuration's own folder, the log directory and the archive — and never returns file contents.

### Accounts

```bash
dicom-gateway admin passwd operator     # prints an [[admin.users]] block to paste
```

Any configured account makes the UI require a login, loopback included. Five failed attempts from one address lock it out for five minutes, and both outcomes are logged with the account name and the peer address.

The same data is available without a browser: `GET /api/snapshot` returns the snapshot as JSON, and `dicom-gateway attach --json` prints the equivalent from the observe socket.

---

## Logging

| `log.level` | Output |
|---|---|
| `trace` | All internal events including PDU-level detail |
| `debug` | Association lifecycle, DIMSE commands, HTTP requests |
| `info` | Normal operations: store/retrieve counts, errors |
| `warn` | Recoverable problems |
| `error` | Fatal or near-fatal errors only |

Log entries include timestamp, level, AE title, peer address, DIMSE command, and relevant UIDs.

### Presentation contexts and recovery

With a DIMSE backend, these lines show what the gateway proposed to the PACS and what it had to fetch again:

| Level | Message | Means |
|---|---|---|
| `info` | `C-GET storage negotiation` `contexts=15 source=requester` | A C-GET for a DIMSE requester proposes that requester's own storage classes. |
| `info` | `C-GET storage negotiation` `contexts=90 source=base learned=1` | Any other C-GET proposes the built-in list, `extra_sop_classes` and the learned classes. |
| `info` | `execute_push: C-STORE storage negotiation` `source=listed` or `base` | A C-MOVE or SEND-RS delivery proposes the classes the backend listed, or the base list. |
| `warn` | `Presentation context limit reached; SOP classes not proposed` | An association would have needed more than 128 contexts; the classes named were left out. |
| `info` | `C-GET recovery of instances whose SOP class was not proposed` | The PACS failed sub-operations for classes the gateway had not proposed; `missing`, `recovered` and `still_failed` say how that ended. |
| `info` | `Learned SOP class; proposed up front from now on` | A recovered class joins the base list for this PACS. |
| `info` | `C-GET failed sub-operations of proposed SOP classes; nothing to recover` | The PACS failed instances of classes that were proposed: its own failures, reported as they are. |
| `warn` | `C-GET failed sub-operations; recovery not possible, …` | The inventory C-FIND failed, or the PACS returned no SOP Class UID. |
| `info` | `PACS refused a C-GET for a list of instances; asking for each one` | The PACS does not support UID lists; the recovery asks per instance. |
| `error` | `No presentation context for SOP class …; the requester did not propose it` | A C-GET requester to this gateway cannot receive that class. |
| `warn` | `Learned SOP classes file is unreadable; starting empty` | `learned-sop-classes.json` is damaged; it is rewritten on the next change. |

### Log to file

```toml
[log]
level = "info"
file  = true
#dir  = "/var/log/dicom-gateway"
```

`file = true` writes to `<dir>/<date>_<time>_<config_name>.log`, where `dir` defaults to a `logs` folder next to the config file. The config stem in the name is what lets several instances share one log directory.

### Rotation and retention

A new file is started on each startup **and** whenever the current one reaches `max_file_size`, so neither a service that restarts daily nor one that runs for months without a restart can produce an unbounded file:

```toml
[log]
max_file_size = "10MB"   # 0 disables size rolling
retain_days   = 30       # 0 keeps files forever
max_files     = 100      # 0 disables the cap
```

Rolled files simply carry a fresh timestamp — there is no `.1`/`.2` renaming — so the newest file is always the last one alphabetically. Old files are deleted at startup and after every rotation: first anything past `retain_days`, then anything beyond `max_files`. The file currently being written is never deleted. With the defaults an instance is capped at roughly 1 GB.

Both limits matter. `retain_days` alone does not bound disk usage, since a `debug`-level instance can roll many files a day, all of them inside the age window; `max_files` alone does not bound age on an instance that logs very little.

The tray application's per-instance **prune >30d** button applies the same age rule on demand — useful for instances that are stopped, or configured with `retain_days = 0`.

### systemd journal (Linux)

When running as a systemd service without a `log.file`, all output goes to the journal:

```bash
journalctl -u dicom-gateway -f              # follow live
journalctl -u dicom-gateway --since today   # today's entries
journalctl -u dicom-gateway -p err          # errors only
```

---

## Service management

### Linux (systemd)

```bash
sudo systemctl start   dicom-gateway
sudo systemctl stop    dicom-gateway
sudo systemctl restart dicom-gateway
sudo systemctl status  dicom-gateway
sudo systemctl enable  dicom-gateway   # start on boot
sudo systemctl disable dicom-gateway
```

### Windows (Service Control Manager)

All commands require an elevated command prompt.

```cmd
dicom-gateway.exe start
dicom-gateway.exe stop
dicom-gateway.exe install    # register the service
dicom-gateway.exe uninstall  # remove the service
```

Alternatively use `services.msc` or PowerShell's `Start-Service` / `Stop-Service`.

### Automatic restarts

An instance restarts itself, without anyone controlling the service, when

- its configuration file changes: a save in the browser or the tray, or an edit by hand, and
- a certificate file it read at startup is replaced by a usable one, typically by a service that renews it. See [Renewing certificates](05_tls.md#renewing-certificates).

On Linux the process replaces itself and keeps its PID, so systemd sees no restart. On Windows the service stops with exit code 3 and the SCM starts it again.

#### What a stop or restart waits for

A stop and a restart end the same way, in this order:

1. **The DIMSE listener closes** and the open associations finish. One that is transferring completes; one that has gone silent ends at `[frontend.scp] idle_timeout_secs` (300 s by default). New connections are refused. Senders that retry, as most modalities and PACS do, deliver after the restart; with others someone has to send again.
2. **Pipeline work** those associations started finishes: `on_association_closed` hooks, and instances any hook emitted that are not yet stored.
3. **Sends and patient changes** already accepted finish: SEND-RS deliveries, sends from the archive browser, and operations on the Patients page.
4. **DICOMweb closes** and its open requests finish. Until here DICOMweb, the admin UI, the archive browser and the observe endpoint serve as usual, so an open association takes only the DIMSE listener offline.
5. **The admin UI, the archive browser and the observe endpoint close**, the archive database is checkpointed, and the process ends or starts again. Admin sessions end with it.

The terminal UI of an interactive run closes at the first step.

All of this shares one limit, `[frontend.scp] shutdown_wait_limit_secs` (900 s by default), which starts with step 1. At the limit

- associations still open are closed, and the log says so (`Shutdown wait limit reached`). DICOM does not require a sender to send again by itself, so check that everything from those senders has arrived, and send what is missing again. An association that does not end within 5 seconds of being closed is logged and left;
- pipeline work still pending is dropped: a close hook still running, and emitted instances not yet stored, are lost. The log says how much (`pending`);
- DICOMweb requests still running get 30 seconds more, and so do sends and patient changes. Then they are cut off, and the log names the sends and changes (`Background jobs still running at the shutdown wait limit`). A send has to be repeated; an interrupted patient change can be resumed from the history on the Patients page.

With `shutdown_wait_limit = false` there is no limit, so a sender that keeps an association busy can hold a restart, including one for a renewed certificate, indefinitely.

While it waits for associations, pipeline work or sends, the log says so every 10 seconds. A page that saved a configuration says so too, and the configuration page shows it at the top. A configuration saved, or a certificate renewed, during the wait needs no second restart: the gateway reads the files as they are when it starts again.

A second Ctrl-C or SIGTERM stops at once, without waiting. A stop that arrives while a restart is waiting ends the process instead of restarting it. On Windows the service shows as running (`sc query`, `services.msc`, the tray) while a restart waits, because Windows refuses a stop for a service that is already shown as stopping. Once a stop is requested it shows as stopping.

On Windows, `service restart`, `service uninstall` and `service install` over an existing service wait until the service has stopped, for as long as it reports progress, and say so. If it reports none for 2 minutes, the command fails and says that the service was not started again (or not removed) and what to run once it has stopped. A service from an older version, which reports no progress, gets 15 minutes. Interrupting `service restart` while it waits leaves the service stopped; start it with `service start`.

A service manager must not cut the wait short, or open associations are aborted and the final database checkpoint and the audit stop event are missing. The systemd unit that `service install` writes therefore sets `TimeoutStopSec=infinity`: the gateway keeps to its own limit, which can change after the unit was written. **Units installed by an earlier version, or written by hand, lack it, and systemd kills the gateway after 90 seconds.** Run `service install` again, or add the line. To end a stop that takes too long, run `systemctl kill <unit>`, which counts as the second signal.

**Shutting down the computer can then take as long as the wait,** 15 minutes by default. Do not cut the power: that skips the final database checkpoint. If the computer has to go down quickly, first run `systemctl stop <unit>`, and `systemctl kill <unit>` if that takes too long, and then shut it down.

---

## Audit trail

With `[atna.repository]` or `[atna.audit]` configured, the gateway records an ATNA audit message for every operation on patient data and every security event. What is recorded, and the admin UI's Audit page, are described in [Audit Log](12_audit_log.md). The keys are in the [Configuration Reference](03_configuration_reference.md#atna--audit-trail).

### Sending to an Audit Record Repository

`[atna.audit]` sends every record to a remote ARR as syslog: RFC 5425 over TLS (port 6514), or RFC 5426 over UDP (port 514). Each message is an RFC 5424 message with MSGID `IHE+RFC-3881` and the DICOM audit message (PS3.15 A.5) as its body.

```toml
[atna.audit]
host        = "arr.example.org"
tls_ca_cert = "pki/arr-ca.pem"
# tls_client_cert / tls_client_key default to [frontend] tls_cert / tls_key
```

**The spool.** Every message is written to a spool on disk before it is sent: `audit/<instance>-spool/` next to the configuration, in segment files of up to 4 MiB. The sender reads from the spool, and moves its position on once the ARR has a batch. So:

- While the ARR is unreachable, messages wait in the spool. The sender retries after 1 s, doubling up to 60 s.
- A restart resumes where the sender left off. On shutdown the sender gets 3 seconds to deliver what is queued; the rest is sent at the next start.
- Syslog has no acknowledgement. A message that was on the wire when a connection broke is sent again, so the ARR may see a few messages twice. It never sees fewer.
- Over `spool_max_bytes` (100 MiB by default) of unsent messages, new ones are no longer spooled; the oldest are kept, because they are the ones an investigation needs. The loss is recorded as a Security Alert (Audit Recording Stopped, subject `audit-spool`), stored locally and sent once there is room.
- Over UDP, a message larger than 65 507 bytes (a very large C-FIND identifier) cannot be sent; it is logged and counted, not sent.

The spool holds patient data (patient IDs, names, query contents): protect it like the archive.

**Is it working?** The Audit page shows a banner: *Forwarding to tls://arr.example.org:6514: N messages sent since the start*, with the backlog, or *is failing* with the last error. The log says the same:

| Level | Message | Means |
|---|---|---|
| `info` | `Audit messages are sent to an Audit Record Repository` | At startup, with the spool folder, the target and the backlog |
| `info` | `Connected to the Audit Record Repository` | A connection is up |
| `warn` | `Audit Record Repository unreachable` | Connecting failed; with the error and the backlog. Retried with backoff |
| `warn` | `Sending audit messages failed; they stay spooled` | A write failed; the batch is sent again on the next connection |
| `warn` | `Audit spool was full; messages were not forwarded` | `spool_max_bytes` reached |
| `warn` | `Audit queue was full; events were dropped` | Events came faster than they could be written; recorded as Audit Recording Stopped, subject `audit-queue` |
| `warn` | `Audit messages not yet sent stay spooled for the next start` | Shutdown came before the ARR had everything |

Nothing warns about a backlog that keeps growing; watch the banner or the `unreachable` lines.

**In gateway mode**, configure `[atna.audit]`. The gateway holds no data of its own: its records belong in the site's ARR, usually the one the PACS behind it sends to, where the gateway's backend-leg records sit next to the PACS's own. Nothing enforces this, not even `[atna] enforce`.

An instance configured to audit does not start without its audit trail: a spool or repository that cannot be opened stops the start, with the reason in the log.

### Clock

Audit records carry the time the event happened, from the operating system clock, in UTC with milliseconds. ATNA asks that all systems sending to one ARR agree within about one second (Consistent Time, ITI-1). The gateway does not set or check the clock. Run an NTP client on the host against the site's time server:

- **Linux:** `chrony` or `systemd-timesyncd`. `timedatectl` should report `System clock synchronized: yes`.
- **Windows:** the Windows Time service, configured for the site's NTP server (`w32tm /config /manualpeerlist:<server> /syncfromflags:manual /update`). `w32tm /query /status` shows the source and the last sync.

---

## Health check

The DICOMWeb frontend exposes a `/health` endpoint (relative to the configured `path`):

```
GET http://localhost:8080/dicomweb/health
```

Returns `200 OK` with a JSON status object when the backend is reachable, or `503 Service Unavailable` when the backend echo fails. Useful for load-balancer health probes.

---

## Monitoring

With an [`[otel]`](03_configuration_reference.md#otel--metrics-traces-and-logs) section the gateway sends its metrics to an OpenTelemetry collector, which passes them on to a monitoring system such as Prometheus with Grafana:

```toml
[otel]
endpoint = "http://collector.example.org:4318"
```

| Metric | Type | Labels | |
|---|---|---|---|
| `dicom_gateway.operation.duration` | histogram, s | `operation`, `backend`, `outcome` | Operations served. Its count is the number of operations |
| `dicom_gateway.operation.phase.time` | counter, s | `operation`, `backend`, `phase` | Where their time went: `receive`, `backend`, `delivery`, `script`, `gateway` |
| `dicom_gateway.operation.instances` | counter | `operation`, `backend` | Instances moved |
| `dicom_gateway.operation.io` | counter, bytes | `operation`, `backend` | Dataset bytes moved |
| `dicom_gateway.association.duration` | histogram, s | `direction`, `outcome`, `purpose` | DIMSE associations that ended; `purpose` only on those the gateway opened |
| `dicom_gateway.backend.request.duration` | histogram, s | `request`, `outcome` | Requests to a DICOMweb or DIMSE backend |
| `dicom_gateway.backend.request.retries` | counter | `operation` | Of those, sent again |
| `dicom_gateway.background.duration` | histogram, s | `task`, `outcome` | `fhir_push`, `fhir_notification`, `pipeline_store` |
| `dicom_gateway.background.dropped` | counter | `task` | Events a FHIR task fell too far behind to handle |
| `dicom_gateway.associations.active` | gauge | — | Inbound associations open now |
| `dicom_gateway.requests.active` | gauge | `kind` | HTTP requests and backend calls under way now |
| `dicom_gateway.certificate.expiry` | gauge, s | — | Time until the frontend certificate expires |
| `dicom_gateway.audit.dropped` | counter | — | Audit events lost; only with an audit trail configured |

Operation ids and outcomes are those of the [Performance tab](07_performance_tab.md). Operations not recorded there, like the changes feed by default, are not exported either.

Each instance is told apart by `service.instance.id` (the configuration file name without `.toml`), `host.name` and `dicom_gateway.instance.name` (its `name`). The metrics hold no patient data, UIDs or addresses, and AE titles only with `peer_label`.

Worth an alert:

- The share of `outcome="failure"` in the operations or in the backend requests rises.
- Associations end with `limit_reached` or `refused`.
- `background.duration` counts failures, or `background.dropped` or `audit.dropped` grows.
- `certificate.expiry` falls below two weeks.
- An instance sends nothing for several intervals.

Counters start at zero after every restart; the usual rate functions allow for that. While the collector is unreachable, exports are not kept: the totals of the next successful one include everything since the start. The log says once when the collector stops taking metrics and once when it takes them again. On shutdown the gateway waits at most 3 seconds for the last export.

### Traces

Metrics show that retrieves are slow; a trace shows where one of them spent its time. With `traces = true` the gateway also sends a trace for a share (`sample_ratio`) of its operations, for a tracing system such as Jaeger or Grafana Tempo:

```toml
[otel]
endpoint = "http://collector.example.org:4318"
traces = true
sample_ratio = 0.1
```

| Span | Name | Shows |
|---|---|---|
| The operation | Its id, e.g. `c_move`, `wado_study` | Outcome, status, instances, bytes and the time per phase. With an archive, also the time in the database and the files |
| ↳ Each request to a DICOMweb or DIMSE backend | `qido`, `wado`, `stow`, … | Outcome, status, retries, bytes, and when it was sent and answered (`sent`, `answered`, in seconds since it was queued) |
| ↳ Each association to a C-MOVE or SEND-RS destination | `destination_association` | Outcome, setup time, instances, bytes |
| A background task | `fhir_push`, `fhir_notification`, `pipeline_store` | Outcome; for a pipeline also the instances and the association that led to it |

The attributes start with `dicom_gateway.`, except `http.response.status_code`; times are in seconds. `dicom_gateway.association.id` is the number on the Associations tab. Like the metrics, traces hold no patient data, UIDs, addresses or error texts; for those, look in the log at the time of the span.

Two gateways in a row, or a gateway and another system that understands `traceparent`, appear in one trace when each has `propagate = true`. DICOM associations cannot carry a trace: it ends at a DIMSE peer.

To keep every failed operation rather than a random share, set `sample_ratio = 1` and let the collector choose (tail sampling). Unlike the metrics, traces that finish while the collector is unreachable are lost.

### Sending the log

If the collector can read the gateway's log files, let it do so (its `filelog` receiver): nothing needs to change here, and lines written while the collector was away are picked up later. Where it cannot, the gateway can send its log itself:

```toml
[otel]
endpoint = "http://collector.example.org:4318"
logs = true
log_level = "warn"
```

`log_level` applies to what is sent only; `[log] level` still decides what goes to the file and the console. The lines carry the same `service.instance.id` as the metrics, and the reason why a gateway refused to start is sent too, unless the file could not be read at all. Lines about the sending itself, from the HTTP and TLS libraries, are left out.

Unlike metrics and traces, log lines name peers, AE titles, UIDs and files, and more of them the lower the level. Search values are left out as in the log file. What a pipeline script prints is logged at `info`, so it is sent only from that level down; a script must not print patient data. Use `https` beyond the local network. Lines written while the collector is unreachable are not sent later, so keep the log file as well.

---

## Rotating the backend token

Where the backend's `auth_token` comes from an issuer that expires it, have a rotator push each new token to `PUT /api/backend/auth-token` on the admin listener (`[admin] allow_token_api = true`). The token takes effect with the next request, with no restart. See [Rotating the token at runtime](04_authentication.md#rotating-the-token-at-runtime) for the API.

Every replacement is logged at `info` level, with the caller's address and the new token's fingerprint, never the token itself:

```
INFO Backend fallback token replaced through the admin API peer=127.0.0.1:53122 backend=dicomweb fingerprint=3f9a1c0e7b22
```

The runtime token lives in memory only. After a restart (an upgrade, a configuration save, a reboot) `GET /api/backend/auth-token` reports `"source": "config"`: the instance is back on the `config.toml` value, which may have expired. A rotator should therefore push on a schedule shorter than the token's lifetime rather than only on expiry, or check `source` and push again when it reads `config`.

---

## Error responses

When the backend cannot serve a DICOMweb request (QIDO-RS, WADO-RS), the status says why, and the body carries the underlying error message:

| Status | Meaning |
|---|---|
| `502 Bad Gateway` | The server the gateway relays to failed or could not be reached: a PACS refusing the connection, a DIMSE failure, an unexpected status from a DICOMweb server. |
| `503 Service Unavailable` | The backend is busy for now: the outbound connection pool stayed full for `acquire_timeout_secs`, the PACS kept refusing associations at its limit, or the DICOMweb server kept shedding requests after the gateway's own retries. Sent with `Retry-After: 1`, like the frontend's own load shedding. |
| `504 Gateway Timeout` | The backend did not answer in time, for example a PACS that accepts the TCP connection but sends no A-ASSOCIATE response within 30 s. |
| `500 Internal Server Error` | The local archive itself failed. |
| `400 Bad Request` | The search asks for something the local archive cannot answer correctly, or names an unknown attribute. The body says which attribute and why; see [Queries on the local archive](02_concepts.md#queries-on-the-local-archive). |

A DIMSE client sees a backend failure as a failed C-FIND, C-GET or C-MOVE (status `0xC000`). A C-FIND the local archive refuses carries the reason in its Error Comment (0000,0902); `findscu -d` shows it. When the PACS behind the gateway fails only some sub-operations of a retrieve, the count is passed on: a DIMSE client gets warning status `0xB000` with those instances counted as failed, and a WADO-RS response ends without its closing boundary.

---

## Upgrading

1. Stop the gateway service.
2. Replace the binary.
3. Verify configuration compatibility (check the release notes for any TOML key changes).
4. Start the gateway service.

**Upgrading to the Clients page (plan 31).** `[auth] bind_identity` is on by default. An existing client whose calling AE title differs from the AE title its token was issued for is refused after the upgrade, and so is a client whose certificate CN differs from that AE title. Set `bind_identity = false` under `[auth]` to keep the old behaviour, or issue the client a new bundle.

**Upgrading to instance-level queries on any attribute (plan 37).** On the first start, the archive reads Referring Physician's Name and the Performed Procedure Step start date and time from every file stored before the upgrade, once; the log reports how many files and how long it took. A large archive takes a while, and is queryable meanwhile. Clients that sent values on keys the archive cannot match at STUDY or SERIES level now get a refusal instead of every study: watch the logs for `cannot be matched`.

No database migrations are required — the SQLite schema is created automatically on first start and extended non-destructively on upgrades.
