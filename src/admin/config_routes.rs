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
//! Reading, writing and probing the configuration from the browser.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use axum::{
    extract::{Extension, Query, State},
    http::StatusCode,
    response::{Html, IntoResponse, Redirect, Response},
    Form, Json,
};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use dicom_gateway::{
    config_edit::{validate, ConfigDraft},
    probe,
};

use super::auth::SessionInfo;
use super::config_page::{self, Banner};
use super::form;
use super::server::{AdminState, ApiError};

// ── The form ──────────────────────────────────────────────────────────────────

/// What the redirect after a save carries back into the page.
///
/// All of it rides in the URL rather than in the response to the post, so that
/// the page the operator is left on is a get they can reload. See `saved_url`.
#[derive(Debug, Default, Deserialize)]
pub struct ConfigView {
    /// The run that wrote the file, when this get is the redirect after a save.
    ///
    /// Its presence is what marks the page as one waiting for a restart; its
    /// value is what the page watches `/health` for a change from.
    #[serde(default)]
    saved: Option<String>,
    /// The tab the save was made from, so the page comes back where it was.
    #[serde(default)]
    tab: Option<String>,
}

/// Load the file and render it.
pub async fn get_config(
    State(state): State<AdminState>,
    Query(view): Query<ConfigView>,
    session: Option<Extension<SessionInfo>>,
) -> Response {
    let path = &state.opts.config_path;

    let draft = match ConfigDraft::read(path) {
        Ok(draft) => draft,
        Err(e) => {
            // Deliberately not a blank form: rendering defaults over a file we
            // could not read would invite a save that destroys it.
            return Html(format!(
                "<!doctype html><meta charset=\"utf-8\"><title>Configuration</title>\
                 <p>Cannot read {}:<br><code>{}</code></p>\
                 <p>Fix the file, or use <code>dicom-gateway-config</code>.</p>",
                config_page::escape(&path.display().to_string()),
                config_page::escape(&format!("{e:#}"))
            ))
            .into_response();
        }
    };

    // The banner the save itself used to write.
    let saved = view.saved.is_some().then(|| Banner {
        kind: "ok",
        text: "Saved. The instance is restarting — this page waits for it and \
               reconnects on its own."
            .to_string(),
    });

    // The draft is rendered from a file that was parsed, not validated, so
    // that an unstartable configuration can be repaired here. Which means this
    // page is the one place that has to say it is unstartable — first in the
    // list, because nothing else on it matters until that is fixed.
    let mut page_warnings = Vec::new();
    if let Err(e) = crate::config::load(path) {
        page_warnings.push(format!("The saved configuration will not start: {e:#}"));
    }
    page_warnings.extend(warnings(&draft));

    let (csrf, user) = identity(&state, session.as_deref());
    Html(config_page::render(
        &draft,
        &path.display().to_string(),
        state.opts.name.as_deref(),
        &csrf,
        &user,
        !state.opts.allow_config_write,
        saved.as_ref(),
        &page_warnings,
        view.tab.as_deref(),
    ))
    .into_response()
}

