use std::collections::HashMap;
use std::time::Instant;

use jiff::Timestamp;
use qwea_wire::{Provider, RateLimitSnapshot};

use crate::account_health::AccountHealth;
use crate::account_id::AccountId;
use crate::account_status::AccountStatus;
use crate::model_key::ModelKey;
use crate::model_status::ModelStatus;
use crate::outcome::Outcome;
use crate::pool_config::PoolConfig;
use crate::stored_limits::{StoredLimits, after};

/// Models tracked per account. The key comes from the client request, so the map is capped:
/// inserting past the cap evicts the least recently reported model. Far above the number of
/// real Anthropic models, so it only bites on junk model names.
pub(crate) const MAX_MODELS_PER_ACCOUNT: usize = 64;

/// `None` for a missing or header-less snapshot, which carries nothing to store.
fn known(limits: Option<RateLimitSnapshot>) -> Option<RateLimitSnapshot> {
    limits.filter(|l| *l != RateLimitSnapshot::default())
}

#[derive(Clone, Copy, Debug)]
enum Health {
    Active,
    SpendCapped { until: Instant },
    Invalid,
}

#[derive(Debug, Default)]
struct ModelState {
    limits: StoredLimits,
    cooldown_until: Option<Instant>,
    /// Last report that touched this entry; drives eviction.
    reported_at: Option<Instant>,
}

impl ModelState {
    fn cooldown(&self, now: Instant) -> Option<Instant> {
        self.cooldown_until.filter(|t| *t > now)
    }

    fn headroom(&self, now: Instant) -> f64 {
        self.limits.headroom(now)
    }
}

#[derive(Debug)]
struct AccountState {
    provider: Provider,
    id: AccountId,
    health: Health,
    inflight: u32,
    consecutive_faults: u32,
    fault_until: Option<Instant>,
    models: HashMap<ModelKey, ModelState>,
}

impl AccountState {
    /// Instant at which every blocker on this account for `m` (its state for the requested
    /// model) has lifted; `None` when it is usable now. Callers must exclude `Invalid`.
    fn blocked_until(&self, m: Option<&ModelState>, now: Instant) -> Option<Instant> {
        let spend = match self.health {
            Health::SpendCapped { until } if until > now => Some(until),
            _ => None,
        };
        let fault = self.fault_until.filter(|t| *t > now);
        let cooldown = m.and_then(|m| m.cooldown(now));
        [spend, fault, cooldown].into_iter().flatten().max()
    }

    /// Entry for `model`, created if missing, evicting the stalest entry when at the cap.
    fn model_entry(&mut self, model: &ModelKey, now: Instant) -> &mut ModelState {
        if !self.models.contains_key(model) && self.models.len() >= MAX_MODELS_PER_ACCOUNT {
            let stalest = self
                .models
                .iter()
                .min_by_key(|(_, m)| m.reported_at)
                .map(|(k, _)| k.clone());
            if let Some(k) = stalest {
                self.models.remove(&k);
            }
        }
        let m = self.models.entry(model.clone()).or_default();
        m.reported_at = Some(now);
        m
    }
}

#[derive(Debug)]
struct Session {
    account: usize,
    last_seen: Instant,
}

/// Outcome of the selection step, before inflight bookkeeping.
pub(crate) enum Selection {
    Account {
        idx: usize,
        id: AccountId,
    },
    WaitUntil(Instant),
    Empty,
    /// Accounts exist, but none of the requested provider.
    NoProvider,
}

#[derive(Debug)]
pub(crate) struct PoolState {
    accounts: Vec<AccountState>,
    sessions: HashMap<u64, Session>,
}

