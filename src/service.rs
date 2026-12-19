//! BPA Service implementation for `template-dtnpm-mod`.

use std::sync::Arc;

use bytes::Bytes;
use dtnpm_core::internal_storage::InternalStorage;
use dtnpm_core::security::{AuthStatus, DirectionalKeyStore, VerifyPolicy, verify_parsed_bundle};
use dtnpm_core::service_tracker::ServiceTracker;
use hardy_async::async_trait;
use hardy_bpa::services::{Result as ServiceResult, Service, ServiceSink, StatusNotify};
use hardy_bpa::stream::{Receiver, Segment, buffer_stream};
use hardy_bpv7::bundle::Id;
use hardy_bpv7::eid::Eid;
use hardy_bpv7::parse::parse;
use hardy_bpv7::status_report::ReasonCode;
use time::OffsetDateTime;
use tokio::sync::OnceCell;
use tracing::{debug, error, info, warn};

/// Permanent DTN BPv7 service for handling module bundles.
#[derive(Clone)]
pub struct TemplateService {
    internal_storage: InternalStorage,
    service_tracker: ServiceTracker,
    keystore: Arc<DirectionalKeyStore>,
    sink: Arc<OnceCell<Box<dyn ServiceSink>>>,
}

impl TemplateService {
    /// Creates a new service bound to internal storage, tracker, and keystore.
    pub fn new(
        internal_storage: InternalStorage,
        service_tracker: ServiceTracker,
        keystore: Arc<DirectionalKeyStore>,
    ) -> Self {
        Self {
            internal_storage,
            service_tracker,
            keystore,
            sink: Arc::new(OnceCell::new()),
        }
    }

    /// Access the registered BPA sink if available.
    pub fn sink(&self) -> Option<&dyn ServiceSink> {
        self.sink.get().map(|s| s.as_ref())
    }

    /// Access the service tracker reference.
    pub fn service_tracker(&self) -> &ServiceTracker {
        &self.service_tracker
    }

    async fn handle_delivered_bundle(&self, data: Bytes) -> ServiceResult<()> {
        let Ok(parsed) = parse(data) else {
            debug!("TemplateService: failed to parse delivered bundle");
            return Ok(());
        };

        let auth_status = verify_parsed_bundle(&parsed, &self.keystore);
        let policy = self.keystore.get_policy();
        if policy == VerifyPolicy::Strict && auth_status != AuthStatus::Valid {
            warn!(
                auth_status = ?auth_status,
                "TemplateService: dropping bundle under strict policy without valid BPSec signature"
            );
            return Ok(());
        }
        if policy == VerifyPolicy::Warn && auth_status != AuthStatus::Valid {
            warn!(
                auth_status = ?auth_status,
                "TemplateService: accepting unverified bundle under warn policy"
            );
        }

        let bundle = &parsed.bundle;
        let source_eid = &bundle.primary.id.source;
        let dest_eid = &bundle.primary.destination;

        if source_eid.is_null() || bundle.primary.flags.is_admin_record {
            debug!("TemplateService: ignoring null source or administrative record");
            return Ok(());
        }

        let Some(payload_slice) = bundle
            .blocks
            .get(&1)
            .and_then(|block| block.payload(&parsed.data))
        else {
            debug!("TemplateService: bundle has no payload block");
            return Ok(());
        };

        let content = String::from_utf8_lossy(payload_slice).to_string();
        let bundle_id = bundle.primary.id.to_key();
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let is_valid = if auth_status == AuthStatus::Valid {
            1
        } else {
            0
        };

        // Persist item safely using parameterized SQL
        let conn_handle = self.internal_storage.connection();
        if let Ok(conn) = conn_handle.lock() {
            let res = conn.execute(
                "INSERT INTO module_items (id, source, destination, title, content, created_at, is_valid_bpsec)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                (
                    &bundle_id,
                    &source_eid.to_string(),
                    &dest_eid.to_string(),
                    "Inbound Item",
                    &content,
                    now,
                    is_valid,
                ),
            );
            if let Err(e) = res {
                error!(bundle_id = %bundle_id, error = %e, "Failed to persist inbound item");
            } else {
                info!(
                    bundle_id = %bundle_id,
                    source = %source_eid,
                    "Successfully persisted inbound module item"
                );
            }
        }

        Ok(())
    }
}

#[async_trait]
impl Service for TemplateService {
    async fn on_register(&self, _source: &Eid, sink: Box<dyn ServiceSink>) {
        let _ = self.sink.set(sink);
        info!("TemplateService registered with BPA");
    }

    async fn on_unregister(&self) {
        warn!("TemplateService unregistered from BPA");
    }

    async fn on_status_notify(
        &self,
        _bundle_id: &Id,
        _from: &Eid,
        _kind: StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<OffsetDateTime>,
    ) {
    }

