use std::{
    collections::VecDeque,
    sync::Arc,
    sync::atomic::{AtomicU64, Ordering},
};

static CONSENT_ID: AtomicU64 = AtomicU64::new(1);

// ── Data types ────────────────────────────────────────────────────────────────

/// A single permission the plugin is requesting.
#[derive(Clone)]
pub struct PermissionEntry {
    /// Phosphor glyph for the permission type (U+E288 globe).
    pub icon: &'static str,
    pub label: String,
    /// Short monospace scope hint shown next to the label.
    pub scope: String,
    /// Whether this permission is considered high-sensitivity.
    pub sensitive: bool,
}

/// Structured description of one consent request, passed to the modal for rendering.
#[derive(Clone)]
pub struct ConsentRequest {
    /// Queue key — passed to `ConsentManager::resolve` after the user decides.
    pub id: String,
    pub title: String,
    pub message: String,
    pub permissions: Vec<PermissionEntry>,
    /// The domain being requested (set for HTTP consent requests).
    pub domain: Option<String>,
    /// The plugin that raised this request (set for HTTP & capability consent requests).
    pub plugin_id: Option<String>,
    /// Host capabilities to persist into `Settings::plugins.capability_grants` on Allow (#119).
    pub grant_capabilities: Vec<crate::plugin::HostPermission>,
}

/// A pending consent request: display data + allow/deny callbacks.
/// `bool` is `true` when the user checked "Remember this choice".
pub type ConsentCallback = Arc<dyn Fn(bool) + Send + Sync + 'static>;

pub struct PendingConsent {
    pub request: ConsentRequest,
    pub on_allow: ConsentCallback,
    pub on_deny: ConsentCallback,
}

// ── Manager ───────────────────────────────────────────────────────────────────

/// Queue for permission consent requests. Completely independent of
/// `NotificationManager` — separate storage, separate global, separate UI.
#[derive(Default)]
pub struct ConsentManager {
    pub(super) queue: VecDeque<PendingConsent>,
}

impl ConsentManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Enqueue a network-access consent request built from a domain name.
    pub fn push_http_consent(
        domain: &str,
        plugin_id: &str,
        on_allow: ConsentCallback,
        on_deny: ConsentCallback,
    ) {
        let id = format!("consent-{}", CONSENT_ID.fetch_add(1, Ordering::Relaxed));
        Self::push(PendingConsent {
            request: ConsentRequest {
                id,
                title: "Network Request Consent".to_string(),
                message: format!("A plugin is requesting access to '{domain}'."),
                permissions: vec![PermissionEntry {
                    icon: "\u{E288}",
                    label: "Make network requests".to_string(),
                    scope: format!("to {domain}"),
                    sensitive: false,
                }],
                domain: Some(domain.to_string()),
                plugin_id: Some(plugin_id.to_string()),
                grant_capabilities: Vec::new(),
            },
            on_allow,
            on_deny,
        });
    }

    /// Enqueue a cross-plugin dataset-read consent request (#116): `consumer`
    /// wants to read `dataset` produced by `source`.
    pub fn push_dataset_consent(
        consumer: &str,
        source: &str,
        dataset: &str,
        on_allow: ConsentCallback,
        on_deny: ConsentCallback,
    ) {
        let id = format!("consent-{}", CONSENT_ID.fetch_add(1, Ordering::Relaxed));
        Self::push(PendingConsent {
            request: ConsentRequest {
                id,
                title: "Dataset Access Consent".to_string(),
                message: format!(
                    "'{consumer}' wants to receive the dataset '{dataset}' (produced by '{source}')."
                ),
                permissions: vec![PermissionEntry {
                    icon: "\u{E1DE}",
                    label: "Receive another plugin's dataset".to_string(),
                    scope: format!("from {source}"),
                    sensitive: true,
                }],
                domain: None,
                plugin_id: Some(consumer.to_string()),
                grant_capabilities: Vec::new(),
            },
            on_allow,
            on_deny,
        });
    }

    /// Enqueue a first-load capability-permissions prompt for a plugin (#119).
    pub fn push_capability_consent(
        plugin_id: &str,
        plugin_name: &str,
        permissions: &[crate::plugin::HostPermission],
        on_allow: ConsentCallback,
        on_deny: ConsentCallback,
    ) {
        let id = format!("consent-{}", CONSENT_ID.fetch_add(1, Ordering::Relaxed));
        let entries = permissions
            .iter()
            .map(|&perm| PermissionEntry {
                icon: perm.icon(),
                label: perm.label().to_string(),
                scope: perm.to_string(),
                sensitive: perm.is_sensitive(),
            })
            .collect();
        Self::push(PendingConsent {
            request: ConsentRequest {
                id,
                title: "Plugin Capability Permissions".to_string(),
                message: format!(
                    "'{plugin_name}' ({plugin_id}) requests the following host capabilities:"
                ),
                permissions: entries,
                domain: None,
                plugin_id: Some(plugin_id.to_string()),
                grant_capabilities: permissions.to_vec(),
            },
            on_allow,
            on_deny,
        });
    }

    /// Enqueue any consent request.
    pub fn push(consent: PendingConsent) {
        if let Some(mutex) = crate::CONSENT_MANAGER.get()
            && let Ok(mut cm) = mutex.lock()
        {
            cm.queue.push_back(consent);
        }
    }

    /// Remove the consent with the given id (call after the user decides).
    pub fn resolve(id: &str) {
        if let Some(mutex) = crate::CONSENT_MANAGER.get()
            && let Ok(mut cm) = mutex.lock()
        {
            cm.queue.retain(|c| c.request.id != id);
        }
    }

    /// Clone the first pending consent's data so the caller can render without
    /// holding the lock across frames.
    pub fn take_first() -> Option<(ConsentRequest, ConsentCallback, ConsentCallback)> {
        crate::CONSENT_MANAGER
            .get()
            .and_then(|m| m.lock().ok())
            .and_then(|cm| {
                cm.queue.front().map(|c| {
                    (
                        c.request.clone(),
                        Arc::clone(&c.on_allow),
                        Arc::clone(&c.on_deny),
                    )
                })
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::HostPermission;

    #[test]
    fn push_capability_consent_builds_and_resolves_request() {
        let _ = crate::CONSENT_MANAGER.set(std::sync::Mutex::new(ConsentManager::new()));
        let allowed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let denied = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let a2 = Arc::clone(&allowed);
        let d2 = Arc::clone(&denied);

        ConsentManager::push_capability_consent(
            "com.example.test",
            "Test Plugin",
            &[HostPermission::Network, HostPermission::SecureStorage],
            Arc::new(move |remember| a2.store(remember, Ordering::SeqCst)),
            Arc::new(move |_| d2.store(true, Ordering::SeqCst)),
        );

        let (req, on_allow, on_deny) = ConsentManager::take_first().expect("consent queued");
        assert_eq!(req.plugin_id.as_deref(), Some("com.example.test"));
        assert_eq!(req.permissions.len(), 2);
        assert!(!req.permissions[0].sensitive);
        assert!(req.permissions[1].sensitive);
        assert_eq!(
            req.grant_capabilities,
            vec![HostPermission::Network, HostPermission::SecureStorage]
        );

        on_allow(true);
        assert!(allowed.load(Ordering::SeqCst));
        on_deny(false);
        assert!(denied.load(Ordering::SeqCst));

        ConsentManager::resolve(&req.id);
    }
}
