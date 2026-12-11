//! Local estimate → provider-token calibration, without sessions or I/O.
//!
//! The provider's reported `prompt_tokens` for a request ox itself built is the
//! only true anchor for the model-specific drift of the local `bytes / 4`
//! estimate. One blended ratio per model is enough for the only decision it
//! feeds: whether a given amount of history still fits. The first four
//! observations form a running mean and the ratio then freezes, so two passes
//! over the same content measure it identically; a model switch starts over.

/// Observations folded into the running mean before the ratio freezes.
const SAMPLES_BEFORE_FREEZE: u32 = 4;

/// The band a single sample may land in. Outside it the provider reported
/// implausibly few (or many) tokens for the bytes we sent, so the sample is
/// clamped instead of trusted.
const MIN_RATIO: f64 = 0.5;
const MAX_RATIO: f64 = 2.0;

/// One model's measured provider ÷ local ratio: pure state, no I/O.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Calibration {
    model: Option<String>,
    ratio: f64,
    samples: u32,
}

impl Calibration {
    /// The ratio to scale local counts by: `1.0` until the first sample.
    #[must_use]
    pub fn ratio(&self, provider: &str, model: &str) -> f64 {
        let identity = format!("{provider}/{model}");
        if self.samples == 0 || self.model.as_deref() != Some(identity.as_str()) {
            1.0
        } else {
            self.ratio
        }
    }

    /// Whether one more observation would still move the ratio for `model`.
    ///
    /// The caller uses this to skip the measurement work once the ratio is
    /// frozen; a different model is a fresh measurement and always wants one.
    #[must_use]
    pub fn wants_sample(&self, provider: &str, model: &str) -> bool {
        let identity = format!("{provider}/{model}");
        self.samples < SAMPLES_BEFORE_FREEZE || self.model.as_deref() != Some(identity.as_str())
    }

    /// Fold one `(provider prompt_tokens, local estimate)` observation in.
    ///
    /// A different model starts the measurement over rather than blending two
    /// tokenizers. A zero on either side is not a measurement and is ignored.
    pub fn observe(
        &mut self,
        provider: &str,
        model: &str,
        provider_tokens: u64,
        local_tokens: usize,
    ) {
        let identity = format!("{provider}/{model}");
        if self.model.as_deref() != Some(identity.as_str()) {
            *self = Self {
                model: Some(identity),
                ..Self::default()
            };
            // …and fall through: this observation is the first sample.
        }
        if self.samples >= SAMPLES_BEFORE_FREEZE || provider_tokens == 0 || local_tokens == 0 {
            return;
        }
        let sample = (provider_tokens as f64 / local_tokens as f64).clamp(MIN_RATIO, MAX_RATIO);
        let taken = f64::from(self.samples);
        self.ratio = (self.ratio * taken + sample) / (taken + 1.0);
        self.samples += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::Calibration;

    #[test]
    fn ratio_freezes_after_four_samples() {
        let mut calibration = Calibration::default();
        assert_eq!(calibration.ratio("p", "m"), 1.0);
        assert!(calibration.wants_sample("p", "m"));
        for _ in 0..4 {
            calibration.observe("p", "m", 8, 4);
        }
        assert_eq!(calibration.ratio("p", "m"), 2.0);
        assert!(!calibration.wants_sample("p", "m"));
        calibration.observe("p", "m", 2, 4);
        assert_eq!(calibration.ratio("p", "m"), 2.0);
    }

    #[test]
    fn model_switch_restarts_measurement() {
        let mut calibration = Calibration::default();
        for _ in 0..4 {
            calibration.observe("p", "m1", 8, 4);
        }
        assert_eq!(calibration.ratio("p", "m1"), 2.0);
        assert_eq!(calibration.ratio("p", "m2"), 1.0);
        assert!(calibration.wants_sample("p", "m2"));
        calibration.observe("p", "m2", 4, 4);
        assert_eq!(calibration.ratio("p", "m2"), 1.0);
        calibration.observe("p", "m2", 8, 4);
        assert_eq!(calibration.ratio("p", "m2"), 1.5);
        assert_eq!(
            calibration.ratio("p", "m1"),
            1.0,
            "the old measurement is discarded"
        );
        assert!(calibration.wants_sample("p", "m1"));
        assert!(calibration.wants_sample("other", "m2"));
        calibration.observe("other", "m2", 2, 4);
        assert_eq!(calibration.ratio("other", "m2"), 0.5);
    }

    #[test]
    fn zero_and_out_of_band_samples_do_not_move_the_ratio() {
        let mut calibration = Calibration::default();
        calibration.observe("p", "m", 0, 4);
        calibration.observe("p", "m", 8, 0);
        assert_eq!(calibration.ratio("p", "m"), 1.0);
        assert!(calibration.wants_sample("p", "m"));
        calibration.observe("p", "m", 100, 4);
        calibration.observe("p", "m", 1, 4);
        assert_eq!(calibration.ratio("p", "m"), 1.25);
    }
}
