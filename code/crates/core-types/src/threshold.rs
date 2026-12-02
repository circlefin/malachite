use crate::VotingPower;

/// Represents the different quorum thresholds.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Threshold<ValueId> {
    /// No quorum has been reached yet
    Unreached,

    /// Quorum of votes but not for the same value
    Any,

    /// Quorum of votes for nil
    Nil,

    /// Quorum (+2/3) of votes for a value
    Value(ValueId),
}

/// Represents the different quorum thresholds.
///
/// There are two thresholds:
/// - The quorum threshold, which is the minimum number of votes required for a quorum.
/// - The honest threshold, which is the minimum number of votes required for a quorum of honest nodes.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ThresholdParams {
    /// Threshold for a quorum (default: 2f+1)
    pub quorum: ThresholdParam,

    /// Threshold for the minimum number of honest nodes (default: f+1)
    pub honest: ThresholdParam,
}

impl Default for ThresholdParams {
    fn default() -> Self {
        Self {
            quorum: ThresholdParam::TWO_F_PLUS_ONE,
            honest: ThresholdParam::F_PLUS_ONE,
        }
    }
}

/// Represents the different quorum thresholds.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ThresholdParam {
    /// Numerator of the threshold
    pub numerator: u64,

    /// Denominator of the threshold
    pub denominator: u64,
}

impl ThresholdParam {
    /// 2f+1, ie. more than two thirds of the total weight
    pub const TWO_F_PLUS_ONE: Self = Self::new(2, 3);

    /// f+1, ie. more than one third of the total weight
    pub const F_PLUS_ONE: Self = Self::new(1, 3);

    /// Create a new threshold parameter with the given numerator and denominator.
    pub const fn new(numerator: u64, denominator: u64) -> Self {
        Self {
            numerator,
            denominator,
        }
    }

    /// Check whether the threshold is met, that is, whether `weight` is strictly more than
    /// `numerator / denominator` of `total`.
    ///
    /// The result is exact for all `weight` and `total` values.
    pub fn is_met(&self, weight: VotingPower, total: VotingPower) -> bool {
        // Compute in u128 so the cross-product cannot overflow for any u64 inputs.
        let lhs = u128::from(weight) * u128::from(self.denominator);
        let rhs = u128::from(total) * u128::from(self.numerator);

        lhs > rhs
    }

    /// Return the minimum expected weight to meet the threshold when applied to the given total.
    ///
    /// If `numerator >= denominator`, the minimum weight can be more than `VotingPower::MAX`.
    /// When it is, no weight can meet the threshold and the result saturates at
    /// `VotingPower::MAX`. This cannot occur with the built-in thresholds.
    ///
    /// # Panics
    ///
    /// Panics if `denominator` is zero.
    pub fn min_expected(&self, total: VotingPower) -> VotingPower {
        // Compute in u128 so the product cannot overflow for any u64 inputs.
        let min = (u128::from(total) * u128::from(self.numerator))
            .checked_div(u128::from(self.denominator))
            .expect("denominator must not be zero")
            + 1;

        // Fits in u64 when `numerator < denominator`: the result is then at most `max(total, 1)`.
        VotingPower::try_from(min).unwrap_or(VotingPower::MAX)
    }
}

#[cfg(test)]
mod tests {
    use arbtest::arbitrary::{Result, Unstructured};
    use arbtest::arbtest;
    use core::iter;
    use rand::{rngs::StdRng, Rng, SeedableRng};

    use super::*;

    /// Reference implementation of [`ThresholdParam::is_met`], computed in `u128`.
    fn is_met_reference(param: ThresholdParam, weight: u64, total: u64) -> bool {
        u128::from(weight) * u128::from(param.denominator)
            > u128::from(total) * u128::from(param.numerator)
    }

    /// Reference implementation of [`ThresholdParam::min_expected`], computed in `u128`.
    fn min_expected_reference(param: ThresholdParam, total: u64) -> u128 {
        u128::from(total) * u128::from(param.numerator) / u128::from(param.denominator) + 1
    }

    /// The built-in thresholds and small `numerator < denominator` pairs.
    fn arb_threshold_param(u: &mut Unstructured) -> Result<ThresholdParam> {
        Ok(match u.int_in_range(0..=2)? {
            0 => ThresholdParam::F_PLUS_ONE,
            1 => ThresholdParam::TWO_F_PLUS_ONE,
            _ => {
                let denominator = u.int_in_range(2..=1000)?;
                let numerator = u.int_in_range(1..=denominator - 1)?;
                ThresholdParam::new(numerator, denominator)
            }
        })
    }

