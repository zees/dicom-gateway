# PATCH_README.md

## Purpose of Patch

This patch was applied to the `dicom-ul-patched` crate to address issues with C-GET operations and DICOM role negotiation, specifically for compatibility with strict DICOM SCUs (such as pynetdicom ≥ 2.0) that require correct SCP/SCU Role Selection handling.

## Patched File

- `dicom-ul-patched/src/association/server.rs`

## Details of the Patch

- **Problem:**
  - The original implementation did not properly echo back SCP/SCU Role Selection sub-items (type 0x54) in the Association Accept (AC) response.
  - This caused failures with C-GET operations, where the server must act as SCP for storage classes, and strict SCUs expect the roles to be confirmed in the AC.

- **Solution:**
  - The patched code collects SCP/SCU Role Selection sub-items from the requestor's user variables and includes them in the AC response.
  - This is done in `dicom-ul-patched/src/association/server.rs`:
    - The code filters for `UserVariableItem::Unknown(0x54, _)` in the requestor's user variables.
    - These items are then appended to the AC's user variables, ensuring the requested roles are confirmed.

- **Relevant Code Snippet:**

```rust
// Collect SCP/SCU Role Selection sub-items (type 0x54) from the
// requestor's user variables so we can echo them back in the AC,
// confirming the requested roles (required by strict SCUs such as
// pynetdicom >= 2.0 for C-GET where we act as SCP for storage classes).
let role_selection_items: Vec<UserVariableItem> = user_variables
    .iter()
    .filter(|item| matches!(item, UserVariableItem::Unknown(0x54, _)))
    .cloned()
    .collect();

let mut ac_user_variables = vec![
    UserVariableItem::MaxLength(self.max_pdu_length),
    UserVariableItem::ImplementationClassUID(
        IMPLEMENTATION_CLASS_UID.to_string(),
    ),
    UserVariableItem::ImplementationVersionName(
        IMPLEMENTATION_VERSION_NAME.to_string(),
    ),
];
ac_user_variables.extend(role_selection_items);
```

## Impact

- Ensures compatibility with DICOM SCUs that require strict role negotiation.
- Enables successful C-GET operations by confirming the server's SCP role for storage classes.

---
For further details, see comments in `dicom-ul-patched/src/association/server.rs` around the handling of user variables and role selection items.
