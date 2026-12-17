//! Failed password logins, counted so a guessing run gets a handful of tries
//! per window instead of the hash rate. Counts live in this process only.
//!
//! A stranger must never be able to lock an owner out, so the refusing
//! limits are keyed on the caller's public address: (email, address) and
//! address alone. The email-wide count only slows attempts down.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::client_ip::{ClientIpConfig, is_public, rate_key};

/// Failures one email may take from one address per window.
pub const PAIR_FAILURE_LIMIT: usize = 10;
/// Failures one address may cause per window, across emails.
pub const ADDRESS_FAILURE_LIMIT: usize = 50;
/// Failures on one email, from anywhere, after which every attempt on it
/// waits [`EMAIL_BACKOFF`] first. A correct password still signs in.
pub const EMAIL_FAILURE_CEILING: usize = 100;
pub const EMAIL_BACKOFF: Duration = Duration::from_secs(2);
pub const FAILURE_WINDOW: Duration = Duration::from_secs(15 * 60);
/// Expired counts are swept at most this often, so the cost of a sweep is
/// bounded by the failures one interval can bring.
const SWEEP_EVERY: Duration = Duration::from_secs(60);
/// Keys tracked at once. Past it, failures on keys not yet tracked go
/// uncounted, so a full map lets new callers past the refusing limits until
/// the sweep frees room: bounded memory is the better trade.
pub const MAX_TRACKED_KEYS: usize = 100_000;
/// Attempts paused at once; past it, the pause is skipped. Refusing instead
/// would let a stranger holding the permits lock the owner out.
pub const MAX_PAUSED: usize = 64;

pub struct LoginGuard {
    window: Duration,
    client_ip: ClientIpConfig,
    state: Mutex<State>,
    max_keys: usize,
    paused: tokio::sync::Semaphore,
}

struct State {
    failures: HashMap<String, VecDeque<Instant>>,
    last_sweep: Instant,
}

impl Default for LoginGuard {
    fn default() -> Self {
        Self::new(FAILURE_WINDOW, ClientIpConfig::default())
    }
}

/// What to do with a login attempt before checking its password.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Proceed,
    /// Check the password after this pause.
    Slow(Duration),
    /// Answer 429; retry after this long.
    Refuse(Duration),
}

/// The counters one attempt touches. The address-keyed ones exist only
/// for a public address: a proxy's or an unknown address names no client.
pub(crate) struct LoginKeys {
    email: String,
    pair: Option<String>,
    address: Option<String>,
}

impl LoginKeys {
    pub(crate) fn new(email: &str, address: Option<IpAddr>) -> Self {
        let email = email.trim().to_lowercase();
        let public = address
            .filter(|ip| is_public(*ip))
            .map(|ip| rate_key(Some(ip)));
        Self {
            pair: public.as_ref().map(|a| format!("pair:{email}|{a}")),
            address: public.map(|a| format!("address:{a}")),
            email: format!("email:{email}"),
        }
    }

    fn refusing(&self) -> impl Iterator<Item = (&str, usize)> {
        [
            (self.pair.as_deref(), PAIR_FAILURE_LIMIT),
            (self.address.as_deref(), ADDRESS_FAILURE_LIMIT),
        ]
        .into_iter()
        .filter_map(|(key, limit)| Some((key?, limit)))
    }

    fn all(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.email.as_str()).chain(self.refusing().map(|(k, _)| k))
    }
}

impl LoginGuard {
    pub fn new(window: Duration, client_ip: ClientIpConfig) -> Self {
        Self::bounded(window, client_ip, MAX_TRACKED_KEYS, MAX_PAUSED)
    }

    pub(crate) fn bounded(
        window: Duration,
        client_ip: ClientIpConfig,
        max_keys: usize,
        paused: usize,
    ) -> Self {
        Self {
            window,
            client_ip,
            state: Mutex::new(State {
                failures: HashMap::new(),
                last_sweep: Instant::now(),
            }),
            max_keys,
            paused: tokio::sync::Semaphore::new(paused),
        }
    }

    /// Wait out `pause`, unless too many attempts are already waiting:
    /// then return `false` at once and let the attempt go ahead unpaused.
    pub(crate) async fn pause(&self, pause: Duration) -> bool {
        let Ok(_permit) = self.paused.try_acquire() else {
            return false;
        };
        tokio::time::sleep(pause).await;
        true
    }

    pub fn client_ip(&self) -> &ClientIpConfig {
        &self.client_ip
    }

    pub(crate) fn verdict(&self, keys: &LoginKeys) -> Verdict {
        let now = Instant::now();
        let mut state = self.lock();
        let window = self.window;
        let mut count = |key: &str| -> (usize, Option<Instant>) {
            let Some(seen) = state.failures.get_mut(key) else {
                return (0, None);
            };
            prune(seen, now, window);
            (seen.len(), seen.front().copied())
        };
        let refuse = keys
            .refusing()
            .filter_map(|(key, limit)| match count(key) {
                (n, Some(oldest)) if n >= limit => Some(window.saturating_sub(now - oldest)),
                _ => None,
            })
            .max();
        if let Some(wait) = refuse {
            return Verdict::Refuse(wait);
        }
        if count(&keys.email).0 >= EMAIL_FAILURE_CEILING {
            return Verdict::Slow(EMAIL_BACKOFF);
        }
        Verdict::Proceed
    }

