use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use qwea_wire::Provider;

use crate::account_id::AccountId;
use crate::account_status::AccountStatus;
use crate::lease::Lease;
use crate::model_key::ModelKey;
use crate::pick::Pick;
use crate::pool_config::PoolConfig;
use crate::pool_state::{PoolState, Selection};

/// Account scheduler. Cheap to clone; clones share state.
#[derive(Clone, Debug)]
pub struct Pool {
    state: Arc<Mutex<PoolState>>,
    pub(crate) cfg: PoolConfig,
}

impl Pool {
    /// Pool over the given accounts and the provider each one belongs to. Duplicate labels are
    /// ignored.
    #[must_use]
    pub fn new(accounts: Vec<(AccountId, Provider)>, cfg: PoolConfig) -> Self {
        Self {
            state: Arc::new(Mutex::new(PoolState::new(accounts))),
            cfg,
        }
    }

    /// Lock the state. A poisoned mutex is recovered: the state is plain counters and maps,
    /// and panicking here would abort when a `Lease` drops during unwinding.
    pub(crate) fn lock(&self) -> MutexGuard<'_, PoolState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Choose an account of `provider` for `model`. Accounts of another provider are never
    /// considered; when accounts exist but none belongs to `provider` the answer is
    /// [`Pick::NoProvider`].
    ///
    /// A `session` key sticks to its previous account while that account keeps enough
    /// headroom (Anthropic prompt caches are per organization). `exclude` lists accounts
    /// already tried for this request.
    #[must_use]
    pub fn pick(
        &self,
        provider: Provider,
        model: &ModelKey,
        session: Option<u64>,
        exclude: &[AccountId],
        now: Instant,
    ) -> Pick {
        let mut st = self.lock();
        match st.pick(provider, &self.cfg, model, session, exclude, now) {
            Selection::Account { idx, id } => Pick::Ready(Lease {
                id,
                idx,
                pool: self.clone(),
                reported: AtomicBool::new(false),
            }),
            Selection::WaitUntil(t) => Pick::WaitUntil(t),
            Selection::Empty => Pick::Empty,
            Selection::NoProvider => Pick::NoProvider,
        }
    }

    /// Per-account health, in-flight count, headroom and cooldowns.
    #[must_use]
    pub fn status(&self, now: Instant) -> Vec<AccountStatus> {
        self.lock().status(now)
    }
}

#[cfg(test)]
mod test {
    use std::time::{Duration, Instant};

    use jiff::Timestamp;
    use qwea_wire::{Bucket, Provider, RateLimitSnapshot};

    use super::Pool;
    use crate::account_health::AccountHealth;
    use crate::account_id::AccountId;
    use crate::lease::Lease;
    use crate::model_key::ModelKey;
    use crate::outcome::Outcome;
    use crate::pick::Pick;
    use crate::pool_config::PoolConfig;
    use crate::pool_state::MAX_MODELS_PER_ACCOUNT;
    use crate::stored_limits::MAX_DELAY;

    struct Clock {
        t0: Instant,
        w0: Timestamp,
    }

    impl Clock {
        fn new() -> Self {
            Self {
                t0: Instant::now(),
                w0: "2026-10-31T10:00:00Z".parse().expect("timestamp"),
            }
        }
        fn at(&self, secs: u64) -> (Instant, Timestamp) {
            let w = self.w0 + jiff::SignedDuration::from_secs(i64::try_from(secs).expect("secs"));
            (self.t0 + Duration::from_secs(secs), w)
        }
    }

    /// Explicit test config, so retuning `PoolConfig::default` cannot break these tests.
    fn cfg() -> PoolConfig {
        PoolConfig {
            sticky_min_headroom: 0.15,
            inflight_penalty: 0.05,
            default_cooldown: Duration::from_secs(30),
            fault_threshold: 3,
            fault_cooldown: Duration::from_secs(30),
            session_ttl: Duration::from_secs(3600),
            session_capacity: 4096,
        }
    }

    fn pool(labels: &[&str], cfg: PoolConfig) -> Pool {
        let accounts = labels
            .iter()
            .map(|l| (AccountId::new(l), Provider::Anthropic))
            .collect();
        Pool::new(accounts, cfg)
    }

    fn ready(p: Pick) -> Lease {
        match p {
            Pick::Ready(l) => l,
            other => panic!("expected Ready, got {other:?}"),
        }
    }

