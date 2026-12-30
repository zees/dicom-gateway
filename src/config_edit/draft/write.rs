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
//! Writing a [`ConfigDraft`] onto a TOML document, one section at a time. The order
//! [`ConfigDraft::apply`] calls these in is the order missing tables are added in.

use super::*;

impl ConfigDraft {
    /// `[frontend]` with `[frontend.scp]` and `[frontend.dicomweb]`.
    pub(super) fn write_frontend(&self, doc: &mut DocumentMut) {
        let fe = doc["frontend"].or_insert(Item::Table(Table::new()));
        let t = fe.as_table_mut().unwrap();
        set_value(t, "mode", FRONTEND_MODES[self.frontend.mode]);
        self.write_scp(t);
        self.write_frontend_dicomweb(t);
        set_optional_str(t, "tls_cert", &self.frontend.tls_cert);
        set_optional_str(t, "tls_key", &self.frontend.tls_key);
        t["tls_version_mode"] = value(match self.frontend.tls_version_mode {
            0 => FrontendTlsVersionMode::Tls13.as_str(),
            1 => FrontendTlsVersionMode::Tls13WithFallback12.as_str(),
            2 => FrontendTlsVersionMode::Tls12.as_str(),
            _ => FrontendTlsVersionMode::Tls13.as_str(),
        });
        set_value(t, "tls_dimse_enabled", self.frontend.tls_dimse_enabled);
        set_value(t, "tls_dicomweb_enabled", self.frontend.tls_dicomweb_enabled);
        set_optional_str(t, "tls_client_ca", &self.frontend.tls_client_ca);
        set_optional_str(t, "tls_crl", &self.frontend.tls_crl);
        // Omit the client-auth keys at "off" so existing configs stay untouched.
        for (key, mode) in [
            ("tls_client_auth_dimse", self.frontend.tls_client_auth_dimse),
            ("tls_client_auth_dicomweb", self.frontend.tls_client_auth_dicomweb),
        ] {
            if mode == 0 {
                t.remove(key);
            } else {
                t[key] = value(FRONTEND_CLIENT_AUTH_MODES[mode.min(2)]);
            }
        }
    }

    /// `[frontend.scp]` and its pipelines.
    pub(super) fn write_scp(&self, t: &mut Table) {
        let scp = t["scp"].or_insert(Item::Table(Table::new()));
        let st = scp.as_table_mut().unwrap();
        set_value(st, "ae_title", self.scp.ae_title.trim());
        set_value(st, "host", self.scp.host.trim());
        if let Ok(p) = self.scp.port.trim().parse::<i64>() { st["port"] = value(p); }
        if let Ok(p) = self.scp.max_pdu.trim().parse::<i64>() { st["max_pdu_length"] = value(p); }
        if let Ok(p) = self.scp.max_assoc.trim().parse::<i64>() { st["max_associations"] = value(p); }
        // Blank means "let the gateway derive it" — write no key at all,
        // so the file keeps tracking `max_associations` instead of
        // pinning whatever the derived value happened to be today.
        set_optional_int(st, "max_associations_per_peer", &self.scp.max_assoc_per_peer);
        if let Ok(p) = self.scp.idle_timeout_secs.trim().parse::<i64>() {
            set_value(st, "idle_timeout_secs", p);
        }
        // Both written, on or off, so the saved file shows the choice.
        set_value(st, "shutdown_wait_limit", self.scp.shutdown_wait_limit);
        if let Ok(n) = self.scp.shutdown_wait_limit_secs.trim().parse::<i64>() {
            set_value(st, "shutdown_wait_limit_secs", n);
        }
        set_uid_list(st, "extra_sop_classes", &self.scp.extra_sop_classes);
        // Omitted when off, so existing configs stay untouched.
        if self.scp.accept_unknown_sop_classes {
            set_value(st, "accept_unknown_sop_classes", true);
        } else {
            st.remove("accept_unknown_sop_classes");
        }
        if let Ok(n) = self.scp.cmove_associations.trim().parse::<i64>() {
            set_value(st, "cmove_associations", n);
        }
        self.scp.services.write(st);
        self.write_pipelines(st);
    }

