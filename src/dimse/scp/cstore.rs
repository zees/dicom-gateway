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
//! C-STORE-RQ handler.

use anyhow::{anyhow, Result};
use bytes::Bytes;
use tracing::info;

use crate::backend::{Backend, BackendTrait, InstanceData};
use crate::dimse::DimseCommand;

pub(super) async fn handle_cstore(
    cmd: &DimseCommand,
    data_bytes: Bytes,
    ts_uid: &str,
    backend: &Backend,
    token: Option<&str>,
) -> Result<(String, String)> {
    let instance = InstanceData {
        sop_class_uid: cmd.affected_sop_class.clone(),
        sop_instance_uid: cmd.affected_sop_instance.clone(),
        transfer_syntax: ts_uid.to_string(),
        payload: data_bytes.into(),
    };
    backend.store(&instance, token).await
        .map_err(|e| anyhow!("C-STORE backend error: {e}"))?;
    info!(msg_id = cmd.message_id, sop = %cmd.affected_sop_instance, "C-STORE stored via backend");
    Ok((String::new(), String::new()))
}
