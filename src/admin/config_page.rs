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
//! Rendering the configuration form.
//!
//! Server-rendered: the page arrives complete, and the only JavaScript on it
//! runs the probe buttons and the path picker. A form that needs a framework to
//! display a text input would be a strange thing to ship to a hospital network.

use std::fmt::Write as _;
use std::path::Path;

use dicom_gateway::config_edit::ConfigDraft;

use super::form::{self, sections, Field, Group, Kind, Section};

/// Section keys this module dispatches on.
///
/// Named rather than spelled out at each use: the probe buttons were once
/// matched on the tab's *title* and silently stopped rendering when the titles
/// were reworded, because a `match` arm that matches nothing is not an error.
const AUTH_KEY: &str = "frontend.auth";
const FHIR_KEY: &str = "frontend.fhir";
const DIMSE_FRONTEND_KEY: &str = "frontend.dimse";
const DIMSE_BACKEND_KEY: &str = "backend.dimse";
const DICOMWEB_BACKEND_KEY: &str = "backend.dicomweb";
const ARCHIVE_KEY: &str = "backend.archive";

/// One entry in a tab bar.
struct Tab {
    key: &'static str,
    group: Group,
    title: &'static str,
    /// Encoded rule, for the browser to re-evaluate as modes change.
    when: String,
    reason: &'static str,
    enabled: bool,
}

/// Escape text going into element content or an attribute value.
///
/// Field values come from the configuration file, which an operator edits by
/// hand — a stray `<` in a comment or an AE title must not become markup.
pub fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// One banner above the form: what just happened, and whether it went well.
pub struct Banner {
    pub kind: &'static str,
    pub text: String,
}

/// Which configuration the page edits, and who is looking at it: the same for
/// every response to one request, whatever the outcome.
pub struct PageContext<'a> {
    pub config_path: &'a Path,
    /// The configuration's `name`, shown ahead of the path when it has one.
    pub name: Option<&'a str>,
    pub csrf: &'a str,
    /// Empty when nobody is signed in.
    pub user: &'a str,
    pub read_only: bool,
}

