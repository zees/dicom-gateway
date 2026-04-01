//! QIDO-RS async client, backed by `dicom-web`.
//!
//! Called with `.await` from the async `handle_connection` task;
//! blocking dicom-ul calls in that same task use `block_in_place`.

use anyhow::Result;
use dicom_core::{ops::AttributeSelector, Tag};
use dicom_object::InMemDicomObject;
use dicom_web::DicomWebClient;
use tracing::{debug, info};

use crate::config::DicomWebConfig;

/// Async QIDO-RS client wrapping [`DicomWebClient`].
#[derive(Clone)]
pub struct QidoClient {
    base_url: String,
    client: DicomWebClient,
}

impl QidoClient {
    pub fn new(cfg: &DicomWebConfig) -> Self {
        let base_url = cfg.base_url.trim_end_matches('/').to_string();
        Self {
            client: DicomWebClient::with_single_url(&base_url),
            base_url,
        }
    }

    // ── Study-level query ─────────────────────────────────────────────────────

    pub async fn query_studies(
        &self,
        filters: &[(Tag, String)],
    ) -> Result<Vec<InMemDicomObject>> {
        let url = format!("{}/studies", self.base_url);
        self.log_request(&url, filters);
        let req = filters
            .iter()
            .fold(self.client.query_studies(), |r, (tag, value)| {
                r.with_filter(AttributeSelector::from(*tag), value.clone())
            });
        let matches = req
            .run()
            .await
            .map_err(|e| anyhow::anyhow!("QIDO-RS studies query failed: {}", e))?;
        self.log_response(&url, matches.len());
        Ok(matches)
    }

    // ── Series-level query ────────────────────────────────────────────────────

    pub async fn query_series(
        &self,
        filters: &[(Tag, String)],
    ) -> Result<Vec<InMemDicomObject>> {
        // DICOM C-FIND at SERIES level always carries StudyInstanceUID (0020,000D).
        // The correct QIDO-RS URL is /studies/{uid}/series, not a flat /series with
        // the UID as a query parameter.
        const STUDY_INSTANCE_UID: Tag = Tag(0x0020, 0x000D);

        let study_uid = filters
            .iter()
            .find(|(tag, _)| *tag == STUDY_INSTANCE_UID)
            .map(|(_, v)| v.as_str());

        let (url, base_req) = if let Some(uid) = study_uid {
            (
                format!("{}/studies/{}/series", self.base_url, uid),
                self.client.query_series_in_study(uid),
            )
        } else {
            (
                format!("{}/series", self.base_url),
                self.client.query_series(),
            )
        };

        self.log_request(&url, filters);

        // StudyInstanceUID is already encoded in the URL path; omit it from the
        // query parameters to avoid sending it twice.
        let req = filters
            .iter()
            .filter(|(tag, _)| *tag != STUDY_INSTANCE_UID)
            .fold(base_req, |r, (tag, value)| {
                r.with_filter(AttributeSelector::from(*tag), value.clone())
            });

        let matches = req
            .run()
            .await
            .map_err(|e| anyhow::anyhow!("QIDO-RS series query failed: {}", e))?;
        self.log_response(&url, matches.len());
        Ok(matches)
    }

    // ── Instance-level query ──────────────────────────────────────────────────

    pub async fn query_instances(
        &self,
        filters: &[(Tag, String)],
    ) -> Result<Vec<InMemDicomObject>> {
        const STUDY_INSTANCE_UID: Tag = Tag(0x0020, 0x000D);
        const SERIES_INSTANCE_UID: Tag = Tag(0x0020, 0x000E);

        let study_uid = filters
            .iter()
            .find(|(tag, _)| *tag == STUDY_INSTANCE_UID)
            .map(|(_, v)| v.as_str());
        let series_uid = filters
            .iter()
            .find(|(tag, _)| *tag == SERIES_INSTANCE_UID)
            .map(|(_, v)| v.as_str());

        let (url, base_req) = match (study_uid, series_uid) {
            (Some(s), Some(se)) => (
                format!("{}/studies/{}/series/{}/instances", self.base_url, s, se),
                self.client.query_instances_in_series(s, se),
            ),
            _ => (
                format!("{}/instances", self.base_url),
                self.client.query_instances(),
            ),
        };

        self.log_request(&url, filters);

        // UIDs encoded in the path are excluded from query parameters.
        let req = filters
            .iter()
            .filter(|(tag, _)| *tag != STUDY_INSTANCE_UID && *tag != SERIES_INSTANCE_UID)
            .fold(base_req, |r, (tag, value)| {
                r.with_filter(AttributeSelector::from(*tag), value.clone())
            });

        let matches = req
            .run()
            .await
            .map_err(|e| anyhow::anyhow!("QIDO-RS instances query failed: {}", e))?;
        self.log_response(&url, matches.len());
        Ok(matches)
    }

    // ── Logging helpers ───────────────────────────────────────────────────────

    fn log_request(&self, url: &str, filters: &[(Tag, String)]) {
        let filter_display: Vec<String> = filters
            .iter()
            .map(|(t, v)| format!("{:04X}{:04X}={}", t.group(), t.element(), v))
            .collect();
        info!(
            method = "GET",
            url = url,
            filters = %filter_display.join("&"),
            "QIDO-RS request"
        );
    }

    fn log_response(&self, url: &str, count: usize) {
        debug!(url = url, matches = count, "QIDO-RS response received");
        info!(
            url = url,
            matches = count,
            "QIDO-RS response: {} match(es)",
            count
        );
    }
}