    /// Snapshot with only a requests bucket: `remaining` of `limit`, resetting at `reset`.
    fn snap(remaining: u64, reset: Timestamp) -> RateLimitSnapshot {
        RateLimitSnapshot {
            requests: Some(Bucket {
                limit: 100,
                remaining,
                reset,
            }),
            ..RateLimitSnapshot::default()
        }
    }

    fn pick(p: &Pool, m: &ModelKey, session: Option<u64>, c: &Clock, secs: u64) -> Pick {
        let now = c.at(secs).0;
        p.pick(Provider::Anthropic, m, session, &[], now)
    }

    /// Pick on `model`, report Success with the given remaining, release the lease.
    fn set_remaining(p: &Pool, c: &Clock, label: &str, model: &ModelKey, remaining: u64) {
        let (now, wall) = c.at(0);
        let l = ready(p.pick(
            Provider::Anthropic,
            model,
            None,
            &p_others(p, label, now),
            now,
        ));
        assert_eq!(l.account().as_str(), label);
        l.report(
            model,
            Outcome::Success {
                limits: Some(snap(remaining, wall + jiff::SignedDuration::from_secs(60))),
            },
            now,
            wall,
        );
    }

    /// Exclusion list holding every account except `label`.
    fn p_others(p: &Pool, label: &str, now: Instant) -> Vec<AccountId> {
        p.status(now)
            .into_iter()
            .map(|s| s.label)
            .filter(|l| l.as_str() != label)
            .collect()
    }

    #[test]
    fn higher_headroom_wins() {
        let c = Clock::new();
        let p = pool(&["a", "b"], cfg());
        let m = ModelKey::new("claude-sonnet-4-5");
        set_remaining(&p, &c, "a", &m, 20);
        set_remaining(&p, &c, "b", &m, 80);
        let l = ready(pick(&p, &m, None, &c, 1));
        assert_eq!(l.account().as_str(), "b");
    }

    #[test]
    fn inflight_penalty_breaks_equal_headroom() {
        let c = Clock::new();
        let p = pool(&["a", "b"], cfg());
        let m = ModelKey::new("claude-sonnet-4-5");
        let first = ready(pick(&p, &m, None, &c, 0));
        assert_eq!(first.account().as_str(), "a", "tie goes to label order");
        let second = ready(pick(&p, &m, None, &c, 0));
        assert_eq!(second.account().as_str(), "b", "a carries inflight penalty");
        let third = ready(pick(&p, &m, None, &c, 0));
        assert_eq!(
            third.account().as_str(),
            "a",
            "equal inflight again, label order"
        );
    }

    #[test]
    fn inflight_penalty_is_exact_score_offset() {
        // a: headroom 0.90, one inflight -> 0.85. b: headroom 0.86 -> wins.
        let c = Clock::new();
        let p = pool(&["a", "b"], cfg());
        let m = ModelKey::new("m");
        set_remaining(&p, &c, "a", &m, 90);
        set_remaining(&p, &c, "b", &m, 86);
        let _held = ready(pick(&p, &m, None, &c, 1));
        let next = ready(pick(&p, &m, None, &c, 1));
        assert_eq!(next.account().as_str(), "b");
    }

    #[test]
    fn session_sticks_while_headroom_ok_and_moves_below_threshold() {
        let c = Clock::new();
        let p = pool(&["a", "b"], cfg());
        let m = ModelKey::new("claude-sonnet-4-5");
        set_remaining(&p, &c, "a", &m, 100);
        set_remaining(&p, &c, "b", &m, 100);
        let first = ready(pick(&p, &m, Some(7), &c, 1));
        assert_eq!(first.account().as_str(), "a");
        let (now, wall) = c.at(1);
        // a drops to exactly 0.15: still sticky although b has more headroom and a has inflight.
        first.report(
            &m,
            Outcome::Success {
                limits: Some(snap(15, wall + jiff::SignedDuration::from_secs(60))),
            },
            now,
            wall,
        );
        let again = ready(pick(&p, &m, Some(7), &c, 2));
        assert_eq!(again.account().as_str(), "a");
        // below 0.15: session moves to b and the mapping follows.
        again.report(
            &m,
            Outcome::Success {
                limits: Some(snap(14, wall + jiff::SignedDuration::from_secs(60))),
            },
            now,
            wall,
        );
        let moved = ready(pick(&p, &m, Some(7), &c, 3));
        assert_eq!(moved.account().as_str(), "b");
        drop(first);
        drop(again);
        // a recovers fully, but the session now belongs to b.
        let (now, wall) = c.at(3);
        let l = ready(p.pick(Provider::Anthropic, &m, None, &p_others(&p, "a", now), now));
        l.report(
            &m,
            Outcome::Success {
                limits: Some(snap(100, wall + jiff::SignedDuration::from_secs(60))),
            },
            now,
            wall,
        );
        drop(l);
        let stay = ready(pick(&p, &m, Some(7), &c, 4));
        assert_eq!(stay.account().as_str(), "b");
    }

