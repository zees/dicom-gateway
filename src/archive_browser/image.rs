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
//! An instance's pixel data as viewable images (plan 36, A2).
//!
//! `/image` says what the instance holds and whether it can be rendered;
//! `/rendered` renders one frame. Both take the instance from the archive by
//! SOP Instance UID, like the dump, and read only the frame asked for.
//!
//! No server-side cache: an `ETag` of the instance, the file size and every
//! parameter lets the browser's own cache make paging back and forth free.

use std::collections::HashMap;

use axum::{
    extract::{Path as UrlPath, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use sha2::{Digest, Sha256};
use tracing::{debug, warn};

use crate::dicomweb::part10_read::{read_metadata, InstanceMeta};
use crate::render::{self, RenderError, SWITCHED_OFF};

use super::BrowserState;

/// How long a browser may reuse an image without asking.
const MAX_AGE: &str = "private, max-age=3600";

/// `GET /api/instances/{sop}/image`
pub(super) async fn get_image(State(state): State<BrowserState>, UrlPath(sop): UrlPath<String>) -> Response {
    let Some(store) = state.gateway.archive_store.get().cloned() else {
        return unavailable();
    };
    let max = state.renderer.max_decoded_bytes();
    let enabled = state.renderer.enabled();
    let sop = sop.trim().to_string();
    let result = tokio::task::spawn_blocking(move || {
        let Some(meta) = open(&store, &sop)? else { return Ok(None) };
        let mut info = render::info(&meta, max);
        if !enabled {
            info.renderable = Err(SWITCHED_OFF.to_string());
        }
        Ok::<_, RenderError>(Some(info))
    })
    .await;
    // JSON errors, as the dump answers: the page reads this one.
    let json_error = |status: StatusCode, error: &str| {
        (status, Json(serde_json::json!({ "error": error }))).into_response()
    };
    match result {
        Ok(Ok(Some(info))) => Json(info).into_response(),
        Ok(Ok(None)) => json_error(StatusCode::NOT_FOUND, GONE),
        Ok(Err(e)) => json_error(e.status(), e.message()),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

/// `GET /api/instances/{sop}/rendered?frame=&window=&viewport=&quality=&format=`
pub(super) async fn get_rendered(
    State(state): State<BrowserState>,
    UrlPath(sop): UrlPath<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if !state.renderer.enabled() {
        return (StatusCode::NOT_FOUND, SWITCHED_OFF).into_response();
    }
    let req = match render::parse_query(&query) {
        Ok(req) => req,
        Err(e) => return error_response(&e),
    };
    let Some(store) = state.gateway.archive_store.get().cloned() else {
        return unavailable();
    };

    let sop = sop.trim().to_string();
    let lookup = {
        let (store, sop) = (store.clone(), sop.clone());
        tokio::task::spawn_blocking(move || file_size(&store, &sop)).await
    };
    let size = match lookup {
        Ok(Ok(Some(size))) => size,
        Ok(Ok(None)) => return gone(),
        Ok(Err(e)) => return error_response(&e),
        Err(e) => return error_response(&RenderError::Failed(e.to_string())),
    };
    let etag = etag(&sop, size, &req.cache_key());
    if if_none_match(&headers, &etag) {
        return (StatusCode::NOT_MODIFIED, cache_headers(&etag)).into_response();
    }

    let max = state.renderer.max_decoded_bytes();
    let started = std::time::Instant::now();
    let frame = req.frame;
    let work = {
        let sop = sop.clone();
        move || {
            let Some(meta) = open(&store, &sop)? else {
                return Err(RenderError::NotFound(GONE.into()));
            };
            render::render(&meta, &req, max)
        }
    };
    match state.renderer.run(work).await {
        Ok(rendered) => {
            debug!(
                sop = %sop,
                frame,
                bytes = rendered.bytes.len(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "Archive browser: frame rendered"
            );
            let mut response = (cache_headers(&etag), rendered.bytes).into_response();
            response
                .headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static(rendered.media_type));
            response
        }
        Err(e) => {
            if matches!(e, RenderError::Failed(_)) {
                warn!(sop = %sop, frame, error = %e, "Archive browser: render failed");
            }
            error_response(&e)
        }
    }
}

/// The instance's metadata, `None` when it is not archived.
fn open(store: &crate::archive::ArchiveStore, sop: &str) -> Result<Option<InstanceMeta>, RenderError> {
    let failed = |e: anyhow::Error| RenderError::Failed(format!("{e:#}"));
    let Some(stored) = store.get_instance(sop).map_err(failed)?.into_iter().next() else {
        return Ok(None);
    };
    read_metadata(&stored.file_path, &stored.transfer_syntax).map(Some).map_err(failed)
}

/// The stored file's size, `None` when the instance is not archived.
fn file_size(store: &crate::archive::ArchiveStore, sop: &str) -> Result<Option<u64>, RenderError> {
    let failed = |e: String| RenderError::Failed(e);
    let Some(stored) = store.get_instance(sop).map_err(|e| failed(format!("{e:#}")))?.into_iter().next() else {
        return Ok(None);
    };
    let size = std::fs::metadata(&stored.file_path)
        .map_err(|e| failed(format!("cannot read {}: {e}", stored.file_path.display())))?
        .len();
    Ok(Some(size))
}

/// Patient reconciliation (plan 32) rewrites headers, never pixels, so an
/// image cached across one is still right; a changed size still renews it.
fn etag(sop: &str, size: u64, key: &str) -> String {
    let digest = Sha256::digest(format!("{sop}|{size}|{key}").as_bytes());
    format!("\"{}\"", hex::encode(&digest[..12]))
}

fn if_none_match(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim() == etag || t.trim() == "*"))
}

fn cache_headers(etag: &str) -> [(header::HeaderName, String); 2] {
    [(header::ETAG, etag.to_string()), (header::CACHE_CONTROL, MAX_AGE.to_string())]
}

fn error_response(e: &RenderError) -> Response {
    (e.status(), e.message().to_string()).into_response()
}

fn unavailable() -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, [(header::RETRY_AFTER, "1")], "the archive is not open yet").into_response()
}