    /// `[[frontend.scp.pipelines]]`.
    pub(super) fn write_pipelines(&self, st: &mut Table) {
        if self.pipelines.is_empty() {
            st.remove("pipelines");
        } else {
            let mut arr = toml_edit::ArrayOfTables::new();
            for pipeline in &self.pipelines {
                let mut t = Table::new();
                set_value(&mut t, "ae_title", pipeline.ae_title.trim());
                set_value(&mut t, "script", pipeline.script.trim());
                if !pipeline.files.trim().is_empty() {
                    set_value(&mut t, "files", pipeline.files.trim());
                }
                // Text that is not TOML is left out here; `check`
                // refuses it before anything is written.
                if let Ok(params) = pipeline.params_table()
                    && !params.is_empty()
                {
                    // Implicit: a header only when it holds values of
                    // its own, not before `[…params.defaults]` alone.
                    let mut params = toml_table(&params);
                    params.set_implicit(true);
                    t.insert("params", Item::Table(params));
                }
                arr.push(t);
            }
            st.insert("pipelines", Item::ArrayOfTables(arr));
        }
    }

    /// `[frontend.dicomweb]`, present only when the frontend serves DICOMweb.
    pub(super) fn write_frontend_dicomweb(&self, t: &mut Table) {
        let has_dw = self.frontend.mode == 1 || self.frontend.mode == 2;
        if has_dw {
            let dw = t["dicomweb"].or_insert(Item::Table(Table::new()));
            let dt = dw.as_table_mut().unwrap();
            set_value(dt, "bind_addr", self.frontend.bind_addr.trim());
            let dicomweb_path = {
                let trimmed = self.frontend.path.trim();
                if trimmed.is_empty() { "/dicomweb" } else { trimmed }
            };
            set_value(dt, "path", dicomweb_path);
            if let Ok(n) = self.frontend.max_concurrent_requests.trim().parse::<i64>() {
                set_value(dt, "max_concurrent_requests", n);
            }
            set_optional_int(
                dt,
                "max_concurrent_requests_per_client",
                &self.frontend.max_concurrent_requests_per_client,
            );
            set_optional_str(dt, "public_url", &self.frontend.public_url);
            set_uid_list(dt, "cors_allowed_origins", &self.frontend.cors_allowed_origins);
            match FRONTEND_ENCODINGS.get(self.frontend.encoding) {
                Some(&encoding) if self.frontend.encoding > 0 => set_value(dt, "encoding", encoding),
                _ => { dt.remove("encoding"); }
            }
            self.frontend.services.write(dt);
        } else {
            t.remove("dicomweb");
        }
    }

    /// `[backend]`.
    pub(super) fn write_backend(&self, doc: &mut DocumentMut) {
        let be = doc["backend"].or_insert(Item::Table(Table::new()));
        let t = be.as_table_mut().unwrap();
        set_value(t, "mode", BACKEND_MODES[self.backend.mode]);
    }

    /// `[dicomweb]`, the DICOMweb backend, present only when it is the backend.
    pub(super) fn write_dicomweb_backend(&self, doc: &mut DocumentMut) {
        match self.backend.mode {
            1 => {
                let dw = doc["dicomweb"].or_insert(Item::Table(Table::new()));
                let t = dw.as_table_mut().unwrap();
                let normalized_endpoint = match normalize_endpoint(&self.dw_backend.endpoint, self.dw_backend.use_tls) {
                    Ok(v) => v,
                    Err(_) => self.dw_backend.endpoint.trim().to_string(),
                };
                let base_url = compose_dicomweb_base_url(&normalized_endpoint, &self.dw_backend.path);
                set_value(t, "base_url", base_url);
                set_value(t, "use_tls", self.dw_backend.use_tls);
                if self.dw_backend.use_tls {
                    set_optional_str(t, "tls_server_name", &self.dw_backend.tls_server_name);
                    set_optional_str(t, "tls_ca_cert", &self.dw_backend.tls_ca_cert);
                    set_optional_str(t, "tls_client_cert", &self.dw_backend.tls_client_cert);
                    set_optional_str(t, "tls_client_key", &self.dw_backend.tls_client_key);
                } else {
                    t.remove("tls_server_name");
                    t.remove("tls_ca_cert");
                    t.remove("tls_client_cert");
                    t.remove("tls_client_key");
                }
                set_optional_str(t, "auth_token", &self.dw_backend.auth_token);
                if let Ok(n) = self.dw_backend.parallel_retrieve_threshold.trim().parse::<i64>() {
                    set_value(t, "parallel_retrieve_threshold", n);
                    if let Ok(m) = self.dw_backend.max_parallel_connections.trim().parse::<i64>() {
                        set_value(t, "max_parallel_connections", m);
                    } else {
                        t.remove("max_parallel_connections");
                    }
                    if let Ok(s) = self.dw_backend.acquire_timeout_secs.trim().parse::<i64>() {
                        set_value(t, "acquire_timeout_secs", s);
                    } else {
                        t.remove("acquire_timeout_secs");
                    }
                } else {
                    t.remove("parallel_retrieve_threshold");
                    t.remove("max_parallel_connections");
                    t.remove("acquire_timeout_secs");
                }
                match BACKEND_ENCODINGS.get(self.dw_backend.encoding) {
                    Some(&encoding) if self.dw_backend.encoding > 0 => set_value(t, "encoding", encoding),
                    _ => { t.remove("encoding"); }
                }
                self.dw_backend.cache.write(t);
                self.dw_backend.services.write(t);
            }
            _ => { doc.remove("dicomweb"); }
        }
    }