    #[test]
    fn session_expires_after_ttl() {
        let c = Clock::new();
        let cfg = PoolConfig {
            session_ttl: Duration::from_secs(10),
            ..cfg()
        };
        let p = pool(&["a", "b"], cfg);
        let m = ModelKey::new("m");
        set_remaining(&p, &c, "a", &m, 50);
        set_remaining(&p, &c, "b", &m, 60);
        let l = ready(pick(&p, &m, Some(1), &c, 1));
        assert_eq!(l.account().as_str(), "b");
        drop(l);
        let (now, wall) = c.at(1);
        let a = ready(p.pick(Provider::Anthropic, &m, None, &p_others(&p, "a", now), now));
        a.report(
            &m,
            Outcome::Success {
                limits: Some(snap(90, wall + jiff::SignedDuration::from_secs(600))),
            },
            now,
            wall,
        );
        drop(a);
        let within = ready(pick(&p, &m, Some(1), &c, 10));
        assert_eq!(within.account().as_str(), "b", "9s idle: still sticky");
        drop(within);
        let expired = ready(pick(&p, &m, Some(1), &c, 30));
        assert_eq!(
            expired.account().as_str(),
            "a",
            "20s idle: mapping expired, best headroom wins"
        );
    }

    #[test]
    fn rate_limit_on_one_model_leaves_other_model_pickable() {
        let c = Clock::new();
        let p = pool(&["a"], cfg());
        let opus = ModelKey::new("claude-opus-4-1-20250805");
        let sonnet = ModelKey::new("claude-sonnet-4-5");
        let l = ready(pick(&p, &opus, None, &c, 0));
        let (now, wall) = c.at(0);
        l.report(
            &opus,
            Outcome::RateLimited {
                retry_after: Some(Duration::from_secs(60)),
                limits: None,
            },
            now,
            wall,
        );
        drop(l);
        match pick(&p, &opus, None, &c, 1) {
            Pick::WaitUntil(t) => assert_eq!(t, c.at(60).0),
            other => panic!("expected WaitUntil, got {other:?}"),
        }
        assert_eq!(
            ready(pick(&p, &sonnet, None, &c, 1)).account().as_str(),
            "a"
        );
        assert_eq!(
            ready(pick(&p, &opus, None, &c, 60)).account().as_str(),
            "a",
            "cooldown over"
        );
    }

    #[test]
    fn rate_limit_without_retry_after_uses_default_cooldown() {
        let c = Clock::new();
        let p = pool(&["a"], cfg());
        let m = ModelKey::new("m");
        let l = ready(pick(&p, &m, None, &c, 0));
        let (now, wall) = c.at(0);
        l.report(
            &m,
            Outcome::RateLimited {
                retry_after: None,
                limits: None,
            },
            now,
            wall,
        );
        drop(l);
        match pick(&p, &m, None, &c, 5) {
            Pick::WaitUntil(t) => assert_eq!(t, c.at(30).0),
            other => panic!("expected WaitUntil, got {other:?}"),
        }
    }

    #[test]
    fn spend_cap_blocks_all_models_and_recovers() {
        let c = Clock::new();
        let p = pool(&["a"], cfg());
        let m1 = ModelKey::new("m1");
        let m2 = ModelKey::new("m2");
        let l = ready(pick(&p, &m1, None, &c, 0));
        let (now, wall) = c.at(0);
        l.report(
            &m1,
            Outcome::SpendCapped {
                retry_in: Duration::from_secs(3600),
            },
            now,
            wall,
        );
        drop(l);
        for m in [&m1, &m2] {
            match pick(&p, m, None, &c, 10) {
                Pick::WaitUntil(t) => assert_eq!(t, c.at(3600).0),
                other => panic!("expected WaitUntil, got {other:?}"),
            }
        }
        let now = c.at(100).0;
        assert!(
            matches!(p.status(now)[0].health, AccountHealth::SpendCapped { retry_in } if retry_in == Duration::from_secs(3500))
        );
        assert_eq!(ready(pick(&p, &m2, None, &c, 3600)).account().as_str(), "a");
        let now = c.at(3600).0;
        assert_eq!(p.status(now)[0].health, AccountHealth::Active);
    }

