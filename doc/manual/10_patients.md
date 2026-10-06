# Patients

The admin UI's **Patients** page lists the patients in the local archive and lets you fix their data: correct a patient's details, merge two patients into one, or move studies to another patient. Every change can be undone.

Open it from the dashboard's **Patients** link, or at `/patients` on the instance's admin UI. The page exists only with the local archive backend; a proxy gateway does not own its data.

> _**[Screenshot needed]** — Admin UI, Patients page: the patient list with one patient expanded to its studies, and the History below._

---

## Switching it on

The page always lists the patients. Changing them needs **Allow patient editing** in the archive settings of the configuration editor:

```toml
[archive]
allow_patient_edit = true
```

It is off by default. Changing patient identity is a powerful action: keep the admin UI behind a login (`[admin] users`) on any instance where you switch it on.

---

## The patient list

Patients are grouped by **Patient ID**. Each row shows every distinct value found under that ID: names, issuers, birth dates and sexes. A **⚠** marks a patient whose studies disagree, for example the same ID with two spellings of the name. These rows are listed first, because they are usually what needs fixing.

**Issuer** is Issuer of Patient ID `(0010,0021)`: the system that assigned the ID. Patient ID `12345` from hospital A and `12345` from hospital B are different patients; the issuer tells them apart. Many senders leave it empty.

Click a patient to see their studies: date, description, accession number, modalities, instance count, and the patient name as stored in that study.

---

## Changing patients

| Action | How | What it does |
|---|---|---|
| **Edit** | *Edit…* on a patient row | Every study of the patient gets the values you enter. Use it for a typo, or to make disagreeing studies agree |
| **Merge** | Tick two or more patients, then *Merge selected…* | All their studies are filed under one patient. Choose whose details they take; you can still edit them |
| **Move** | Expand a patient, tick studies, then *Move selected studies…* | The selected studies are filed under another patient: pick one from the list or type the details |

The dialog shows a **preview**: the values the studies have now, with instance counts, and the values every instance will have afterwards. Instances that already have those values are left alone.

**Keep the old Patient ID in Other Patient IDs** (on by default): when a change gives an instance a new Patient ID, the old one is added to Other Patient IDs Sequence `(0010,1002)`, so the instance can still be found by it.

A change runs in the background; the page shows its progress. Only one change runs at a time.

---

## What is changed, and where

The change is made **in the DICOM files**, not only in the database. That has three consequences:

1. **Every client gets the corrected data.** C-GET, C-MOVE, WADO-RS, QIDO-RS, C-FIND and FHIR all show the new values.
2. **The file says what was changed.** Each change adds an item to the Original Attributes Sequence `(0400,0561)`, holding the previous values, the time, the modifying system (`DICOM Gateway <instance name>`) and the reason `CORRECT`. The archive browser's instance view shows it.
3. **Corrections survive a rebuilt database.** If `archive.db` is lost, the index is rebuilt from the files, with the corrected values.

The SOP Instance, Series and Study UIDs do not change, and nothing else in the file is touched: the rest of the dataset, including the pixel data, stays byte for byte as it was.

A value with non-ASCII characters (`MÜLLER`) in a file without a character set adds Specific Character Set `ISO_IR 192` (UTF-8) to it. Files in Big Endian or Deflated transfer syntaxes cannot be changed; they are reported as failed and left as they were.

### Copies that already left the gateway

A client that retrieved a study before the change keeps its old copy; DICOM has no way to tell it. What the gateway does:

- The `/changes` feed gets a `PatientUpdated` entry for each changed study, once with the old Patient ID and once with the new one. A client following the feed re-queries both.
- FHIR subscribers are notified for each changed study.

To give a client the corrected study, send it again from the archive browser.

---

## Instances sent again

The archive keeps the **first** copy of every instance. If a modality sends a corrected study again with its original data, the archive answers "stored" but drops the copy, so the correction stays. This applies to every instance whose SOP Instance UID is already stored, not only to corrected ones: to replace an instance, delete it first.

---

## History and undo

The **History** lists every change, newest first: what was done, from which patient to which, how many instances changed, its state, and the admin account that ran it.

- **Undo** gives every instance the change touched its previous values back. The undo is a change of its own: it is listed in the history and adds another item to the files' Original Attributes Sequence. An undo can itself be undone.
- A change can be undone only while no later change to the same instances is in effect. Undo the later one first.
- **Resume** appears on a change that did not finish, for example because the gateway stopped in the middle. It finishes the remaining instances. Undo on such a change reverts the instances it had already changed.

The history is kept in the database. After a rebuilt database the corrections are still in the files, but the history starts empty.