    /// A threshold from [`arb_threshold_param`], a weight that is either arbitrary or within 2 of
    /// the smallest weight that meets the threshold, and a total in the whole `u64` range.
    fn arb_param_weight_total(u: &mut Unstructured) -> Result<(ThresholdParam, u64, u64)> {
        let param = arb_threshold_param(u)?;
        let total = u.arbitrary()?;
        let boundary = u64::try_from(min_expected_reference(param, total))
            .expect("fits in u64 when numerator < denominator");
        let weight = if u.arbitrary()? {
            u.arbitrary()?
        } else {
            u.int_in_range(boundary.saturating_sub(2)..=boundary.saturating_add(2))?
        };
        Ok((param, weight, total))
    }

    #[test]
    fn threshold_param_is_met_matches_reference() {
        arbtest(|u| {
            let (param, weight, total) = arb_param_weight_total(u)?;
            assert_eq!(
                param.is_met(weight, total),
                is_met_reference(param, weight, total),
                "{param:?}, weight = {weight}, total = {total}"
            );
            Ok(())
        });
    }

    #[test]
    fn threshold_param_min_expected_matches_reference() {
        arbtest(|u| {
            let param = arb_threshold_param(u)?;
            let total = u.arbitrary()?;
            assert_eq!(
                u128::from(param.min_expected(total)),
                min_expected_reference(param, total),
                "{param:?}, total = {total}"
            );
            Ok(())
        });
    }

    #[test]
    fn threshold_param_min_expected_is_smallest_weight_meeting_threshold() {
        arbtest(|u| {
            let param = arb_threshold_param(u)?;
            let total = u.arbitrary()?;
            let min = param.min_expected(total);
            assert!(param.is_met(min, total), "{param:?}, total = {total}");
            assert!(!param.is_met(min - 1, total), "{param:?}, total = {total}");
            Ok(())
        });
    }

    #[test]
    fn threshold_param_is_met() {
        assert!(!ThresholdParam::TWO_F_PLUS_ONE.is_met(1, 3));
        assert!(!ThresholdParam::TWO_F_PLUS_ONE.is_met(2, 3));
        assert!(ThresholdParam::TWO_F_PLUS_ONE.is_met(3, 3));

        assert!(!ThresholdParam::F_PLUS_ONE.is_met(3, 10));
        assert!(ThresholdParam::F_PLUS_ONE.is_met(4, 10));
        assert!(!ThresholdParam::TWO_F_PLUS_ONE.is_met(6, 10));
        assert!(ThresholdParam::TWO_F_PLUS_ONE.is_met(7, 10));
    }

    #[test]
    fn threshold_param_is_met_extreme_values() {
        assert!(!ThresholdParam::TWO_F_PLUS_ONE.is_met(1, u64::MAX));
        assert!(!ThresholdParam::TWO_F_PLUS_ONE.is_met(0, u64::MAX));
        assert!(ThresholdParam::TWO_F_PLUS_ONE.is_met(u64::MAX, u64::MAX));
        assert!(ThresholdParam::TWO_F_PLUS_ONE.is_met(u64::MAX, 1));
        assert!(!ThresholdParam::F_PLUS_ONE.is_met(1, u64::MAX));
        assert!(ThresholdParam::F_PLUS_ONE.is_met(u64::MAX, u64::MAX));

        // `u64::MAX` is a multiple of 3, so these weights are exactly one third and two thirds.
        assert!(!ThresholdParam::F_PLUS_ONE.is_met(u64::MAX / 3, u64::MAX));
        assert!(!ThresholdParam::TWO_F_PLUS_ONE.is_met(u64::MAX / 3 * 2, u64::MAX));
    }

    #[test]
    fn threshold_param_zero_total() {
        for param in [ThresholdParam::F_PLUS_ONE, ThresholdParam::TWO_F_PLUS_ONE] {
            assert_eq!(param.min_expected(0), 1);
            assert!(!param.is_met(0, 0));
            assert!(param.is_met(1, 0));
        }
    }