    #[test]
    fn three_server_faults_trigger_fault_cooldown_and_success_resets_counter() {
        let c = Clock::new();
        let p = pool(&["a", "b"], cfg());
        let m = ModelKey::new("m");
        let (now, wall) = c.at(0);
        let fault = |p: &Pool| {
            let l = ready(p.pick(Provider::Anthropic, &m, None, &p_others(p, "a", now), now));
            assert_eq!(l.account().as_str(), "a");
            l.report(&m, Outcome::ServerFault, now, wall);
        };
        fault(&p);
        fault(&p);
        // Success in between resets the counter.
        let l = ready(p.pick(Provider::Anthropic, &m, None, &p_others(&p, "a", now), now));
        l.report(&m, Outcome::Success { limits: None }, now, wall);
        drop(l);
        fault(&p);
        fault(&p);
        assert!(
            p.status(now)[0].fault_cooldown.is_none(),
            "only two faults since success"
        );
        fault(&p);
        assert_eq!(
            p.status(now)[0].fault_cooldown,
            Some(Duration::from_secs(30))
        );
        assert_eq!(ready(pick(&p, &m, None, &c, 1)).account().as_str(), "b");
        let both = [AccountId::new("b")];
        let n1 = c.at(1).0;
        match p.pick(Provider::Anthropic, &m, None, &both, n1) {
            Pick::WaitUntil(t) => assert_eq!(t, c.at(30).0),
            other => panic!("expected WaitUntil, got {other:?}"),
        }
        assert_eq!(ready(pick(&p, &m, None, &c, 30)).account().as_str(), "a");
        // The counter restarted at the trip, so the threshold re-trips after the cooldown.
        let (now, wall) = c.at(30);
        for _ in 0..3 {
            ready(p.pick(Provider::Anthropic, &m, None, &p_others(&p, "a", now), now)).report(
                &m,
                Outcome::ServerFault,
                now,
                wall,
            );
        }
        assert_eq!(
            p.status(now)[0].fault_cooldown,
            Some(Duration::from_secs(30))
        );
    }

    #[test]
    fn all_cooling_waits_for_earliest_and_ignores_invalid() {
        let c = Clock::new();
        let p = pool(&["a", "b", "c"], cfg());
        let m = ModelKey::new("m");
        let (now, wall) = c.at(0);
        let others = |l: &str| p_others(&p, l, now);
        ready(p.pick(Provider::Anthropic, &m, None, &others("a"), now)).report(
            &m,
            Outcome::RateLimited {
                retry_after: Some(Duration::from_secs(50)),
                limits: None,
            },
            now,
            wall,
        );
        ready(p.pick(Provider::Anthropic, &m, None, &others("b"), now)).report(
            &m,
            Outcome::RateLimited {
                retry_after: Some(Duration::from_secs(20)),
                limits: None,
            },
            now,
            wall,
        );
        ready(p.pick(Provider::Anthropic, &m, None, &others("c"), now)).report(
            &m,
            Outcome::Invalid,
            now,
            wall,
        );
        match pick(&p, &m, None, &c, 1) {
            Pick::WaitUntil(t) => assert_eq!(t, c.at(20).0, "invalid c never counts as a recovery"),
            other => panic!("expected WaitUntil, got {other:?}"),
        }
        // Excluding b leaves only a's recovery.
        let n1 = c.at(1).0;
        match p.pick(Provider::Anthropic, &m, None, &[AccountId::new("b")], n1) {
            Pick::WaitUntil(t) => assert_eq!(t, c.at(50).0),
            other => panic!("expected WaitUntil, got {other:?}"),
        }
    }

    #[test]
    fn all_invalid_or_no_accounts_is_empty() {
        let c = Clock::new();
        let m = ModelKey::new("m");
        let p = pool(&["a", "b"], cfg());
        let (now, wall) = c.at(0);
        for label in ["a", "b"] {
            ready(p.pick(
                Provider::Anthropic,
                &m,
                None,
                &p_others(&p, label, now),
                now,
            ))
            .report(&m, Outcome::Invalid, now, wall);
        }
        assert!(matches!(pick(&p, &m, None, &c, 1), Pick::Empty));
        assert_eq!(p.status(now)[0].health, AccountHealth::Invalid);
        assert!(matches!(
            pick(&pool(&[], cfg()), &m, None, &c, 0),
            Pick::Empty
        ));
        // Everything excluded and nothing cooling is Empty too.
        let q = pool(&["a"], cfg());
        assert!(matches!(
            q.pick(Provider::Anthropic, &m, None, &[AccountId::new("a")], now),
            Pick::Empty
        ));
    }