/// Apply the submitted values, check the result, and write it.
// `Form` consumes the body, so it has to come last; the session arrives as an
// extension rather than by reading the request, which `Form` already owns.
pub async fn post_config(
    State(state): State<AdminState>,
    session: Option<Extension<SessionInfo>>,
    Form(fields): Form<HashMap<String, String>>,
) -> Response {
    let path = state.opts.config_path.clone();
    let (csrf, user) = identity(&state, session.as_deref());
    let path_text = path.display().to_string();

    // The token the middleware could not check, because it travels in the form
    // body rather than in a header no form can set.
    if !csrf_ok(&csrf, &fields) {
        warn!(user = %user, "Rejected a configuration post with a stale or missing token");
        return refuse(
            &state,
            &csrf,
            &user,
            "This form is no longer valid — reload the page and try again.",
        );
    }

    if !state.opts.allow_config_write {
        return refuse(
            &state,
            &csrf,
            &user,
            "This instance does not permit configuration changes from the browser.",
        );
    }

    let mut draft = match ConfigDraft::read(&path) {
        Ok(draft) => draft,
        Err(e) => {
            return refuse(&state, &csrf, &user, &format!("Cannot read the configuration: {e:#}"))
        }
    };

    form::apply(&mut draft, &fields);

    // The buttons that add, remove or issue a token re-render the form from
    // the values on screen and write nothing. Only Save reaches the file.
    if let Some(action) = fields.get("action").map(String::as_str)
        && action != "save"
    {
        let banner = apply_action(action, &mut draft, &user);
        return Html(config_page::render(
            &draft,
            &path_text,
            state.opts.name.as_deref(),
            &csrf,
            &user,
            false,
            banner.as_ref(),
            &warnings(&draft),
            fields.get("tab").map(String::as_str),
        ))
        .into_response();
    }

    // Checked before anything is written: this save restarts the instance, and
    // an instance that cannot start serves no page to repair itself from.
    if let Err(e) = draft.check(&path) {
        warn!(user = %user, error = %format!("{e:#}"), "Rejected a configuration change");
        return Html(config_page::render(
            &draft,
            &path_text,
            state.opts.name.as_deref(),
            &csrf,
            &user,
            false,
            Some(&Banner {
                kind: "error",
                text: format!("Not saved — {e:#}"),
            }),
            &warnings(&draft),
            fields.get("tab").map(String::as_str),
        ))
        .into_response();
    }

    match draft.write(&path) {
        Ok(()) => {
            info!(user = %user, path = %path_text, "Configuration written from the admin UI");
            // Post/Redirect/Get. Answering the save with a page would leave the
            // browser standing on the result of a post, and the reload the
            // operator presses while waiting for the restart would replay it —
            // rewriting the file and restarting the instance a second time. A
            // 303 makes that page a plain get, which a reload can only repeat.
            Redirect::to(&saved_url(fields.get("tab").map(String::as_str), &state.run))
                .into_response()
        }
        Err(e) => {
            warn!(user = %user, error = %format!("{e:#}"), "Configuration write failed");
            refuse(&state, &csrf, &user, &format!("Save failed: {e:#}"))
        }
    }
}

/// Where a successful save sends the browser: a get that renders the same page,
/// with the tab to open and the run that is about to be replaced.
fn saved_url(tab: Option<&str>, run: &str) -> String {
    let mut query = form_urlencoded::Serializer::new(String::new());
    query.append_pair("saved", run);
    if let Some(tab) = tab.filter(|tab| !tab.is_empty()) {
        query.append_pair("tab", tab);
    }
    format!("/config?{}", query.finish())
}

/// Whether the submitted form carries this session's CSRF token.
fn csrf_ok(expected: &str, fields: &HashMap<String, String>) -> bool {
    let provided = fields.get("csrf").map(String::as_str).unwrap_or_default();
    dicom_gateway::config_edit::constant_time_eq(provided, expected)
}

