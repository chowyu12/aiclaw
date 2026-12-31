use super::{TokenUsage, Tokens, ToolCall};
use serde::Deserialize;
use serde_json::Value;
use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};

#[derive(Default, Deserialize, Clone, Copy)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Budget {
    tokens: Option<u64>,
    pub(super) seconds: Option<u64>,
    cost_usd: Option<f64>,
    usd_per_million: Option<f64>,
}

pub(super) fn sample_limit(external: bool, scheduled: bool) -> Option<u64> {
    if external {
        Some(super::EXTERNAL_MAX_SAMPLES)
    } else {
        scheduled.then_some(super::SCHEDULED_TOOL_ROUNDS + 1)
    }
}

fn total(used: Tokens) -> u64 {
    used.total_tokens
        .max(used.input_tokens.saturating_add(used.output_tokens))
        .max(0) as u64
}

impl Budget {
    pub(super) fn enabled(self) -> bool {
        self.tokens.is_some() || self.seconds.is_some() || self.cost_usd.is_some()
    }

    pub(super) fn remaining(self, used: Tokens, elapsed: u64, goal: Option<Value>) -> Value {
        let mut remaining = goal.unwrap_or(Value::Null);
        let used = total(used);
        if let Some(limit) = self.tokens {
            let left = limit.saturating_sub(used);
            remaining["tokens"] = left
                .min(remaining["tokens"].as_u64().unwrap_or(left))
                .into();
        }
        if let Some(seconds) = self.seconds {
            let left = (seconds * 1000).saturating_sub(elapsed);
            remaining["timeMs"] = left
                .min(remaining["timeMs"].as_u64().unwrap_or(left))
                .into();
        }
        if let (Some(limit), Some(rate)) = (self.cost_usd, self.usd_per_million) {
            remaining["estimatedUsd"] = (limit - used as f64 * rate / 1_000_000.0).max(0.0).into();
        }
        remaining
    }

    pub(super) fn validate(self) -> Result<(), &'static str> {
        if self.tokens == Some(0)
            || self.seconds == Some(0)
            || self.seconds.is_some_and(|n| n > 31_536_000)
            || self.cost_usd.is_some() != self.usd_per_million.is_some()
            || [self.cost_usd, self.usd_per_million]
                .into_iter()
                .flatten()
                .any(|v| !v.is_finite() || v <= 0.0)
        {
            return Err("预算须为正数，时间最多一年，费用和每百万 Token 单价须同时填写");
        }
        Ok(())
    }

    pub(super) fn check(self, used: Tokens, sample: Option<TokenUsage>) -> Option<&'static str> {
        if self.tokens.is_none() && self.cost_usd.is_none() {
            return None;
        }
        if sample.is_some_and(|s| s.budget_tokens().is_none()) {
            return Some("模型未返回完整用量，无法核算本次预算，已暂停");
        }
        let total = total(used);
        if self.tokens.is_some_and(|limit| total >= limit) {
            return Some("本次 Token 预算已用尽");
        }
        if let (Some(limit), Some(rate)) = (self.cost_usd, self.usd_per_million)
            && total as f64 * rate / 1_000_000.0 >= limit
        {
            return Some("本次预估费用预算已用尽");
        }
        None
    }
}

// One ledger per submitted turn, shared with its delegated work. Usage events
// remain local to each session and are never added twice to the UI totals.
#[derive(Clone)]
pub(crate) struct Ledger {
    limits: Budget,
    state: std::sync::Arc<std::sync::Mutex<Spend>>,
}

#[derive(Default)]
struct Spend {
    tokens: Tokens,
    stopped: Option<&'static str>,
    deadline: Option<std::time::Instant>,
}

impl Ledger {
    pub(super) fn new(limits: Budget) -> Self {
        Self {
            limits,
            state: Default::default(),
        }
    }

    pub(crate) fn compatible(&self, other: &Self) -> bool {
        (!self.enabled() && !other.enabled()) || std::sync::Arc::ptr_eq(&self.state, &other.state)
    }

