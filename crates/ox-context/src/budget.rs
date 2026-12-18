//! Model-window budgets for compression and history assembly.
//!
//! Unlike magic-context's mc-module/src/boundary.rs (lines 42, 897, 983),
//! ox does not start two points early or use tail size as an independent
//! trigger for a known window. The complete input must reach 80%. Tail size
//! still informs protected space and the unknown-window fallback. Request
//! admission is a separate safety check, not another fold threshold.

/// The window assumed for the **historian** model when the catalogue does not
/// name it: the reference's own `BoundaryContext` default (§8.2). Erring small
/// is the safe direction — a run reads less, never more than the model can hold.
const ASSUMED_HISTORIAN_WINDOW: u32 = 128_000;

/// The budgets used when the **session** model's window is unknown: the numbers
/// ox ran with before any of this was derived (60k trigger denominator, 60k
/// history block). A cold catalogue must not change the compression strategy —
/// only a known window may make it model-aware.
const FALLBACK_TRIGGER: u32 = 60_000;
const FALLBACK_HISTORY: u32 = 60_000;

/// One threshold for both local estimates and reported prompt usage.
const FOLD_PERCENT: u64 = 80;
pub const FOLD_THRESHOLD_PCT: f64 = FOLD_PERCENT as f64;
const FOLD_TARGET_PCT: f64 = 28.0;
const HISTORY_SHARE: f64 = 0.15;
/// Escalation for an already due fold, not a second start condition.
const HARD_FLOOR_PCT: f64 = 85.0;

// Legacy range exports retained for engine re-exports, not used for sizing.
pub const MIN_EXECUTE_PCT: f64 = 20.0;
pub const MAX_EXECUTE_PCT: f64 = 90.0;
pub const MIN_FOLD_TARGET_PCT: f64 = 5.0;
pub const MAX_FOLD_TARGET_PCT: f64 = 80.0;
pub const MIN_HISTORY_SHARE: f64 = 0.05;
pub const MAX_HISTORY_SHARE: f64 = 0.5;

/// Compatibility argument for callers of [`Budget::derive`]. Fold policy is fixed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BudgetConfig {}

/// `derive_trigger_budget`: a share of the usable window, clamped so a small
/// window still folds something and a large one cannot let the tail grow
/// without bound.
const TRIGGER_SHARE: f64 = 0.05;
const TRIGGER_MIN: f64 = 5_000.0;
const TRIGGER_MAX: f64 = 50_000.0;

/// One historian run's input, as a share of the **historian model's** window.
const HISTORIAN_CHUNK_SHARE: f64 = 0.25;
const HISTORIAN_CHUNK_MIN: f64 = 8_000.0;
const HISTORIAN_CHUNK_MAX: f64 = 50_000.0;

/// `deriveProtectedTailTokenTarget`: how many tokens at the end of the tail a
/// run must leave alone.
const PROTECTED_ALPHA: f64 = 0.30;
const PROTECTED_FLOOR_RATIO: f64 = 0.08;
const PROTECTED_FLOOR_MIN: f64 = 2_000.0;
const PROTECTED_FLOOR_MAX: f64 = 12_000.0;
const PROTECTED_ABS_CAP: f64 = 96_000.0;
const PROTECTED_MAX_USABLE_RATIO: f64 = 0.40;
const PROTECTED_HEADROOM_MIN: f64 = 1_000.0;
const PROTECTED_HEADROOM_RATIO: f64 = 0.02;

/// The budgets one session runs with. `Copy`: consumers hold it by value or in
/// an `Arc` and never clone the config it was derived from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Budget {
    /// The main model's context window; `None` when the catalogue does not
    /// report one, which makes the session's usage percentage unknown.
    window: Option<u32>,
    /// Start and escalation percentages, meaningful only for a known window.
    pub soft_pct: f64,
    pub hard_pct: f64,
    /// Tail size budget for headroom and the unknown-window fallback.
    pub trigger: u32,
    /// Tokens the `m[0]` history block may carry (the decay budget).
    pub history: u32,
    /// Tokens one historian run may read.
    pub historian_chunk: u32,
    /// Low-water goal, not a guarantee about the size after a fold.
    pub target: Option<u32>,
    /// Working space for history, the protected tail and the cache head.
    usable: u32,
    /// Fixed request layers consume headroom but are part of the full input.
    baseline: u32,
    /// First complete input size due for folding: ceil(4W/5), or no threshold
    /// when the main model's effective input window is unknown.
    pub fold_threshold: Option<u64>,
}

