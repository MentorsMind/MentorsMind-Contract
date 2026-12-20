use soroban_sdk::{contracttype, Address, Env, Symbol};

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MevProtectionFlag {
    pub is_arbitrage: bool,
    pub is_sandwich: bool,
    pub risk_score: u32,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FairValueExtractionRecord {
    pub extracted_amount: i128,
    pub penalty_bps: u32,
    pub timestamp: u64,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MevMonitoringRecord {
    pub protocol: Symbol,
    pub caller: Address,
    pub detected_arbitrage: bool,
    pub value_extracted: i128,
    pub timestamp: u64,
}

pub const MEV_ARBITRAGE_RISK_THRESHOLD: u32 = 75;
pub const DEFAULT_MEV_PENALTY_BPS: u32 = 500;
pub const MAX_MEV_PENALTY_BPS: u32 = 2500;

/// Value extracted at or above which an interaction is considered high value
/// (in the smallest token unit).
pub const MEV_HIGH_VALUE_THRESHOLD: i128 = 10_000_000_000;
/// Interactions closer together than this many seconds count as rapid.
pub const MEV_RAPID_WINDOW_SECS: u64 = 10;
/// Pass as `time_delta_secs` when the caller cannot measure the time since
/// the previous interaction; it never triggers the time-density signal.
pub const MEV_UNKNOWN_TIME_DELTA_SECS: u64 = u64::MAX;
const MEV_VALUE_RISK: u32 = 15;
const MEV_TIME_RISK: u32 = 15;
const MEV_MAX_RISK: u32 = 100;

/// Score a caller's recent activity for atomic arbitrage / sandwich patterns.
///
/// Besides the interaction count, the score considers how much value was
/// extracted and how densely in time the interactions occurred, so spacing
/// interactions out cannot hide a high-value rapid sequence.
pub fn detect_atomic_arbitrage(
    _env: &Env,
    _caller: &Address,
    recent_interactions_count: u32,
    value_extracted: i128,
    time_delta_secs: u64,
) -> MevProtectionFlag {
    let high_value = value_extracted >= MEV_HIGH_VALUE_THRESHOLD;
    let rapid = recent_interactions_count >= 2 && time_delta_secs <= MEV_RAPID_WINDOW_SECS;

    let is_arbitrage = recent_interactions_count >= 3 || (high_value && rapid);
    let is_sandwich = recent_interactions_count >= 5;

    let mut risk_score = 0;
    if is_arbitrage {
        risk_score += 50;
    }
    if is_sandwich {
        risk_score += 40;
    }
    if high_value && recent_interactions_count >= 2 {
        risk_score += MEV_VALUE_RISK;
    }
    if rapid {
        risk_score += MEV_TIME_RISK;
    }
    if risk_score > MEV_MAX_RISK {
        risk_score = MEV_MAX_RISK;
    }

    MevProtectionFlag {
        is_arbitrage,
        is_sandwich,
        risk_score,
    }
}

pub fn enforce_protocol_isolation(flag: &MevProtectionFlag) -> bool {
    flag.risk_score < MEV_ARBITRAGE_RISK_THRESHOLD
}

/// Compute the amount captured from a flagged transaction.
///
/// Returns a record whose `extracted_amount` is `transaction_volume` scaled by
/// the penalty for the flag (500 bps for arbitrage, 2500 bps for sandwich).
/// Unflagged or non-positive volumes extract nothing. The multiplication
/// saturates instead of silently returning zero on overflow.
pub fn compute_mev_redistribution(
    env: &Env,
    transaction_volume: i128,
    flag: &MevProtectionFlag,
) -> FairValueExtractionRecord {
    let mut penalty_bps = 0;
    let mut amount = 0;

    if flag.is_arbitrage && transaction_volume > 0 {
        penalty_bps = if flag.is_sandwich {
            MAX_MEV_PENALTY_BPS
        } else {
            DEFAULT_MEV_PENALTY_BPS
        };

        amount = transaction_volume.saturating_mul(penalty_bps as i128) / 10_000;
    }

    FairValueExtractionRecord {
        extracted_amount: amount,
        penalty_bps,
        timestamp: env.ledger().timestamp(),
    }
}

/// Split an extraction equally between the affected parties.
///
/// Returns `(share_per_party, remainder)`; the remainder (rounding dust) stays
/// in the redistribution pool. With no affected parties nothing is distributed.
pub fn split_redistribution(
    extraction: &FairValueExtractionRecord,
    affected_parties: u32,
) -> (i128, i128) {
    if affected_parties == 0 || extraction.extracted_amount <= 0 {
        return (0, extraction.extracted_amount.max(0));
    }
    let n = affected_parties as i128;
    let share = extraction.extracted_amount / n;
    (share, extraction.extracted_amount - share * n)
}

pub fn record_mev_monitoring(
    env: &Env,
    protocol: Symbol,
    caller: Address,
    flag: &MevProtectionFlag,
    extraction: &FairValueExtractionRecord,
) -> MevMonitoringRecord {
    let record = MevMonitoringRecord {
        protocol: protocol.clone(),
        caller: caller.clone(),
        detected_arbitrage: flag.is_arbitrage,
        value_extracted: extraction.extracted_amount,
        timestamp: env.ledger().timestamp(),
    };
    
    env.events().publish(
        (Symbol::new(env, "mev"), Symbol::new(env, "monitoring"), protocol),
        (caller, flag.is_arbitrage, extraction.extracted_amount)
    );
    
    record
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_no_arbitrage_at_count_2() {
        let env = Env::default();
        let caller = Address::generate(&env);
        let result = detect_atomic_arbitrage(&env, &caller, 2, 0, MEV_UNKNOWN_TIME_DELTA_SECS);
        
        assert_eq!(result.is_arbitrage, false);
        assert_eq!(result.is_sandwich, false);
        assert_eq!(result.risk_score, 0);
    }

    #[test]
    fn test_arbitrage_at_count_3() {
        let env = Env::default();
        let caller = Address::generate(&env);
        let result = detect_atomic_arbitrage(&env, &caller, 3, 0, MEV_UNKNOWN_TIME_DELTA_SECS);
        
        assert_eq!(result.is_arbitrage, true);
        assert_eq!(result.is_sandwich, false);
        assert_eq!(result.risk_score, 50);
    }

    #[test]
    fn test_sandwich_at_count_5() {
        let env = Env::default();
        let caller = Address::generate(&env);
        let result = detect_atomic_arbitrage(&env, &caller, 5, 0, MEV_UNKNOWN_TIME_DELTA_SECS);
        
        assert_eq!(result.is_arbitrage, true);
        assert_eq!(result.is_sandwich, true);
        assert_eq!(result.risk_score, 90); // 50 + 40
    }

    #[test]
    fn test_enforce_protocol_isolation_below_threshold() {
        let flag = MevProtectionFlag {
            is_arbitrage: true,
            is_sandwich: false,
            risk_score: 50,
        };
        
        assert_eq!(enforce_protocol_isolation(&flag), true);
    }

    #[test]
    fn test_enforce_protocol_isolation_at_threshold() {
        let flag = MevProtectionFlag {
            is_arbitrage: true,
            is_sandwich: false,
            risk_score: MEV_ARBITRAGE_RISK_THRESHOLD,
        };
        
        assert_eq!(enforce_protocol_isolation(&flag), false);
    }

    #[test]
    fn test_enforce_protocol_isolation_above_threshold() {
        let flag = MevProtectionFlag {
            is_arbitrage: true,
            is_sandwich: true,
            risk_score: 90,
        };
        
        assert_eq!(enforce_protocol_isolation(&flag), false);
    }

    #[test]
    fn test_high_value_rapid_flagged_below_count_threshold() {
        let env = Env::default();
        let caller = Address::generate(&env);
        let result = detect_atomic_arbitrage(&env, &caller, 2, MEV_HIGH_VALUE_THRESHOLD, 1);

        assert!(result.is_arbitrage);
        assert!(!result.is_sandwich);
        assert_eq!(result.risk_score, 50 + MEV_VALUE_RISK + MEV_TIME_RISK);
    }

    #[test]
    fn test_low_value_slow_not_flagged() {
        let env = Env::default();
        let caller = Address::generate(&env);
        let result = detect_atomic_arbitrage(&env, &caller, 2, 1_000, 3_600);

        assert!(!result.is_arbitrage);
        assert_eq!(result.risk_score, 0);
    }

    #[test]
    fn test_high_value_slow_not_arbitrage() {
        let env = Env::default();
        let caller = Address::generate(&env);
        let result = detect_atomic_arbitrage(&env, &caller, 2, MEV_HIGH_VALUE_THRESHOLD, 3_600);

        assert!(!result.is_arbitrage);
        assert_eq!(result.risk_score, MEV_VALUE_RISK);
    }

    #[test]
    fn test_risk_score_is_capped() {
        let env = Env::default();
        let caller = Address::generate(&env);
        let result = detect_atomic_arbitrage(&env, &caller, 9, i128::MAX, 0);

        assert_eq!(result.risk_score, 100);
    }

    #[test]
    fn test_redistribution_arbitrage_amount() {
        let env = Env::default();
        let flag = MevProtectionFlag { is_arbitrage: true, is_sandwich: false, risk_score: 50 };
        let record = compute_mev_redistribution(&env, 1_000_000, &flag);

        assert_eq!(record.penalty_bps, DEFAULT_MEV_PENALTY_BPS);
        assert_eq!(record.extracted_amount, 50_000);
    }

    #[test]
    fn test_redistribution_sandwich_amount() {
        let env = Env::default();
        let flag = MevProtectionFlag { is_arbitrage: true, is_sandwich: true, risk_score: 90 };
        let record = compute_mev_redistribution(&env, 1_000_000, &flag);

        assert_eq!(record.penalty_bps, MAX_MEV_PENALTY_BPS);
        assert_eq!(record.extracted_amount, 250_000);
    }

    #[test]
    fn test_redistribution_unflagged_or_invalid_volume_is_zero() {
        let env = Env::default();
        let clean = MevProtectionFlag { is_arbitrage: false, is_sandwich: false, risk_score: 0 };
        let flagged = MevProtectionFlag { is_arbitrage: true, is_sandwich: false, risk_score: 50 };

        assert_eq!(compute_mev_redistribution(&env, 1_000_000, &clean).extracted_amount, 0);
        assert_eq!(compute_mev_redistribution(&env, 0, &flagged).extracted_amount, 0);
        assert_eq!(compute_mev_redistribution(&env, -5, &flagged).extracted_amount, 0);
    }

    #[test]
    fn test_redistribution_saturates_on_overflow() {
        let env = Env::default();
        let flag = MevProtectionFlag { is_arbitrage: true, is_sandwich: false, risk_score: 50 };
        let record = compute_mev_redistribution(&env, i128::MAX, &flag);

        assert!(record.extracted_amount > 0);
    }

    #[test]
    fn test_split_redistribution() {
        let extraction = FairValueExtractionRecord { extracted_amount: 100, penalty_bps: 500, timestamp: 0 };

        assert_eq!(split_redistribution(&extraction, 3), (33, 1));
        assert_eq!(split_redistribution(&extraction, 0), (0, 100));
    }
}