/// The whole page.
pub fn render(
    draft: &ConfigDraft,
    page_ctx: &PageContext,
    banner: Option<&Banner>,
    warnings: &[String],
    // Tab to open, when the operator was already on one.
    active_tab: Option<&str>,
) -> String {
    let PageContext { config_path, name, csrf, user, read_only } = *page_ctx;
    let mut body = String::with_capacity(16 * 1024);

    let _ = write!(
        body,
        r#"<header class="topbar">
  <div class="identity">
    <h1>Configuration</h1>
    <span class="meta">{named}{path}</span>
  </div>
  <div class="status">
    <a href="/" class="link">← Dashboard</a>{signout}
  </div>
</header>
<main>"#,
        named = name.map(|n| format!("{} · ", escape(n))).unwrap_or_default(),
        path = escape(&config_path.display().to_string()),
        signout = if user.is_empty() {
            String::new()
        } else {
            format!(
                r#"<button type="button" id="logout">Sign out {}</button>"#,
                escape(user)
            )
        }
    );

    if let Some(banner) = banner {
        // A freshly issued token is the one thing on this page the operator has
        // to copy exactly, so it gets its own line in a monospaced block rather
        // than being run together with the sentence explaining it.
        match banner.text.split_once('\n') {
            Some((explanation, secret)) if banner.kind == "token" => {
                let _ = write!(
                    body,
                    r#"<div class="banner token"><p>{explanation}</p><code class="secret">{secret}</code></div>"#,
                    explanation = escape(explanation),
                    secret = escape(secret)
                );
            }
            _ => {
                let _ = write!(
                    body,
                    r#"<p class="banner {kind}">{text}</p>"#,
                    kind = banner.kind,
                    text = escape(&banner.text)
                );
            }
        }
    }

    if !warnings.is_empty() {
        body.push_str(r#"<div class="panel warnings"><h2>Warnings</h2><ul>"#);
        for warning in warnings {
            let _ = write!(body, "<li>{}</li>", escape(warning));
        }
        body.push_str("</ul></div>");
    }

    if read_only {
        body.push_str(
            r#"<p class="banner">This instance is configured with
            <code>[admin] allow_config_write = false</code>, so the form is read-only.</p>"#,
        );
    }

    let values = form::values(draft);
    let all = sections(draft);

    // Every tab, in bar order, as (key, group, title, rule, reason, available).
    let available = |section: &Section| form::holds(section.when, &values);
    let tabs: Vec<Tab> = all
        .iter()
        .map(|s| Tab {
            key: s.key,
            group: s.group,
            title: s.title,
            when: form::encode(s.when),
            reason: s.reason,
            enabled: available(s),
        })
        .collect();

    // The tab to open: the one the operator was last on, when it is still
    // available, otherwise the first that is.
    let active = active_tab
        .filter(|wanted| tabs.iter().any(|t| t.key == *wanted && t.enabled))
        .map(str::to_string)
        .or_else(|| tabs.iter().find(|t| t.enabled).map(|t| t.key.to_string()))
        .unwrap_or_default();
    let active_group = tabs
        .iter()
        .find(|t| t.key == active)
        .map(|t| t.group)
        .unwrap_or(Group::Frontend);

    let _ = write!(
        body,
        r#"<form method="post" action="/config" id="config-form">
        <input type="hidden" name="csrf" value="{csrf}">
        <input type="hidden" name="tab" id="active-tab" value="{active}">"#,
        csrf = escape(csrf),
        active = escape(&active)
    );

    // ── Tab bars ────────────────────────────────────────────────────────────
    //
    // Two levels: the halves of a gateway on top, their settings underneath.
    // A tab that does not apply is shown disabled with its reason as the
    // tooltip, rather than removed: an operator looking for the archive
    // settings should learn that they are a backend mode away, not be left
    // wondering where the section went.
    body.push_str(r#"<nav class="tabs top-tabs" role="tablist">"#);
    for group in Group::ALL {
        // A group is only dead if nothing inside it can be opened. In practice
        // every group holds an unconditional tab, but deriving it keeps that a
        // fact about the sections rather than an assumption in the markup.
        let enabled = tabs.iter().any(|t| t.group == group && t.enabled);
        let _ = write!(
            body,
            r#"<button type="button" class="tab{current}" role="tab" data-group="{key}"
               {disabled}aria-selected="{selected}">{title}</button>"#,
            key = group.key(),
            title = escape(group.title()),
            current = if group == active_group { " current" } else { "" },
            selected = group == active_group,
            disabled = if enabled { "" } else { "disabled " }
        );
    }
    body.push_str("</nav>");

    // One card per group, holding its sub-tabs down the side and the open
    // panel beside them. Two stacked tab strips read as two competing bars;
    // nesting the second inside the area it controls makes the hierarchy plain
    // without a second row of chrome.
    body.push_str(r#"<div class="group-body">"#);
    for group in Group::ALL {
        let _ = write!(
            body,
            r#"<nav class="sub-tabs" role="tablist" data-group-tabs="{key}"{hidden}>"#,
            key = group.key(),
            hidden = if group == active_group { "" } else { " hidden" }
        );
        for tab in tabs.iter().filter(|t| t.group == group) {
            let _ = write!(
                body,
                r#"<button type="button" class="tab{current}" role="tab" data-tab="{key}"
                   data-group="{group}" data-when="{when}" data-reason="{reason}"{disabled}{tooltip}
                   aria-selected="{selected}">{title}</button>"#,
                key = escape(tab.key),
                group = group.key(),
                title = escape(tab.title),
                when = escape(&tab.when),
                reason = escape(tab.reason),
                current = if tab.key == active { " current" } else { "" },
                selected = tab.key == active,
                disabled = if tab.enabled { "" } else { " disabled" },
                tooltip = if tab.enabled || tab.reason.is_empty() {
                    String::new()
                } else {
                    format!(r#" title="{}""#, escape(tab.reason))
                }
            );
        }
        body.push_str("</nav>");
    }
    body.push_str(r#"<div class="panels">"#);

    // ── Panels ──────────────────────────────────────────────────────────────
    //
    // Every panel stays in the document whether or not its tab is open. The
    // fields inside are still submitted, so moving between modes never discards
    // what was configured for the one being left.
    for section in &all {
        // The heading names the group as well as the tab: "Mode" alone, read
        // from a printed page or a screenshot, says nothing about which half of
        // the gateway it configures. Titles that already carry the group name
        // are left alone — "Frontend · DIMSE Frontend" says it twice.
        let heading = if section.title.contains(section.group.title()) {
            section.title.to_string()
        } else {
            format!("{} · {}", section.group.title(), section.title)
        };
        // Open/closed is a class, not the `hidden` attribute: the panels are
        // stacked in one grid cell so the area keeps the height of the tallest,
        // and `hidden` would take the closed ones out of the layout entirely.
        let _ = write!(
            body,
            r#"<section class="panel{open}" role="tabpanel" data-panel="{key}" data-group="{group}"><h2>{heading}</h2>"#,
            key = escape(section.key),
            group = section.group.key(),
            heading = escape(&heading),
            open = if section.key == active { " open" } else { "" }
        );
        if !section.note.is_empty() {
            let _ = write!(body, r#"<p class="note">{}</p>"#, section.note);
        }
        body.push_str(r#"<div class="fields-grid">"#);
        for field in &section.fields {
            render_field(&mut body, field, read_only, &values);
        }
        body.push_str("</div>");
        if let Some(subsection) = &section.subsection {
            render_subsection(&mut body, subsection, read_only, &values);
        }
        if section.key == AUTH_KEY {
            render_clients(&mut body, draft, read_only);
        }
        if section.key == DIMSE_FRONTEND_KEY {
            render_move_destinations(&mut body, draft, read_only);
        }
        if section.key == ARCHIVE_KEY {
            render_allowed_callers(&mut body, draft, read_only);
        }
        if section.key == form::PIPELINES_KEY {
            render_pipelines(&mut body, draft, read_only, config_path);
        }
        render_probe(&mut body, section.key, read_only);
        body.push_str("</section>");
    }

    body.push_str("</div></div>");

    if !read_only {
        body.push_str(
            r#"<div class="save-bar">
            <button type="submit" class="primary">Save</button>
            <span class="note">Saving rewrites the file and the instance restarts itself,
            which signs you out. This page waits for it and reconnects.</span>
            </div>"#,
        );
    }

    body.push_str("</form></main>");
    body.push_str(r#"<div class="modal" id="picker" hidden><div class="modal-box">
        <h3>Choose a file</h3>
        <p class="note" id="picker-path"></p>
        <ul class="picker-list" id="picker-list"></ul>
        <button type="button" id="picker-choose" hidden>Use this folder</button>
        <button type="button" id="picker-close">Cancel</button>
    </div></div>"#);
    // What the page raises over itself after a save, while it waits for the
    // restarted instance to answer again. Always in the markup and hidden: the
    // page that shows it is the plain get a save redirects to, so there is
    // nothing here for the server to decide.
    body.push_str(r#"<div class="modal" id="restart-wait" hidden><div class="modal-box restart-box">
        <h3>Restarting</h3>
        <p class="note" id="restart-state">Saved. Waiting for the instance to stop…</p>
        <div class="restart-bar"></div>
        <button type="button" id="restart-now" hidden>Reload now</button>
    </div></div>"#);
    body.push_str(r#"<script src="/assets/config.js"></script>"#);

    let instance = crate::config::instance_name(config_path);
    page(&body, name.unwrap_or(&instance))
}

fn render_field(
    body: &mut String,
    field: &Field,
    read_only: bool,
    values: &std::collections::HashMap<String, String>,
) {
    let disabled = if read_only { " disabled" } else { "" };
    let id = format!("f-{}", field.name);

    let input = match &field.kind {
        Kind::Bool => {
            let checked = if field.value == "true" { " checked" } else { "" };
            format!(
                r#"<input type="checkbox" id="{id}" name="{name}"{checked}{disabled}>"#,
                name = escape(field.name)
            )
        }
        Kind::Select(labels) => {
            let selected: usize = field.value.parse().unwrap_or(0);
            let mut options = String::new();
            for (index, label) in labels.iter().enumerate() {
                let _ = write!(
                    options,
                    r#"<option value="{index}"{sel}>{label}</option>"#,
                    sel = if index == selected { " selected" } else { "" },
                    label = escape(label)
                );
            }
            format!(
                r#"<select id="{id}" name="{name}"{disabled}>{options}</select>"#,
                name = escape(field.name)
            )
        }
        Kind::Path => format!(
            r#"<span class="with-button">
                <input type="text" id="{id}" name="{name}" value="{value}"{disabled}>
                <button type="button" class="browse" data-for="{id}"{pick}{disabled}>Browse</button>
            </span>"#,
            name = escape(field.name),
            value = escape(&field.value),
            // A field naming a directory gets a picker that chooses folders.
            pick = if field.name.ends_with(".dir") { r#" data-pick="dir""# } else { "" }
        ),
        Kind::Secret => format!(
            r#"<input type="password" id="{id}" name="{name}" value="{value}" autocomplete="off"{disabled}>"#,
            name = escape(field.name),
            value = escape(&field.value)
        ),
        Kind::Number => format!(
            r#"<input type="text" inputmode="numeric" id="{id}" name="{name}" value="{value}"{disabled}>"#,
            name = escape(field.name),
            value = escape(&field.value)
        ),
        Kind::Text => format!(
            r#"<input type="text" id="{id}" name="{name}" value="{value}"{disabled}>"#,
            name = escape(field.name),
            value = escape(&field.value)
        ),
        Kind::List => format!(
            r#"<textarea id="{id}" name="{name}" rows="3" spellcheck="false"{disabled}>{value}</textarea>"#,
            name = escape(field.name),
            value = escape(&field.value)
        ),
    };

    let hint = if field.hint.is_empty() {
        String::new()
    } else {
        format!(r#"<span class="hint">{}</span>"#, escape(field.hint))
    };

    // Hidden, never disabled: a disabled control is not submitted, so hiding a
    // field that way would quietly clear whatever the operator had configured
    // for the mode they are not currently looking at.
    let _ = write!(
        body,
        r#"<div class="field" data-when="{when}"{hidden}><label for="{id}">{label}</label>{input}{hint}</div>"#,
        when = escape(&form::encode(field.when)),
        hidden = if form::holds(field.when, values) { "" } else { " hidden" },
        label = escape(field.label)
    );
}

/// The JWT clients, read-only: they are created, re-issued and removed on the
/// Clients page, which keeps the token, the certificate, the move destination
/// and the allowed caller of one client together.
///
/// No inputs and no list marker, so a save from this page leaves the list in
/// the file exactly as it is.
fn render_clients(body: &mut String, draft: &ConfigDraft, _read_only: bool) {
    body.push_str(
        r#"<div class="clients"><h3>Clients</h3>
        <p class="note">Clients are managed on the <a href="/clients">Clients page</a>:
        it issues the token, the certificate and the move destination of one
        client together, and revokes them together.</p>"#,
    );

    if draft.auth.clients.is_empty() {
        body.push_str(r#"<p class="note">No clients yet.</p>"#);
    } else {
        body.push_str(
            r#"<table class="grid clients-table"><thead><tr>
            <th>AE title</th><th>Description</th><th>Token</th><th>Certificate</th>
            </tr></thead><tbody>"#,
        );
        for client in &draft.auth.clients {
            let token = if client.token_hash.trim().is_empty() {
                "no token".to_string()
            } else {
                format!("sha256:{}…", &client.token_hash[..8.min(client.token_hash.len())])
            };
            let cert = if client.cert_serial.trim().is_empty() {
                "none".to_string()
            } else {
                format!("serial {}", client.cert_serial.trim())
            };
            let _ = write!(
                body,
                r#"<tr><td>{aet}</td><td>{desc}</td><td class="fingerprint">{token}</td><td class="fingerprint">{cert}</td></tr>"#,
                aet = escape(&client.ae_title),
                desc = escape(&client.description),
                token = escape(&token),
                cert = escape(&cert),
            );
        }
        body.push_str("</tbody></table>");
    }
    body.push_str("</div>");
}

/// The named C-MOVE destinations: one card per entry, plus add and remove.
///
/// They sit with the DIMSE Frontend because it is the SCP that answers a
/// C-MOVE and looks the destination up here. Cards rather than table rows:
/// eight fields, three of them paths with a Browse button, do not fit a line.
/// Add and Remove work like the client buttons — a whole-form post that
/// re-renders from the values on screen and writes nothing.
/// Fields under a heading of their own below a sub-tab's fields — an
/// interface's service switches, the archive browser — laid out like the
/// C-MOVE destinations beneath the DIMSE Frontend.
fn render_subsection(
    body: &mut String,
    subsection: &form::Subsection,
    read_only: bool,
    values: &std::collections::HashMap<String, String>,
) {
    let _ = write!(
        body,
        r#"<div class="subsection"><h3>{title}</h3><p class="note">{note}</p><div class="fields-grid">"#,
        title = escape(subsection.title),
        note = escape(subsection.note)
    );
    for field in &subsection.fields {
        render_field(body, field, read_only, values);
    }
    body.push_str("</div></div>");
}

fn render_move_destinations(body: &mut String, draft: &ConfigDraft, read_only: bool) {
    let disabled = if read_only { " disabled" } else { "" };
    let prefix = form::MOVE_DEST_PREFIX;

    let _ = write!(
        body,
        r#"<div class="move-dests"><h3>C-MOVE destinations</h3>
        <p class="note">Where a C-MOVE sends its results, by the AE title the
        requester names as its Move Destination.</p>
        <input type="hidden" name="{marker}" value="1">"#,
        marker = form::list_marker(prefix)
    );

    if draft.move_destinations.is_empty() {
        body.push_str(r#"<p class="note">No destinations yet.</p>"#);
    }

    for (row, dest) in draft.move_destinations.iter().enumerate() {
        let _ = write!(
            body,
            r#"<div class="move-dest"><div class="move-dest-head"><h4>{title}</h4>
            <button type="submit" name="action" value="remove-move-dest:{row}"{disabled}>Remove</button></div>
            <div class="fields-grid">"#,
            title = if dest.ae_title.trim().is_empty() {
                format!("Destination {}", row + 1)
            } else {
                escape(dest.ae_title.trim())
            }
        );
        let fields: [(&str, &str, &str, bool, &str); 9] = [
            ("ae_title", "AE title", &dest.ae_title, false, ""),
            ("host", "Host", &dest.host, false, ""),
            ("port", "Port", &dest.port, false, ""),
            ("tls_server_name", "TLS server name", &dest.tls_server_name, false,
                "set to connect with TLS; blank connects in the clear"),
            ("tls_ca_cert", "TLS CA certificate", &dest.tls_ca_cert, true, ""),
            ("tls_client_cert", "TLS client certificate", &dest.tls_client_cert, true, ""),
            ("tls_client_key", "TLS client key", &dest.tls_client_key, true, ""),
            ("max_associations", "C-MOVE associations", &dest.max_associations, false,
                "blank uses the DIMSE frontend's C-MOVE associations"),
            ("send_rs_url", "STOW-RS URL", &dest.send_rs_url, false,
                "optional: deliver over DICOMweb instead of, or as well as, C-STORE"),
        ];
        for (field, label, value, is_path, hint) in fields {
            let name = format!("{prefix}.{row}.{field}");
            let id = format!("f-{name}");
            let input = format!(
                r#"<input type="text" id="{id}" name="{name}" value="{value}"{disabled}>"#,
                value = escape(value)
            );
            let input = if is_path {
                format!(
                    r#"<span class="with-button">{input}<button type="button" class="browse" data-for="{id}"{disabled}>Browse</button></span>"#
                )
            } else {
                input
            };
            let hint = if hint.is_empty() {
                String::new()
            } else {
                format!(r#"<span class="hint">{}</span>"#, escape(hint))
            };
            let _ = write!(
                body,
                r#"<div class="field"><label for="{id}">{label}</label>{input}{hint}</div>"#
            );
        }
        body.push_str("</div></div>");
    }

    let _ = write!(
        body,
        r#"<button type="submit" name="action" value="add-move-dest" class="add"{disabled}>Add destination</button></div>"#
    );
}

/// The pipelines: one card per entry, plus add and remove.
///
/// A card's parameters are rendered from what its script declares, so the
/// page compiles each script it shows. Choosing another script (or folder)
/// re-renders the form from the values on screen — the "Load parameters"
/// button, which the page also presses when the script field changes.
fn render_pipelines(body: &mut String, draft: &ConfigDraft, read_only: bool, config_path: &Path) {
    use crate::pipeline::params::{to_form, ParamKind};

    let disabled = if read_only { " disabled" } else { "" };
    let prefix = form::PIPELINE_PREFIX;
    let base = config_path.parent().unwrap_or(Path::new("."));
    let resolve = |p: &str| {
        let p = Path::new(p.trim());
        if p.is_absolute() { p.to_path_buf() } else { base.join(p) }
    };

    let _ = write!(
        body,
        r#"<div class="move-dests pipelines">
        <p class="note">Senders choose a pipeline by calling its AE title. The script's
        <code>parameters()</code> decide the fields below; see the manual's Pipelines chapter.</p>
        <input type="hidden" name="{marker}" value="1">"#,
        marker = form::list_marker(prefix)
    );
    if draft.pipelines.is_empty() {
        body.push_str(r#"<p class="note">No pipelines yet.</p>"#);
    }

    for (row, pipeline) in draft.pipelines.iter().enumerate() {
        let name = |field: &str| format!("{prefix}.{row}.{field}");
        let reload = format!("pipeline-reload-{row}");
        let files_dir = (!pipeline.files.trim().is_empty()).then(|| resolve(&pipeline.files));
        let _ = write!(
            body,
            r#"<div class="move-dest pipeline"><div class="move-dest-head"><h4>{title}</h4>
            <button type="submit" name="action" value="remove-pipeline:{row}"{disabled}>Remove</button></div>
            <div class="fields-grid">"#,
            title = if pipeline.ae_title.trim().is_empty() {
                format!("Pipeline {}", row + 1)
            } else {
                escape(pipeline.ae_title.trim())
            }
        );
        for (field, label, value, browse, hint) in [
            ("ae_title", "AE title", &pipeline.ae_title, false, "the called AE title senders use"),
            ("script", "Script", &pipeline.script, true, "a .rhai file"),
            ("files", "Files folder", &pipeline.files, true, "optional: the only folder the script may load() from"),
        ] {
            let id = format!("f-{}", name(field));
            let reload_attr = if browse { format!(r#" data-reload="{reload}""#) } else { String::new() };
            let input = format!(
                r#"<input type="text" id="{id}" name="{n}" value="{v}"{reload_attr}{disabled}>"#,
                n = escape(&name(field)),
                v = escape(value)
            );
            let input = if browse {
                // The files folder is a folder: its picker offers folders.
                let pick = if field == "files" { r#" data-pick="dir""# } else { "" };
                format!(r#"<span class="with-button">{input}<button type="button" class="browse" data-for="{id}"{pick}{disabled}>Browse</button></span>"#)
            } else {
                input
            };
            let _ = write!(
                body,
                r#"<div class="field"><label for="{id}">{label}</label>{input}<span class="hint">{hint}</span></div>"#,
                hint = escape(hint)
            );
        }
        body.push_str("</div>");
        let _ = write!(
            body,
            r#"<div class="pipeline-params"><h5>Parameters
            <button type="submit" name="action" value="reload-pipeline:{row}" id="{reload}"{disabled}>Load parameters</button></h5>"#
        );

        let given = pipeline.params_table();
        let empty = toml::Table::new();
        let inspection = (!pipeline.script.trim().is_empty()).then(|| {
            crate::pipeline::inspect(&resolve(&pipeline.script), files_dir.as_deref(), given.as_ref().unwrap_or(&empty))
        });
        let raw_box = |body: &mut String, note: &str| {
            let id = format!("f-{}", name("params"));
            let _ = write!(
                body,
                r#"<p class="note">{note}</p><div class="field"><label for="{id}">params (TOML)</label>
                <textarea id="{id}" name="{n}" rows="4" spellcheck="false"{disabled}>{v}</textarea></div>"#,
                n = escape(&name("params")),
                v = escape(&pipeline.params)
            );
        };
        match inspection.as_ref().map(|i| &i.declared) {
            None => raw_box(body, "Choose a script to see the parameters it declares."),
            Some(Err(e)) => {
                let _ = write!(body, r#"<p class="banner error">The script does not load: {}</p>"#, escape(e));
                raw_box(body, "Until it loads, the parameters are edited as text.");
            }
            Some(Ok(None)) => raw_box(body, "This script declares no parameters(); they are handed to it as written."),
            Some(Ok(Some(specs))) => {
                let _ = write!(
                    body,
                    r#"<input type="hidden" name="{}" value="1"><div class="fields-grid">"#,
                    escape(&name("declared"))
                );
                let given = given.as_ref().ok();
                if specs.is_empty() {
                    body.push_str(r#"<p class="note">This script takes no parameters.</p>"#);
                }
                for spec in specs {
                    let field = name(&format!("param.{}.{}", spec.kind.name(), spec.name));
                    let id = format!("f-{field}");
                    let configured = given.and_then(|g| g.get(&spec.name));
                    let current = configured.map(to_form).unwrap_or_default();
                    let default = spec.default.as_ref().map(to_form).unwrap_or_default();
                    let input = match spec.kind {
                        ParamKind::Bool => {
                            let on = configured.or(spec.default.as_ref()).and_then(toml::Value::as_bool).unwrap_or(false);
                            format!(
                                r#"<input type="hidden" name="{marker}" value="1"><input type="checkbox" id="{id}" name="{f}"{checked}{disabled}>"#,
                                marker = escape(&name(&format!("bool.{}", spec.name))),
                                f = escape(&field),
                                checked = if on { " checked" } else { "" }
                            )
                        }
                        ParamKind::List | ParamKind::Map => format!(
                            r#"<textarea id="{id}" name="{f}" rows="3" spellcheck="false" placeholder="{ph}"{disabled}>{v}</textarea>"#,
                            f = escape(&field),
                            ph = escape(&default),
                            v = escape(&current)
                        ),
                        ParamKind::File => format!(
                            r#"<span class="with-button"><input type="text" id="{id}" name="{f}" value="{v}" placeholder="{ph}" data-base="{base}"{disabled}><button type="button" class="browse" data-for="{id}"{disabled}>Browse</button></span>"#,
                            f = escape(&field),
                            v = escape(&current),
                            ph = escape(&default),
                            base = escape(&files_dir.as_ref().map(|d| d.display().to_string()).unwrap_or_default())
                        ),
                        _ => format!(
                            r#"<input type="text" id="{id}" name="{f}" value="{v}" placeholder="{ph}"{disabled}>"#,
                            f = escape(&field),
                            v = escape(&current),
                            ph = escape(&default)
                        ),
                    };
                    let mut hints: Vec<String> = Vec::new();
                    if !spec.help.is_empty() {
                        hints.push(spec.help.clone());
                    }
                    match spec.kind {
                        ParamKind::List => hints.push("one per line".into()),
                        ParamKind::Map => hints.push("one key = value per line".into()),
                        ParamKind::File => hints.push("a file in the files folder".into()),
                        _ => {}
                    }
                    if spec.required {
                        hints.push("required".into());
                    }
                    if !default.is_empty() && spec.kind != ParamKind::Bool {
                        hints.push("empty uses the default".into());
                    }
                    let _ = write!(
                        body,
                        r#"<div class="field"><label for="{id}">{label}</label>{input}<span class="hint">{hint}</span></div>"#,
                        label = escape(&spec.label),
                        hint = escape(&hints.join("; "))
                    );
                }
                body.push_str("</div>");
                if let Some(given) = given {
                    let stray: Vec<&str> = given
                        .keys()
                        .map(String::as_str)
                        .filter(|k| !specs.iter().any(|s| s.name == *k))
                        .collect();
                    if !stray.is_empty() {
                        let _ = write!(
                            body,
                            r#"<p class="note">Not declared by the script, removed on save: {}</p>"#,
                            escape(&stray.join(", "))
                        );
                    }
                }
            }
        }
        if let Err(e) = &given {
            let _ = write!(body, r#"<p class="banner error">{}</p>"#, escape(&format!("{e:#}")));
        }
        if let Some(problem) = inspection.as_ref().and_then(|i| i.params_problem.as_ref()) {
            let _ = write!(
                body,
                r#"<p class="banner warn">Parameter problems (the pipeline starts anyway, but may fail when it runs): {}</p>"#,
                escape(problem)
            );
        }
        body.push_str("</div></div>");
    }

    let _ = write!(
        body,
        r#"<button type="submit" name="action" value="add-pipeline" class="add"{disabled}>Add pipeline</button></div>"#
    );
}

/// The connectivity check that belongs to a section, where there is one.
fn render_probe(body: &mut String, section: &str, read_only: bool) {
    let probe = match section {
        DIMSE_BACKEND_KEY => "dimse",
        DICOMWEB_BACKEND_KEY => "dicomweb",
        FHIR_KEY => "fhir",
        _ => return,
    };
    let _ = write!(
        body,
        r#"<div class="probe">
            <button type="button" class="probe-run" data-probe="{probe}"{disabled}>Test connection</button>
            <span class="probe-result" data-probe-result="{probe}"></span>
        </div>"#,
        disabled = if read_only { " disabled" } else { "" }
    );
}

/// The archive's allowed callers: editable rows, plus add and remove.
///
/// Only consulted while "Accept any AE title" is off. A row matches on each
/// field it has, so a row left entirely blank admits everybody — the warnings
/// above the form say so.
fn render_allowed_callers(body: &mut String, draft: &ConfigDraft, read_only: bool) {
    let disabled = if read_only { " disabled" } else { "" };
    let prefix = form::CALLER_PREFIX;

    let _ = write!(
        body,
        r#"<div class="callers"><h3>Allowed callers</h3>
        <p class="note">With "Accept any AE title" off, only these may associate.
        A caller matches on every field it sets; leave one blank to match any.</p>
        <input type="hidden" name="{marker}" value="1">"#,
        marker = form::list_marker(prefix)
    );

    if draft.archive.allowed_callers.is_empty() {
        body.push_str(r#"<p class="note">No callers yet.</p>"#);
    } else {
        body.push_str(
            r#"<table class="grid callers-table"><thead><tr>
            <th>AE title</th><th>IP address</th><th></th>
            </tr></thead><tbody>"#,
        );
        for (row, caller) in draft.archive.allowed_callers.iter().enumerate() {
            let _ = write!(
                body,
                r#"<tr>
                <td><input type="text" name="{prefix}.{row}.aet" value="{aet}"{disabled}></td>
                <td><input type="text" name="{prefix}.{row}.ip" value="{ip}"{disabled}></td>
                <td class="row-actions">
                    <button type="submit" name="action" value="remove-caller:{row}"{disabled}>Remove</button>
                </td></tr>"#,
                aet = escape(&caller.aet),
                ip = escape(&caller.ip),
            );
        }
        body.push_str("</tbody></table>");
    }

    let _ = write!(
        body,
        r#"<button type="submit" name="action" value="add-caller" class="add"{disabled}>Add caller</button></div>"#
    );
}

fn page(body: &str, title_name: &str) -> String {
    let title_name = escape(title_name);
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Configuration — {title_name} — DICOM Gateway</title>
<meta name="application-name" content="{title_name}">
<link rel="stylesheet" href="/assets/style.css">
<link rel="icon" href="data:,">
</head>
<body>
{body}
</body>
</html>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(draft: &ConfigDraft, active: Option<&str>) -> String {
        let page_ctx = PageContext {
            config_path: Path::new("/etc/gw/config.toml"),
            name: None,
            csrf: "csrf",
            user: "ops",
            read_only: false,
        };
        render(draft, &page_ctx, None, &[], active)
    }

    /// Every key this module dispatches on has to name a real section.
    ///
    /// The regression: the probe buttons were matched on the tab's *title*
    /// ("DIMSE backend") while the section was called "DIMSE Backend", so the
    /// `match` fell through to `_ => return` and no Test-connection button was
    /// ever rendered. A `match` arm that matches nothing is not a compile error,
    /// so only this can catch it.
    #[test]
    fn every_dispatch_key_names_a_real_section() {
        let draft = ConfigDraft::new();
        let keys: Vec<&str> = sections(&draft).iter().map(|s| s.key).collect();
        for key in [AUTH_KEY, FHIR_KEY, DIMSE_FRONTEND_KEY, DIMSE_BACKEND_KEY, DICOMWEB_BACKEND_KEY, ARCHIVE_KEY] {
            assert!(keys.contains(&key), "{key} matches no section");
        }
    }

    #[test]
    fn a_backend_offers_its_probe_button() {
        let mut draft = ConfigDraft::new();
        draft.backend.mode = 2; // dimse
        let html = page(&draft, None);
        assert!(html.contains(r#"data-probe="dimse""#), "no DIMSE probe button");

        draft.backend.mode = 1; // dicom_web
        let html = page(&draft, None);
        assert!(html.contains(r#"data-probe="dicomweb""#), "no DICOMWeb probe button");

        draft.backend.mode = 0; // archive, which brings FHIR with it
        let html = page(&draft, None);
        assert!(html.contains(r#"data-probe="fhir""#), "no FHIR probe button");
    }

    #[test]
    fn the_page_carries_both_tab_levels() {
        let html = page(&ConfigDraft::new(), None);
        for group in Group::ALL {
            assert!(
                html.contains(&format!(r#"data-group="{}""#, group.key())),
                "{} has no top-level tab",
                group.title()
            );
            assert!(
                html.contains(&format!(r#"data-group-tabs="{}""#, group.key())),
                "{} has no sub-tab bar",
                group.title()
            );
        }
        // Both "Mode" tabs exist and are told apart by key, not by label.
        assert!(html.contains(r#"data-tab="frontend.mode""#));
        assert!(html.contains(r#"data-tab="backend.mode""#));
    }

    fn open_panels(html: &str) -> Vec<String> {
        let mut open = Vec::new();
        for chunk in html.split("<section class=\"panel").skip(1) {
            let head = &chunk[..chunk.find('>').unwrap_or(0)];
            if head.starts_with(" open") {
                let key = head.split("data-panel=\"").nth(1).unwrap_or("");
                open.push(key[..key.find('"').unwrap_or(0)].to_string());
            }
        }
        open
    }

    /// Exactly one section is open, and none is taken out of the layout.
    ///
    /// The panels share one grid cell so the area keeps the height of the
    /// tallest and the Save button below it does not move. `hidden` would
    /// remove a closed panel from the layout and bring the jumping back.
    #[test]
    fn closed_sections_stay_in_the_layout() {
        let mut draft = ConfigDraft::new();
        draft.archive.allowed_callers.push(Default::default());
        let html = page(&draft, None);

        assert_eq!(open_panels(&html), vec!["frontend.mode".to_string()]);

        // No panel may carry the `hidden` attribute: the stylesheet's global
        // rule for it is `display: none !important`, which would drop the
        // closed panels out of the grid and bring the jumping back.
        for chunk in html.split("<section class=\"panel").skip(1) {
            let head = &chunk[..chunk.find('>').unwrap_or(0)];
            assert!(!head.contains("hidden"), "panel closed with `hidden`: {head}");
        }
    }

    /// Allowed callers are edited in the Archive panel, as inputs the form
    /// posts back.
    #[test]
    fn allowed_callers_are_editable_in_the_archive_panel() {
        let mut draft = ConfigDraft::new();
        draft.backend.mode = 0; // archive
        draft.archive.allowed_callers.push(dicom_gateway::config_edit::draft::AllowedCallerEdit {
            aet: "CT<1>".into(),
            ip: "10.0.0.7".into(),
        });
        let html = page(&draft, Some(ARCHIVE_KEY));

        let panel = html.find(r#"data-panel="backend.archive""#).expect("no Archive panel");
        let panel_end = panel + html[panel..].find("</section>").unwrap();
        let inside = &html[panel..panel_end];

        assert!(inside.contains(r#"name="archive.caller.listed""#), "no list marker");
        assert!(inside.contains(r#"name="archive.caller.0.aet" value="CT&lt;1&gt;""#));
        assert!(inside.contains(r#"name="archive.caller.0.ip" value="10.0.0.7""#));
        assert!(inside.contains(r#"value="remove-caller:0""#));
        assert!(inside.contains(r#"value="add-caller""#));
        assert!(!html.contains("dicom-gateway-config"));
    }

    /// C-MOVE destinations are edited in the DIMSE Frontend panel, as inputs
    /// the form posts back, not listed read-only elsewhere.
    #[test]
    fn move_destinations_are_editable_in_the_dimse_frontend() {
        let mut draft = ConfigDraft::new();
        draft.move_destinations.push(dicom_gateway::config_edit::draft::MoveDestEdit {
            ae_title: "WS<1>".into(),
            host: "10.0.0.5".into(),
            port: "11112".into(),
            ..Default::default()
        });
        let html = page(&draft, None);

        let panel = html.find(r#"data-panel="frontend.dimse""#).expect("no DIMSE panel");
        let panel_end = panel + html[panel..].find("</section>").unwrap();
        let inside = &html[panel..panel_end];

        assert!(inside.contains(r#"name="move_dest.listed""#), "no list marker");
        assert!(inside.contains(r#"name="move_dest.0.host" value="10.0.0.5""#));
        assert!(inside.contains(r#"name="move_dest.0.ae_title" value="WS&lt;1&gt;""#));
        assert!(inside.contains(r#"value="remove-move-dest:0""#));
        assert!(inside.contains(r#"value="add-move-dest""#));
        assert!(inside.contains(r#"data-for="f-move_dest.0.tls_ca_cert""#), "no Browse");

    }

    /// An empty list still posts its marker, or removing the last entry and
    /// saving would bring it back from the file.
    #[test]
    fn empty_lists_still_carry_their_marker() {
        let html = page(&ConfigDraft::new(), None);
        assert!(html.contains(r#"name="move_dest.listed""#));
        assert!(html.contains(r#"name="archive.caller.listed""#));
    }

    /// Clients are read-only here: no inputs a save could write back.
    #[test]
    fn the_clients_table_is_read_only_and_links_to_the_clients_page() {
        let mut draft = ConfigDraft::new();
        draft.auth.enabled = true;
        draft.auth.clients.push(dicom_gateway::config_edit::draft::ClientAuthEdit {
            ae_title: "CT<1>".into(),
            token_hash: "ab".repeat(32),
            cert_serial: "0a0b".into(),
            ..Default::default()
        });
        let html = page(&draft, None);
        assert!(!html.contains("auth.client."), "no client inputs or marker");
        assert!(html.contains(r#"href="/clients""#));
        assert!(html.contains("CT&lt;1&gt;"));
        assert!(html.contains("serial 0a0b"));
    }

    /// The sub-tabs and the panel they switch live in one card, so the group
    /// reads as an area rather than as a second tab strip under the first.
    #[test]
    fn the_sub_tabs_sit_inside_the_group_card_with_their_panels() {
        let mut draft = ConfigDraft::new();
        draft.archive.allowed_callers.push(Default::default());
        let html = page(&draft, None);

        let card = html.find(r#"<div class="group-body">"#).expect("no group card");
        let panels = html.find(r#"<div class="panels">"#).expect("no panels area");
        let nav = html.find(r#"data-group-tabs="frontend""#).expect("no sub-nav");
        let close = html.find(r#"</div></div><div class="save-bar""#)
            .or_else(|| html.find(r#"</div></div>"#))
            .expect("the card is never closed");

        assert!(card < nav && nav < panels, "the sub-nav belongs inside the card");
        assert!(panels < close, "the panels belong inside the card");

        // The sub-navs are no longer a horizontal tab strip.
        assert!(!html.contains(r#"class="tabs sub-tabs""#));
    }

    /// Opening the page on a tab the current modes have closed must not leave
    /// every panel hidden.
    #[test]
    fn an_unavailable_remembered_tab_falls_back() {
        let mut draft = ConfigDraft::new();
        draft.backend.mode = 0; // archive: the DICOMWeb backend tab is closed
        let html = page(&draft, Some("backend.dicomweb"));

        assert!(
            html.contains(r#"value="frontend.mode""#),
            "expected a fallback to the first available tab"
        );
    }

    #[test]
    fn a_remembered_tab_that_still_applies_is_reopened() {
        let mut draft = ConfigDraft::new();
        draft.backend.mode = 0;
        let html = page(&draft, Some("backend.archive"));

        assert!(html.contains(r#"value="backend.archive""#));

        // ...and its group opens with it: the Backend sub-tab bar is the one
        // left unhidden, and the Frontend one is not.
        assert!(html.contains(r#"data-group-tabs="backend">"#), "backend bar hidden");
        assert!(html.contains(r#"data-group-tabs="frontend" hidden>"#), "frontend bar shown");
    }

    /// A page whose config lives in `dir`, with one pipeline running `script`.
    fn pipeline_page(dir: &Path, script: &str, params: &str) -> String {
        std::fs::write(dir.join("hooks.rhai"), script).unwrap();
        let mut draft = ConfigDraft::new();
        draft.pipelines.push(dicom_gateway::config_edit::draft::PipelineEdit {
            ae_title: "FILL-IN".into(),
            script: "hooks.rhai".into(),
            files: String::new(),
            params: params.into(),
        });
        let config_path = dir.join("config.toml");
        let page_ctx = PageContext { config_path: &config_path, name: None, csrf: "csrf", user: "ops", read_only: false };
        render(&draft, &page_ctx, None, &[], Some(form::PIPELINES_KEY))
    }

    const DECLARING: &str = r#"
        fn parameters() {
            #{
                suffix: #{ type: "string", default_value: " [GW]", label: "Suffix", help: "appended" },
                strict: #{ type: "bool" },
                defaults: #{ type: "map" },
            }
        }
        fn on_receive(ctx, ds) {}
    "#;

    #[test]
    fn declared_parameters_become_fields_of_their_kind() {
        let dir = tempfile::tempdir().unwrap();
        let html = pipeline_page(dir.path(), DECLARING, "strict = true\n[defaults]\nInstitutionName = \"X\"\n");
        assert!(html.contains(r#"name="pipeline.listed""#));
        assert!(html.contains(r#"name="pipeline.0.declared""#));
        assert!(html.contains(r#"name="pipeline.0.param.string.suffix" value="" placeholder=" [GW]""#), "{html}");
        assert!(html.contains(r#"name="pipeline.0.bool.strict""#));
        assert!(html.contains(r#"name="pipeline.0.param.bool.strict" checked"#));
        assert!(html.contains(">InstitutionName = X</textarea>"));
        assert!(html.contains(">Suffix</label>"));
        assert!(html.contains(r#"value="reload-pipeline:0""#));
        assert!(html.contains(r#"data-for="f-pipeline.0.files" data-pick="dir""#), "the files folder picks folders");
        assert!(!html.contains(r#"data-for="f-pipeline.0.script" data-pick"#), "the script picks a file");
        assert!(!html.contains(r#"name="pipeline.0.params""#), "no text box for a declaring script");
        assert!(!html.contains("Parameter problems"), "{html}");
    }

    #[test]
    fn a_misspelled_parameter_is_shown_as_not_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let html = pipeline_page(dir.path(), DECLARING, "sufix = \"x\"\n");
        assert!(html.contains("Parameter problems"), "{html}");
        assert!(html.contains("removed on save: sufix"));
    }

    #[test]
    fn a_script_without_declaration_or_that_does_not_load_gets_the_text_box() {
        let dir = tempfile::tempdir().unwrap();
        let html = pipeline_page(dir.path(), "fn on_receive(ctx, ds) {}", "x = 1");
        assert!(html.contains("declares no parameters()"));
        assert!(html.contains(r#"name="pipeline.0.params""#));

        let html = pipeline_page(dir.path(), "fn on_receive(ctx, ds) { let }", "x = 1");
        assert!(html.contains("The script does not load"), "{html}");
        assert!(html.contains(r#"name="pipeline.0.params""#));
    }
}