    /// `[archive]`, kept while the archive backend or the "both" frontend needs it.
    pub(super) fn write_archive(&self, doc: &mut DocumentMut) {
        match self.backend.mode {
            0 => {
                let arc = doc["archive"].or_insert(Item::Table(Table::new()));
                let t = arc.as_table_mut().unwrap();
                set_value(t, "dir", self.archive.dir.trim());
                set_value(t, "accept_any_aet", self.archive.accept_any_aet);
                set_value(t, "allow_delete", self.archive.allow_delete);
                set_value(t, "allow_patient_edit", self.archive.allow_patient_edit);
                set_value(t, "changes", self.archive.changes);
                t["changes_retain"] =
                    value(self.archive.changes_retain.trim().parse::<i64>().unwrap_or(100_000));
                set_value(t, "browser", self.archive.browser);
                set_value(t, "browser_bind_addr", self.archive.browser_bind_addr.trim());
                // allowed_callers
                if self.archive.allowed_callers.is_empty() {
                    t.remove("allowed_callers");
                } else {
                    let mut arr = Array::new();
                    for c in &self.archive.allowed_callers {
                        let mut inner = toml_edit::InlineTable::new();
                        if !c.ip.trim().is_empty() {
                            inner.insert("ip", c.ip.trim().into());
                        }
                        if !c.aet.trim().is_empty() {
                            inner.insert("aet", c.aet.trim().into());
                        }
                        arr.push(toml_edit::Value::InlineTable(inner));
                    }
                    t["allowed_callers"] = Item::Value(toml_edit::Value::Array(arr));
                }
            }
            _ => {
                // Only remove if backend is NOT archive AND not "both" frontend (which always needs archive)
                if self.frontend.mode != 2 {
                    doc.remove("archive");
                }
            }
        }
    }