const GONE: &str = "the instance is no longer in the archive";

fn gone() -> Response {
    (StatusCode::NOT_FOUND, GONE).into_response()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
    use dicom_dictionary_std::tags;
    use dicom_object::InMemDicomObject;

    use super::super::{router, send, BrowserState};
    use crate::archive::ArchiveStore;
    use crate::backend::{Backend, BackendTrait, InstanceData};
    use crate::config::{Config, RenderConfig};
    use crate::tui::{GatewayConfig, GatewayState};

    const SOP: &str = "1.2.3.4.5.6";

    /// A 2×2 16-bit CT, stored in a fresh archive.
    async fn archive(dir: &std::path::Path) -> Arc<ArchiveStore> {
        let path = dir.to_path_buf();
        let store = Arc::new(tokio::task::spawn_blocking(move || ArchiveStore::open(path)).await.unwrap().unwrap());
        let mut obj = InMemDicomObject::new_empty();
        for (tag, vr, v) in [
            (tags::SOP_CLASS_UID, VR::UI, "1.2.840.10008.5.1.4.1.1.2"),
            (tags::SOP_INSTANCE_UID, VR::UI, SOP),
            (tags::STUDY_INSTANCE_UID, VR::UI, "1.2.3"),
            (tags::SERIES_INSTANCE_UID, VR::UI, "1.2.3.4"),
            (tags::PHOTOMETRIC_INTERPRETATION, VR::CS, "MONOCHROME2"),
            (tags::WINDOW_CENTER, VR::DS, "100"),
            (tags::WINDOW_WIDTH, VR::DS, "200"),
        ] {
            obj.put(DataElement::new(tag, vr, PrimitiveValue::from(v)));
        }
        for (tag, v) in [
            (tags::ROWS, 2u16),
            (tags::COLUMNS, 2),
            (tags::SAMPLES_PER_PIXEL, 1),
            (tags::BITS_ALLOCATED, 16),
            (tags::BITS_STORED, 16),
            (tags::HIGH_BIT, 15),
            (tags::PIXEL_REPRESENTATION, 0),
        ] {
            obj.put(DataElement::new(tag, VR::US, PrimitiveValue::from(v)));
        }
        let pixels: Vec<u8> = [0u16, 100, 200, 300].iter().flat_map(|v| v.to_le_bytes()).collect();
        obj.put(DataElement::new(Tag(0x7FE0, 0x0010), VR::OW, PrimitiveValue::from(pixels)));
        let ts = dicom_transfer_syntax_registry::entries::EXPLICIT_VR_LITTLE_ENDIAN.erased();
        let mut bytes = Vec::new();
        obj.write_dataset_with_ts(&mut bytes, &ts).unwrap();
        let instance = InstanceData {
            sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".into(),
            sop_instance_uid: SOP.into(),
            transfer_syntax: "1.2.840.10008.1.2.1".into(),
            payload: bytes.into(),
        };
        Backend::LocalArchive(Arc::clone(&store)).store(&instance, None).await.unwrap();
        store
    }

    /// Serve the browser over `store`; its base URL.
    async fn serve(store: Arc<ArchiveStore>, render: RenderConfig) -> String {
        let gateway = GatewayState::new(GatewayConfig {
            config_name: "test".into(),
            dimse_scp: None,
            dicomweb_frontend: None,
            dicomweb_frontend_path: None,
            dimse_tls: false,
            dicomweb_tls: false,
            frontend_tls_cert: None,
            dimse_scu: None,
            dicomweb_backend: None,
            archive: None,
            auth_enabled: false,
            fhir_frontend_path: None,
            fhir_remote_endpoint: None,
            sop_classes_learned: false,
            sop_classes_negotiation: false,
        });
        gateway.set_archive_store(store);
        let config: Config = toml::from_str("[backend]\nmode = \"archive\"\n").unwrap();
        let state = BrowserState {
            gateway,
            title_name: "test".into(),
            identity: "test".into(),
            send: Arc::new(send::SendSettings::from_config(&config)),
            jobs: Arc::default(),
            allow_delete: false,
            wado_json: "null".into(),
            allowed_hosts: None,
            renderer: Arc::new(crate::render::Renderer::new(&render)),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
        format!("http://{addr}/api/instances")
    }

    #[tokio::test]
    async fn a_frame_is_rendered_cached_and_bad_parameters_refused() {
        let dir = tempfile::tempdir().unwrap();
        let base = serve(archive(dir.path()).await, RenderConfig::default()).await;
        let http = reqwest::Client::new();

        let res = http.get(format!("{base}/{SOP}/rendered?format=png")).send().await.unwrap();
        assert_eq!(res.status(), 200);
        assert_eq!(res.headers()["content-type"], "image/png");
        assert_eq!(res.headers()["cache-control"], "private, max-age=3600");
        let etag = res.headers()["etag"].to_str().unwrap().to_string();
        let image = image::load_from_memory(&res.bytes().await.unwrap()).unwrap();
        assert_eq!((image.width(), image.height()), (2, 2));

        let again = http
            .get(format!("{base}/{SOP}/rendered?format=png"))
            .header("if-none-match", &etag)
            .send()
            .await
            .unwrap();
        assert_eq!(again.status(), 304);
        // Another window is another image.
        let other = http.get(format!("{base}/{SOP}/rendered?format=png&window=0,10")).send().await.unwrap();
        assert_ne!(other.headers()["etag"].to_str().unwrap(), etag);

        let jpeg = http.get(format!("{base}/{SOP}/rendered?window=40,400")).send().await.unwrap();
        assert_eq!(jpeg.headers()["content-type"], "image/jpeg");

        let status = |url: String| {
            let http = http.clone();
            async move { http.get(url).send().await.unwrap().status() }
        };
        assert_eq!(status(format!("{base}/{SOP}/rendered?window=abc")).await, 400);
        assert_eq!(status(format!("{base}/{SOP}/rendered?frame=2")).await, 404);
        assert_eq!(status(format!("{base}/9.9.9/rendered")).await, 404);
        assert_eq!(status(format!("{base}/9.9.9/image")).await, 404);

        let info: serde_json::Value = http.get(format!("{base}/{SOP}/image")).send().await.unwrap().json().await.unwrap();
        assert_eq!(info["renderable"], true);
        assert_eq!(info["frames"], 1);
        assert_eq!(info["windows"][0]["center"], 100.0);
    }

    #[tokio::test]
    async fn switched_off_rendered_is_404_and_image_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let render = RenderConfig { enabled: false, ..RenderConfig::default() };
        let base = serve(archive(dir.path()).await, render).await;
        let http = reqwest::Client::new();

        let res = http.get(format!("{base}/{SOP}/rendered")).send().await.unwrap();
        assert_eq!(res.status(), 404);
        assert_eq!(res.text().await.unwrap(), crate::render::SWITCHED_OFF);

        let info: serde_json::Value = http.get(format!("{base}/{SOP}/image")).send().await.unwrap().json().await.unwrap();
        assert_eq!(info["renderable"], false);
        assert_eq!(info["reason"], crate::render::SWITCHED_OFF);
        assert_eq!(info["rows"], 2, "the attributes are still there");
    }
}