impl PoolState {
    pub(crate) fn new(ids: Vec<(AccountId, Provider)>) -> Self {
        let mut accounts: Vec<AccountState> = Vec::with_capacity(ids.len());
        for (id, provider) in ids {
            if accounts.iter().any(|a| a.id == id) {
                tracing::warn!(account = %id, "duplicate account label ignored");
                continue;
            }
            accounts.push(AccountState {
                provider,
                id,
                health: Health::Active,
                inflight: 0,
                consecutive_faults: 0,
                fault_until: None,
                models: HashMap::new(),
            });
        }
        Self {
            accounts,
            sessions: HashMap::new(),
        }
    }

    pub(crate) fn release(&mut self, idx: usize) {
        if let Some(a) = self.accounts.get_mut(idx) {
            a.inflight = a.inflight.saturating_sub(1);
        }
    }

    #[cfg(test)]
    pub(crate) fn session_len(&self) -> usize {
        self.sessions.len()
    }

    /// Choose an account and count it in flight.
    pub(crate) fn pick(
        &mut self,
        provider: Provider,
        cfg: &PoolConfig,
        model: &ModelKey,
        session: Option<u64>,
        exclude: &[AccountId],
        now: Instant,
    ) -> Selection {
        for a in &mut self.accounts {
            if matches!(a.health, Health::SpendCapped { until } if until <= now) {
                a.health = Health::Active;
            }
        }

        let sticky_idx = session.and_then(|key| {
            let s = self.sessions.get(&key)?;
            if now.saturating_duration_since(s.last_seen) >= cfg.session_ttl {
                self.sessions.remove(&key);
                return None;
            }
            Some(s.account)
        });

        // One pass, one model lookup per account, no allocation: the lock is global.
        let mut sticky = None;
        let mut best: Option<(usize, f64)> = None;
        let mut soonest: Option<Instant> = None;
        let mut serves = false;
        for (i, a) in self.accounts.iter().enumerate() {
            if a.provider != provider {
                continue;
            }
            serves = true;
            if matches!(a.health, Health::Invalid) || exclude.contains(&a.id) {
                continue;
            }
            let m = a.models.get(model);
            if let Some(t) = a.blocked_until(m, now) {
                soonest = Some(soonest.map_or(t, |s| s.min(t)));
                continue;
            }
            let headroom = m.map_or(1.0, |m| m.headroom(now));
            if sticky_idx == Some(i) && headroom >= cfg.sticky_min_headroom {
                sticky = Some(i);
            }
            let score = headroom - cfg.inflight_penalty * f64::from(a.inflight);
            let better = best.is_none_or(|(b, best_score)| {
                let b = &self.accounts[b];
                score
                    .total_cmp(&best_score)
                    .reverse()
                    .then(a.inflight.cmp(&b.inflight))
                    .then_with(|| a.id.cmp(&b.id))
                    .is_lt()
            });
            if better {
                best = Some((i, score));
            }
        }

        let Some(chosen) = sticky.or(best.map(|(i, _)| i)) else {
            return match soonest {
                Some(t) => Selection::WaitUntil(t),
                // A pool with no account at all stays `Empty` (503), as before providers.
                None if serves || self.accounts.is_empty() => Selection::Empty,
                None => Selection::NoProvider,
            };
        };
        if let Some(key) = session {
            self.touch_session(cfg, key, chosen, now);
        }
        let a = &mut self.accounts[chosen];
        a.inflight += 1;
        Selection::Account {
            idx: chosen,
            id: a.id.clone(),
        }
    }

    fn touch_session(&mut self, cfg: &PoolConfig, key: u64, account: usize, now: Instant) {
        if cfg.session_capacity == 0 {
            return;
        }
        if !self.sessions.contains_key(&key) && self.sessions.len() >= cfg.session_capacity {
            // One pass drops every expired mapping, so the oldest-entry scan below only runs
            // while the table is full of live sessions.
            self.sessions
                .retain(|_, s| now.saturating_duration_since(s.last_seen) < cfg.session_ttl);
        }
        if !self.sessions.contains_key(&key) && self.sessions.len() >= cfg.session_capacity {
            let oldest = self
                .sessions
                .iter()
                .min_by_key(|(_, s)| s.last_seen)
                .map(|(k, _)| *k);
            if let Some(k) = oldest {
                self.sessions.remove(&k);
            }
        }
        self.sessions.insert(
            key,
            Session {
                account,
                last_seen: now,
            },
        );
    }