/// Carry out one of the form's own buttons, in memory.
///
/// Returns the banner to show, if the action has something to say.
fn apply_action(action: &str, draft: &mut ConfigDraft, user: &str) -> Option<Banner> {
    let (verb, argument) = match action.split_once(':') {
        Some((verb, argument)) => (verb, Some(argument)),
        None => (action, None),
    };
    let row = argument.and_then(|a| a.parse::<usize>().ok());

    match verb {
        "add-client" => {
            draft.auth.clients.push(Default::default());
            draft.auth.enabled = true;
            None
        }

        "remove-client" => {
            if let Some(row) = row
                && row < draft.auth.clients.len()
            {
                let removed = draft.auth.clients.remove(row);
                info!(user = %user, client = %removed.ae_title, "JWT client removed in the editor");
            }
            None
        }

        "add-move-dest" => {
            draft.move_destinations.push(Default::default());
            None
        }

        "remove-move-dest" => {
            if let Some(row) = row
                && row < draft.move_destinations.len()
            {
                let removed = draft.move_destinations.remove(row);
                info!(user = %user, destination = %removed.ae_title, "C-MOVE destination removed in the editor");
            }
            None
        }

        "generate-token" => {
            let Some(row) = row.filter(|row| *row < draft.auth.clients.len()) else {
                return Some(Banner { kind: "error", text: "No such client.".to_string() });
            };

            let ae_title = draft.auth.clients[row].ae_title.trim().to_string();
            if ae_title.is_empty() {
                return Some(Banner {
                    kind: "error",
                    text: "Give the client an AE title before issuing a token.".to_string(),
                });
            }

            // A token has to be signed by something. Minting the key here rather
            // than at save time means the token issued now stays valid.
            if draft.auth.secret_key.trim().is_empty() {
                draft.auth.secret_key = dicom_gateway::auth::generate_secret_key();
            }

            match dicom_gateway::auth::generate_token(&draft.auth.secret_key, &ae_title) {
                Ok(token) => {
                    draft.auth.clients[row].token_hash = dicom_gateway::auth::hash_token(&token);
                    draft.auth.enabled = true;
                    // The token itself is never logged: the hash is all this
                    // gateway keeps, and a log file is not where a credential
                    // should end up.
                    info!(user = %user, client = %ae_title, "JWT token issued in the editor");
                    Some(Banner {
                        kind: "token",
                        text: format!(
                            "Token for {ae_title} — copy it now, it is not shown again \
                             and is not saved until you press Save:\n{token}"
                        ),
                    })
                }
                Err(e) => Some(Banner {
                    kind: "error",
                    text: format!("Could not issue a token: {e}"),
                }),
            }
        }

        other => Some(Banner {
            kind: "error",
            text: format!("Unknown action: {other}"),
        }),
    }
}

fn refuse(state: &AdminState, csrf: &str, user: &str, message: &str) -> Response {
    let path = &state.opts.config_path;
    let draft = ConfigDraft::read(path).unwrap_or_else(|_| ConfigDraft::new());
    (
        StatusCode::BAD_REQUEST,
        Html(config_page::render(
            &draft,
            &path.display().to_string(),
            state.opts.name.as_deref(),
            csrf,
            user,
            !state.opts.allow_config_write,
            Some(&Banner { kind: "error", text: message.to_string() }),
            &warnings(&draft),
            None,
        )),
    )
        .into_response()
}

fn warnings(draft: &ConfigDraft) -> Vec<String> {
    let mut warnings = validate::frontend_tls_warnings(&validate::FrontendTlsDraft {
        dimse_active: draft.frontend.mode == 0 || draft.frontend.mode == 2,
        dicomweb_active: draft.frontend.mode == 1 || draft.frontend.mode == 2,
        tls_dimse_enabled: draft.frontend.tls_dimse_enabled,
        tls_dicomweb_enabled: draft.frontend.tls_dicomweb_enabled,
        tls_cert: draft.frontend.tls_cert.clone(),
        tls_key: draft.frontend.tls_key.clone(),
        tls_client_ca: draft.frontend.tls_client_ca.clone(),
        client_auth_dimse: client_auth(draft.frontend.tls_client_auth_dimse),
        client_auth_dicomweb: client_auth(draft.frontend.tls_client_auth_dicomweb),
    });
    warnings.extend(validate::service_warnings(draft));
    warnings
}

fn client_auth(index: usize) -> dicom_gateway::config::FrontendClientAuthMode {
    use dicom_gateway::config::FrontendClientAuthMode as M;
    match index {
        1 => M::Optional,
        2 => M::Required,
        _ => M::Off,
    }
}

fn identity(state: &AdminState, session: Option<&SessionInfo>) -> (String, String) {
    match session {
        Some(session) => (session.csrf.clone(), session.user.clone()),
        None => (state.open_csrf.to_string(), String::new()),
    }
}

// ── Probes ────────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct ProbeAnswer {
    ok: bool,
    message: String,
}

