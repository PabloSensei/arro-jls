//! Ordering guard for diagnostics published for open documents.
//!
//! LSP permits diagnostics notifications to arrive from different background
//! work, but a client must never observe the result of an older document
//! version after a newer one. Each open document keeps the newest version for
//! which diagnostics were accepted; stale publications are dropped.

use std::collections::HashMap;

pub(crate) struct PublicationJournal {
    versions: HashMap<String, i64>,
}

impl PublicationJournal {
    pub(crate) fn new() -> Self {
        Self {
            versions: HashMap::new(),
        }
    }

    /// Starts a new editor session for a document; versions may restart at any
    /// value after the document was closed.
    pub(crate) fn opened(&mut self, uri: &str) {
        self.versions.remove(uri);
    }

    /// Forgets the editor session once the document is closed. Diagnostics for
    /// the file on disk are unversioned and are not filtered here.
    pub(crate) fn closed(&mut self, uri: &str) {
        self.versions.remove(uri);
    }

    /// Returns whether a publication of `version` is allowed. Equal versions
    /// are allowed because local diagnostics can be replaced by project-wide
    /// diagnostics once the workspace index is ready; older versions are not.
    pub(crate) fn admit(&mut self, uri: &str, version: Option<i64>) -> bool {
        let Some(version) = version else {
            return true;
        };
        if let Some(&last) = self.versions.get(uri)
            && version < last
        {
            return false;
        }
        self.versions.insert(uri.to_owned(), version);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::PublicationJournal;

    #[test]
    fn older_versions_are_dropped_and_equal_versions_replace() {
        let mut journal = PublicationJournal::new();
        assert!(journal.admit("file:///A.java", Some(1)));
        assert!(journal.admit("file:///A.java", Some(1)));
        assert!(journal.admit("file:///A.java", Some(3)));
        assert!(!journal.admit("file:///A.java", Some(2)));
        assert!(journal.admit("file:///A.java", Some(3)));
        assert!(journal.admit("file:///A.java", None));
    }

    #[test]
    fn reopening_resets_the_version_sequence() {
        let mut journal = PublicationJournal::new();
        assert!(journal.admit("file:///A.java", Some(7)));
        journal.closed("file:///A.java");
        journal.opened("file:///A.java");
        assert!(journal.admit("file:///A.java", Some(1)));
    }
}
