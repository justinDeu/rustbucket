use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionEffect {
    Allow,
    Ask,
    Deny,
    Pass,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleDecision {
    pub rule_id: String,
    pub effect: PermissionEffect,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionDecision {
    pub effect: PermissionEffect,
    pub reason: Option<String>,
    pub matched_rules: Vec<String>,
    /// Whether a rule the user's or the project's config wrote
    /// (`rb.permissions.allow`, `ask`, `deny`) decided. An answer given on a
    /// card never overrides such a decision.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub from_config: bool,
}

pub fn combine_rule_decisions(
    decisions: &[RuleDecision],
    default_effect: PermissionEffect,
) -> PermissionDecision {
    for target in [
        PermissionEffect::Deny,
        PermissionEffect::Ask,
        PermissionEffect::Allow,
    ] {
        let matches: Vec<&RuleDecision> = decisions
            .iter()
            .filter(|decision| decision.effect == target)
            .collect();

        if !matches.is_empty() {
            return PermissionDecision {
                effect: target,
                reason: matches.iter().find_map(|decision| decision.reason.clone()),
                matched_rules: matches
                    .into_iter()
                    .map(|decision| decision.rule_id.clone())
                    .collect(),
                from_config: false,
            };
        }
    }

    PermissionDecision {
        effect: default_effect,
        reason: None,
        matched_rules: Vec::new(),
        from_config: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decision(rule_id: &str, effect: PermissionEffect) -> RuleDecision {
        RuleDecision {
            rule_id: rule_id.to_string(),
            effect,
            reason: Some(format!("{rule_id} reason")),
        }
    }

    #[test]
    fn rules_combine_deny_over_ask_over_allow_and_pass_falls_to_the_default() {
        use PermissionEffect::{Allow, Ask, Deny, Pass};
        // (what, decisions, default, effect, first reason, matched rules)
        let cases = [
            (
                "deny beats ask and allow",
                vec![
                    decision("allow-read", Allow),
                    decision("ask-shell", Ask),
                    decision("deny-prod", Deny),
                ],
                Allow,
                Deny,
                Some("deny-prod reason"),
                vec!["deny-prod"],
            ),
            (
                "ask beats allow",
                vec![decision("allow-read", Allow), decision("ask-shell", Ask)],
                Deny,
                Ask,
                Some("ask-shell reason"),
                vec!["ask-shell"],
            ),
            (
                "several denies: the first reason, every rule listed",
                vec![decision("deny-1", Deny), decision("deny-2", Deny)],
                Allow,
                Deny,
                Some("deny-1 reason"),
                vec!["deny-1", "deny-2"],
            ),
            (
                "several asks: the first reason, every rule listed",
                vec![decision("ask-1", Ask), decision("ask-2", Ask)],
                Allow,
                Ask,
                Some("ask-1 reason"),
                vec!["ask-1", "ask-2"],
            ),
            (
                "a pass decides nothing, so the default ask applies",
                vec![decision("pass", Pass)],
                Ask,
                Ask,
                None,
                vec![],
            ),
            (
                "a pass decides nothing, so the default deny applies",
                vec![decision("pass-rule", Pass)],
                Deny,
                Deny,
                None,
                vec![],
            ),
        ];
        for (what, decisions, default, effect, reason, matched) in cases {
            let combined = combine_rule_decisions(&decisions, default);
            assert_eq!(combined.effect, effect, "{what}");
            assert_eq!(combined.reason.as_deref(), reason, "{what}");
            assert_eq!(combined.matched_rules, matched, "{what}");
        }
    }
}