/// Run a connectivity check against the values currently in the form, not the
/// ones on disk — the point is to test a change before committing to it.
pub async fn post_probe(
    State(state): State<AdminState>,
    axum::extract::Path(kind): axum::extract::Path<String>,
    Form(fields): Form<HashMap<String, String>>,
) -> Result<Json<ProbeAnswer>, ApiError> {
    let mut draft = ConfigDraft::read(&state.opts.config_path).unwrap_or_else(|_| ConfigDraft::new());
    form::apply(&mut draft, &fields);

    // Every probe is synchronous, and the DICOMWeb and FHIR ones build a
    // runtime of their own — which panics on a runtime worker thread. They also
    // block for as long as a handshake takes, which is not a reactor's to
    // spend. So the whole probe runs on a blocking thread.
    let answer = match kind.as_str() {
        "dimse" => blocking(move || probe::dimse_echo(&probe::DimseTarget {
            host: draft.dimse_client.host.clone(),
            port: draft.dimse_client.port.clone(),
            calling_aet: draft.dimse_client.calling_aet.clone(),
            called_aet: draft.dimse_client.called_aet.clone(),
            auth_token: draft.dimse_client.auth_token.clone(),
            use_tls: draft.dimse_client.use_tls,
            tls_server_name: draft.dimse_client.tls_server_name.clone(),
            tls_ca_cert: draft.dimse_client.tls_ca_cert.clone(),
            tls_client_cert: draft.dimse_client.tls_client_cert.clone(),
            tls_client_key: draft.dimse_client.tls_client_key.clone(),
        })
        .map(|()| "C-ECHO-RSP status 0x0000".to_string()))
        .await?,

        "dicomweb" => blocking(move || probe::dicomweb_echo(&probe::DicomWebTarget {
            endpoint: draft.dw_backend.endpoint.clone(),
            path: draft.dw_backend.path.clone(),
            auth_token: draft.dw_backend.auth_token.clone(),
            use_tls: draft.dw_backend.use_tls,
            tls_server_name: draft.dw_backend.tls_server_name.clone(),
            tls_ca_cert: draft.dw_backend.tls_ca_cert.clone(),
            tls_client_cert: draft.dw_backend.tls_client_cert.clone(),
            tls_client_key: draft.dw_backend.tls_client_key.clone(),
        })
        .map(|o| format!("{} {} — {}", o.method, o.status, o.url)))
        .await?,

        "fhir" => {
            let ca = if draft.fhir.oauth_enabled && !draft.fhir.oauth_tls_ca_cert.trim().is_empty() {
                draft.fhir.oauth_tls_ca_cert.clone()
            } else {
                draft.fhir.tls_ca_cert.clone()
            };
            let oauth = draft.fhir.oauth_enabled && !draft.fhir.token_endpoint.trim().is_empty();
            let token_endpoint = draft.fhir.token_endpoint.clone();
            let endpoint = draft.fhir.endpoint.clone();
            blocking(move || {
                if oauth {
                    probe::fhir_oauth_echo(&token_endpoint, &ca)
                        .map(|()| "OAuth endpoint answered".to_string())
                } else {
                    probe::fhir_echo(&endpoint, &ca).map(|()| "FHIR endpoint answered".to_string())
                }
            })
            .await?
        }

        other => {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                format!("no such probe: {other}"),
            ))
        }
    };

    Ok(Json(answer))
}

/// Run one probe off the reactor and turn its answer into something the page
/// can show either way — a failed probe is a result, not an error.
async fn blocking<F>(probe: F) -> Result<ProbeAnswer, ApiError>
where
    F: FnOnce() -> Result<String, String> + Send + 'static,
{
    let outcome = tokio::task::spawn_blocking(probe).await.map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("the probe did not finish: {e}"),
        )
    })?;

    Ok(match outcome {
        Ok(message) => ProbeAnswer { ok: true, message },
        Err(message) => ProbeAnswer { ok: false, message },
    })
}

