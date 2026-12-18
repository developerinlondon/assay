//! Messages handed to a live harness (an OpenBot thread, a Grok routine) and
//! not yet answered.
//!
//! The hand-over moves the sender's task to `working`; the harness's reply
//! in that task completes it (`assay agent send` acks the message), and a
//! reply that never comes fails it after a timeout. One file per message in
//! `<state-dir>/pending/`, so a retry of the same delivery is recognised.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// A claim older than this belongs to a process that died.
const STALE_CLAIM: std::time::Duration = std::time::Duration::from_secs(120);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub message_id: String,
    pub task_id: String,
    pub deadline: i64,
}

#[derive(Clone, Debug)]
pub struct PendingStore {
    dir: PathBuf,
}

fn safe(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

impl PendingStore {
    pub fn new(state_dir: impl AsRef<Path>) -> Self {
        Self {
            dir: state_dir.as_ref().join("pending"),
        }
    }

    /// `false` when the message is already pending or was already answered
    /// (a duplicate delivery).
    pub fn put(&self, message_id: &str, task_id: &str, deadline: i64) -> Result<bool, String> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        if !safe(message_id) {
            return Err(format!("not a usable message id: {message_id:?}"));
        }
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?;
        if ["done", "claimed"]
            .iter()
            .any(|ext| self.dir.join(format!("{message_id}.{ext}")).exists())
        {
            return Ok(false);
        }
        let record = Pending {
            message_id: message_id.to_string(),
            task_id: task_id.to_string(),
            deadline,
        };
        let text = serde_json::to_string(&record).map_err(|e| e.to_string())?;
        let path = self.dir.join(format!("{message_id}.json"));
        let suffix: u64 = {
            use rand::RngExt;
            rand::rng().random()
        };
        let tmp = self.dir.join(format!(".{message_id}.{suffix:016x}.tmp"));
        if let Err(e) = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .and_then(|mut f| f.write_all(text.as_bytes()))
        {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("{}: {e}", tmp.display()));
        }
        let linked = std::fs::hard_link(&tmp, &path);
        let _ = std::fs::remove_file(&tmp);
        match linked {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    pub fn remove(&self, message_id: &str) {
        if safe(message_id) {
            let _ = std::fs::remove_file(self.dir.join(format!("{message_id}.json")));
        }
    }

    fn claim_where(&self, want: impl Fn(&Pending) -> bool) -> Vec<Claim> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut claims = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let (Some(stem), true) = (
                path.file_stem().map(|s| s.to_string_lossy().into_owned()),
                path.extension().is_some_and(|e| e == "json"),
            ) else {
                continue;
            };
            if !safe(&stem) {
                continue;
            }
            let Some(pending) = std::fs::read_to_string(&path)
                .ok()
                .and_then(|t| serde_json::from_str::<Pending>(&t).ok())
            else {
                continue;
            };
            if pending.message_id != stem || !want(&pending) {
                continue;
            }
            let claimed = self.dir.join(format!("{stem}.claimed"));
            if std::fs::rename(&path, &claimed).is_ok() {
                claims.push(Claim {
                    pending,
                    original: path,
                    claimed,
                    done: self.dir.join(format!("{stem}.done")),
                });
            }
        }
        claims
    }

    /// Claims the one message an in-task reply answers. The claim ends with
    /// [`Claim::finish`] once the ack went through, or [`Claim::release`] so
    /// the reaper can still fail the task.
    pub fn claim_message(&self, message_id: &str) -> Option<Claim> {
        self.claim_where(|p| p.message_id == message_id)
            .into_iter()
            .next()
    }

    /// Claims what is past its deadline, and forgets old tombstones.
    pub fn claim_expired(&self, now: i64) -> Vec<Claim> {
        if let Ok(entries) = std::fs::read_dir(&self.dir) {
            for e in entries.flatten() {
                let path = e.path();
                let age = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .unwrap_or_default();
                match path.extension().and_then(|x| x.to_str()) {
                    Some("done") if age > std::time::Duration::from_secs(86_400) => {
                        let _ = std::fs::remove_file(&path);
                    }
                    Some("tmp") if age > STALE_CLAIM => {
                        let _ = std::fs::remove_file(&path);
                    }
                    // An `assay agent send` killed during its ack leaves the claim behind.
                    Some("claimed") if age > STALE_CLAIM => {
                        let _ = std::fs::rename(&path, path.with_extension("json"));
                    }
                    _ => {}
                }
            }
        }
        self.claim_where(|p| p.deadline <= now)
    }
}