    pub(super) fn time_limit(&self) -> Option<std::time::Duration> {
        let duration = std::time::Duration::from_secs(self.limits.seconds?);
        let mut state = self.state.lock().unwrap();
        Some(
            state
                .deadline
                .get_or_insert_with(|| std::time::Instant::now() + duration)
                .saturating_duration_since(std::time::Instant::now()),
        )
    }

    pub(super) fn charge(&self, usage: TokenUsage, success: bool) -> Option<&'static str> {
        if !self.limits.enabled() {
            return None;
        }
        let mut state = self.state.lock().unwrap();
        state.tokens.add(usage.tokens());
        state.stopped = state
            .stopped
            .or_else(|| self.limits.check(state.tokens, success.then_some(usage)));
        state.stopped
    }

    pub(super) fn stopped(&self) -> Option<&'static str> {
        if !self.limits.enabled() {
            return None;
        }
        let state = self.state.lock().unwrap();
        state.stopped.or_else(|| {
            state
                .deadline
                .filter(|t| *t <= std::time::Instant::now())
                .map(|_| "本次时间预算已用尽")
        })
    }

    pub(super) fn remaining(&self, goal: Option<Value>) -> Value {
        let state = self.state.lock().unwrap();
        let elapsed = state
            .deadline
            .zip(self.limits.seconds)
            .map_or(0, |(deadline, seconds)| {
                (seconds * 1000).saturating_sub(
                    deadline
                        .saturating_duration_since(std::time::Instant::now())
                        .as_millis() as u64,
                )
            });
        self.limits.remaining(state.tokens, elapsed, goal)
    }

    pub(super) fn enabled(&self) -> bool {
        self.limits.enabled()
    }
}

// Productive compactions can repeat throughout a long turn. Suppress retries
// on a nearly unchanged prompt, but leave one reactive recovery per sample.
#[derive(Default)]
pub(super) struct Compaction {
    retry_at: u64,
    weak: u8,
}

impl Compaction {
    pub(super) fn ready(&self, estimated: u64) -> bool {
        estimated >= self.retry_at
    }

    pub(super) fn record(&mut self, before: u64, after: u64) -> Result<(), String> {
        let margin = (before / 20).clamp(64, 4096);
        if before.saturating_sub(after) >= margin {
            *self = Self::default();
        } else {
            self.weak += 1;
            self.retry_at = after.saturating_add(margin);
            if self.weak >= 2 {
                return Err(
                    "连续两次整理未能释放足够的上下文空间，已暂停。请缩小任务范围或开始新会话。"
                        .into(),
                );
            }
        }
        Ok(())
    }
}

// Only keep fingerprints. Call IDs change on every sample and outputs can be large.
#[derive(Default)]
pub(super) struct Progress {
    recent: VecDeque<u64>,
    failures: usize,
}

pub(super) fn fingerprint(value: &impl Hash) -> u64 {
    let mut hash = DefaultHasher::new();
    value.hash(&mut hash);
    hash.finish()
}

