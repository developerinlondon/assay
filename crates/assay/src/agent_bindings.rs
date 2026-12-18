//! Durable `contextId` -> harness thread map for `assay agent serve` and
//! `assay agent send`.
//!
//! An A2A `contextId` is one conversation. A harness (OpenBot, Claude Code,
//! Codex, ...) keeps its own thread or session for it; the binding records
//! which, so a reply arriving later is delivered into the thread the request
//! came from. One file per context under `<state-dir>/bindings/`, written
//! atomically, so a sender and a server never race a read-modify-write.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Bindings older than this are pruned on write.
pub const BINDING_TTL_SECS: i64 = 30 * 86_400;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub adapter: String,
    #[serde(rename = "ref")]
    pub harness_ref: String,
    pub at: i64,
    /// DID of the other party; a binding is used only for that sender.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
}

#[derive(Clone, Debug)]
pub struct BindingStore {
    dir: PathBuf,
}

/// A ULID or UUID-like id; anything else could escape the directory.
fn valid_context(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

impl BindingStore {
    pub fn new(state_dir: impl AsRef<Path>) -> Self {
        Self {
            dir: state_dir.as_ref().join("bindings"),
        }
    }

    /// The directory holding `bindings/` and `pending/`.
    pub fn state_dir(&self) -> &Path {
        self.dir.parent().unwrap_or(&self.dir)
    }

    fn path(&self, context_id: &str) -> Option<PathBuf> {
        valid_context(context_id).then(|| self.dir.join(format!("{context_id}.json")))
    }

    pub fn get(&self, context_id: &str) -> Option<Binding> {
        let text = std::fs::read_to_string(self.path(context_id)?).ok()?;
        serde_json::from_str(&text).ok()
    }

    pub fn put(
        &self,
        context_id: &str,
        adapter: &str,
        harness_ref: &str,
        now: i64,
    ) -> Result<(), String> {
        self.put_for(context_id, adapter, harness_ref, now, None)
    }

    pub fn put_for(
        &self,
        context_id: &str,
        adapter: &str,
        harness_ref: &str,
        now: i64,
        peer: Option<&str>,
    ) -> Result<(), String> {
        let path = self
            .path(context_id)
            .ok_or_else(|| format!("not a usable contextId: {context_id:?}"))?;
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?;
        let binding = Binding {
            adapter: adapter.to_string(),
            harness_ref: harness_ref.to_string(),
            at: now,
            peer: peer.map(str::to_string),
        };
        let suffix: u64 = {
            use rand::RngExt;
            rand::rng().random()
        };
        let tmp = self.dir.join(format!(
            ".{context_id}.{}.{suffix:016x}.tmp",
            std::process::id()
        ));
        let text = serde_json::to_string(&binding).map_err(|e| e.to_string())?;
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)
                .and_then(|mut f| f.write_all(text.as_bytes()))
                .map_err(|e| format!("{}: {e}", tmp.display()))?;
        }
        std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))?;
        self.prune(now);
        Ok(())
    }

    fn prune(&self, now: i64) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let stale = std::fs::read_to_string(entry.path())
                .ok()
                .and_then(|t| serde_json::from_str::<Binding>(&t).ok())
                .is_some_and(|b| now - b.at > BINDING_TTL_SECS);
            if stale {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, BindingStore) {
        let dir = tempfile::tempdir().unwrap();
        let s = BindingStore::new(dir.path());
        (dir, s)
    }

    #[test]
    fn a_binding_survives_a_new_store_on_the_same_directory() {
        let (dir, s) = store();
        s.put("01CTX", "openbot", "wait-1", 100).unwrap();
        let again = BindingStore::new(dir.path());
        let b = again.get("01CTX").unwrap();
        assert_eq!(
            (b.adapter.as_str(), b.harness_ref.as_str()),
            ("openbot", "wait-1")
        );
        assert_eq!(again.get("01OTHER"), None);
    }

    #[test]
    fn binding_files_are_private_and_concurrent_puts_to_one_context_all_succeed() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, s) = store();
        let handles: Vec<_> = (0..16)
            .map(|i| {
                let s = s.clone();
                std::thread::spawn(move || {
                    s.put_for("C", "openbot", &format!("w{i}"), 1, Some("did:x"))
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap().unwrap();
        }
        let mode = std::fs::metadata(dir.path().join("bindings/C.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(s.get("C").unwrap().peer.as_deref(), Some("did:x"));
    }

    #[test]
    fn a_later_put_replaces_the_binding() {
        let (_d, s) = store();
        s.put("C", "openbot", "w1", 1).unwrap();
        s.put("C", "openbot", "w2", 2).unwrap();
        assert_eq!(s.get("C").unwrap().harness_ref, "w2");
    }

    #[test]
    fn a_context_that_could_leave_the_directory_is_refused() {
        let (_d, s) = store();
        assert!(s.put("../escape", "x", "y", 1).is_err());
        assert_eq!(s.get("../escape"), None);
        assert!(s.put("", "x", "y", 1).is_err());
        for bad in ["a.b", "a b", "a/b", "a\\b", "a\0b"] {
            assert!(s.put(bad, "x", "y", 1).is_err(), "{bad:?} must be refused");
            assert_eq!(s.get(bad), None);
        }
    }

    #[test]
    fn old_bindings_are_pruned_on_the_next_write() {
        let (_d, s) = store();
        s.put("OLD", "openbot", "w", 1).unwrap();
        s.put("NEW", "openbot", "w", 1 + BINDING_TTL_SECS + 5)
            .unwrap();
        assert_eq!(s.get("OLD"), None);
        assert!(s.get("NEW").is_some());
    }
}