    async fn on_deliver(
        &self,
        bundle_id: &Id,
        _expiry: OffsetDateTime,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> ServiceResult<()> {
        let max_size = 10 * 1024 * 1024; // 10 MiB limit
        if total_len > max_size {
            warn!(
                bundle_id = %bundle_id.to_key(),
                total_len,
                "Inbound bundle rejected: payload exceeds 10 MiB limit"
            );
            return Err(hardy_bpa::services::Error::PayloadTooLarge {
                size: total_len,
                max: max_size,
            });
        }

        let data = buffer_stream(stream, total_len).await?;
        self.handle_delivered_bundle(data).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use bytes::Bytes;
    use dtnpm_core::MockBpa;
    use dtnpm_core::internal_storage::InternalStorage;
    use dtnpm_core::security::{
        Direction, DirectionalKeyStore, KeyEntry, VerifyPolicy, sign_bundle_with_key,
    };
    use dtnpm_core::service_tracker::ServiceTracker;
    use hardy_bpv7::builder::Builder;
    use hardy_bpv7::creation_timestamp::CreationTimestamp;
    use hardy_bpv7::eid::Eid;
    use hardy_bpv7::parse::parse;

    use super::TemplateService;

    fn make_service(
        keystore: Arc<DirectionalKeyStore>,
    ) -> anyhow::Result<(TemplateService, InternalStorage)> {
        let storage = InternalStorage::new_in_memory()?;
        {
            let conn_handle = storage.connection();
            let conn = conn_handle
                .lock()
                .map_err(|_| anyhow::anyhow!("database mutex poisoned"))?;
            conn.execute_batch(crate::INITIAL_SCHEMA_SQL)?;
        }
        let bpa = Arc::new(MockBpa::new("dtn://local/"));
        let tracker = ServiceTracker::new(bpa);
        Ok((
            TemplateService::new(storage.clone(), tracker, keystore),
            storage,
        ))
    }

    fn build_bundle(src: &str, dst: &str, payload: &str) -> anyhow::Result<Vec<u8>> {
        let src_eid: Eid = src.parse()?;
        let dst_eid: Eid = dst.parse()?;
        let (_bundle, raw) = Builder::new(src_eid, dst_eid)
            .with_lifetime(Duration::from_secs(3600))
            .with_payload(payload.as_bytes().to_vec().into())
            .build(CreationTimestamp::now())?;
        Ok(raw.into_vec())
    }

    fn persisted_items(storage: &InternalStorage) -> anyhow::Result<Vec<(String, i64)>> {
        let conn_handle = storage.connection();
        let conn = conn_handle
            .lock()
            .map_err(|_| anyhow::anyhow!("database mutex poisoned"))?;
        let mut stmt = conn.prepare("SELECT content, is_valid_bpsec FROM module_items")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn sign_for_test(raw: &[u8], secret: &[u8]) -> anyhow::Result<Vec<u8>> {
        let parsed =
            parse(Bytes::copy_from_slice(raw)).map_err(|e| anyhow::anyhow!("parse error: {e}"))?;
        let key = KeyEntry {
            id: "test-key".into(),
            direction: Direction::Outbound,
            pattern: "dtn://local/*".into(),
            label: None,
            secret: secret.to_vec(),
            created_at: "now".into(),
        };
        sign_bundle_with_key(&parsed.bundle, raw, &key, None)
    }

    #[tokio::test]
    async fn strict_policy_drops_unverified_and_accepts_valid_only() -> anyhow::Result<()> {
        let keystore = Arc::new(DirectionalKeyStore::empty());
        keystore.set_policy(VerifyPolicy::Strict)?;
        let valid_secret = b"template_valid_secret_key_32byte".to_vec();
        keystore.add_key(
            Direction::Inbound,
            "dtn://peer/*".to_string(),
            valid_secret.clone(),
            None,
        )?;

        let (service, storage) = make_service(keystore)?;

        // 1. Unsigned bundle must be dropped
        let unsigned = build_bundle("dtn://peer/template", "dtn://local/template", "unsigned")?;
        service
            .handle_delivered_bundle(Bytes::from(unsigned))
            .await
            .map_err(|e| anyhow::anyhow!("delivery error: {e}"))?;
        assert!(persisted_items(&storage)?.is_empty());

        // 2. Signed bundle from sender without matching key (MissingKey) must be dropped
        let unknown_raw = build_bundle(
            "dtn://unknown/template",
            "dtn://local/template",
            "missing-key",
        )?;
        let missing_key_signed = sign_for_test(&unknown_raw, b"other_peer_secret_key_32_bytes!!")?;
        service
            .handle_delivered_bundle(Bytes::from(missing_key_signed))
            .await
            .map_err(|e| anyhow::anyhow!("delivery error: {e}"))?;
        assert!(persisted_items(&storage)?.is_empty());

        // 3. Bundle signed with wrong secret (Invalid) must be dropped
        let invalid_raw = build_bundle("dtn://peer/template", "dtn://local/template", "invalid")?;
        let invalid_signed = sign_for_test(&invalid_raw, b"wrong_secret_key_32_bytes_123456")?;
        service
            .handle_delivered_bundle(Bytes::from(invalid_signed))
            .await
            .map_err(|e| anyhow::anyhow!("delivery error: {e}"))?;
        assert!(persisted_items(&storage)?.is_empty());

        // 4. Validly signed bundle must be accepted and marked is_valid_bpsec = 1
        let valid_raw = build_bundle(
            "dtn://peer/template",
            "dtn://local/template",
            "valid-signed",
        )?;
        let valid_signed = sign_for_test(&valid_raw, &valid_secret)?;
        service
            .handle_delivered_bundle(Bytes::from(valid_signed))
            .await
            .map_err(|e| anyhow::anyhow!("delivery error: {e}"))?;

        let items = persisted_items(&storage)?;
        assert_eq!(items, vec![("valid-signed".to_string(), 1)]);
        Ok(())
    }

    #[tokio::test]
    async fn warn_policy_accepts_unsigned_as_not_bpsec_valid() -> anyhow::Result<()> {
        let keystore = Arc::new(DirectionalKeyStore::empty());
        keystore.set_policy(VerifyPolicy::Warn)?;
        let (service, storage) = make_service(keystore)?;

        let unsigned = build_bundle("dtn://peer/template", "dtn://local/template", "opt-in")?;
        service
            .handle_delivered_bundle(Bytes::from(unsigned))
            .await
            .map_err(|e| anyhow::anyhow!("delivery error: {e}"))?;

        let items = persisted_items(&storage)?;
        assert_eq!(items, vec![("opt-in".to_string(), 0)]);
        Ok(())
    }
}