    /// `[dimse_client]`, the DIMSE backend, present only when it is the backend.
    pub(super) fn write_dimse_client(&self, doc: &mut DocumentMut) {
        match self.backend.mode {
            2 => {
                let dc = doc["dimse_client"].or_insert(Item::Table(Table::new()));
                let t = dc.as_table_mut().unwrap();
                set_value(t, "host", self.dimse_client.host.trim());
                if let Ok(p) = self.dimse_client.port.trim().parse::<i64>() { t["port"] = value(p); }
                set_value(t, "calling_ae_title", self.dimse_client.calling_aet.trim());
                set_value(t, "called_ae_title", self.dimse_client.called_aet.trim());
                if let Ok(p) = self.dimse_client.max_connections.trim().parse::<i64>() { t["max_connections"] = value(p); }
                if let Ok(s) = self.dimse_client.acquire_timeout_secs.trim().parse::<i64>() {
                    set_value(t, "acquire_timeout_secs", s);
                }
                if let Ok(p) = self.dimse_client.max_pdu.trim().parse::<i64>() {
                    set_value(t, "max_pdu_length", p);
                }
                if let Ok(n) = self.dimse_client.parallel_retrieve_threshold.trim().parse::<i64>() {
                    set_value(t, "parallel_retrieve_threshold", n);
                }
                if let Ok(n) = self.dimse_client.retrieve_associations.trim().parse::<i64>() {
                    set_value(t, "retrieve_associations", n);
                }
                if let Ok(n) = self.dimse_client.idle_association_secs.trim().parse::<i64>() {
                    set_value(t, "idle_association_secs", n);
                }
                set_value(t, "retrieve_method", RETRIEVE_METHODS[self.dimse_client.retrieve_method]);
                set_value(t, "use_tls", self.dimse_client.use_tls);
                set_optional_str(t, "move_aet", &self.dimse_client.move_aet);
                if let Ok(p) = self.dimse_client.move_port.trim().parse::<i64>() {
                    set_value(t, "move_port", p);
                } else {
                    t.remove("move_port");
                }
                if self.dimse_client.use_tls {
                    let tls_server_name = if self.dimse_client.tls_server_name.trim().is_empty() {
                        self.dimse_client.host.trim()
                    } else {
                        self.dimse_client.tls_server_name.trim()
                    };
                    set_optional_str(t, "tls_server_name", tls_server_name);
                    set_optional_str(t, "tls_ca_cert", &self.dimse_client.tls_ca_cert);
                    set_optional_str(t, "tls_client_cert", &self.dimse_client.tls_client_cert);
                    set_optional_str(t, "tls_client_key", &self.dimse_client.tls_client_key);
                } else {
                    t.remove("tls_server_name");
                    t.remove("tls_ca_cert");
                    t.remove("tls_client_cert");
                    t.remove("tls_client_key");
                }
                set_optional_str(t, "auth_token", &self.dimse_client.auth_token);
                set_uid_list(t, "extra_sop_classes", &self.dimse_client.extra_sop_classes);
                self.dimse_client.cache.write(t);
                self.dimse_client.services.write(t);
            }
            _ => { doc.remove("dimse_client"); }
        }
    }

    /// `[[move_destinations]]`.
    pub(super) fn write_move_destinations(&self, doc: &mut DocumentMut) {
        if self.move_destinations.is_empty() {
            doc.remove("move_destinations");
        } else {
            let mut arr = toml_edit::ArrayOfTables::new();
            for dest in &self.move_destinations {
                let mut t = Table::new();
                set_value(&mut t, "ae_title", dest.ae_title.trim());
                set_value(&mut t, "host", dest.host.trim());
                if let Ok(p) = dest.port.trim().parse::<i64>() { t["port"] = value(p); }
                set_optional_str(&mut t, "tls_server_name", &dest.tls_server_name);
                set_optional_str(&mut t, "tls_ca_cert", &dest.tls_ca_cert);
                set_optional_str(&mut t, "tls_client_cert", &dest.tls_client_cert);
                set_optional_str(&mut t, "tls_client_key", &dest.tls_client_key);
                set_optional_int(&mut t, "max_associations", &dest.max_associations);
                set_optional_str(&mut t, "send_rs_url", &dest.send_rs_url);
                arr.push(t);
            }
            doc["move_destinations"] = Item::ArrayOfTables(arr);
        }
    }

    /// `[log]`.
    pub(super) fn write_log(&self, doc: &mut DocumentMut) {
        let log = doc["log"].or_insert(Item::Table(Table::new()));
        let t = log.as_table_mut().unwrap();
        set_value(t, "level", LOG_LEVELS[self.log.level]);
        set_value(t, "file", self.log.file);
    }

    /// `[admin]`.
    ///
    /// Only touched when it is switched on or the file already carries the
    /// table. Writing it unconditionally would sprinkle an `[admin]` section
    /// into every configuration that has never wanted one — while a file
    /// that *does* have the table must still be able to record
    /// `enabled = false`, so the presence check cannot be on the flag alone.
    pub(super) fn write_admin(&self, doc: &mut DocumentMut) {
        if self.admin.enabled
            || doc.get("admin").is_some()
            || !self.admin.tls_client_ca.trim().is_empty()
        {
            let admin = doc["admin"].or_insert(Item::Table(Table::new()));
            let t = admin.as_table_mut().unwrap();
            set_value(t, "enabled", self.admin.enabled);
            set_value(t, "bind_addr", self.admin.bind_addr.trim());
            set_optional_str(t, "tls_cert", &self.admin.tls_cert);
            set_optional_str(t, "tls_key", &self.admin.tls_key);
            set_optional_str(t, "tls_client_ca", &self.admin.tls_client_ca);
        }
    }