    #[test]
    fn threshold_param_boundaries_at_large_totals() {
        // (total, smallest weight that meets F_PLUS_ONE, smallest weight that meets TWO_F_PLUS_ONE)
        let cases = [
            (
                u64::MAX / 3,
                2_049_638_230_412_172_402,
                4_099_276_460_824_344_804,
            ),
            (
                u64::MAX / 2,
                3_074_457_345_618_258_603,
                6_148_914_691_236_517_205,
            ),
            (
                u64::MAX - 1,
                6_148_914_691_236_517_205,
                12_297_829_382_473_034_410,
            ),
            (
                u64::MAX,
                6_148_914_691_236_517_206,
                12_297_829_382_473_034_411,
            ),
        ];

        for (total, one_third, two_thirds) in cases {
            for (param, boundary) in [
                (ThresholdParam::F_PLUS_ONE, one_third),
                (ThresholdParam::TWO_F_PLUS_ONE, two_thirds),
            ] {
                assert_eq!(
                    param.min_expected(total),
                    boundary,
                    "{param:?}, total = {total}"
                );

                for weight in boundary - 2..=boundary + 2 {
                    assert_eq!(
                        param.is_met(weight, total),
                        weight >= boundary,
                        "{param:?}, weight = {weight}, total = {total}"
                    );
                }
            }
        }
    }

    #[test]
    fn threshold_param_min_expected_saturates() {
        // The minimum weight fits in u64.
        assert_eq!(ThresholdParam::new(3, 2).min_expected(10), 16);
        assert_eq!(
            ThresholdParam::new(1, 1).min_expected(u64::MAX - 1),
            u64::MAX
        );

        // The minimum weight is more than `u64::MAX`.
        assert_eq!(ThresholdParam::new(1, 1).min_expected(u64::MAX), u64::MAX);
        assert_eq!(ThresholdParam::new(2, 1).min_expected(u64::MAX), u64::MAX);

        // When the result saturates, no weight meets the threshold.
        assert!(!ThresholdParam::new(1, 1).is_met(u64::MAX, u64::MAX));
        assert!(!ThresholdParam::new(2, 1).is_met(u64::MAX, u64::MAX));
    }

    #[test]
    #[should_panic(expected = "denominator must not be zero")]
    fn threshold_param_min_expected_panics_on_zero_denominator() {
        ThresholdParam::new(2, 0).min_expected(1);
    }

    #[test]
    fn threshold_params_corner_cases() {
        let mut rng = StdRng::seed_from_u64(123456789);
        let max_total_power: u64 = 1u64 << 20; // ~10^6
        let mut total_power: u64 = 0;

        let steps = iter::from_fn(|| {
            let step = rng.gen_range(1..=20);
            total_power += step;
            Some(total_power)
        });

        for total in steps.take_while(|&v| v <= max_total_power) {
            let one_third_expected = ThresholdParam::F_PLUS_ONE.min_expected(total);
            let two_thirds_expected = ThresholdParam::TWO_F_PLUS_ONE.min_expected(total);
            // Assumption: f < n/3, take a margin before and after
            let power_margin = 3;
            let min_power = core::cmp::max(total / 3, power_margin + 1) - power_margin;
            let max_power = core::cmp::min(total / 3 + power_margin, total);
            for power in min_power..max_power {
                // Assumption: a quorum Q has more than 1/3 of the voting power
                let one_third = ThresholdParam::F_PLUS_ONE.is_met(power, total);
                assert!(
                    one_third == (3 * power > total),
                    "power = {power}, 3*power = {}, total = {total}, {one_third}",
                    3 * power,
                );
                assert!(
                    one_third == (power >= one_third_expected),
                    "power = {power}, total = {total}, one_third_expected = {one_third_expected}"
                );

                // Assumption: a quorum Q has twice more voting power than the remaining
                // Q = total - power; if Q is even, Q/2 > power; else (Q+1)/2 > power
                let two_thirds = ThresholdParam::TWO_F_PLUS_ONE.is_met(total - power, total);
                assert!(
                    two_thirds == ((total - power).div_ceil(2) > power),
                    "power = {power}, total - power = {}, total = {total}, {two_thirds}",
                    total - power,
                );
                assert!(
                    two_thirds == (total - power >= two_thirds_expected),
                    "power = {}, total = {total}, two_thirds_expected = {two_thirds_expected}",
                    total - power,
                );
            }
        }
    }
}
