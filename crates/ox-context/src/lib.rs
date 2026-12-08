//! Pure text token estimates and context budget arithmetic.

pub mod budget;
pub mod tokens;

#[cfg(test)]
mod tests {
    use super::budget::{Budget, BudgetConfig};
    use super::tokens::{counter_fn, heuristic, heuristic_bytes};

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
        };
        let budget = Budget::derive(config, Some(100_000), None);
        assert_eq!(budget.soft_pct, 18.0);
        assert_eq!(budget.history, 10_000);
        assert_eq!(budget.target, Some(13_000));
    }
}