// ── Path picker ───────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct BrowseQuery {
    /// Directory to list; blank lists the roots themselves.
    #[serde(default)]
    dir: String,
}

#[derive(Debug, Serialize)]
pub struct Entry {
    name: String,
    path: String,
    is_dir: bool,
}

#[derive(Debug, Serialize)]
pub struct Listing {
    dir: String,
    parent: Option<String>,
    entries: Vec<Entry>,
}

/// List a directory, refusing anything outside the instance's own roots.
///
/// A browser rooted at `/` would turn an admin session into a filesystem
/// reader, so the reachable set is exactly the directories this instance
/// already works in: the configuration's own folder, the log directory and the
/// archive. Nothing here returns file *contents*.
pub async fn get_paths(
    State(state): State<AdminState>,
    Query(q): Query<BrowseQuery>,
) -> Result<Json<Listing>, ApiError> {
    let roots = &state.opts.browse_roots;

    if q.dir.trim().is_empty() {
        return Ok(Json(Listing {
            dir: String::new(),
            parent: None,
            entries: roots
                .iter()
                .map(|root| Entry {
                    name: root.display().to_string(),
                    path: root.display().to_string(),
                    is_dir: true,
                })
                .collect(),
        }));
    }

    let requested = PathBuf::from(&q.dir);
    let resolved = requested
        .canonicalize()
        .map_err(|e| ApiError::new(StatusCode::NOT_FOUND, format!("{}: {e}", requested.display())))?;

    if !is_within(&resolved, roots) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "that directory is outside this instance's folders",
        ));
    }

    let mut entries: Vec<Entry> = std::fs::read_dir(&resolved)
        .map_err(|e| ApiError::new(StatusCode::FORBIDDEN, format!("cannot list: {e}")))?
        .flatten()
        .map(|entry| {
            let path = entry.path();
            Entry {
                name: entry.file_name().to_string_lossy().into_owned(),
                path: path.display().to_string(),
                is_dir: path.is_dir(),
            }
        })
        .collect();
    entries.sort_by(|a, b| (b.is_dir, a.name.to_lowercase()).cmp(&(a.is_dir, b.name.to_lowercase())));

    let parent = resolved
        .parent()
        .filter(|p| is_within(p, roots))
        .map(|p| p.display().to_string());

    Ok(Json(Listing {
        dir: resolved.display().to_string(),
        parent,
        entries,
    }))
}

/// Whether `candidate` sits inside one of the roots.
fn is_within(candidate: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| candidate.starts_with(root))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_paths_under_a_root_are_reachable() {
        let roots = vec![PathBuf::from("/srv/gateway"), PathBuf::from("/var/lib/dicom")];

        assert!(is_within(Path::new("/srv/gateway"), &roots));
        assert!(is_within(Path::new("/srv/gateway/certs"), &roots));
        assert!(is_within(Path::new("/var/lib/dicom/archive/2026"), &roots));

        assert!(!is_within(Path::new("/etc"), &roots));
        assert!(!is_within(Path::new("/srv"), &roots), "a root's parent is not inside it");
        // The traversal itself is stopped by canonicalising before this check;
        // what is left cannot climb out by prefix alone.
        assert!(!is_within(Path::new("/srv/gateway-other"), &roots));
    }

    #[test]
    fn a_save_redirects_to_a_reloadable_url() {
        // The run that wrote the file travels with it: the page waits for
        // `/health` to stop naming it.
        assert_eq!(saved_url(None, "abc123"), "/config?saved=abc123");
        assert_eq!(saved_url(Some(""), "abc123"), "/config?saved=abc123");
        assert_eq!(
            saved_url(Some("backend.archive"), "abc123"),
            "/config?saved=abc123&tab=backend.archive"
        );
    }

    #[test]
    fn a_tab_name_cannot_escape_the_query() {
        // The tab comes back from the form, so it reaches the URL as a value
        // rather than as more query of its own.
        assert_eq!(saved_url(Some("a&b=c"), "r"), "/config?saved=r&tab=a%26b%3Dc");
    }
}
