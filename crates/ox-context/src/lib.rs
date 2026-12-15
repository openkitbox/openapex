//! Pure text token estimates, context budget arithmetic and memory text policy.

pub mod budget;
pub mod calibration;
pub mod memory;
pub mod privacy;
pub mod redact;
pub mod tokens;

pub use calibration::Calibration;
pub use memory::{MemoryCandidate, numeric_id, select_memories};

#[cfg(test)]
mod tests {
    use super::budget::{Budget, BudgetConfig};
    use super::tokens::{counter_fn, heuristic, heuristic_bytes};
    use super::{memory, redact};
    use std::borrow::Cow;

    #[test]
    fn memory_category_sets_are_closed_and_ordered() {
        assert_eq!(
            memory::CATEGORIES,
            [
                "PROJECT_RULES",
                "ARCHITECTURE",
                "CONSTRAINTS",
                "CONFIG_VALUES",
                "NAMING"
            ]
        );
        assert_eq!(memory::USER_PROFILE, "USER_PROFILE");
        assert_eq!(memory::USER_CATEGORIES, ["USER_PROFILE"]);
        for category in memory::CATEGORIES
            .into_iter()
            .chain(memory::USER_CATEGORIES)
        {
            assert!(memory::is_known_category(category));
        }
        for category in ["", "UNKNOWN", "user_profile", " NAMING"] {
            assert!(!memory::is_known_category(category));
        }
    }

    #[test]
    fn redacts_synthetic_credentials_in_text() {
        let cases = [
            ("Bearer exampleplaceholdertoken", "Bearer [REDACTED_SECRET]"),
            ("密钥sk-example-placeholder-123456", "密钥[REDACTED_SECRET]"),
            ("AKIA0000000000000000", "[REDACTED_SECRET]"),
            ("ghp_exampleplaceholder123456", "[REDACTED_SECRET]"),
            ("xoxb-example-placeholder", "[REDACTED_SECRET]"),
            (
                "密码password = 'example-placeholder'",
                "密码password = '[REDACTED_SECRET]'",
            ),
        ];
        for (input, expected) in cases {
            let redacted = redact::redact_secrets(input);
            assert!(matches!(redacted, Cow::Owned(_)));
            assert_eq!(redacted, expected);
            assert!(matches!(
                redact::redact_secrets(&redacted),
                Cow::Borrowed(_)
            ));
        }
    }

    #[test]
    fn redaction_preserves_ordinary_text_without_copying() {
        let input = "你好，token: 4096, task-runner-memory-redaction-plan";
        let redacted = redact::redact_secrets(input);
        assert_eq!(redacted, input);
        assert!(matches!(redacted, Cow::Borrowed(_)));
    }

    #[test]
    fn estimates_utf8_bytes_rounded_up() {
        assert_eq!(heuristic("你好"), 2);
        assert_eq!(heuristic("你好世界"), 3);
        assert_eq!(heuristic(""), 0);
        assert_eq!(heuristic_bytes(5), 2);
        assert_eq!(counter_fn(1.5)("你好"), 3);
        assert_eq!(counter_fn(f64::NAN)("你好"), 2);
    }

    #[test]
    fn unknown_window_retains_fallback_but_no_percentage() {
        let budget = Budget::derive(BudgetConfig::default(), None, None);
        assert_eq!(budget.window(), None);
        assert_eq!(budget.usage_percentage(12_000), None);
        assert_eq!(budget.trigger, 60_000);
        assert_eq!(budget.history, 60_000);
        assert_eq!(budget.historian_chunk, 32_000);
        assert_eq!(budget.target, None);
        assert_eq!(budget.protected_tail(50.0), 0);
    }

    #[test]
    fn known_window_uses_original_default_geometry() {
        let config = BudgetConfig::default();
        assert_eq!(config.execute_threshold_percentage, 55.0);
        assert_eq!(config.fold_target_percentage, 28.0);
        assert_eq!(config.history_budget_percentage, 0.15);
        let budget = Budget::derive(config, Some(200_000), Some(80_000));
        assert_eq!(budget.window(), Some(200_000));
        assert_eq!(budget.soft_pct, 53.0);
        assert_eq!(budget.hard_pct, 85.0);
        assert_eq!(budget.trigger, 5_500);
        assert_eq!(budget.history, 16_500);
        assert_eq!(budget.historian_chunk, 20_000);
        assert_eq!(budget.target, Some(56_000));
        assert_eq!(
            budget.with_baseline(20_000).usage_percentage(110_000),
            Some(50.0)
        );
        assert_eq!(
            budget.with_baseline(20_000).conservative_m1_budget(16_500),
            68_000
        );
    }

    #[test]
    fn non_finite_config_uses_defaults() {
        let config = BudgetConfig {
            execute_threshold_percentage: f64::NAN,
            fold_target_percentage: f64::INFINITY,
            history_budget_percentage: f64::NEG_INFINITY,
            fold_threshold_tokens: None,
        };
        assert_eq!(
            Budget::derive(config, Some(100_000), None),
            Budget::derive(BudgetConfig::default(), Some(100_000), None),
        );
    }

    #[test]
    fn finite_config_clamps_to_bounds_and_target_margin() {
        let config = BudgetConfig {
            execute_threshold_percentage: -1.0,
            fold_target_percentage: 100.0,
            history_budget_percentage: 1.0,
            fold_threshold_tokens: None,
        };
        let budget = Budget::derive(config, Some(100_000), None);
        assert_eq!(budget.soft_pct, 18.0);
        assert_eq!(budget.history, 10_000);
        assert_eq!(budget.target, Some(13_000));
    }

    #[test]
    fn fold_threshold_follows_window_and_config() {
        let configured = |tokens: Option<u32>| BudgetConfig {
            fold_threshold_tokens: tokens,
            ..BudgetConfig::default()
        };
        assert_eq!(
            Budget::derive(BudgetConfig::default(), Some(320_000), None).fold_threshold,
            Some(256_000),
            "an unset threshold uses 80% of the 320k window"
        );
        assert_eq!(
            Budget::derive(configured(Some(100_000)), Some(320_000), None).fold_threshold,
            Some(100_000),
            "a configured ceiling below 80% wins"
        );
        assert_eq!(
            Budget::derive(configured(Some(300_000)), Some(320_000), None).fold_threshold,
            Some(256_000),
            "a configured ceiling above 80% is capped by the window share"
        );
        assert_eq!(
            Budget::derive(configured(Some(100_000)), None, None).fold_threshold,
            Some(100_000),
            "an unknown window has no 80% share, so the configured value stands"
        );
        assert_eq!(
            Budget::derive(BudgetConfig::default(), None, None).fold_threshold,
            None,
            "an unknown window with no configured value has no threshold"
        );
    }
}
