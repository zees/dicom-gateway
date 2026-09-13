/*
 * DICOM Gateway: A DICOM gateway translating DIMSE <-> DICOMWeb
 * Copyright (C) 2026 IHE-RO Tooling Group
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as published by
 * the Free Software Foundation, version 3.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY. See the GNU Affero General Public License
 * for more details (https://www.gnu.org/licenses/).
 */
//! The editing helpers this view still calls directly.
//!
//! The rest moved to `dicom_gateway::config_edit` when the browser editor
//! arrived — reading, writing and validating a configuration is the same work
//! wherever the fields are drawn.

pub(super) use dicom_gateway::config_edit::{
    elastic_hint, extract_host_from_bind_addr, merge_csv_values,
};
