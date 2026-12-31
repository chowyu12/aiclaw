use super::*;

impl Ledger {
    // Charge each actual provider attempt once, including failed retries.
    // The caller persists the receipt alongside the corresponding turn items.
    pub(super) fn settle(
        &self,
        usage: TokenUsage,
        model: &str,
        detail: &str,
        at: i64,
        duration_ms: i64,
        failed: bool,
    ) -> (usage::Event, Option<&'static str>) {
        let exhausted = self.charge(usage, !failed);
        (
            usage::Event {
                at,
                operation: usage::Operation::Model {
                    name: model.into(),
                    tokens: usage.tokens(),
                },
                duration_ms,
                failed,
                detail: detail.into(),
            },
            exhausted,
        )
    }
}

impl ToolContext<'_> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn account_model_request(
        &self,
        evidence: &mut CodeEvidence,
        usage: TokenUsage,
        model: &str,
        detail: &str,
        at: i64,
        duration_ms: i64,
        failed: bool,
        enforce_goal: bool,
    ) -> Result<(), ToolError> {
        let (event, _) = self
            .budget
            .settle(usage, model, detail, at, duration_ms, failed);
        evidence.extra_tokens.add(usage.tokens());
        evidence.accounting.push(event);
        if self.goal_clock.active() {
            let state = self
                .goal_clock
                .account(
                    self.data_home,
                    self.session_id,
                    usage.budget_tokens(),
                    true,
                    true,
                )
                .map_err(|error| ToolError::Failed(error.message))?;
            if let Some(goal) = state {
                (self.notify)(json!({
                    "jsonrpc":"2.0","method":"session/workUpdated","params":{"sessionId":self.session_id,"goal":goal}
                }));
                if enforce_goal && let Some(reason) = goal.limit_message() {
                    return Err(ToolError::Failed(reason.into()));
                }
            }
        }
        self.check_budget()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_usage_stops_only_on_success_and_preserves_attempt_details() {
        let ledger = Ledger::new(serde_json::from_value(json!({"tokens":20})).unwrap());
        let (retry, stop) = ledger.settle(TokenUsage::default(), "test", "", 1, 5, true);
        assert!(retry.failed && stop.is_none());
        let (event, stop) = ledger.settle(TokenUsage::default(), "test", "compact", 2, 6, false);
        assert_eq!((event.at, event.duration_ms), (2, 6));
        assert!(!event.failed);
        assert_eq!(event.detail, "compact");
        assert!(stop.unwrap().contains("完整用量"));
        assert_eq!(stop, ledger.stopped());
    }
}