    #[test]
    fn overloaded_and_neutral_change_no_health() {
        let c = Clock::new();
        let p = pool(&["a"], cfg());
        let m = ModelKey::new("m");
        let (now, wall) = c.at(0);
        set_remaining(&p, &c, "a", &m, 50);
        ready(p.pick(Provider::Anthropic, &m, None, &[], now)).report(
            &m,
            Outcome::Overloaded,
            now,
            wall,
        );
        ready(p.pick(Provider::Anthropic, &m, None, &[], now)).report(
            &m,
            Outcome::Neutral {
                limits: Some(snap(10, wall + jiff::SignedDuration::from_secs(60))),
            },
            now,
            wall,
        );
        let st = &p.status(now)[0];
        assert_eq!(st.health, AccountHealth::Active);
        assert!(st.models[0].cooldown.is_none());
        assert!(
            (st.models[0].headroom - 0.10).abs() < 1e-9,
            "neutral refreshes limits of a known model"
        );
    }

    #[test]
    fn dropping_lease_restores_inflight_without_report() {
        let c = Clock::new();
        let p = pool(&["a"], cfg());
        let m = ModelKey::new("m");
        let l1 = ready(pick(&p, &m, None, &c, 0));
        let l2 = ready(pick(&p, &m, None, &c, 0));
        let now = c.at(0).0;
        assert_eq!(p.status(now)[0].inflight, 2);
        drop(l1);
        assert_eq!(p.status(now)[0].inflight, 1);
        drop(l2);
        assert_eq!(p.status(now)[0].inflight, 0);
    }

    #[test]
    fn expired_reset_bucket_counts_as_full_headroom() {
        let c = Clock::new();
        let p = pool(&["a", "b"], cfg());
        let m = ModelKey::new("m");
        let (now, wall) = c.at(0);
        // a: empty bucket resetting in 30s. b: 50% resetting in 600s.
        let la = ready(p.pick(Provider::Anthropic, &m, None, &p_others(&p, "a", now), now));
        la.report(
            &m,
            Outcome::Success {
                limits: Some(snap(0, wall + jiff::SignedDuration::from_secs(30))),
            },
            now,
            wall,
        );
        let lb = ready(p.pick(Provider::Anthropic, &m, None, &p_others(&p, "b", now), now));
        lb.report(
            &m,
            Outcome::Success {
                limits: Some(snap(50, wall + jiff::SignedDuration::from_secs(600))),
            },
            now,
            wall,
        );
        drop((la, lb));
        assert_eq!(ready(pick(&p, &m, None, &c, 29)).account().as_str(), "b");
        let n = c.at(29).0;
        assert!(p.status(n)[0].models[0].headroom.abs() < 1e-9);
        let n = c.at(30).0;
        assert!((p.status(n)[0].models[0].headroom - 1.0).abs() < 1e-9);
        assert_eq!(ready(pick(&p, &m, None, &c, 30)).account().as_str(), "a");
    }

    #[test]
    fn headroom_is_min_over_buckets() {
        let c = Clock::new();
        let p = pool(&["a"], cfg());
        let m = ModelKey::new("m");
        let (now, wall) = c.at(0);
        let reset = wall + jiff::SignedDuration::from_secs(60);
        let b = |remaining| {
            Some(Bucket {
                limit: 1000,
                remaining,
                reset,
            })
        };
        let l = ready(p.pick(Provider::Anthropic, &m, None, &[], now));
        l.report(
            &m,
            Outcome::Success {
                limits: Some(RateLimitSnapshot {
                    requests: b(900),
                    input_tokens: b(250),
                    output_tokens: b(700),
                }),
            },
            now,
            wall,
        );
        drop(l);
        assert!((p.status(now)[0].models[0].headroom - 0.25).abs() < 1e-9);
    }

    #[test]
    fn past_reset_timestamp_is_treated_as_already_reset() {
        let c = Clock::new();
        let p = pool(&["a"], cfg());
        let m = ModelKey::new("m");
        let (now, wall) = c.at(10);
        let l = ready(p.pick(Provider::Anthropic, &m, None, &[], now));
        l.report(
            &m,
            Outcome::Success {
                limits: Some(snap(0, c.w0)),
            },
            now,
            wall,
        );
        drop(l);
        assert!((p.status(now)[0].models[0].headroom - 1.0).abs() < 1e-9);
    }

