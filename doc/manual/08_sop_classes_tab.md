# SOP Classes tab

The browser UI's **SOP Classes** tab (see [Browser UI](06_operations.md#browser-ui)) answers one question from both sides of the gateway: *which storage SOP classes could not get through, and what did the gateway do about it?*

Every DICOM association lists up front, as presentation contexts, the SOP classes it will carry — at most 128 of them. An instance of a class that is not on the list cannot be sent on that association. The tab shows where that happened:

| Section | Shown when | Kept |
|---|---|---|
| **Learned classes** | the backend is DIMSE and retrieves by C-GET | in `learned-sop-classes.json`, across restarts |
| **Recent recoveries** | the backend is DIMSE and retrieves by C-GET | in memory, last 100 |
| **Refused at negotiation** | the DIMSE frontend is enabled | in memory, since start |
| **Not offered by the requester** | the DIMSE frontend is enabled | in memory, since start |

The tab is greyed out when neither applies. It polls the gateway every 5 seconds while it is open; **reload** fetches at once. The line under the heading shows how many places for learned classes are in use.

---

## Learned classes

When the gateway retrieves by C-GET from a PACS, the PACS sends the instances back on the gateway's own association, so the gateway has to propose every class it expects:

- **for a DIMSE C-GET requester**, exactly the classes that requester accepted on its association to the gateway;
- **for everything else** — WADO-RS, C-MOVE, SEND-RS — a base list: the built-in storage classes, then `[dimse_client] extra_sop_classes`, then the learned classes.

When a base-list retrieve comes back with failed sub-operations, the gateway asks the PACS (C-FIND) which instances the scope holds, and fetches the missing ones whose class it had not proposed on a second association proposing exactly those classes. Each class fetched that way is **learned**: proposed up front from then on, so the next retrieve does not pay for the recovery again. A WADO-RS response receives the recovered instances at its end.

| Column | Meaning |
|---|---|
| **SOP class UID** | The class. |
| **Name** | Its standard name; *private or unknown* for a vendor class. |
| **First learned** | When a recovery first fetched it. |
| **Last needed** | The last recovery that fetched it, or — at most hourly — the last retrieve that received it. |
| **Recoveries** | Recoveries that fetched instances of it. |
| **Instances** | Instances those recoveries fetched. |

The places are limited: an association has 127 beside Study Root GET, and the built-in list and `extra_sop_classes` take theirs first. When the learned classes fill the rest, the least recently needed one is forgotten to make room.

Learned classes are kept per PACS — Called AE Title, host and port — in `learned-sop-classes.json` in the instance directory, next to the configuration file. Pointing the instance at another PACS starts from nothing; pointing it back restores what was learned. A damaged file is logged, ignored, and rewritten on the next change.

**forget** removes a class from memory and from the file. The next retrieve that needs it recovers it again and learns it back.

### Making a learned class permanent

A learned class can be evicted; a configured one cannot. To keep one:

1. Copy its UID from this tab.
2. On the configuration page, add it to `[dimse_client] extra_sop_classes` and save. The instance restarts.
3. Back on this tab, **forget** the learned entry — it is now proposed from the configuration and no longer needs its place.

---

## Recent recoveries

One row per retrieve that fetched instances on a second association.

| Column | Meaning |
|---|---|
| **Time** | When the recovery ended. |
| **Scope UID** | The study, series or instance retrieved. |
| **Missing** | Instances the PACS holds for the scope that had not arrived. |
| **Unproposed classes** | The classes of those instances that the first association had not proposed. |
| **Recovered** | Instances the second association delivered. |
| **Still failed** | Instances still missing; the retrieve reports these as failed. Shown in red when not zero. |

A retrieve whose missing instances all belong to proposed classes is not listed: those are the PACS's own failures, reported as they are, and logged.

---

## Refused at negotiation

Classes a peer proposed to the DIMSE frontend that the gateway does not accept — typically a private (vendor) storage class. The association still opens; only that class is refused, so the peer cannot store or receive instances of it.

| Column | Meaning |
|---|---|
| **Peer AE**, **Address** | Who proposed it. |
| **SOP class UID**, **Name** | What was refused. |
| **Times** | How often, since start. |
| **Last seen** | The latest refusal. |

To accept a storage class, copy its UID into `[frontend.scp] extra_sop_classes` on the configuration page. The list holds 256 peer/class pairs; the one seen least recently is dropped when it is full.

---

## Not offered by the requester

Instances the gateway could not send to a C-GET requester because the requester proposed no presentation context for their class. Each counts as a failed sub-operation of that C-GET.

| Column | Meaning |
|---|---|
| **Peer AE** | The requester. |
| **SOP class UID**, **Name** | The class it did not propose. |
| **Instances** | Instances that could not be sent, since start. |
| **Last seen** | The latest one. |

No gateway setting fixes this: only the requester can propose the class. A requester that proposes one fixed list of 128 classes has no room for anything else, so this section shows what its list lacks. The list holds 256 peer/class pairs.

---

See [Operations → Presentation contexts and recovery](06_operations.md#presentation-contexts-and-recovery) for the log lines behind this tab.