    /// `[performance]`.
    ///
    /// The [admin] rule again: a file without the table that still holds the
    /// default gets none, while a file carrying it can record any list —
    /// including the empty one that switches the default exclusion off.
    pub(super) fn write_performance(&self, doc: &mut DocumentMut) {
        if self.performance.exclude != config::PerformanceConfig::default().exclude
            || doc.get("performance").is_some()
        {
            let performance = doc["performance"].or_insert(Item::Table(Table::new()));
            let t = performance.as_table_mut().unwrap();
            set_value(t, "exclude", Array::from_iter(self.performance.exclude.iter().map(|e| e.trim())));
        }
    }

    /// `[render]`.
    ///
    /// Only `enabled = false` is written: the default is on, so a section
    /// holding only defaults is left out, and `max_decoded_bytes`, which
    /// the editor does not show, is kept as the file has it.
    pub(super) fn write_render(&self, doc: &mut DocumentMut) {
        if self.render.enabled {
            if let Some(t) = doc.get_mut("render").and_then(Item::as_table_mut) {
                t.remove("enabled");
                if t.is_empty() {
                    doc.remove("render");
                }
            }
        } else {
            let render = doc["render"].or_insert(Item::Table(Table::new()));
            set_value(render.as_table_mut().unwrap(), "enabled", false);
        }
    }

    /// `[atna]`, `[atna.repository]` and `[atna.audit]`.
    ///
    /// The [admin] rule: nothing is added to a file that has never audited,
    /// and a part switched off keeps its table with `enabled = false`.
    pub(super) fn write_atna(&self, doc: &mut DocumentMut) {
        let a = &self.atna;
        if a.enforce || a.repository || a.sender || !a.audit_source_id.trim().is_empty()
            || !a.enterprise_site_id.trim().is_empty() || doc.get("atna").is_some()
        {
            let atna = doc["atna"].or_insert(Item::Table(Table::new()));
            let t = atna.as_table_mut().unwrap();
            if a.enforce {
                set_value(t, "enforce", true);
            } else {
                t.remove("enforce");
            }
            set_optional_str(t, "audit_source_id", &a.audit_source_id);
            set_optional_str(t, "enterprise_site_id", &a.enterprise_site_id);

            if a.repository || t.get("repository").is_some() {
                let repo = t["repository"].or_insert(Item::Table(Table::new()));
                let rt = repo.as_table_mut().unwrap();
                if a.repository {
                    rt.remove("enabled");
                    set_optional_str(rt, "db", &a.repository_db);
                    if let Ok(days) = a.retain_days.trim().parse::<i64>() {
                        set_value(rt, "retain_days", days);
                    }
                    set_optional_str(rt, "listen_tls", &a.listen_tls);
                    set_optional_str(rt, "listen_udp", &a.listen_udp);
                    let networks: Vec<&str> =
                        a.allowed_networks.split(',').map(str::trim).filter(|n| !n.is_empty()).collect();
                    if networks.is_empty() {
                        rt.remove("allowed_networks");
                    } else {
                        set_value(rt, "allowed_networks", Array::from_iter(networks));
                    }
                } else {
                    set_value(rt, "enabled", false);
                }
            }

            if a.sender || t.get("audit").is_some() {
                let audit = t["audit"].or_insert(Item::Table(Table::new()));
                let st = audit.as_table_mut().unwrap();
                if a.sender {
                    st.remove("enabled");
                    set_value(st, "host", a.host.trim());
                    set_optional_int(st, "port", &a.port);
                    match AUDIT_TRANSPORTS.get(a.transport) {
                        Some(&transport) if a.transport > 0 => set_value(st, "transport", transport),
                        _ => { st.remove("transport"); }
                    }
                    set_optional_str(st, "tls_ca_cert", &a.tls_ca_cert);
                    set_optional_str(st, "tls_client_cert", &a.tls_client_cert);
                    set_optional_str(st, "tls_client_key", &a.tls_client_key);
                    if let Ok(bytes) = a.spool_max_bytes.trim().parse::<i64>() {
                        set_value(st, "spool_max_bytes", bytes);
                    }
                } else {
                    set_value(st, "enabled", false);
                }
            }
        }
    }

