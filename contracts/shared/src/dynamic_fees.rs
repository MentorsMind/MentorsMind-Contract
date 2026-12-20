use crate::params::{
    get_param, key_fee_gaming_max_transactions, key_fee_gaming_min_volume,
    key_high_load_threshold, DEFAULT_FEE_GAMING_MAX_TRANSACTIONS, DEFAULT_FEE_GAMING_MIN_VOLUME,
    DEFAULT_HIGH_LOAD_THRESHOLD,
};
use soroban_sdk::{contracterror, contracttype, Env};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

pub const BASE_FEE_BPS: u32 = 200; // 2%
pub const MAX_FEE_BPS: u32 = 1000; // 10%
pub const MIN_FEE_BPS: u32 = 100; // 1%
pub const HIGH_LOAD_THRESHOLD: u32 = 1000; // System load threshold
/// Minimum seconds between two fee adjustments (#1459).
pub const MIN_FEE_ADJUSTMENT_INTERVAL_SECS: u64 = 5 * 60;

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DynamicFeeResult {
    pub fee_bps: u32,
    pub is_emergency: bool,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FeeEvasionResult {
    pub is_evading: bool,
    pub evasion_score: u32,
}

/// Error returned when a fee adjustment is attempted too soon (#1459).
#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum DynamicFeeError {
    AdjustmentTooFrequent = 1,
}

/// Storage key that enforces the minimum adjustment interval (#1459).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FeeDataKey {
    LastFeeAdjustedAt,
}

// ---------------------------------------------------------------------------
// Logic
// ---------------------------------------------------------------------------

pub fn calculate_dynamic_fee(
    env: &Env,
    system_load: u32,
    reputation_score: u32, // 0-100
) -> DynamicFeeResult {
    let mut fee = BASE_FEE_BPS;

    // Governance-configurable surge threshold (#1566), falling back to the
    // compile-time default when no value has been stored.
    let threshold = get_param(env, &key_high_load_threshold(), DEFAULT_HIGH_LOAD_THRESHOLD);
    let load = system_load as i128;

    // Surge pricing based on system load
    let mut is_emergency = false;
    if load > threshold.saturating_mul(2) {
        fee = MAX_FEE_BPS;
        is_emergency = true;
    } else if load > threshold {
        fee += 300; // Add 3% surge
    }

    // Contributor discount
    if reputation_score >= 80 {
        fee = fee.saturating_sub(100); // 1% discount
    } else if reputation_score >= 50 {
        fee = fee.saturating_sub(50); // 0.5% discount
    }

    // Clamp values
    if fee < MIN_FEE_BPS {
        fee = MIN_FEE_BPS;
    }
    if fee > MAX_FEE_BPS {
        fee = MAX_FEE_BPS;
    }

    DynamicFeeResult {
        fee_bps: fee,
        is_emergency,
    }
}

/// Rate-limited fee adjustment (#1459).
///
/// Guards `calculate_dynamic_fee` with `LastFeeAdjustedAt` so rapid oracle-driven
/// load changes cannot oscillate fees. The first adjustment always succeeds;
/// later ones require `MIN_FEE_ADJUSTMENT_INTERVAL_SECS` to elapse.
pub fn adjust_fee(
    env: &Env,
    system_load: u32,
    reputation_score: u32,
) -> Result<DynamicFeeResult, DynamicFeeError> {
    let key = FeeDataKey::LastFeeAdjustedAt;
    let now = env.ledger().timestamp();
    if let Some(last) = env.storage().instance().get::<_, u64>(&key) {
        if now.saturating_sub(last) < MIN_FEE_ADJUSTMENT_INTERVAL_SECS {
            return Err(DynamicFeeError::AdjustmentTooFrequent);
        }
    }
    let result = calculate_dynamic_fee(env, system_load, reputation_score);
    env.storage().instance().set(&key, &now);
    Ok(result)
}

/// Timestamp of the last accepted adjustment, for operators/tests.
pub fn last_fee_adjusted_at(env: &Env) -> Option<u64> {
    env.storage().instance().get(&FeeDataKey::LastFeeAdjustedAt)
}