    pub(crate) fn report(
        &mut self,
        cfg: &PoolConfig,
        idx: usize,
        model: &ModelKey,
        outcome: Outcome,
        now: Instant,
        wall: Timestamp,
    ) {
        let Some(a) = self.accounts.get_mut(idx) else {
            return;
        };
        match outcome {
            Outcome::Success { limits } => {
                a.consecutive_faults = 0;
                // Keep any cooldown: a sibling lease may have hit a 429 after this one started.
                if let Some(l) = known(limits) {
                    a.model_entry(model, now).limits.merge(&l, now, wall);
                }
            }
            Outcome::RateLimited {
                retry_after,
                limits,
            } => {
                let wait = retry_after.unwrap_or(cfg.default_cooldown);
                let m = a.model_entry(model, now);
                if let Some(l) = known(limits) {
                    m.limits.merge(&l, now, wall);
                }
                // Out-of-order reports never shorten a cooldown.
                m.cooldown_until = m.cooldown_until.max(Some(after(now, wait)));
                tracing::debug!(account = %a.id, %model, ?wait, "rate limited");
            }
            Outcome::SpendCapped { retry_in } => {
                let until = after(now, retry_in);
                a.health = match a.health {
                    // Only an operator lifts Invalid; a late report must not make it auto-recover.
                    Health::Invalid => return,
                    Health::SpendCapped { until: old } => Health::SpendCapped {
                        until: old.max(until),
                    },
                    Health::Active => Health::SpendCapped { until },
                };
                tracing::warn!(account = %a.id, ?retry_in, "account spend capped");
            }
            Outcome::Invalid => {
                a.health = Health::Invalid;
                tracing::warn!(account = %a.id, "account credentials rejected");
            }
            Outcome::ServerFault => {
                a.consecutive_faults += 1;
                if a.consecutive_faults >= cfg.fault_threshold {
                    a.consecutive_faults = 0;
                    a.fault_until = Some(after(now, cfg.fault_cooldown));
                    tracing::warn!(account = %a.id, "repeated server faults, account cooling down");
                }
            }
            Outcome::Overloaded => {}
            // A 4xx may name a model that does not exist: refresh known models, never add one.
            Outcome::Neutral { limits } => {
                if let (Some(l), Some(m)) = (known(limits), a.models.get_mut(model)) {
                    m.limits.merge(&l, now, wall);
                    m.reported_at = Some(now);
                }
            }
        }
    }

    pub(crate) fn status(&self, now: Instant) -> Vec<AccountStatus> {
        let remaining = |t: Instant| t.saturating_duration_since(now);
        self.accounts
            .iter()
            .map(|a| {
                let mut models: Vec<ModelStatus> = a
                    .models
                    .iter()
                    .map(|(k, m)| ModelStatus {
                        model: k.clone(),
                        headroom: m.headroom(now),
                        cooldown: m.cooldown(now).map(remaining),
                    })
                    .collect();
                models.sort_by(|x, y| x.model.cmp(&y.model));
                AccountStatus {
                    label: a.id.clone(),
                    provider: a.provider,
                    health: match a.health {
                        Health::SpendCapped { until } if until > now => {
                            AccountHealth::SpendCapped {
                                retry_in: remaining(until),
                            }
                        }
                        Health::Invalid => AccountHealth::Invalid,
                        _ => AccountHealth::Active,
                    },
                    inflight: a.inflight,
                    fault_cooldown: a.fault_until.filter(|t| *t > now).map(remaining),
                    models,
                }
            })
            .collect()
    }
}