    #[test]
    fn session_table_never_exceeds_capacity_and_evicts_oldest() {
        let c = Clock::new();
        let cfg = PoolConfig {
            session_capacity: 3,
            ..cfg()
        };
        let p = pool(&["a"], cfg);
        let m = ModelKey::new("m");
        for key in 0..10u64 {
            drop(ready(pick(&p, &m, Some(key), &c, key)));
            assert!(p.lock().session_len() <= 3);
        }
        assert_eq!(p.lock().session_len(), 3);
        // Oldest (keys 0..7) were evicted; refreshing key 7 must not evict anything.
        drop(ready(pick(&p, &m, Some(7), &c, 20)));
        assert_eq!(p.lock().session_len(), 3);
    }

    #[test]
    fn duplicate_labels_are_ignored() {
        let c = Clock::new();
        let p = pool(&["a", "a"], cfg());
        let now = c.at(0).0;
        assert_eq!(p.status(now).len(), 1);
    }

    #[test]
    fn poisoned_mutex_is_recovered() {
        let c = Clock::new();
        let p = pool(&["a"], cfg());
        let m = ModelKey::new("m");
        let l = ready(pick(&p, &m, None, &c, 0));
        let p2 = p.clone();
        let res = std::thread::spawn(move || {
            let _guard = p2.lock();
            panic!("poison the pool mutex");
        })
        .join();
        assert!(res.is_err());
        drop(l);
        let now = c.at(0).0;
        assert_eq!(p.status(now)[0].inflight, 0);
    }

    #[test]
    fn delays_are_capped_but_cover_a_full_month() {
        let c = Clock::new();
        let p = pool(&["a", "b"], cfg());
        let m = ModelKey::new("m");
        let (now, wall) = c.at(0);
        let month = Duration::from_secs(31 * 24 * 3600);
        ready(p.pick(Provider::Anthropic, &m, None, &p_others(&p, "a", now), now)).report(
            &m,
            Outcome::SpendCapped { retry_in: month },
            now,
            wall,
        );
        ready(p.pick(Provider::Anthropic, &m, None, &p_others(&p, "b", now), now)).report(
            &m,
            Outcome::RateLimited {
                retry_after: Some(Duration::from_secs(u64::MAX / 2)),
                limits: None,
            },
            now,
            wall,
        );
        let st = p.status(now);
        assert_eq!(st[0].health, AccountHealth::SpendCapped { retry_in: month });
        assert_eq!(st[1].models[0].cooldown, Some(MAX_DELAY));
    }

    #[test]
    fn partial_or_empty_snapshot_keeps_known_buckets() {
        let c = Clock::new();
        let p = pool(&["a"], cfg());
        let m = ModelKey::new("m");
        let (now, wall) = c.at(0);
        let reset = wall + jiff::SignedDuration::from_secs(60);
        let b = |remaining| {
            Some(Bucket {
                limit: 100,
                remaining,
                reset,
            })
        };
        let report = |limits| {
            ready(p.pick(Provider::Anthropic, &m, None, &[], now)).report(
                &m,
                Outcome::Success {
                    limits: Some(limits),
                },
                now,
                wall,
            );
        };
        report(RateLimitSnapshot {
            requests: b(80),
            input_tokens: b(20),
            output_tokens: None,
        });
        report(RateLimitSnapshot::default());
        let headroom = || p.status(now)[0].models[0].headroom;
        assert!(
            (headroom() - 0.20).abs() < 1e-9,
            "empty snapshot is a no-op"
        );
        report(RateLimitSnapshot {
            requests: b(50),
            ..RateLimitSnapshot::default()
        });
        assert!(
            (headroom() - 0.20).abs() < 1e-9,
            "input bucket survives a requests-only snapshot"
        );
        report(RateLimitSnapshot {
            input_tokens: b(90),
            ..RateLimitSnapshot::default()
        });
        assert!(
            (headroom() - 0.50).abs() < 1e-9,
            "requests bucket was updated"
        );
    }