    pub(crate) fn record_failure(&self, keys: &LoginKeys) {
        let now = Instant::now();
        let window = self.window;
        let mut state = self.lock();
        if now - state.last_sweep >= SWEEP_EVERY {
            state.failures.retain(|_, seen| {
                prune(seen, now, window);
                !seen.is_empty()
            });
            state.last_sweep = now;
        }
        for key in keys.all() {
            if state.failures.len() >= self.max_keys && !state.failures.contains_key(key) {
                continue;
            }
            let seen = state.failures.entry(key.to_string()).or_default();
            prune(seen, now, window);
            seen.push_back(now);
            while seen.len() > EMAIL_FAILURE_CEILING {
                seen.pop_front();
            }
        }
    }

    /// A correct password clears what this caller ran up on this email; the
    /// address count stays, so one known password cannot reset a guessing
    /// run on other emails.
    pub(crate) fn record_success(&self, keys: &LoginKeys) {
        let mut state = self.lock();
        if let Some(pair) = &keys.pair {
            state.failures.remove(pair);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

fn prune(seen: &mut VecDeque<Instant>, now: Instant, window: Duration) {
    while seen.front().is_some_and(|t| now - *t >= window) {
        seen.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER_AT: &str = "198.51.100.1";
    const STRANGER_AT: &str = "203.0.113.7";

    fn keys(email: &str, address: &str) -> LoginKeys {
        LoginKeys::new(email, address.parse().ok())
    }

    fn fail(guard: &LoginGuard, k: &LoginKeys, times: usize) {
        for _ in 0..times {
            guard.record_failure(k);
        }
    }

    #[test]
    fn a_strangers_failures_never_refuse_the_owner_elsewhere() {
        let guard = LoginGuard::default();
        let stranger = keys("Owner@Example.com", STRANGER_AT);
        fail(&guard, &stranger, PAIR_FAILURE_LIMIT);
        assert!(matches!(guard.verdict(&stranger), Verdict::Refuse(w)
            if w > Duration::from_secs(14 * 60) && w <= FAILURE_WINDOW));
        assert_eq!(
            guard.verdict(&keys("owner@example.com", OWNER_AT)),
            Verdict::Proceed
        );
    }

    #[test]
    fn past_the_email_ceiling_attempts_slow_down_but_are_not_refused() {
        let guard = LoginGuard::default();
        for n in 0..EMAIL_FAILURE_CEILING {
            let from = format!("198.51.{}.{}", 100 + n / 200, n % 200 + 1);
            guard.record_failure(&keys("owner@example.com", &from));
        }
        assert_eq!(
            guard.verdict(&keys("owner@example.com", OWNER_AT)),
            Verdict::Slow(EMAIL_BACKOFF)
        );
    }

    #[test]
    fn an_address_is_refused_after_its_limit_across_emails() {
        let guard = LoginGuard::default();
        for n in 0..ADDRESS_FAILURE_LIMIT {
            guard.record_failure(&keys(&format!("u{n}@example.com"), STRANGER_AT));
        }
        assert!(matches!(
            guard.verdict(&keys("fresh@example.com", STRANGER_AT)),
            Verdict::Refuse(_)
        ));
        assert_eq!(
            guard.verdict(&keys("fresh@example.com", OWNER_AT)),
            Verdict::Proceed
        );
    }

    #[test]
    fn a_proxy_or_unknown_address_is_never_refused() {
        for address in ["10.0.0.5", "127.0.0.1", "unknown"] {
            let guard = LoginGuard::default();
            let k = keys("owner@example.com", address);
            fail(&guard, &k, ADDRESS_FAILURE_LIMIT);
            assert_eq!(guard.verdict(&k), Verdict::Proceed, "{address}");
        }
    }

    #[test]
    fn past_the_key_ceiling_new_keys_are_not_tracked() {
        let guard = LoginGuard::bounded(FAILURE_WINDOW, ClientIpConfig::default(), 3, 1);
        let early = keys("early@example.com", STRANGER_AT);
        guard.record_failure(&early);
        for n in 0..50 {
            guard.record_failure(&keys(&format!("u{n}@example.com"), "unknown"));
        }
        assert_eq!(guard.lock().failures.len(), 3);
        fail(&guard, &early, PAIR_FAILURE_LIMIT);
        assert!(
            matches!(guard.verdict(&early), Verdict::Refuse(_)),
            "keys already tracked keep counting"
        );
    }

    #[tokio::test]
    async fn past_the_pause_bound_an_attempt_skips_the_pause() {
        let guard = std::sync::Arc::new(LoginGuard::bounded(
            FAILURE_WINDOW,
            ClientIpConfig::default(),
            MAX_TRACKED_KEYS,
            1,
        ));
        let waiting = {
            let guard = guard.clone();
            tokio::spawn(async move { guard.pause(Duration::from_millis(200)).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!guard.pause(Duration::from_millis(200)).await);
        assert!(waiting.await.unwrap());
        assert!(
            guard.pause(Duration::from_millis(1)).await,
            "the permit returns"
        );
    }

    #[test]
    fn failures_expire_and_success_clears_the_pair() {
        let guard = LoginGuard::new(Duration::from_millis(30), ClientIpConfig::default());
        let k = keys("owner@example.com", STRANGER_AT);
        fail(&guard, &k, PAIR_FAILURE_LIMIT);
        assert!(matches!(guard.verdict(&k), Verdict::Refuse(_)));
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(guard.verdict(&k), Verdict::Proceed);

        let guard = LoginGuard::default();
        fail(&guard, &k, PAIR_FAILURE_LIMIT);
        guard.record_success(&k);
        assert_eq!(guard.verdict(&k), Verdict::Proceed);
    }
}