impl Budget {
    #[must_use]
    pub fn window(&self) -> Option<u32> {
        self.window
    }

    /// Derive the budgets from the effective session and historian windows.
    #[must_use]
    pub fn derive(
        _config: impl Into<BudgetConfig>,
        window: Option<u32>,
        historian: Option<u32>,
    ) -> Self {
        let historian_chunk = clamp_u32(
            (f64::from(historian.unwrap_or(ASSUMED_HISTORIAN_WINDOW)) * HISTORIAN_CHUNK_SHARE)
                .round(),
            HISTORIAN_CHUNK_MIN,
            HISTORIAN_CHUNK_MAX,
        );
        let window = window.filter(|&size| size > 0);
        let threshold = window.map(|size| (u64::from(size) * FOLD_PERCENT).div_ceil(100) as u32);
        Self {
            window,
            soft_pct: FOLD_THRESHOLD_PCT,
            hard_pct: HARD_FLOOR_PCT,
            trigger: threshold.map_or(FALLBACK_TRIGGER, |tokens| {
                clamp_u32(
                    (f64::from(tokens) * TRIGGER_SHARE).round(),
                    TRIGGER_MIN,
                    TRIGGER_MAX,
                )
            }),
            history: threshold.map_or(FALLBACK_HISTORY, |tokens| {
                (f64::from(tokens) * HISTORY_SHARE).floor().max(1.0) as u32
            }),
            historian_chunk,
            target: window
                .map(|size| (f64::from(size) * FOLD_TARGET_PCT / 100.0).round().max(1.0) as u32),
            usable: threshold.unwrap_or_default(),
            baseline: 0,
            fold_threshold: threshold.map(u64::from),
        }
    }

    /// The budget with its fixed-layer baseline set (see [`Self::baseline`]).
    /// Builder-style so [`Self::derive`] stays the one place the numbers come
    /// from and the caller that knows the request's static layers adds the one
    /// it measured.
    #[must_use]
    pub fn with_baseline(mut self, baseline_tokens: u32) -> Self {
        self.baseline = baseline_tokens;
        self
    }

    /// Full prompt share including fixed layers, fresh input and cache reads
    /// and writes. Without a window, no percentage can be inferred.
    #[must_use]
    pub fn usage_percentage(&self, prompt_tokens: i64) -> Option<f64> {
        Some(prompt_tokens.max(0) as f64 * 100.0 / f64::from(self.window?))
    }

    /// Conservative token ceiling for the volatile cache head. The fixed
    /// request layers (system/instructions/tools) are `baseline`; the frozen
    /// baseline is bounded by `m0_tokens`; and `trigger` reserves room for the
    /// live tail. The usable window also reserves the pressure margin.
    /// An unknown window retains the conservative fallback history ceiling.
    /// The request-budget layer still derives the output cap from
    /// the final serialized request, so this gate never relies on a guessed
    /// output size to admit an over-window input.
    #[must_use]
    pub fn conservative_m1_budget(&self, m0_tokens: usize) -> usize {
        let fixed = u64::from(self.baseline)
            .saturating_add(u64::try_from(m0_tokens).unwrap_or(u64::MAX))
            .saturating_add(u64::from(self.trigger));
        let available = self.window.map_or(u64::from(self.history), |_| {
            u64::from(self.usable).saturating_sub(fixed)
        });
        available.try_into().unwrap_or(usize::MAX)
    }

