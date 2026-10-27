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
//! Rendering the Clients page (plan 31).
//!
//! Server-rendered like the configuration form. Each client row is a form of
//! its own, posting one action for one AE title; the "New client" form posts
//! the whole description at once. The only script reads a CSR file into its
//! text area, asks before a revocation, and waits out the restart a save sets
//! off.

use std::fmt::Write as _;

use base64::Engine as _;

use dicom_gateway::config_edit::draft::ClientAuthEdit;
use dicom_gateway::config_edit::onboard::{self, Bundle};
use dicom_gateway::config_edit::ConfigDraft;
use dicom_gateway::pki::KeyType;

use super::config_page::{escape, Banner};

/// Everything about the instance the page needs besides the draft.
pub struct ClientsContext<'a> {
    pub title_name: &'a str,
    pub identity: String,
    pub csrf: &'a str,
    pub user: &'a str,
    pub read_only: bool,
    /// Why a bundle cannot be downloaded here, when it cannot (Decision 12).
    pub download_refusal: Option<&'a str>,
    /// Subject of the gateway CA, or `None` before it exists.
    pub ca_subject: Option<String>,
    /// Where the CA lives, for the operator to back it up.
    pub ca_path: String,
    /// The configured server certificate: subject, and whether the gateway
    /// CA issued it.
    pub server_cert: Option<(String, bool)>,
    /// A default for "how clients reach the gateway".
    pub gateway_host: String,
    /// Warnings that are about the setup rather than one client.
    pub notices: Vec<String>,
}

