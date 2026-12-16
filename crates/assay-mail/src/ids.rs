//! ULID generation. Monotonic within a process so ids sort in send order
//! even when several messages land in the same millisecond.

use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rand::RngCore;

const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const RANDOM_MASK: u128 = (1u128 << 80) - 1;

static LAST: Mutex<(u64, u128)> = Mutex::new((0, 0));

fn fresh_random() -> u128 {
    let mut buf = [0u8; 10];
    rand::rng().fill_bytes(&mut buf);
    let mut wide = [0u8; 16];
    wide[6..].copy_from_slice(&buf);
    u128::from_be_bytes(wide)
}

pub fn new_ulid() -> String {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let (ms, random) = {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let next = if now_ms > last.0 {
            (now_ms, fresh_random())
        } else if last.1 >= RANDOM_MASK {
            // The 80 random bits are exhausted for this millisecond; move
            // the clock forward instead of wrapping to a smaller id.
            (last.0 + 1, fresh_random())
        } else {
            (last.0, last.1 + 1)
        };
        *last = next;
        next
    };
    let value = ((ms as u128) << 80) | random;
    (0..26)
        .rev()
        .map(|i| CROCKFORD[((value >> (i * 5)) & 0x1f) as usize] as char)
        .collect()
}

pub fn is_ulid(s: &str) -> bool {
    s.len() == 26 && s.bytes().all(|b| CROCKFORD.contains(&b))
}

pub fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_26_chars_and_sort_in_creation_order() {
        let ids: Vec<String> = (0..2000).map(|_| new_ulid()).collect();
        assert!(ids.iter().all(|id| is_ulid(id)));
        let mut sorted = ids.clone();
        sorted.sort();
        assert_eq!(
            ids, sorted,
            "inbox pagination keys on id order, so ids must be monotonic"
        );
    }

    #[test]
    fn rejects_malformed_ids() {
        assert!(!is_ulid("short"));
        assert!(
            !is_ulid(&"U".repeat(26)),
            "U is not in the Crockford alphabet"
        );
    }
}