    /// How many tokens at the end of the tail a run must leave verbatim
    /// (`deriveProtectedTailTokenTarget`): the model keeps what it is working
    /// on, and a fold cannot leave it with only the newest message.
    ///
    /// `usage_pct` shrinks the target as the window fills — at high pressure
    /// the alternative to a big fold is an overflow.
    #[must_use]
    pub fn protected_tail(&self, usage_pct: f64) -> u32 {
        if self.usable == 0 {
            // No known window: nothing to protect against, and protecting a
            // share of an invented number would block folds that used to run.
            return 0;
        }
        let usable = f64::from(self.usable);
        let usage = usage_pct.clamp(0.0, 100.0);
        let reserve = (usable * PROTECTED_HEADROOM_RATIO)
            .round()
            .max(PROTECTED_HEADROOM_MIN);
        let raw = (usable * PROTECTED_ALPHA * (1.0 - usage / 100.0)).round();
        let floor = (usable * PROTECTED_FLOOR_RATIO)
            .round()
            .clamp(PROTECTED_FLOOR_MIN, PROTECTED_FLOOR_MAX);
        let headroom = (f64::from(self.trigger) + reserve).min((usable * 0.5).floor());
        let ceiling = 1.0_f64.max(
            PROTECTED_ABS_CAP
                .min((usable * PROTECTED_MAX_USABLE_RATIO).floor())
                .min(usable - headroom),
        );
        ceiling.min(floor.max(raw)).max(0.0) as u32
    }
}

/// The share of the `m[0]` history budget the `<project-memory>` pinboard may
/// spend. The pinboard is a fixed prefix paid on every request, so it is
/// bounded by the history budget it rides beside rather than by a knob of its
/// own (the reference's `trimMemoriesToBudgetV2` shape: a share, clamped).
pub const MEMORY_BUDGET_SHARE: f64 = 0.25;
/// Floor of [`memory_budget`]: a tiny window still injects the most important
/// facts (a bare share would round a small history budget down to nothing, and
/// the pinboard is what makes a fresh session competent).
pub const MEMORY_BUDGET_MIN: usize = 1_000;
/// Ceiling of [`memory_budget`]: no window is large enough to justify paying
/// more than this on project memories every turn.
pub const MEMORY_BUDGET_MAX: usize = 8_000;

/// The token budget for the `<project-memory>` pinboard, derived from the
/// history budget it rides beside ([`MEMORY_BUDGET_SHARE`] of it, clamped to
/// [`MEMORY_BUDGET_MIN`]..=[`MEMORY_BUDGET_MAX`]).
///
/// A non-finite history budget takes the floor: the selection is conservative
/// on spend, and a zero budget would silently drop every memory.
#[must_use]
pub fn memory_budget(history_tokens: f64) -> usize {
    share_of_history(
        history_tokens,
        MEMORY_BUDGET_SHARE,
        MEMORY_BUDGET_MIN..=MEMORY_BUDGET_MAX,
    )
}

/// Share of the history budget the `<user-profile>` tier may take: a fifth of
/// the pinboard's. A profile is a handful of universal observations, not a
/// project's accumulated knowledge, and it is paid in *every* project.
pub const USER_PROFILE_BUDGET_SHARE: f64 = 0.05;
/// Floor of [`user_profile_budget`]: room for a few observations always.
pub const USER_PROFILE_BUDGET_MIN: usize = 300;
/// Ceiling of [`user_profile_budget`].
pub const USER_PROFILE_BUDGET_MAX: usize = 1_500;

/// The token budget for the `<user-profile>` block, derived like
/// [`memory_budget`] with its own, smaller share and clamp.
#[must_use]
pub fn user_profile_budget(history_tokens: f64) -> usize {
    share_of_history(
        history_tokens,
        USER_PROFILE_BUDGET_SHARE,
        USER_PROFILE_BUDGET_MIN..=USER_PROFILE_BUDGET_MAX,
    )
}

/// `share` of the history budget, clamped to `bounds`. A non-finite history
/// budget takes the floor: the selection is conservative on spend, and a zero
/// budget would silently drop every memory.
fn share_of_history(
    history_tokens: f64,
    share: f64,
    bounds: std::ops::RangeInclusive<usize>,
) -> usize {
    if !history_tokens.is_finite() {
        return *bounds.start();
    }
    ((history_tokens.max(0.0) * share).round() as usize).clamp(*bounds.start(), *bounds.end())
}

fn clamp_u32(value: f64, min: f64, max: f64) -> u32 {
    value.clamp(min, max) as u32
}
