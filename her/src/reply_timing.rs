//! Pure reserved2 reply-timing math: quiet windows, urgent detection, typing budgets,
//! burst gaps, and deterministic seeded sampling.
//!
//! Sits below `console` so `console`, `console_reply`, and `eval::dream_rsi` share one
//! timing math implementation without upward dependencies on HTTP handlers.

use serde_json::Value;

/// Quiet hold window bounds `(min, median, max)` in milliseconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct QuietWindow {
    pub median: i64,
    pub min: i64,
    pub max: i64,
}

impl QuietWindow {
    /// Load the configured normal or urgent quiet window, falling back to defaults if inverted.
    pub(crate) fn configured(cfg: &Value, urgent: bool) -> Self {
        let [min, median, max] = &crate::settings::reply::WINDOWS[if urgent { 1 } else { 0 }];
        let window = Self {
            min: min.integer(cfg),
            median: median.integer(cfg),
            max: max.integer(cfg),
        };
        if (window.min..=window.max).contains(&window.median) {
            window
        } else {
            Self {
                min: min.integer(&Value::Null),
                median: median.integer(&Value::Null),
                max: max.integer(&Value::Null),
            }
        }
    }
}

/// Return true if the conversation state or key requires the urgent reply quiet window.
pub(crate) fn urgent(cfg: &Value, key: &str, conv: &Value) -> bool {
    let latest = conv["recentMessages"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .find(|m| m["isSelf"] != true && m["quietNeutral"] != true);
    conv["lastReplyUrgent"] == true
        || latest.is_some_and(|m| m["isOwner"] == true || m["atSelf"] == true)
        || crate::config::owner_id(cfg).is_some_and(|id| id.matches_conversation(key))
}

/// xorshift64*, seeded with OS entropy in production and explicitly in seam tests and sweeps.
pub(crate) struct TimingRandom(u64);

impl TimingRandom {
    pub(crate) fn seeded(seed: u64) -> Self {
        Self(seed.max(1))
    }

    fn uniform(&mut self) -> f64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        // Open interval, so Box-Muller never takes ln(0).
        ((x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    }

    pub(crate) fn quiet(&mut self, window: QuietWindow) -> i64 {
        let normal =
            (-2.0 * self.uniform().ln()).sqrt() * (std::f64::consts::TAU * self.uniform()).cos();
        (window.median as f64 * (0.5 * normal).exp())
            .round()
            .clamp(window.min as f64, window.max as f64) as i64
    }

    pub(crate) fn typing(&mut self, budget: i64) -> i64 {
        (budget as f64 * (0.75 + self.uniform() * 0.5)).round() as i64
    }
}

/// Deterministic pure reply-timing sample `(quiet_ms, typing_ms)` for offline `Dream-RSI` sweeps.
pub(crate) fn sample_quiet_window_ms(
    seed: u64,
    window: QuietWindow,
    typing_budget_ms: i64,
) -> (i64, i64) {
    let mut rng = TimingRandom::seeded(seed);
    let quiet_ms = rng.quiet(window);
    let typing_ms = rng.typing(typing_budget_ms);
    (quiet_ms, typing_ms)
}

/// Typing budget (ms) for the first bubble based on configured base + UTF-16 unit length.
pub(crate) fn first_typing_delay(cfg: &Value, text: &str) -> i64 {
    use crate::settings::send::{
        first_gap_setting, BURST_MIN_MS, FIRST_BASE, FIRST_PER_CHAR, GAP_BASE, GAP_MAX,
        GAP_PER_CHAR,
    };
    let base = first_gap_setting(cfg, &FIRST_BASE, &GAP_BASE);
    let per = first_gap_setting(cfg, &FIRST_PER_CHAR, &GAP_PER_CHAR);
    let min = BURST_MIN_MS.integer(cfg).max(100);
    let max = GAP_MAX.integer(cfg).max(min);
    base.saturating_add((text.encode_utf16().count() as i64).saturating_mul(per))
        .clamp(min, max)
}

/// Automatic inter-bubble burst gap (ms) drawn from short or long range based on `choose`/`position`.
pub(crate) fn automatic_gap(cfg: &Value, choose: f64, position: f64) -> i64 {
    use crate::settings::send::{BURST_MAX_MS, BURST_MIN_MS, LONG_CHANCE, LONG_MAX, LONG_MIN};
    let (min, max) = if choose < LONG_CHANCE.probability(cfg) {
        (LONG_MIN.integer(cfg), LONG_MAX.integer(cfg))
    } else {
        (BURST_MIN_MS.integer(cfg), BURST_MAX_MS.integer(cfg))
    };
    let (min, max) = (min.min(max), min.max(max));
    min + ((position * (max - min + 1) as f64) as i64).min(max - min)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sample_quiet_window_ms_is_deterministic_and_within_configured_bounds() {
        let cfg = json!({});
        let normal = QuietWindow::configured(&cfg, false);
        let budget = first_typing_delay(&cfg, "hello");
        let a = sample_quiet_window_ms(42, normal, budget);
        let b = sample_quiet_window_ms(42, normal, budget);
        assert_eq!(a, b);
        assert!((normal.min..=normal.max).contains(&a.0));
        assert!(a.1 >= 0);
    }

    #[test]
    fn urgent_detects_owner_at_self_and_owner_private_key() {
        let cfg = json!({"ownerQQ": 8808});
        assert!(urgent(&cfg, "private:8808", &json!({})));
        assert!(!urgent(&cfg, "group:1", &json!({})));
        assert!(urgent(
            &cfg,
            "group:1",
            &json!({"recentMessages": [{"isSelf": false, "atSelf": true}]})
        ));
        assert!(!urgent(
            &cfg,
            "group:1",
            &json!({"recentMessages": [{"isSelf": false, "isOwner": true, "quietNeutral": true}]})
        ));
    }
}