/// The whole page.
pub fn render(draft: &ConfigDraft, ctx: &ClientsContext, banner: Option<&Banner>) -> String {
    let mut body = String::with_capacity(16 * 1024);
    topbar(&mut body, ctx);
    body.push_str("<main>");

    if let Some(banner) = banner {
        let _ = write!(
            body,
            r#"<p class="banner {kind}">{text}</p>"#,
            kind = banner.kind,
            text = escape(&banner.text)
        );
    }

    let mut warnings = onboard::warnings(draft, true, true);
    warnings.extend(ctx.notices.iter().cloned());
    if !warnings.is_empty() {
        body.push_str(r#"<div class="panel warnings"><h2>Before you onboard</h2><ul>"#);
        for warning in &warnings {
            let _ = write!(body, "<li>{}</li>", escape(warning));
        }
        body.push_str("</ul></div>");
    }

    let issuing_disabled = ctx.read_only || ctx.download_refusal.is_some();
    if ctx.read_only {
        body.push_str(
            r#"<p class="banner">This instance is configured with
            <code>[admin] allow_config_write = false</code>, so clients cannot be changed here.</p>"#,
        );
    } else if let Some(reason) = ctx.download_refusal {
        let _ = write!(
            body,
            r#"<p class="banner error">Issuing is disabled: {}</p>"#,
            escape(reason)
        );
    }

    render_clients(&mut body, draft, ctx, issuing_disabled);
    render_unlinked(&mut body, draft, ctx);
    render_new_client(&mut body, draft, ctx, issuing_disabled);
    render_ca(&mut body, ctx, issuing_disabled);

    body.push_str("</main>");
    restart_modal(&mut body);
    body.push_str(r#"<script src="assets/clients.js"></script>"#);
    page(&body, ctx.title_name, "Clients")
}

/// The page that hands over a bundle: the download, the PKCS#12 password,
/// and nothing to reload.
///
/// The ZIP rides in the page itself as a `data:` link. Saving the
/// configuration restarts the instance moments after this page is sent, and
/// a link back to the server could find nothing there to answer it.
pub fn render_issued(bundle: &Bundle, ctx: &ClientsContext, run: &str, what: &str) -> String {
    let mut body = String::with_capacity(bundle.zip.len() * 2 + 4096);
    topbar(&mut body, ctx);
    let _ = write!(
        body,
        r#"<main><div class="panel issued"><h2>{what} for {aet}</h2>
        <p>The configuration is saved. Download the bundle now: it holds the only
        copy of {secrets}, and it is not shown again.</p>
        <p><a class="button primary" download="{file}" href="data:application/zip;base64,{zip}">Download {file}</a></p>"#,
        what = escape(what),
        aet = escape(&bundle.ae_title),
        secrets = match (bundle.p12_password.is_some(), bundle.token_issued) {
            (true, true) => "the private key and the token",
            (true, false) => "the private key",
            (false, true) => "the token",
            (false, false) => "this material",
        },
        file = escape(&bundle.file_name),
        zip = base64::engine::general_purpose::STANDARD.encode(&bundle.zip),
    );
    if let Some(password) = &bundle.p12_password {
        let _ = write!(
            body,
            r#"<div class="banner token"><p>Password of <code>client.p12</code> — copy it now,
            it is in neither the bundle nor the configuration:</p><code class="secret">{}</code></div>"#,
            escape(password)
        );
    }
    if let Some(serial) = &bundle.serial {
        let _ = write!(body, r#"<p class="note">Certificate serial {}.</p>"#, escape(serial));
    }
    let _ = write!(
        body,
        r#"<p class="note">Send the bundle to the client's operator over a channel you trust. {help}
        <code>connection.txt</code> in it says how to connect.</p>
        <p class="note" id="issued-restart" data-was="{run}">The instance restarts to apply the
        change; this page stays usable meanwhile.</p>
        <p><a href="clients" class="link">← Back to clients</a></p>
        </div></main><script src="assets/clients.js"></script>"#,
        run = escape(run),
        help = help("bundle"),
    );
    page(&body, ctx.title_name, "Client issued")
}

/// The explanations behind the ☰ menu: static, and readable without script —
/// the menu is a `<details>` element.
const HELP: &str = include_str!("assets/clients_help.html");

/// A "?" beside a heading, opening the help at `section`.
fn help(section: &str) -> String {
    format!(r##"<a href="#help-{section}" class="help-link" title="What is this?" aria-label="Help on this section">?</a>"##)
}

fn topbar(body: &mut String, ctx: &ClientsContext) {
    let _ = write!(
        body,
        r#"<header class="topbar">
  <div class="identity">
    <h1>Clients</h1>
    <span class="meta">{identity}</span>
  </div>
  <div class="status">
    <a href="./" class="link">← Dashboard</a>
    <a href="patients" class="link">Patients</a>
    <a href="audit" class="link">Audit</a>
    <a href="config" class="link">Configuration →</a>{signout}
    <details class="help-menu"><summary title="What the settings mean" aria-label="Help">☰</summary>
    <aside class="help-panel">{help}</aside></details>
  </div>
</header>
<input type="hidden" id="csrf" value="{csrf}">"#,
        identity = escape(&ctx.identity),
        csrf = escape(ctx.csrf),
        help = HELP,
        signout = if ctx.user.is_empty() {
            String::new()
        } else {
            format!(r#"<button type="button" id="logout">Sign out {}</button>"#, escape(ctx.user))
        }
    );
}

/// The start of a form posting one action to `/clients`.
fn form_open(body: &mut String, ctx: &ClientsContext, class: &str) {
    let _ = write!(
        body,
        r#"<form method="post" action="clients" class="{class}"><input type="hidden" name="csrf" value="{csrf}">"#,
        csrf = escape(ctx.csrf)
    );
}

fn disabled(on: bool) -> &'static str {
    if on { " disabled" } else { "" }
}

fn render_clients(body: &mut String, draft: &ConfigDraft, ctx: &ClientsContext, issuing_disabled: bool) {
    let _ = write!(body, r#"<section class="panel clients-page"><h2>Clients{}</h2>"#, help("actions"));
    if draft.auth.clients.is_empty() {
        body.push_str(r#"<p class="note">No clients yet. Onboard the first one below.</p></section>"#);
        return;
    }
    body.push_str(
        r#"<table class="grid clients-table"><thead><tr>
        <th>AE title</th><th>Description</th><th>Token</th><th>Certificate</th>
        <th>C-MOVE destination</th><th>Allowed caller</th><th></th>
        </tr></thead><tbody>"#,
    );
    for client in &draft.auth.clients {
        let aet = client.ae_title.trim();
        let _ = write!(
            body,
            r#"<tr><td><strong>{aet}</strong></td><td>{desc}</td><td class="fingerprint">{token}</td>
            <td class="fingerprint">{cert}</td><td>{dest}</td><td>{caller}</td><td class="row-actions">"#,
            aet = escape(aet),
            desc = escape(&client.description),
            token = escape(&token_label(client)),
            cert = cert_label(client),
            dest = escape(&move_dest_label(draft, aet)),
            caller = escape(&caller_label(draft, aet)),
        );
        render_row_actions(body, client, draft, ctx, issuing_disabled);
        body.push_str("</td></tr>");
    }
    body.push_str("</tbody></table></section>");
}

fn token_label(client: &ClientAuthEdit) -> String {
    match client.token_hash.trim() {
        "" => "none".to_string(),
        hash => format!("sha256:{}…", &hash[..8.min(hash.len())]),
    }
}

/// The certificate column, as markup (the expiry may be flagged).
fn cert_label(client: &ClientAuthEdit) -> String {
    if client.cert_serial.trim().is_empty() {
        return "none".to_string();
    }
    let expiry = client.cert_not_after.trim();
    let expired = chrono::DateTime::parse_from_rfc3339(expiry)
        .map(|t| t < chrono::Utc::now())
        .unwrap_or(false);
    format!(
        "serial {}…<br>until {}{}",
        escape(&client.cert_serial[..12.min(client.cert_serial.len())]),
        escape(expiry.get(..10).unwrap_or(expiry)),
        if expired { r#" <span class="tag">expired</span>"# } else { "" }
    )
}

fn move_dest_label(draft: &ConfigDraft, aet: &str) -> String {
    draft
        .move_destinations
        .iter()
        .find(|d| d.ae_title.trim() == aet)
        .map(|d| {
            let mut parts = Vec::new();
            if !d.port.trim().is_empty() {
                parts.push(format!("{}:{}", d.host.trim(), d.port.trim()));
            }
            if !d.send_rs_url.trim().is_empty() {
                parts.push("STOW-RS".to_string());
            }
            parts.join(" + ")
        })
        .unwrap_or_else(|| "—".to_string())
}

fn caller_label(draft: &ConfigDraft, aet: &str) -> String {
    let rows: Vec<String> = draft
        .archive
        .allowed_callers
        .iter()
        .filter(|c| c.aet.trim() == aet)
        .map(|c| if c.ip.trim().is_empty() { "any address".to_string() } else { c.ip.trim().to_string() })
        .collect();
    if rows.is_empty() { "—".to_string() } else { rows.join(", ") }
}

/// The actions of one client: a small form whose key options apply to the
/// buttons that issue a certificate.
fn render_row_actions(
    body: &mut String,
    client: &ClientAuthEdit,
    draft: &ConfigDraft,
    ctx: &ClientsContext,
    issuing_disabled: bool,
) {
    let aet = client.ae_title.trim();
    let has_cert = !client.cert_serial.trim().is_empty();
    let san = draft
        .move_destinations
        .iter()
        .find(|d| d.ae_title.trim() == aet)
        .map(|d| d.host.trim().to_string())
        .unwrap_or_default();
    body.push_str(r#"<details class="client-actions"><summary>Actions</summary>"#);
    form_open(body, ctx, "client-action");
    let _ = write!(
        body,
        r#"<input type="hidden" name="ae_title" value="{aet}">
        <div class="fields-grid">"#,
        aet = escape(aet)
    );
    key_fields(body, &format!("row-{}", escape(aet)), issuing_disabled);
    let _ = write!(
        body,
        r#"<div class="field"><label>Certificate valid for (days)</label>
        <input type="number" name="validity_days" value="365" min="1" max="3650"{d}></div>
        <div class="field"><label>Subject alternative name</label>
        <input type="text" name="san_host" value="{san}" placeholder="host or IP, optional"{d}></div>
        <div class="field"><label>Gateway host for connection.txt</label>
        <input type="text" name="gateway_host" value="{host}"{d}></div>
        </div>
        <div class="row-actions">
        <button type="submit" name="action" value="new-bundle"{d}>New bundle</button>
        <button type="submit" name="action" value="new-token"{d}>New token</button>
        <button type="submit" name="action" value="new-cert"{d}>{cert_verb}</button>
        <button type="submit" name="action" value="revoke-cert" data-confirm="Revoke the certificate of {aet}? It stops working after the restart."{rd}>Revoke certificate</button>
        <button type="submit" name="action" value="remove" data-confirm="Remove {aet}? Its certificate is revoked, and its token, move destination and allowed caller are deleted."{wd}>Remove</button>
        </div></form></details>"#,
        d = disabled(issuing_disabled),
        rd = disabled(ctx.read_only || !has_cert),
        wd = disabled(ctx.read_only),
        san = escape(&san),
        host = escape(&ctx.gateway_host),
        aet = escape(aet),
        cert_verb = if has_cert { "New certificate" } else { "Add certificate" },
    );
}

/// Key generation or a CSR: shared by the new-client form and the row forms.
fn key_fields(body: &mut String, id: &str, disabled_on: bool) {
    let d = disabled(disabled_on);
    let _ = write!(body, r#"<div class="field"><label for="key-{id}">Key</label><select id="key-{id}" name="key"{d}>"#);
    for key_type in KeyType::ALL {
        let _ = write!(
            body,
            r#"<option value="{}">Generate {}</option>"#,
            key_type.id(),
            key_type.label()
        );
    }
    let _ = write!(
        body,
        r#"<option value="csr">Sign the client's CSR</option></select>
        <span class="hint">RSA for toolkits without ECDSA. With a CSR the key stays with the client.</span></div>
        <div class="field csr-field"><label for="csr-{id}">CSR (PEM)</label>
        <textarea id="csr-{id}" name="csr" rows="4" placeholder="-----BEGIN CERTIFICATE REQUEST-----"{d}></textarea>
        <input type="file" class="csr-file" data-for="csr-{id}" accept=".csr,.pem,.req,.txt"{d}>
        <span class="hint">Only its key is used: the certificate names the AE title whatever the CSR asks for.</span></div>"#
    );
}

fn render_unlinked(body: &mut String, draft: &ConfigDraft, ctx: &ClientsContext) {
    let unlinked = onboard::unlinked(draft);
    if unlinked.is_empty() {
        return;
    }
    let _ = write!(
        body,
        r#"<section class="panel"><h2>Unlinked entries{hu}</h2>
        <p class="note">Move destinations and allowed callers that belong to no client. Adopting
        one creates the client record, which can then be issued a token and a certificate.</p>
        <table class="grid"><thead><tr><th>AE title</th><th>C-MOVE destination</th><th>Allowed caller</th><th></th></tr></thead><tbody>"#,
        hu = help("unlinked"),
    );
    for aet in unlinked {
        let _ = write!(
            body,
            r#"<tr><td>{a}</td><td>{dest}</td><td>{caller}</td><td class="row-actions">"#,
            a = escape(&aet),
            dest = escape(&move_dest_label(draft, &aet)),
            caller = escape(&caller_label(draft, &aet)),
        );
        form_open(body, ctx, "inline");
        let _ = write!(
            body,
            r#"<input type="hidden" name="ae_title" value="{a}"><button type="submit" name="action" value="adopt"{d}>Adopt</button></form></td></tr>"#,
            a = escape(&aet),
            d = disabled(ctx.read_only)
        );
    }
    body.push_str("</tbody></table></section>");
}

fn render_new_client(body: &mut String, draft: &ConfigDraft, ctx: &ClientsContext, issuing_disabled: bool) {
    let d = disabled(issuing_disabled);
    let open = if draft.auth.clients.is_empty() { " open" } else { "" };
    let _ = write!(body, r#"<section class="panel"><details class="new-client"{open}><summary><h2>New client</h2></summary>{h}"#, h = help("overview"));
    form_open(body, ctx, "new-client-form");
    body.push_str(r#"<input type="hidden" name="action" value="create">"#);

    let _ = write!(
        body,
        r#"<h3>Identity{hi}</h3><div class="fields-grid">
        <div class="field"><label for="nc-aet">AE title</label>
        <input type="text" id="nc-aet" name="ae_title" maxlength="16" required{d}>
        <span class="hint">Up to 16 characters. The token's subject and the certificate's name; DICOMweb-only clients get one too.</span></div>
        <div class="field"><label for="nc-desc">Description</label><input type="text" id="nc-desc" name="description"{d}></div>
        <div class="field"><label for="nc-days">Certificate valid for (days)</label>
        <input type="number" id="nc-days" name="validity_days" value="365" min="1" max="3650"{d}>
        <span class="hint">The token expires with the certificate.</span></div>
        </div><h3>Key{hk}</h3><div class="fields-grid">"#,
        hi = help("identity"),
        hk = help("key"),
    );
    key_fields(body, "new", issuing_disabled);
    let dimse = draft.frontend.mode == 0 || draft.frontend.mode == 2;
    let dicomweb = draft.frontend.mode == 1 || draft.frontend.mode == 2;
    let _ = write!(
        body,
        r#"</div><h3>Access{ha}</h3><div class="fields-grid">
        <label class="check"><input type="checkbox" name="dimse"{dimse}{d}> DIMSE</label>
        <label class="check"><input type="checkbox" name="dicomweb"{dicomweb}{d}> DICOMweb</label>
        <span class="hint">Decides what connection.txt describes.</span>
        </div><h3>Network{hn}</h3><div class="fields-grid">
        <div class="field"><label for="nc-host">Client IP address or host name</label>
        <input type="text" id="nc-host" name="client_host"{d}>
        <span class="hint">The move destination's host, and optionally an allowed-caller address and a certificate SAN.</span></div>
        <label class="check"><input type="checkbox" name="san_from_host"{d}> Put it in the certificate as a SAN</label>
        <div class="field"><label for="nc-gw">Gateway host, as clients reach it</label>
        <input type="text" id="nc-gw" name="gateway_host" value="{host}"{d}></div>
        </div>"#,
        dimse = if dimse { " checked" } else { "" },
        dicomweb = if dicomweb && !dimse { " checked" } else { "" },
        host = escape(&ctx.gateway_host),
        ha = help("access"),
        hn = help("network"),
    );

    if dimse {
        let _ = write!(
            body,
            r#"<h3>Retrieve (C-MOVE){}</h3><div class="fields-grid">
            <label class="check"><input type="checkbox" name="move_dest" checked{d}> Create a move destination for this AE title</label>
            <div class="field"><label for="nc-port">Port of the client's SCP</label>
            <input type="text" id="nc-port" name="move_port" placeholder="from RET&lt;port&gt; when blank"{d}></div>
            <div class="field"><label for="nc-stow">STOW-RS URL</label><input type="text" id="nc-stow" name="move_send_rs_url" placeholder="optional"{d}></div>
            <div class="field"><label for="nc-maxassoc">C-MOVE associations</label><input type="text" id="nc-maxassoc" name="move_max_associations" placeholder="default"{d}></div>
            <label class="check"><input type="checkbox" name="move_tls"{d}> The client's SCP uses TLS</label>
            <div class="field"><label for="nc-tlsname">Its TLS server name</label><input type="text" id="nc-tlsname" name="move_tls_server_name" placeholder="the host when blank"{d}></div>
            <div class="field"><label for="nc-tlsca">Its CA certificate (path)</label><input type="text" id="nc-tlsca" name="move_tls_ca_cert" placeholder="system trust when blank"{d}></div>
            </div>"#,
            help("retrieve")
        );
    }

    if draft.backend.mode == 0 && !draft.archive.accept_any_aet {
        let _ = write!(
            body,
            r#"<h3>Archive{}</h3><div class="fields-grid">
            <label class="check"><input type="checkbox" name="allowed_caller" checked{d}> Add to the allowed callers</label>
            <label class="check"><input type="checkbox" name="caller_ip_from_host"{d}> Only from the client's IP address</label>
            </div>"#,
            help("archive")
        );
    }

    let _ = write!(
        body,
        r#"<h3>Browser client{}</h3><div class="fields-grid">
        <div class="field"><label for="nc-origin">Origin</label><input type="text" id="nc-origin" name="browser_origin" placeholder="https://viewer.example.org"{d}>
        <span class="hint">Optional, only for a web page calling DICOMweb from a browser. Added to the CORS origins.</span></div></div>"#,
        help("browser")
    );

    let client_auth_off = (draft.frontend.tls_dimse_enabled && draft.frontend.tls_client_auth_dimse == 0)
        || (draft.frontend.tls_dicomweb_enabled && draft.frontend.tls_client_auth_dicomweb == 0);
    if !draft.auth.enabled || client_auth_off {
        let _ = write!(body, r#"<h3>Changes to the gateway{}</h3><div class="fields-grid">"#, help("changes"));
        if !draft.auth.enabled {
            let _ = write!(
                body,
                r#"<label class="check"><input type="checkbox" name="enable_auth"{d}> Switch on token authentication — every other client then needs a token too</label>"#
            );
        }
        if client_auth_off {
            let _ = write!(
                body,
                r#"<label class="check"><input type="checkbox" name="client_auth_optional" checked{d}> Set client certificates to optional where they are off, so this client's certificate is checked</label>"#
            );
        }
        body.push_str("</div>");
    }

    let _ = write!(
        body,
        r#"<div class="save-bar"><button type="submit" class="primary"{d}>Create client and download bundle</button>
        <span class="note">Saving restarts the instance. The bundle is offered once, on the next page.</span></div>
        </form></details></section>"#
    );
}

fn render_ca(body: &mut String, ctx: &ClientsContext, issuing_disabled: bool) {
    let _ = write!(body, r#"<section class="panel"><h2>Gateway CA{}</h2>"#, help("ca"));
    match &ctx.ca_subject {
        Some(subject) => {
            let _ = write!(
                body,
                r#"<p class="note"><code>{subject}</code>, in <code>{path}</code>. Back up this folder:
                every client certificate chains to the key in it.</p>"#,
                subject = escape(subject),
                path = escape(&ctx.ca_path)
            );
        }
        None => {
            let _ = write!(
                body,
                r#"<p class="note">Not created yet. The first client, or the button below, creates it
                in <code>{}</code>.</p>"#,
                escape(&ctx.ca_path)
            );
        }
    }
    match &ctx.server_cert {
        Some((subject, true)) => {
            let _ = write!(body, r#"<p class="note">The frontend certificate <code>{}</code> is issued by the gateway CA: clients need only <code>ca.pem</code>.</p>"#, escape(subject));
        }
        Some((subject, false)) => {
            let _ = write!(body, r#"<p class="note">The frontend certificate <code>{}</code> is not from the gateway CA: clients get it in the bundle as <code>server.crt.pem</code> to trust.</p>"#, escape(subject));
        }
        None => body.push_str(r#"<p class="note">No frontend certificate is configured.</p>"#),
    }
    form_open(body, ctx, "server-cert-form");
    let host = &ctx.gateway_host;
    let (dns, ip) = if host.parse::<std::net::IpAddr>().is_ok() {
        (String::new(), host.clone())
    } else {
        (host.clone(), String::new())
    };
    let _ = write!(
        body,
        r#"<input type="hidden" name="action" value="server-cert">
        <h3>Reissue the server certificate from the gateway CA{hc}</h3><div class="fields-grid">
        <div class="field"><label>DNS names</label><input type="text" name="san_dns" value="{dns}"{d}>
        <span class="hint">Comma-separated; the first is also the common name.</span></div>
        <div class="field"><label>IP addresses</label><input type="text" name="san_ip" value="{ip}"{d}></div>
        <div class="field"><label>Valid for (days)</label><input type="number" name="validity_days" value="825" min="1" max="3650"{d}></div>
        </div>
        <div class="row-actions"><button type="submit" data-confirm="Replace the frontend certificate? Clients that pinned the old one need the new server.crt.pem."{d}>Issue server certificate</button></div>
        </form></section>"#,
        dns = escape(&dns),
        ip = escape(&ip),
        d = disabled(issuing_disabled),
        hc = help("ca"),
    );
}

fn restart_modal(body: &mut String) {
    body.push_str(
        r#"<div class="modal" id="restart-wait" hidden><div class="modal-box restart-box">
        <h3>Restarting</h3>
        <p class="note" id="restart-state">Saved. Waiting for the instance to stop…</p>
        <div class="restart-bar"></div>
        <button type="button" id="restart-now" hidden>Reload now</button>
    </div></div>"#,
    );
}

fn page(body: &str, title_name: &str, heading: &str) -> String {
    let title_name = escape(title_name);
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{heading} — {title_name} — DICOM Gateway</title>
<meta name="application-name" content="{title_name}">
<link rel="stylesheet" href="assets/style.css">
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

    fn ctx() -> ClientsContext<'static> {
        ClientsContext {
            title_name: "gw",
            identity: "gw.toml".into(),
            csrf: "tok\"en",
            user: "",
            read_only: false,
            download_refusal: None,
            ca_subject: None,
            ca_path: "/etc/gw/pki/gw".into(),
            server_cert: None,
            gateway_host: "gw.example.org".into(),
            notices: Vec::new(),
        }
    }

    fn draft() -> ConfigDraft {
        let mut d = ConfigDraft::new();
        d.frontend.mode = 2;
        d.auth.enabled = true;
        d.auth.clients.push(ClientAuthEdit {
            ae_title: "CT<1>".into(),
            token_hash: "ab".repeat(32),
            cert_serial: "0a0b0c".into(),
            cert_not_after: "2020-01-01T00:00:00Z".into(),
            ..Default::default()
        });
        d
    }

    #[test]
    fn every_form_carries_the_csrf_token_and_values_are_escaped() {
        let html = render(&draft(), &ctx(), None);
        let forms = html.matches(r#"<form method="post" action="clients""#).count();
        assert!(forms >= 3, "{forms}");
        assert_eq!(html.matches(r#"name="csrf" value="tok&quot;en""#).count(), forms);
        assert!(html.contains("CT&lt;1&gt;") && !html.contains("CT<1>"));
        assert!(html.contains(r#"<span class="tag">expired</span>"#));
    }

    /// Every "?" on the page lands on a section of the help, and the help is
    /// on every page that has the top bar.
    #[test]
    fn every_help_link_has_a_section_to_open() {
        let mut d = draft();
        d.archive.accept_any_aet = false;
        d.move_destinations.push(Default::default());
        d.move_destinations[0].ae_title = "OLD".into();
        let html = render(&d, &ctx(), None);
        let targets: Vec<&str> = html
            .match_indices(r##"href="#help-"##)
            .map(|(i, m)| {
                let rest = &html[i + m.len()..];
                &rest[..rest.find('"').unwrap()]
            })
            .collect();
        assert!(targets.len() > 20, "{}", targets.len());
        for t in targets {
            assert!(html.contains(&format!(r#"id="help-{t}""#)), "no help section {t}");
        }
        for heading in ["Identity", "Key", "Network", "Retrieve (C-MOVE)", "Archive", "Browser client", "Unlinked entries"] {
            assert!(html.contains(&format!("{heading}<a href=\"#help-")), "{heading} has no ?");
        }
    }

    #[test]
    fn issuing_is_disabled_with_its_reason_when_the_download_is_not_safe() {
        let mut c = ctx();
        c.download_refusal = Some("the admin UI is served over plain HTTP on the network");
        let html = render(&draft(), &c, None);
        assert!(html.contains("Issuing is disabled: the admin UI is served over plain HTTP"));
        assert!(html.contains(r#"value="new-bundle" disabled"#));
        // Removing issues nothing and stays possible.
        assert!(html.contains(r#"value="remove" data-confirm="#));
        assert!(!html.contains(r#"value="remove" data-confirm="Remove CT&lt;1&gt;? Its certificate is revoked, and its token, move destination and allowed caller are deleted." disabled"#));
    }

    #[test]
    fn the_issued_page_embeds_the_bundle_and_the_password() {
        let bundle = Bundle {
            ae_title: "CT1".into(),
            zip: b"PK\x03\x04zip".to_vec(),
            file_name: "CT1-bundle.zip".into(),
            p12_password: Some("secretpass".into()),
            serial: Some("0a".into()),
            token_issued: true,
        };
        let html = render_issued(&bundle, &ctx(), "run1", "Client created");
        assert!(html.contains(r#"download="CT1-bundle.zip" href="data:application/zip;base64,UEsDBHppcA==""#));
        assert!(html.contains("secretpass"));
        assert!(html.contains(r#"data-was="run1""#));
    }
}