    #[test]
    fn late_success_keeps_rate_limit_cooldown() {
        let c = Clock::new();
        let p = pool(&["a"], cfg());
        let m = ModelKey::new("m");
        let (now, wall) = c.at(0);
        let early = ready(p.pick(Provider::Anthropic, &m, None, &[], now));
        let late = ready(p.pick(Provider::Anthropic, &m, None, &[], now));
        late.report(
            &m,
            Outcome::RateLimited {
                retry_after: Some(Duration::from_secs(60)),
                limits: None,
            },
            now,
            wall,
        );
        early.report(&m, Outcome::Success { limits: None }, now, wall);
        assert_eq!(
            p.status(now)[0].models[0].cooldown,
            Some(Duration::from_secs(60))
        );
    }

    #[test]
    fn shorter_retry_after_does_not_shorten_cooldown() {
        let c = Clock::new();
        let p = pool(&["a"], cfg());
        let m = ModelKey::new("m");
        let (now, wall) = c.at(0);
        let leases = [
            ready(p.pick(Provider::Anthropic, &m, None, &[], now)),
            ready(p.pick(Provider::Anthropic, &m, None, &[], now)),
        ];
        for (l, secs) in leases.iter().zip([60, 10]) {
            l.report(
                &m,
                Outcome::RateLimited {
                    retry_after: Some(Duration::from_secs(secs)),
                    limits: None,
                },
                now,
                wall,
            );
        }
        assert_eq!(
            p.status(now)[0].models[0].cooldown,
            Some(Duration::from_secs(60))
        );
    }

    #[test]
    fn spend_cap_keeps_the_later_lift_and_never_overrides_invalid() {
        let c = Clock::new();
        let p = pool(&["a", "b"], cfg());
        let m = ModelKey::new("m");
        let (now, wall) = c.at(0);
        let cap = |l: &Lease, secs| {
            l.report(
                &m,
                Outcome::SpendCapped {
                    retry_in: Duration::from_secs(secs),
                },
                now,
                wall,
            );
        };
        let first = ready(p.pick(Provider::Anthropic, &m, None, &p_others(&p, "a", now), now));
        let second = ready(p.pick(Provider::Anthropic, &m, None, &p_others(&p, "a", now), now));
        cap(&first, 3600);
        cap(&second, 60);
        assert_eq!(
            p.status(now)[0].health,
            AccountHealth::SpendCapped {
                retry_in: Duration::from_secs(3600)
            }
        );
        let late = ready(p.pick(Provider::Anthropic, &m, None, &p_others(&p, "b", now), now));
        ready(p.pick(Provider::Anthropic, &m, None, &p_others(&p, "b", now), now)).report(
            &m,
            Outcome::Invalid,
            now,
            wall,
        );
        cap(&late, 60);
        assert_eq!(p.status(now)[1].health, AccountHealth::Invalid);
    }

    #[test]
    fn neutral_on_unknown_model_adds_no_entry() {
        let c = Clock::new();
        let p = pool(&["a"], cfg());
        let (now, wall) = c.at(0);
        for i in 0..100 {
            let bogus = ModelKey::new(&format!("bogus-{i}"));
            ready(p.pick(Provider::Anthropic, &bogus, None, &[], now)).report(
                &bogus,
                Outcome::Neutral {
                    limits: Some(snap(10, wall + jiff::SignedDuration::from_secs(60))),
                },
                now,
                wall,
            );
        }
        assert!(p.status(now)[0].models.is_empty());
    }

    #[test]
    fn model_map_is_capped_and_evicts_the_stalest() {
        let c = Clock::new();
        let p = pool(&["a"], cfg());
        for i in 0..=MAX_MODELS_PER_ACCOUNT as u64 {
            let (now, wall) = c.at(i);
            let m = ModelKey::new(&format!("m{i}"));
            ready(p.pick(Provider::Anthropic, &m, None, &[], now)).report(
                &m,
                Outcome::RateLimited {
                    retry_after: None,
                    limits: None,
                },
                now,
                wall,
            );
        }
        let models = p.status(c.at(0).0)[0].models.clone();
        assert_eq!(models.len(), MAX_MODELS_PER_ACCOUNT);
        assert!(
            models.iter().all(|s| s.model.as_str() != "m0"),
            "m0 was stalest"
        );
    }

    #[test]
    fn full_session_table_drops_expired_mappings_first() {
        let c = Clock::new();
        let p = pool(
            &["a"],
            PoolConfig {
                session_capacity: 3,
                session_ttl: Duration::from_secs(10),
                ..cfg()
            },
        );
        let m = ModelKey::new("m");
        for key in 0..3u64 {
            drop(ready(pick(&p, &m, Some(key), &c, key)));
        }
        drop(ready(pick(&p, &m, Some(3), &c, 20)));
        assert_eq!(
            p.lock().session_len(),
            1,
            "all three expired, only key 3 left"
        );
    }

