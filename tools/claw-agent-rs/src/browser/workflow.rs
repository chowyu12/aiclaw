use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use super::{Action, ElementAction, definition, valid_index};

#[derive(Debug)]
pub struct Condition {
    pub target: ConditionTarget,
    pub timeout: Duration,
}

#[derive(Debug)]
pub enum ConditionTarget {
    Visible(String),
    Enabled(String),
    Text {
        selector: Option<String>,
        value: String,
    },
    Url(String),
}

#[derive(Debug)]
pub struct Step {
    pub index: u64,
    pub operation: ElementAction,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckInput {
    kind: CheckKind,
    selector: Option<String>,
    value: Option<String>,
    #[serde(default)]
    timeout_ms: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum CheckKind {
    Visible,
    Enabled,
    TextContains,
    UrlContains,
}

impl CheckInput {
    fn into_condition(self, default: u64) -> Result<Condition, String> {
        let timeout = if self.timeout_ms == 0 {
            default
        } else {
            self.timeout_ms
        };
        if !(100..=8000).contains(&timeout) {
            return Err("浏览器条件的等待时间应在 100 到 8000 毫秒之间".into());
        }
        let selector = bounded(self.selector, 300)?;
        let value = bounded(self.value, 500)?;
        let target = match (self.kind, selector, value) {
            (CheckKind::Visible, Some(selector), None) => ConditionTarget::Visible(selector),
            (CheckKind::Enabled, Some(selector), None) => ConditionTarget::Enabled(selector),
            (CheckKind::TextContains, selector, Some(value)) => {
                ConditionTarget::Text { selector, value }
            }
            (CheckKind::UrlContains, None, Some(value)) => ConditionTarget::Url(value),
            _ => return Err("请提供此条件所需的 CSS 选择器或要查找的文字".into()),
        };
        Ok(Condition {
            target,
            timeout: Duration::from_millis(timeout),
        })
    }
}

fn bounded(value: Option<String>, limit: usize) -> Result<Option<String>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    let value = value.trim();
    if value.chars().count() > limit {
        return Err("浏览器条件参数过长".into());
    }
    Ok((!value.is_empty()).then(|| value.to_owned()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchInput {
    steps: Vec<StepInput>,
    expect: Option<CheckInput>,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum StepInput {
    Click { index: u64 },
    Type { index: u64, text: String },
    Select { index: u64, value: String },
}

impl StepInput {
    fn into_step(self) -> Result<Step, String> {
        let (index, operation) = match self {
            Self::Click { index } => (index, ElementAction::Click),
            Self::Type { index, text } if text.chars().count() <= 2048 => (
                index,
                ElementAction::Type {
                    text,
                    submit: false,
                },
            ),
            Self::Select { index, value }
                if !value.trim().is_empty() && value.chars().count() <= 256 =>
            {
                (index, ElementAction::Select(value))
            }
            _ => return Err("批量输入文字或下拉选项无效".into()),
        };
        valid_index(index)?;
        Ok(Step { index, operation })
    }
}

pub(super) const KEYS: &[&str] = &[
    "Enter",
    "Escape",
    "Tab",
    "Shift+Tab",
    "ArrowUp",
    "ArrowDown",
    "ArrowLeft",
    "ArrowRight",
    "PageUp",
    "PageDown",
    "Home",
    "End",
    "Space",
];

pub(super) fn definitions(writes: bool) -> Vec<Value> {
    let fields = json!({
        "kind":{"type":"string","enum":["visible","enabled","text_contains","url_contains"]},
        "selector":{"type":"string","maxLength":300},
        "value":{"type":"string","maxLength":500},
        "timeout_ms":{"type":"integer","minimum":100,"maximum":8000}
    });
    let mut definitions = vec![
        definition(
            "browser_wait",
            "Wait briefly for a known visible or enabled control, visible text, or URL substring. Returns the observed state and snapshot even if the condition did not match.",
            fields.clone(),
            &["kind"],
        ),
        definition(
            "browser_verify",
            "Check a known observable result that is still missing from the latest browser output. Returns matching evidence or the current snapshot on timeout.",
            fields.clone(),
            &["kind"],
        ),
    ];
    if writes {
        definitions.extend([
            definition("browser_key", "Press a page key at the current focus and get the resulting snapshot.", json!({"key":{"type":"string","enum":KEYS}}), &["key"]),
            definition("browser_batch", "Apply 1–8 clicks, text replacements or selections using indices from the same latest snapshot. Put submission or navigation last. Stops after the first stale or failed step. Use expect to verify the final result. Never blindly retry a partially completed batch.",
                json!({
                    "steps":{"type":"array","minItems":1,"maxItems":8,"items":{"type":"object",
                        "properties":{"action":{"type":"string","enum":["click","type","select"]},
                            "index":{"type":"integer","minimum":1},"text":{"type":"string","maxLength":2048},
                            "value":{"type":"string","maxLength":256}},
                        "required":["action","index"],"additionalProperties":false}},
                    "expect":{"type":"object","properties":fields,"required":["kind"],"additionalProperties":false}
                }), &["steps"]),
        ]);
    }
    definitions
}

pub(super) fn parse(name: &str, arguments: &str) -> Option<Result<Action, String>> {
    let invalid = |_| "浏览器操作参数无效".to_owned();
    Some(match name {
        "browser_wait" | "browser_verify" => serde_json::from_str::<CheckInput>(arguments)
            .map_err(invalid)
            .and_then(|input| input.into_condition(1000))
            .map(Action::Check),
        "browser_batch" => serde_json::from_str::<BatchInput>(arguments)
            .map_err(invalid)
            .and_then(|input| {
                if !(1..=8).contains(&input.steps.len()) {
                    return Err("批量浏览器操作只支持 1 到 8 步".into());
                }
                let steps = input
                    .steps
                    .into_iter()
                    .map(StepInput::into_step)
                    .collect::<Result<_, _>>()?;
                let expect = input
                    .expect
                    .map(|input| input.into_condition(3000))
                    .transpose()?;
                Ok(Action::Batch { steps, expect })
            }),
        "browser_key" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct KeyInput {
                key: String,
            }
            serde_json::from_str::<KeyInput>(arguments)
                .map_err(invalid)
                .and_then(|input| {
                    KEYS.iter()
                        .find(|key| key.eq_ignore_ascii_case(input.key.trim()))
                        .map(|key| Action::Key(key))
                        .ok_or_else(|| "此按键不受内置浏览器支持".into())
                })
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_validates_every_step_before_creating_an_action() {
        let result = parse("browser_batch", r##"{"steps":[{"action":"type","index":193,"text":"中文"},{"action":"click","index":194}],"expect":{"kind":"visible","selector":"#receipt"}}"##).unwrap().unwrap();
        let Action::Batch {
            steps,
            expect: Some(expect),
        } = result
        else {
            panic!("expected batch with verification");
        };
        assert_eq!(steps.len(), 2);
        assert!(matches!(
            steps[0].operation,
            ElementAction::Type { submit: false, .. }
        ));
        assert_eq!(expect.timeout, Duration::from_secs(3));
        for invalid in [
            r#"{"steps":[]}"#,
            r#"{"steps":[{"action":"click","index":0}]}"#,
            r#"{"steps":[{"action":"type","index":1,"text":"a","submit":true}]}"#,
            r#"{"steps":[{"action":"click","index":1}],"expect":{"kind":"visible","selector":" "}}"#,
        ] {
            assert!(
                parse("browser_batch", invalid).unwrap().is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn verification_uses_requested_bounds_and_keeps_checks_read_only() {
        let action = parse(
            "browser_verify",
            r#"{"kind":"text_contains","value":"Receipt","timeout_ms":250}"#,
        )
        .unwrap()
        .unwrap();
        assert!(action.change().is_none());
        assert!(
            matches!(action, Action::Check(Condition { timeout, .. }) if timeout == Duration::from_millis(250))
        );
        for invalid in [
            r#"{"kind":"url_contains","selector":"body","value":"receipt"}"#,
            r#"{"kind":"enabled","selector":"button","timeout_ms":9000}"#,
        ] {
            assert!(
                parse("browser_verify", invalid).unwrap().is_err(),
                "{invalid}"
            );
        }
        assert!(
            parse("browser_key", r#"{"key":"unknown key"}"#)
                .unwrap()
                .is_err()
        );
    }
}
