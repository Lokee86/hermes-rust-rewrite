//! Read several catalog views together without repeating database and folder checks.
use super::*;
use std::collections::HashMap;

/// A point-in-time view of validated catalog metadata. It holds no filesystem or
/// database lock. Take a new snapshot on refresh and use the library for mutations.
pub struct CatalogSnapshot {
    library: Library,
    catalog: Catalog,
}

impl Library {
    pub fn catalog_snapshot(&self) -> Result<CatalogSnapshot> {
        // This is the read-only path. Move the decoded records out of the
        // callback before the lock is released, avoiding a second catalog copy.
        let catalog = self.with_catalog(false, |catalog| Ok(std::mem::take(catalog)))?;
        Ok(CatalogSnapshot {
            library: self.clone(),
            catalog,
        })
    }
}

impl CatalogSnapshot {
    pub fn root(&self) -> &Path {
        self.library.root()
    }

    pub fn projects(&self) -> &[Project] {
        &self.catalog.projects
    }

    pub fn discovered_repos(&self) -> &[DiscoveredRepo] {
        &self.catalog.discovered_repos
    }

    pub fn selected_project(&self) -> Option<&Project> {
        let id = self.catalog.selected_project.as_deref()?;
        self.catalog
            .projects
            .iter()
            .find(|project| project.id == id)
    }

    /// Direct lookups include roster chats, just as Library::session does.
    pub fn session(&self, id: &str) -> Option<SessionSummary> {
        let record = self
            .catalog
            .sessions
            .iter()
            .find(|record| record.id == id)?;
        Some(self.library.summary(record))
    }

    /// Every validated catalog chat, including archived, hidden and roster chats.
    pub fn authority_sessions(&self) -> Vec<SessionSummary> {
        self.catalog
            .sessions
            .iter()
            .map(|record| self.library.summary(record))
            .collect()
    }

    /// Chat removals whose memory fence has not been acknowledged yet.
    pub fn pending_memory_deletions(&self) -> &[String] {
        &self.catalog.pending_memory_deletions
    }

    pub fn memory_deletion_source(&self, id: &str) -> MemoryDeletionSource {
        self.catalog
            .memory_deletion_sources
            .get(id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn active_session(&self) -> Option<SessionSummary> {
        self.session(self.catalog.active_session.as_deref()?)
    }

    /// Stop at the first match without building or sorting summaries.
    pub fn has_sessions(&self, query: &SessionQuery) -> Result<bool> {
        Ok(self
            .library
            .matching_sessions(&self.catalog, query)?
            .next()
            .is_some())
    }

    pub fn list_sessions(&self, query: &SessionQuery) -> Result<Vec<SessionSummary>> {
        let mut sessions: Vec<_> = self
            .library
            .matching_sessions(&self.catalog, query)?
            .map(|record| self.library.summary(record))
            .collect();
        sort_sessions(&mut sessions, &self.catalog.pinned_order);
        Ok(sessions)
    }
}

/// Order summaries like the session list: pinned first in durable pin order,
/// then by recency, creation time and identity.
pub(super) fn sort_sessions(sessions: &mut [SessionSummary], pinned_order: &[String]) {
    let pin_order: HashMap<_, _> = pinned_order
        .iter()
        .enumerate()
        .map(|(index, id)| (id.as_str(), index))
        .collect();
    let rank = |session: &SessionSummary| {
        pin_order
            .get(session.id.as_str())
            .copied()
            .unwrap_or(usize::MAX)
    };
    sessions.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| {
                // The first comparison already established equal pin status.
                if a.pinned {
                    rank(a).cmp(&rank(b))
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .then_with(|| b.recency().cmp(a.recency()))
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| a.id.cmp(&b.id))
    });
}

#[cfg(any(test, feature = "test-support"))]
fn catalog_reads()
-> &'static std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, usize>> {
    static READS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, usize>>,
    > = std::sync::OnceLock::new();
    READS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

#[cfg(any(test, feature = "test-support"))]
pub(super) fn record_catalog_read(root: &std::path::Path) {
    *catalog_reads()
        .lock()
        .expect("catalog read counter poisoned")
        .entry(root.to_owned())
        .or_default() += 1;
}

#[cfg(any(test, feature = "test-support"))]
pub fn catalog_read_count(root: &std::path::Path) -> usize {
    catalog_reads()
        .lock()
        .expect("catalog read counter poisoned")
        .get(root)
        .copied()
        .unwrap_or(0)
}

#[cfg(any(test, feature = "test-support"))]
pub fn reset_catalog_read_count(root: &std::path::Path) {
    catalog_reads()
        .lock()
        .expect("catalog read counter poisoned")
        .remove(root);
}

#[cfg(test)]
mod tests;
