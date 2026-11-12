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
//! Audit Record Repository (plan 44).
//!
//! Every record, whatever its origin, goes through the same path: raw bytes
//! plus where they came from, parsed by [`parse`], stored by [`store`]. The
//! gateway's own events take that path too, so the parser that foreign
//! messages rely on is exercised from the start.

pub mod maintenance;
pub mod parse;
pub mod receive;
mod schema;
pub mod store;

pub use maintenance::AuditLog;
pub use store::{AuditRepo, Filter, Incoming};