    #[test]
    fn zero_session_capacity_keeps_no_mappings() {
        let c = Clock::new();
        let p = pool(
            &["a", "b"],
            PoolConfig {
                session_capacity: 0,
                ..cfg()
            },
        );
        let m = ModelKey::new("m");
        let first = ready(pick(&p, &m, Some(1), &c, 0));
        assert_eq!(first.account().as_str(), "a");
        assert_eq!(p.lock().session_len(), 0);
        let second = ready(pick(&p, &m, Some(1), &c, 0));
        assert_eq!(
            second.account().as_str(),
            "b",
            "no stickiness without a table"
        );
    }

    #[test]
    fn lease_counts_only_its_first_report() {
        let c = Clock::new();
        let p = pool(
            &["a"],
            PoolConfig {
                fault_threshold: 2,
                ..cfg()
            },
        );
        let m = ModelKey::new("m");
        let (now, wall) = c.at(0);
        let l = ready(p.pick(Provider::Anthropic, &m, None, &[], now));
        l.report(&m, Outcome::ServerFault, now, wall);
        l.report(&m, Outcome::ServerFault, now, wall);
        assert!(p.status(now)[0].fault_cooldown.is_none());
    }

    #[test]
    fn session_expires_exactly_at_ttl() {
        let c = Clock::new();
        let p = pool(
            &["a", "b"],
            PoolConfig {
                session_ttl: Duration::from_secs(10),
                ..cfg()
            },
        );
        let m = ModelKey::new("m");
        set_remaining(&p, &c, "a", &m, 50);
        set_remaining(&p, &c, "b", &m, 60);
        drop(ready(pick(&p, &m, Some(1), &c, 0)));
        set_remaining(&p, &c, "a", &m, 90);
        let still = ready(pick(&p, &m, Some(1), &c, 9));
        assert_eq!(still.account().as_str(), "b", "9s idle: sticky");
        drop(still);
        let expired = ready(pick(&p, &m, Some(1), &c, 19));
        assert_eq!(expired.account().as_str(), "a", "exactly ttl idle: expired");
    }

    #[test]
    fn zero_limit_bucket_counts_as_unknown() {
        let c = Clock::new();
        let p = pool(&["a"], cfg());
        let m = ModelKey::new("m");
        let (now, wall) = c.at(0);
        let reset = wall + jiff::SignedDuration::from_secs(60);
        ready(p.pick(Provider::Anthropic, &m, None, &[], now)).report(
            &m,
            Outcome::Success {
                limits: Some(RateLimitSnapshot {
                    requests: Some(Bucket {
                        limit: 0,
                        remaining: 0,
                        reset,
                    }),
                    input_tokens: Some(Bucket {
                        limit: 100,
                        remaining: 40,
                        reset,
                    }),
                    output_tokens: None,
                }),
            },
            now,
            wall,
        );
        assert!((p.status(now)[0].models[0].headroom - 0.40).abs() < 1e-9);
    }

    #[test]
    fn pick_only_considers_accounts_of_the_requested_provider() {
        let c = Clock::new();
        let (now, _) = c.at(0);
        let m = ModelKey::new("gpt-x");
        let p = Pool::new(
            vec![
                (AccountId::new("a"), Provider::Anthropic),
                (AccountId::new("o"), Provider::OpenAi),
            ],
            cfg(),
        );
        let l = ready(p.pick(Provider::OpenAi, &m, None, &[], now));
        assert_eq!(l.account().as_str(), "o");
        let l2 = ready(p.pick(Provider::Anthropic, &m, None, &[], now));
        assert_eq!(l2.account().as_str(), "a");
        // Excluding the only account of a provider is `Empty`, not `NoProvider`.
        assert!(matches!(
            p.pick(Provider::OpenAi, &m, None, &[AccountId::new("o")], now),
            Pick::Empty
        ));
    }

    #[test]
    fn no_account_of_the_provider_is_no_provider() {
        let c = Clock::new();
        let (now, _) = c.at(0);
        let m = ModelKey::new("gpt-x");
        let p = pool(&["a"], cfg());
        assert!(matches!(
            p.pick(Provider::OpenAi, &m, None, &[], now),
            Pick::NoProvider
        ));
        // No accounts at all stays `Empty`.
        assert!(matches!(
            pool(&[], cfg()).pick(Provider::OpenAi, &m, None, &[], now),
            Pick::Empty
        ));
    }
}