    /// `[auth]` and `[[auth.clients]]`. Mints the signing key when there is none.
    pub(super) fn write_auth(&mut self, doc: &mut DocumentMut) {
        if self.auth.enabled {
            if self.auth.secret_key.trim().is_empty() {
                self.auth.secret_key = crate::auth::generate_secret_key();
            }
            let auth = doc["auth"].or_insert(Item::Table(Table::new()));
            let t = auth.as_table_mut().unwrap();
            set_value(t, "secret_key", self.auth.secret_key.trim());
            if self.auth.bind_identity {
                t.remove("bind_identity");
            } else {
                set_value(t, "bind_identity", false);
            }
            // Write clients as an array of inline tables
            if self.auth.clients.is_empty() {
                t.remove("clients");
            } else {
                let mut arr = Array::new();
                for c in &self.auth.clients {
                    let mut inner = toml_edit::InlineTable::new();
                    inner.insert("ae_title", c.ae_title.trim().into());
                    if !c.description.trim().is_empty() {
                        inner.insert("description", c.description.trim().into());
                    }
                    inner.insert("token_hash", c.token_hash.trim().into());
                    for (key, text) in [
                        ("cert_serial", &c.cert_serial),
                        ("cert_fingerprint", &c.cert_fingerprint),
                        ("cert_not_after", &c.cert_not_after),
                        ("created", &c.created),
                    ] {
                        if !text.trim().is_empty() {
                            inner.insert(key, text.trim().into());
                        }
                    }
                    arr.push(toml_edit::Value::InlineTable(inner));
                }
                t["clients"] = Item::Value(toml_edit::Value::Array(arr));
            }
        } else {
            doc.remove("auth");
        }
    }

    /// `[fhir]`, present only with the archive backend.
    pub(super) fn write_fhir(&self, doc: &mut DocumentMut) {
        if self.backend.mode == 0 && self.fhir.enabled {
            let fhir_table = doc["fhir"].or_insert(Item::Table(Table::new()));
            let t = fhir_table.as_table_mut().unwrap();
            set_value(t, "mode", FHIR_MODES[self.fhir.mode]);
            match self.fhir.mode {
                0 => {
                    // local
                    let fhir_path = self.fhir.path.trim();
                    set_value(t, "path", if fhir_path.is_empty() { "/fhir" } else { fhir_path });
                    let scheme = if self.frontend.tls_dicomweb_enabled { "https" } else { "http" };
                    let port = self.frontend.bind_addr.trim().rsplit(':').next().unwrap_or("8080");
                    let dw_path = { let p = self.frontend.path.trim(); if p.is_empty() { "/dicomweb" } else { p } };
                    let host = { let h = self.fhir.dicomweb_host.trim(); if h.is_empty() { "localhost" } else { h } };
                    set_value(t, "dicomweb_endpoint_url", format!("{scheme}://{host}:{port}{dw_path}"));
                    t.remove("endpoint");
                    t.remove("oauth");
                }
                _ => {
                    // remote
                    set_value(t, "endpoint", self.fhir.endpoint.trim());
                    t.remove("path");
                    t.remove("dicomweb_endpoint_url");
                    set_optional_str(t, "tls_ca_cert", &self.fhir.tls_ca_cert);
                    set_optional_str(t, "tls_client_cert", &self.fhir.tls_client_cert);
                    set_optional_str(t, "tls_client_key", &self.fhir.tls_client_key);
                    if self.fhir.oauth_enabled {
                        let oauth = t["oauth"].or_insert(Item::Table(Table::new()));
                        let ot = oauth.as_table_mut().unwrap();
                        set_value(ot, "token_endpoint", self.fhir.token_endpoint.trim());
                        set_value(ot, "client_id", self.fhir.client_id.trim());
                        set_value(ot, "client_secret", self.fhir.client_secret.trim());
                        set_optional_str(ot, "tls_ca_cert", &self.fhir.oauth_tls_ca_cert);
                    } else {
                        t.remove("oauth");
                    }
                }
            }
        } else {
            doc.remove("fhir");
        }
    }
}