/// A pending message taken for processing.
pub struct Claim {
    pub pending: Pending,
    original: PathBuf,
    claimed: PathBuf,
    done: PathBuf,
}

impl Claim {
    /// The ack went through: keep a tombstone so a redelivery is ignored.
    pub fn finish(self) {
        if std::fs::rename(&self.claimed, &self.done).is_ok()
            && let Ok(f) = std::fs::File::options().write(true).open(&self.done)
        {
            let _ = f.set_modified(std::time::SystemTime::now());
        }
    }

    /// The ack failed: put the record back so the reaper retries.
    pub fn release(self) {
        let _ = std::fs::rename(&self.claimed, &self.original);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_put_of_the_same_message_is_a_duplicate_even_after_it_was_answered() {
        let d = tempfile::tempdir().unwrap();
        let s = PendingStore::new(d.path());
        assert!(s.put("M1", "T1", 10).unwrap());
        assert!(!s.put("M1", "T1", 10).unwrap());
        s.claim_message("M1").unwrap().finish();
        assert!(
            !s.put("M1", "T1", 10).unwrap(),
            "a retry after the answer is ignored"
        );
        assert!(s.put("../x", "T", 1).is_err());
    }

    #[test]
    fn a_reply_claims_only_the_message_it_answers() {
        let d = tempfile::tempdir().unwrap();
        let s = PendingStore::new(d.path());
        s.put("M1", "T", 10).unwrap();
        s.put("M2", "T", 10).unwrap();
        s.claim_message("M1").unwrap().finish();
        assert!(s.claim_message("M1").is_none());
        assert!(s.claim_message("M2").is_some());
    }

    #[test]
    fn a_released_claim_can_be_reaped_later() {
        let d = tempfile::tempdir().unwrap();
        let s = PendingStore::new(d.path());
        s.put("M1", "T", 5).unwrap();
        s.claim_message("M1").unwrap().release();
        let expired = s.claim_expired(10);
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].pending.message_id, "M1");
    }

    fn age(path: &std::path::Path, secs: u64) {
        let f = std::fs::File::options().write(true).open(path).unwrap();
        f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(secs))
            .unwrap();
    }

    #[test]
    fn a_claim_left_by_a_killed_sender_is_reclaimed_and_reaped_but_a_fresh_one_is_not() {
        let d = tempfile::tempdir().unwrap();
        let s = PendingStore::new(d.path());
        s.put("M1", "T", 5).unwrap();
        let abandoned = s.claim_message("M1").unwrap();
        std::mem::forget(abandoned);
        assert!(s.claim_expired(10).is_empty(), "a live claim is left alone");
        assert!(
            !s.put("M1", "T", 5).unwrap(),
            "a redelivery during the claim is a duplicate"
        );
        age(&d.path().join("pending/M1.claimed"), 3600);
        let reaped = s.claim_expired(10);
        assert_eq!(
            reaped.len(),
            1,
            "the dead sender's claim comes back to the reaper"
        );
    }

    #[test]
    fn a_tombstone_outlives_the_answer_for_a_day_and_is_then_forgotten() {
        let d = tempfile::tempdir().unwrap();
        let s = PendingStore::new(d.path());
        s.put("M1", "T", 5).unwrap();
        age(&d.path().join("pending/M1.json"), 3 * 86_400);
        s.claim_message("M1").unwrap().finish();
        let done = d.path().join("pending/M1.done");
        let modified = std::fs::metadata(&done).unwrap().modified().unwrap();
        assert!(
            modified.elapsed().unwrap().as_secs() < 60,
            "age counts from the answer"
        );
        assert!(s.claim_expired(100).is_empty());
        assert!(done.exists(), "still remembered");
        age(&done, 2 * 86_400);
        s.claim_expired(100);
        assert!(!done.exists(), "forgotten after a day");
    }

    #[test]
    fn only_past_deadline_entries_expire() {
        let d = tempfile::tempdir().unwrap();
        let s = PendingStore::new(d.path());
        s.put("OLD", "T1", 5).unwrap();
        s.put("NEW", "T2", 50).unwrap();
        let gone = s.claim_expired(10);
        assert_eq!(gone.len(), 1);
        assert_eq!(gone[0].pending.message_id, "OLD");
    }
}