impl Progress {
    pub(super) fn observe(
        &mut self,
        calls: &[ToolCall],
        outputs: &[u64],
        failed: bool,
    ) -> Option<&'static str> {
        let mut hash = DefaultHasher::new();
        for (call, output) in calls.iter().zip(outputs) {
            call.name.hash(&mut hash);
            match serde_json::from_str::<Value>(&call.arguments) {
                Ok(args) => args.hash(&mut hash),
                Err(_) => call.arguments.hash(&mut hash),
            }
            output.hash(&mut hash);
        }
        let signature = hash.finish();
        self.failures = if failed { self.failures + 1 } else { 0 };
        if self.recent.len() == 12 {
            self.recent.pop_front();
        }
        self.recent.push_back(signature);
        if self.recent.len() >= 4 && self.recent.iter().rev().take(4).all(|v| *v == signature) {
            return Some("连续 4 轮工具调用和结果相同，已暂停。请调整方法后继续。");
        }
        if self.failures >= 6 {
            return Some("连续 6 轮工具全部失败，已暂停。请检查错误后继续。");
        }
        // Detect alternating loops without penalizing pagination or changing poll results.
        for period in 2..=4 {
            let n = self.recent.len();
            if n >= period * 3
                && (n - period * 2..n).all(|i| self.recent[i] == self.recent[i - period])
            {
                return Some("工具调用和结果已循环 3 次，没有新进展。请调整方法后继续。");
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn external_ceiling_wins_and_interactive_has_none() {
        assert_eq!(sample_limit(false, false), None);
        assert_eq!(sample_limit(false, true), Some(33));
        assert_eq!(sample_limit(true, true), Some(8));
        assert_eq!(sample_limit(true, false), Some(8));
    }

    #[test]
    fn validates_and_combines_limits() {
        for invalid in [
            json!({"seconds":0}),
            json!({"tokens":0}),
            json!({"costUsd":1}),
            json!({"usdPerMillion":1}),
            json!({"costUsd":-1,"usdPerMillion":1}),
        ] {
            assert!(
                serde_json::from_value::<Budget>(invalid)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
        let budget: Budget = serde_json::from_value(json!({"tokens":100,"seconds":60})).unwrap();
        let left = budget.remaining(
            Tokens {
                total_tokens: 20,
                ..Default::default()
            },
            1000,
            Some(json!({"tokens":50,"timeMs":90000})),
        );
        assert_eq!(left, json!({"tokens":50,"timeMs":59000}));
        assert!(
            budget
                .check(Tokens::default(), Some(TokenUsage::default()))
                .is_some()
        );
        assert!(
            Budget::default()
                .check(Tokens::default(), Some(TokenUsage::default()))
                .is_none()
        );
    }

    #[test]
    fn repeated_calls_ignore_ids_but_allow_changed_results() {
        let mut progress = Progress::default();
        for i in 0..100 {
            let call = ToolCall {
                id: i.to_string(),
                name: "poll".into(),
                arguments: "{}".into(),
            };
            assert!(
                progress
                    .observe(&[call], &[fingerprint(&i)], false)
                    .is_none()
            );
        }
        for i in 0..6 {
            let call = ToolCall {
                id: i.to_string(),
                name: "read".into(),
                arguments: (i % 2).to_string(),
            };
            assert_eq!(
                progress
                    .observe(&[call], &[fingerprint(&"unchanged")], false)
                    .is_some(),
                i == 5
            );
        }
    }

    #[test]
    fn changing_failures_stop_but_success_resets_streak() {
        let mut progress = Progress::default();
        for i in 0..12 {
            let call = ToolCall {
                arguments: i.to_string(),
                ..Default::default()
            };
            assert_eq!(
                progress
                    .observe(&[call], &[fingerprint(&i)], i != 5)
                    .is_some(),
                i == 11
            );
        }
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn shared_limits_are_sticky_and_deadline_is_not_restarted() {
        let limits = serde_json::from_value(json!({"tokens": 20, "seconds": 30})).unwrap();
        let root = Ledger::new(limits);
        let child = root.clone();
        assert!(child.compatible(&root));
        assert!(!child.compatible(&Ledger::new(limits)));
        let deadline = root.time_limit().unwrap();
        assert!(child.time_limit().unwrap() <= deadline);
        assert!(child.charge(TokenUsage::default(), false).is_none());
        assert!(
            child
                .charge(TokenUsage::default(), true)
                .unwrap()
                .contains("完整用量")
        );
        assert_eq!(root.stopped(), child.stopped());
        assert!(Ledger::new(limits).stopped().is_none());
    }

    #[test]
    fn compaction_checks_space_not_an_absolute_count() {
        let mut guard = Compaction::default();
        for _ in 0..12 {
            assert!(guard.ready(9000));
            guard.record(9000, 3500).unwrap();
        }
        guard.record(9000, 8990).unwrap();
        assert!(!guard.ready(9000));
        assert!(guard.ready(9600));
        guard.record(9600, 4000).unwrap();
        guard.record(9000, 9000).unwrap();
        assert!(guard.record(9600, 9599).is_err());
    }
}