/// Flags users who split volume into many small transactions to game fixed
/// costs or rounding. Both thresholds are governance parameters
/// (`key_fee_gaming_max_transactions`, `key_fee_gaming_min_volume`) read live
/// on every call, falling back to the compile-time defaults.
pub fn detect_fee_gaming(
    env: &Env,
    recent_transactions: u32,
    total_volume: i128,
) -> FeeEvasionResult {
    let max_transactions = get_param(
        env,
        &key_fee_gaming_max_transactions(),
        DEFAULT_FEE_GAMING_MAX_TRANSACTIONS,
    );
    let min_volume = get_param(
        env,
        &key_fee_gaming_min_volume(),
        DEFAULT_FEE_GAMING_MIN_VOLUME,
    );
    // If a user is doing many small transactions to game fixed cost aspects or rounding
    if (recent_transactions as i128) > max_transactions && total_volume < min_volume {
        return FeeEvasionResult {
            is_evading: true,
            evasion_score: 90,
        };
    }
    FeeEvasionResult {
        is_evading: false,
        evasion_score: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_base_fee_zero_load_zero_reputation() {
        let env = Env::default();
        let result = calculate_dynamic_fee(&env, 0, 0);
        assert_eq!(result.fee_bps, BASE_FEE_BPS); // 200
        assert_eq!(result.is_emergency, false);
    }

    #[test]
    fn test_max_fee_at_double_threshold_plus_one() {
        let env = Env::default();
        let result = calculate_dynamic_fee(&env, HIGH_LOAD_THRESHOLD * 2 + 1, 0);
        assert_eq!(result.fee_bps, MAX_FEE_BPS); // 1000
        assert_eq!(result.is_emergency, true);
    }

    #[test]
    fn test_reputation_discount_at_score_80() {
        let env = Env::default();
        let result = calculate_dynamic_fee(&env, 0, 80);
        // BASE_FEE_BPS (200) - 100 (1% discount) = 100
        assert_eq!(result.fee_bps, MIN_FEE_BPS); // Should be clamped to MIN_FEE_BPS (100)
        assert_eq!(result.is_emergency, false);
    }

    #[test]
    fn test_reputation_discount_at_score_90() {
        let env = Env::default();
        let result = calculate_dynamic_fee(&env, 0, 90);
        // BASE_FEE_BPS (200) - 100 (1% discount) = 100
        assert_eq!(result.fee_bps, MIN_FEE_BPS); // Should be clamped to MIN_FEE_BPS (100)
        assert_eq!(result.is_emergency, false);
    }

    #[test]
    fn test_emergency_at_double_threshold_load() {
        let env = Env::default();
        let result = calculate_dynamic_fee(&env, HIGH_LOAD_THRESHOLD * 2, 50);
        // At exactly 2 * threshold, the condition is false (needs > not >=)
        // So it falls to the else if condition: > HIGH_LOAD_THRESHOLD
        // fee = 200 + 300 - 50 (0.5% discount for rep >= 50) = 450
        assert_eq!(result.fee_bps, 450);
        assert_eq!(result.is_emergency, false);
        
        // Test just above double threshold
        let result_emergency = calculate_dynamic_fee(&env, HIGH_LOAD_THRESHOLD * 2 + 1, 50);
        assert_eq!(result_emergency.fee_bps, MAX_FEE_BPS);
        assert_eq!(result_emergency.is_emergency, true);
    }
    #[test]
    fn test_adjust_fee_is_rate_limited() {
        let env = Env::default();
        env.ledger().with_mut(|li| li.timestamp = 1_000);

        // First adjustment succeeds and records the timestamp.
        assert_eq!(adjust_fee(&env, 0, 0).unwrap().fee_bps, BASE_FEE_BPS);
        assert_eq!(last_fee_adjusted_at(&env), Some(1_000));

        // Rapid follow-up (e.g. oracle oscillation) is blocked.
        assert_eq!(
            adjust_fee(&env, HIGH_LOAD_THRESHOLD * 2 + 1, 0),
            Err(DynamicFeeError::AdjustmentTooFrequent)
        );
        assert_eq!(last_fee_adjusted_at(&env), Some(1_000));

        // After the interval, a new adjustment is accepted.
        env.ledger().with_mut(|li| li.timestamp = 1_000 + MIN_FEE_ADJUSTMENT_INTERVAL_SECS);
        let result = adjust_fee(&env, HIGH_LOAD_THRESHOLD * 2 + 1, 0).unwrap();
        assert_eq!(result.fee_bps, MAX_FEE_BPS);
        assert_eq!(last_fee_adjusted_at(&env), Some(1_000 + MIN_FEE_ADJUSTMENT_INTERVAL_SECS));
    }
}

#[cfg(test)]
mod threshold_param_tests {
    use super::*;
    use crate::params::{key_high_load_threshold, ParamKey};

    #[test]
    fn test_governed_threshold_changes_surge_pricing() {
        let env = Env::default();
        // Load 1500 surges with the default threshold of 1000.
        assert_eq!(calculate_dynamic_fee(&env, 1500, 0).fee_bps, 500);

        // Raising the governed threshold to 2000 removes the surge.
        env.storage()
            .persistent()
            .set(&ParamKey::Param(key_high_load_threshold()), &2000i128);
        let result = calculate_dynamic_fee(&env, 1500, 0);
        assert_eq!(result.fee_bps, BASE_FEE_BPS);
        assert_eq!(result.is_emergency, false);

        // Emergency boundary follows the governed value (2 * 2000 = 4000).
        assert_eq!(calculate_dynamic_fee(&env, 4001, 0).fee_bps, MAX_FEE_BPS);
    }
}

#[cfg(test)]
mod fee_gaming_param_tests {
    use super::*;
    use crate::params::{key_fee_gaming_max_transactions, key_fee_gaming_min_volume, ParamKey};

    #[test]
    fn test_fee_gaming_default_thresholds() {
        let env = Env::default();
        // 21 transactions with volume below 500_000 is flagged by default.
        assert!(detect_fee_gaming(&env, 21, 499_999).is_evading);
        // 20 transactions is not above the default threshold.
        assert!(!detect_fee_gaming(&env, 20, 499_999).is_evading);
        // Volume at the default threshold is not below it.
        assert!(!detect_fee_gaming(&env, 21, 500_000).is_evading);
    }

    #[test]
    fn test_fee_gaming_governed_thresholds_change_detection() {
        let env = Env::default();
        // Lowering the governed transaction ceiling flags a user with 6 transactions.
        env.storage()
            .persistent()
            .set(&ParamKey::Param(key_fee_gaming_max_transactions()), &5i128);
        let result = detect_fee_gaming(&env, 6, 100_000);
        assert!(result.is_evading);
        assert_eq!(result.evasion_score, 90);

        // Raising the governed volume floor above the user's volume still flags them;
        // lowering it below the user's volume clears the flag.
        env.storage()
            .persistent()
            .set(&ParamKey::Param(key_fee_gaming_min_volume()), &50_000i128);
        assert!(!detect_fee_gaming(&env, 6, 100_000).is_evading);
        assert_eq!(detect_fee_gaming(&env, 6, 100_000).evasion_score, 0);
    }
}
