#![no_std]

use soroban_sdk::{
    contract, contractevent, contractimpl, contracttype, symbol_short, Address, Env, Symbol,
};

const PAUSED: Symbol = symbol_short!("PAUSED");
const ADMIN: Symbol = symbol_short!("ADMIN");
/// Default number of consecutive failures required to trip the circuit
/// breaker. Used whenever no admin-configured threshold has been stored.
const CIRCUIT_THRESHOLD: u32 = 3;
const FAILURES: Symbol = symbol_short!("FAILURES");

/// Instance-storage key prefix for the configurable circuit-breaker threshold.
///
/// Stored as `(CB_THRESH, yield_contract)` when a yield contract is
/// registered, so each registration carries its own failure tolerance, and
/// as the bare `CB_THRESH` key as a guardian-wide fallback otherwise.
const CB_THRESH: Symbol = symbol_short!("CB_THRESH");

// ─── Yield contract health ────────────────────────────────────────────────────

/// Key for storing the registered yield contract address.
const YIELD_CONTRACT: Symbol = symbol_short!("YIELD_CTR");

/// Key for the last health-check timestamp.
const HEALTH_TS: Symbol = symbol_short!("HEALTH_TS");

/// Key for whether the yield contract interface has been validated.
const IFACE_VALID: Symbol = symbol_short!("IFACE_OK");

/// Ledger sequence of the last executed health check. Guards against two
/// invocations in the same ledger both passing the interval check.
const HEALTH_SEQ: Symbol = symbol_short!("HEALTH_SQ");

/// Instance-level lock held while a health check is executing.
const HEALTH_LOCK: Symbol = symbol_short!("HEALTH_LK");

/// Minimum seconds between on-chain health checks to avoid excessive calls.
const HEALTH_CHECK_INTERVAL: u64 = 300; // 5 minutes

/// Yield contract health status returned by `yield_health`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct YieldHealth {
    /// True when the circuit breaker is NOT tripped and yield calls should proceed.
    pub operational: bool,
    /// Current consecutive failure count.
    pub failure_count: u32,
    /// Number of failures needed to trip the breaker.
    pub threshold: u32,
    /// Whether the yield contract interface has been validated.
    pub interface_validated: bool,
    /// Ledger timestamp of last successful health check (0 if never checked).
    pub last_checked_at: u64,
    /// True when this invocation actually ran the health check; false when it
    /// was skipped by the interval / same-ledger guard.
    pub check_executed: bool,
}

#[contractevent]
#[derive(Clone)]
struct GuardianAddressEvent {
    #[topic]
    category: Symbol,
    #[topic]
    action: Symbol,
    addr: Address,
}

#[contractevent]
#[derive(Clone)]
struct GuardianPausedEvent {
    #[topic]
    category: Symbol,
    #[topic]
    action: Symbol,
    paused: bool,
}

#[contractevent]
#[derive(Clone)]
struct GuardianCbTrippedEvent {
    #[topic]
    category: Symbol,
    #[topic]
    action: Symbol,
    count: u32,
}

#[contractevent]
#[derive(Clone)]
struct GuardianUnitEvent {
    #[topic]
    category: Symbol,
    #[topic]
    action: Symbol,
}

#[contractevent]
#[derive(Clone)]
struct GuardianTimestampEvent {
    #[topic]
    category: Symbol,
    #[topic]
    action: Symbol,
    timestamp: u64,
}

#[contract]
pub struct PauseGuardian;

#[contractimpl]
impl PauseGuardian {
    /// Initialize with an admin address.
    pub fn initialize(env: Env, admin: Address) {
        if env.storage().instance().has(&ADMIN) {
            panic!("already initialized");
        }
        env.storage().instance().set(&ADMIN, &admin);
        env.storage().instance().set(&PAUSED, &false);
        env.storage().instance().set(&FAILURES, &0u32);
        env.storage().instance().set(&IFACE_VALID, &false);
        GuardianAddressEvent {
            category: symbol_short!("guardian"),
            action: symbol_short!("init"),
            addr: admin,
        }
        .publish(&env);
    }

    // ─── Core pause / unpause ─────────────────────────────────────────────

    /// Pause or unpause the contract. Admin only.
    pub fn set_paused(env: Env, value: bool) {
        let admin: Address = env.storage().instance().get(&ADMIN).expect("not initialized");
        admin.require_auth();
        env.storage().instance().set(&PAUSED, &value);
        // Reset failure counter when an admin manually unpauses.
        if !value {
            env.storage().instance().set(&FAILURES, &0u32);
        }
        GuardianPausedEvent {
            category: symbol_short!("guardian"),
            action: symbol_short!("paused"),
            paused: value,
        }
        .publish(&env);
    }

    pub fn is_paused(env: Env) -> bool {
        env.storage().instance().get(&PAUSED).unwrap_or(false)
    }

    // ─── Circuit breaker ──────────────────────────────────────────────────

    /// Set the circuit-breaker failure threshold. Admin only.
    ///
    /// When a yield contract is registered the threshold is stored against
    /// that registration; otherwise it becomes the guardian-wide default.
    /// Panics if `threshold` is zero (the breaker would trip on no failures).
    pub fn set_circuit_threshold(env: Env, threshold: u32) {
        let admin: Address = env.storage().instance().get(&ADMIN).expect("not initialized");
        admin.require_auth();
        if threshold == 0 {
            panic!("threshold must be positive");
        }
        let yield_contract: Option<Address> = env.storage().instance().get(&YIELD_CONTRACT);
        match yield_contract {
            Some(addr) => env.storage().instance().set(&(CB_THRESH, addr), &threshold),
            None => env.storage().instance().set(&CB_THRESH, &threshold),
        }
        env.events().publish(
            (symbol_short!("guardian"), symbol_short!("cb_thresh")),
            threshold,
        );
    }

    /// Return the circuit-breaker threshold in effect.
    ///
    /// Resolution order: the threshold stored for the registered yield
    /// contract, then the guardian-wide threshold, then `CIRCUIT_THRESHOLD`.
    pub fn circuit_threshold(env: Env) -> u32 {
        Self::threshold(&env)
    }

    /// Record a yield/external contract failure.
    ///
    /// Automatically trips the circuit breaker (pauses) after the configured
    /// number of consecutive failures (see `circuit_threshold`). Emits a
    /// `cb_tripped` event when the threshold is first crossed.
    pub fn record_failure(env: Env) {
        let count: u32 = env.storage().instance().get(&FAILURES).unwrap_or(0);
        let next = count.saturating_add(1);
        env.storage().instance().set(&FAILURES, &next);
        if next >= Self::threshold(&env) {
            let was_paused: bool = env.storage().instance().get(&PAUSED).unwrap_or(false);
            env.storage().instance().set(&PAUSED, &true);
            if !was_paused {
                // Emit once when the breaker first trips to aid monitoring.
                GuardianCbTrippedEvent {
                    category: symbol_short!("guardian"),
                    action: symbol_short!("cb_trip"),
                    count: next,
                }
                .publish(&env);
            }
        }
    }

    /// Returns the current consecutive failure count.
    pub fn failure_count(env: Env) -> u32 {
        env.storage().instance().get(&FAILURES).unwrap_or(0)
    }

    /// Reset failure counter. Admin only.
    pub fn reset_failures(env: Env) {
        let admin: Address = env.storage().instance().get(&ADMIN).expect("not initialized");
        admin.require_auth();
        env.storage().instance().set(&FAILURES, &0u32);
        env.events().publish(
            (symbol_short!("guardian"), symbol_short!("cb_reset")),
            (),
        );
    }

    // ─── Yield contract registration & interface validation ───────────────

    /// Register the yield contract address. Admin only.
    ///
    /// Clears the interface-validated flag so `validate_yield_interface` must
    /// be called again after changing the contract.
    pub fn set_yield_contract(env: Env, yield_contract: Address) {
        let admin: Address = env.storage().instance().get(&ADMIN).expect("not initialized");
        admin.require_auth();
        env.storage().instance().set(&YIELD_CONTRACT, &yield_contract);
        // Invalidate previous check whenever the address changes.
        env.storage().instance().set(&IFACE_VALID, &false);
        env.events().publish(
            (symbol_short!("guardian"), symbol_short!("yld_set")),
            yield_contract,
        );
    }

    /// Return the registered yield contract address, if any.
    pub fn get_yield_contract(env: Env) -> Option<Address> {
        env.storage().instance().get(&YIELD_CONTRACT)
    }

    /// Mark the yield contract interface as validated.
    ///
    /// Call this after confirming off-chain (or via a cross-contract probe)
    /// that the registered yield contract exposes the expected interface.
    /// Admin only.
    ///
    /// # Validation requirements
    /// - A yield contract must be registered (`set_yield_contract`).
    /// - The caller must be the admin.
    pub fn validate_yield_interface(env: Env) {
        let admin: Address = env.storage().instance().get(&ADMIN).expect("not initialized");
        admin.require_auth();
        if !env.storage().instance().has(&YIELD_CONTRACT) {
            panic!("yield contract not registered");
        }
        env.storage().instance().set(&IFACE_VALID, &true);
        env.events().publish(
            (symbol_short!("guardian"), symbol_short!("iface_ok")),
            (),
        );
    }

    /// Returns true only when the yield contract is registered AND its
    /// interface has been validated by the admin.
    pub fn is_yield_interface_valid(env: Env) -> bool {
        env.storage().instance().get(&IFACE_VALID).unwrap_or(false)
    }

    // ─── Health check ─────────────────────────────────────────────────────

    /// Perform a lightweight on-chain health check of the yield integration.
    ///
    /// Records the current timestamp and returns a `YieldHealth` snapshot.
    /// Rate-limited to one call per `HEALTH_CHECK_INTERVAL` seconds; subsequent
    /// calls within the window are no-ops (still return the current status).
    ///
    /// The guard is enforced atomically:
    /// - an instance-level lock rejects any re-entrant call while a check is
    ///   executing;
    /// - at most one check runs per ledger sequence, even if the interval has
    ///   elapsed;
    /// - `HEALTH_TS` / `HEALTH_SEQ` are written at the *start* of the check,
    ///   before any other work, so a second call can never observe the stale
    ///   timestamp and run the check a second time.
    pub fn check_yield_health(env: Env) -> YieldHealth {
        if env.storage().instance().get(&HEALTH_LOCK).unwrap_or(false) {
            panic!("health check in progress");
        }

        let now = env.ledger().timestamp();
        let seq = env.ledger().sequence();
        let last: u64 = env.storage().instance().get(&HEALTH_TS).unwrap_or(0);
        let last_seq: Option<u32> = env.storage().instance().get(&HEALTH_SEQ);

        let interval_elapsed = last == 0 || now.saturating_sub(last) >= HEALTH_CHECK_INTERVAL;
        let same_ledger = last_seq == Some(seq);
        let execute = interval_elapsed && !same_ledger;

        if execute {
            // Claim this check before doing anything else.
            env.storage().instance().set(&HEALTH_LOCK, &true);
            env.storage().instance().set(&HEALTH_TS, &now);
            env.storage().instance().set(&HEALTH_SEQ, &seq);

            env.events().publish(
                (symbol_short!("guardian"), symbol_short!("health")),
                now,
            );

            env.storage().instance().set(&HEALTH_LOCK, &false);
        }

        let failures: u32 = env.storage().instance().get(&FAILURES).unwrap_or(0);
        let paused: bool = env.storage().instance().get(&PAUSED).unwrap_or(false);
        let validated: bool = env.storage().instance().get(&IFACE_VALID).unwrap_or(false);

        YieldHealth {
            operational: !paused,
            failure_count: failures,
            threshold: Self::threshold(&env),
            interface_validated: validated,
            last_checked_at: env.storage().instance().get(&HEALTH_TS).unwrap_or(0),
            check_executed: execute,
        }
    }

    // ─── Fallback query ───────────────────────────────────────────────────

    /// Returns whether a yield operation should use the fallback path.
    ///
    /// Callers (e.g. `lending_pool`) should check this before attempting any
    /// yield contract call:
    /// - Returns `true` when the circuit breaker is tripped OR the interface
    ///   has not been validated — both are conditions under which the normal
    ///   yield path is unsafe.
    /// - Returns `false` when the guardian is healthy and yield calls may proceed.
    pub fn should_use_fallback(env: Env) -> bool {
        let paused: bool = env.storage().instance().get(&PAUSED).unwrap_or(false);
        let validated: bool = env.storage().instance().get(&IFACE_VALID).unwrap_or(false);
        paused || !validated
    }

    // ── System health monitoring & service disruption detection (#901) ──────

    /// Monitor overall system health by checking failure rates and
    /// circuit breaker status.
    pub fn monitor_system_health(env: Env) -> bool {
        let paused: bool = env.storage().instance().get(&PAUSED).unwrap_or(false);
        let failures: u32 = env.storage().instance().get(&FAILURES).unwrap_or(0);
        let validated: bool = env.storage().instance().get(&IFACE_VALID).unwrap_or(false);

        // System is healthy when: not paused, failures below threshold, and
        // yield interface has been validated.
        !paused && failures < Self::threshold(&env) && validated
    }

    /// Detect whether a service disruption is occurring by analyzing
    /// the recent failure pattern.
    pub fn detect_service_disruption(env: Env) -> bool {
        let failures: u32 = env.storage().instance().get(&FAILURES).unwrap_or(0);
        let paused: bool = env.storage().instance().get(&PAUSED).unwrap_or(false);

        // Disruption detected when circuit is tripped or failures are
        // approaching the threshold.
        paused || failures >= Self::threshold(&env).saturating_sub(1)
    }

    /// Activate additional protections by engaging the circuit breaker
    /// and recording the disruption event.
    pub fn activate_protections(env: Env) {
        let was_paused: bool = env.storage().instance().get(&PAUSED).unwrap_or(false);
        if !was_paused {
            env.storage().instance().set(&PAUSED, &true);
            env.events().publish(
                (symbol_short!("guardian"), symbol_short!("prot_on")),
                env.ledger().timestamp(),
            );
        }
    }

    // ─── Internal helpers ─────────────────────────────────────────────────

    fn threshold(env: &Env) -> u32 {
        let yield_contract: Option<Address> = env.storage().instance().get(&YIELD_CONTRACT);
        if let Some(addr) = yield_contract {
            if let Some(t) = env.storage().instance().get::<_, u32>(&(CB_THRESH, addr)) {
                return t;
            }
        }
        env.storage()
            .instance()
            .get(&CB_THRESH)
            .unwrap_or(CIRCUIT_THRESHOLD)
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_sdk::{
        testutils::{Address as _, Events, Ledger},
        Env,
    };

    fn setup() -> (Env, soroban_sdk::Address, PauseGuardianClient) {
        let env = Env::default();
        env.mock_all_auths();
        let admin = Address::generate(&env);
        let id = env.register(PauseGuardian, ());
        let client = PauseGuardianClient::new(&env, &id);
        client.initialize(&admin);
        (env, admin, client)
    }

    // ─── existing tests ───────────────────────────────────────────────────

    #[test]
    fn test_circuit_breaker_trips_after_threshold() {
        let (_env, _admin, client) = setup();
        assert!(!client.is_paused());
        client.record_failure();
        client.record_failure();
        assert!(!client.is_paused());
        client.record_failure(); // hits threshold
        assert!(client.is_paused());
        assert_eq!(client.failure_count(), 3);
    }

    #[test]
    fn test_manual_unpause_resets_failures() {
        let (_env, _admin, client) = setup();
        client.record_failure();
        client.record_failure();
        client.record_failure();
        assert!(client.is_paused());
        client.set_paused(&false);
        assert!(!client.is_paused());
        assert_eq!(client.failure_count(), 0);
    }

    // ─── #418: yield interface validation ────────────────────────────────

    #[test]
    fn test_yield_interface_invalid_before_registration() {
        let (_env, _admin, client) = setup();
        assert!(!client.is_yield_interface_valid());
    }

    #[test]
    fn test_set_yield_contract_clears_validation() {
        let (env, admin, client) = setup();
        let yield_addr = Address::generate(&env);
        client.set_yield_contract(&yield_addr);
        assert!(!client.is_yield_interface_valid());
        client.validate_yield_interface();
        assert!(client.is_yield_interface_valid());
        // Registering a new contract invalidates the prior validation.
        let new_yield = Address::generate(&env);
        client.set_yield_contract(&new_yield);
        assert!(!client.is_yield_interface_valid());
        let _ = admin; // keep admin in scope
    }

    #[test]
    #[should_panic(expected = "yield contract not registered")]
    fn test_validate_without_registration_panics() {
        let (_env, _admin, client) = setup();
        client.validate_yield_interface();
    }

    // ─── #418: health check ───────────────────────────────────────────────

    #[test]
    fn test_yield_health_operational_when_not_paused() {
        let (env, admin, client) = setup();
        let yield_addr = Address::generate(&env);
        client.set_yield_contract(&yield_addr);
        client.validate_yield_interface();
        let health = client.check_yield_health();
        assert!(health.operational);
        assert_eq!(health.failure_count, 0);
        assert_eq!(health.threshold, 3);
        assert!(health.interface_validated);
        let _ = admin;
    }

    #[test]
    fn test_yield_health_not_operational_after_circuit_trip() {
        let (_env, _admin, client) = setup();
        client.record_failure();
        client.record_failure();
        client.record_failure();
        let health = client.check_yield_health();
        assert!(!health.operational);
        assert_eq!(health.failure_count, 3);
    }

    // ─── #418: fallback detection ─────────────────────────────────────────

    #[test]
    fn test_should_use_fallback_when_not_validated() {
        let (_env, _admin, client) = setup();
        // No yield contract registered → fallback required
        assert!(client.should_use_fallback());
    }

    #[test]
    fn test_should_not_use_fallback_when_healthy_and_validated() {
        let (env, _admin, client) = setup();
        let yield_addr = Address::generate(&env);
        client.set_yield_contract(&yield_addr);
        client.validate_yield_interface();
        assert!(!client.should_use_fallback());
    }

    #[test]
    fn test_should_use_fallback_when_circuit_tripped() {
        let (env, _admin, client) = setup();
        let yield_addr = Address::generate(&env);
        client.set_yield_contract(&yield_addr);
        client.validate_yield_interface();
        // Trip the breaker
        client.record_failure();
        client.record_failure();
        client.record_failure();
        assert!(client.should_use_fallback());
    }

    // ─── #418: failure reset ──────────────────────────────────────────────

    #[test]
    fn test_reset_failures_allows_recovery() {
        let (_env, _admin, client) = setup();
        client.record_failure();
        client.record_failure();
        client.record_failure();
        assert!(client.is_paused());
        client.reset_failures();
        assert_eq!(client.failure_count(), 0);
        // Admin still needs to explicitly unpause after a circuit trip.
        assert!(client.is_paused());
        client.set_paused(&false);
        assert!(!client.is_paused());
    }

    // ─── #418: yield failure scenarios ───────────────────────────────────

    #[test]
    fn test_failure_count_saturates_at_max_u32() {
        let (_env, _admin, client) = setup();
        // Fill up to threshold
        client.record_failure();
        client.record_failure();
        client.record_failure();
        assert!(client.is_paused());
        // Additional calls must not overflow.
        client.record_failure();
        client.record_failure();
        assert_eq!(client.failure_count(), 5);
    }

    #[test]
    fn test_validate_yield_requires_registered_contract() {
        let (_env, _admin, client) = setup();
        // get_yield_contract returns None before registration
        assert!(client.get_yield_contract().is_none());
    }

    #[test]
    fn test_get_yield_contract_returns_registered_address() {
        let (env, _admin, client) = setup();
        let yield_addr = Address::generate(&env);
        client.set_yield_contract(&yield_addr);
        assert_eq!(client.get_yield_contract(), Some(yield_addr));
    }

    // ── System health monitoring (#901) ─────────────────────────────────────

    #[test]
    fn test_monitor_system_health_healthy_initially() {
        let (_env, _admin, client) = setup();
        // Initially not paused, 0 failures, but interface not validated.
        // System is NOT healthy because validated is false.
        assert!(!client.monitor_system_health());
    }

    #[test]
    fn test_monitor_system_health_healthy_when_validated() {
        let (env, _admin, client) = setup();
        let yield_addr = Address::generate(&env);
        client.set_yield_contract(&yield_addr);
        client.validate_yield_interface();
        // Now: not paused, 0 failures, validated = true
        assert!(client.monitor_system_health());
    }

    #[test]
    fn test_detect_service_disruption_no_disruption_initially() {
        let (_env, _admin, client) = setup();
        // 0 failures, not paused → no disruption.
        assert!(!client.detect_service_disruption());
    }

    #[test]
    fn test_detect_service_disruption_when_paused() {
        let (_env, _admin, client) = setup();
        client.set_paused(&true);
        assert!(client.detect_service_disruption());
    }

    #[test]
    fn test_activate_protections_engages_circuit_breaker() {
        let (_env, _admin, client) = setup();
        assert!(!client.is_paused());
        client.activate_protections();
        assert!(client.is_paused());
    }

    // ── #1555: configurable circuit threshold ──────────────────────────────

    #[test]
    fn test_default_circuit_threshold_is_three() {
        let (_env, _admin, client) = setup();
        assert_eq!(client.circuit_threshold(), CIRCUIT_THRESHOLD);
        assert_eq!(client.circuit_threshold(), 3);
    }

    #[test]
    fn test_raised_threshold_delays_circuit_trip() {
        let (_env, _admin, client) = setup();
        client.set_circuit_threshold(&5);
        assert_eq!(client.circuit_threshold(), 5);
        for _ in 0..4 {
            client.record_failure();
        }
        assert!(!client.is_paused());
        client.record_failure();
        assert!(client.is_paused());
        assert_eq!(client.failure_count(), 5);
    }

    #[test]
    fn test_lowered_threshold_trips_sooner() {
        let (_env, _admin, client) = setup();
        client.set_circuit_threshold(&1);
        client.record_failure();
        assert!(client.is_paused());
        assert_eq!(client.check_yield_health().threshold, 1);
    }

    #[test]
    fn test_threshold_is_stored_per_yield_registration() {
        let (env, _admin, client) = setup();
        let yield_a = Address::generate(&env);
        let yield_b = Address::generate(&env);

        client.set_yield_contract(&yield_a);
        client.set_circuit_threshold(&7);
        assert_eq!(client.circuit_threshold(), 7);

        // A new registration falls back to the default until configured.
        client.set_yield_contract(&yield_b);
        assert_eq!(client.circuit_threshold(), CIRCUIT_THRESHOLD);
        client.set_circuit_threshold(&2);
        assert_eq!(client.circuit_threshold(), 2);

        // Switching back restores the first registration's threshold.
        client.set_yield_contract(&yield_a);
        assert_eq!(client.circuit_threshold(), 7);
    }

    #[test]
    fn test_threshold_affects_monitoring_and_disruption() {
        let (env, _admin, client) = setup();
        let yield_addr = Address::generate(&env);
        client.set_yield_contract(&yield_addr);
        client.validate_yield_interface();
        client.set_circuit_threshold(&10);
        for _ in 0..8 {
            client.record_failure();
        }
        assert!(client.monitor_system_health());
        assert!(!client.detect_service_disruption());
        client.record_failure(); // 9 = threshold - 1
        assert!(client.detect_service_disruption());
    }

    #[test]
    #[should_panic(expected = "threshold must be positive")]
    fn test_zero_threshold_rejected() {
        let (_env, _admin, client) = setup();
        client.set_circuit_threshold(&0);
    }

    // ── #1554: atomic health-check interval guard ──────────────────────────

    fn health_events(env: &Env) -> u32 {
        let mut n = 0u32;
        for (_, topics, _) in env.events().all().iter() {
            if topics.len() == 2 {
                let action: Result<Symbol, _> =
                    soroban_sdk::TryFromVal::try_from_val(env, &topics.get(1).unwrap());
                if action == Ok(symbol_short!("health")) {
                    n += 1;
                }
            }
        }
        n
    }

    #[test]
    fn test_concurrent_health_checks_in_same_ledger_execute_once() {
        let (env, _admin, client) = setup();
        env.ledger().with_mut(|li| {
            li.timestamp = 10_000;
            li.sequence_number = 42;
        });

        let first = client.check_yield_health();
        assert!(first.check_executed);
        assert_eq!(first.last_checked_at, 10_000);
        assert_eq!(health_events(&env), 1);

        // Second call in the same ledger sequence must be a no-op.
        let second = client.check_yield_health();
        assert!(!second.check_executed);
        assert_eq!(second.last_checked_at, 10_000);
        assert_eq!(health_events(&env), 0);
    }

    #[test]
    fn test_same_ledger_guard_holds_even_if_interval_elapsed() {
        let (env, _admin, client) = setup();
        env.ledger().with_mut(|li| {
            li.timestamp = 10_000;
            li.sequence_number = 42;
        });
        assert!(client.check_yield_health().check_executed);

        // Timestamp moves past the interval but ledger sequence is unchanged.
        env.ledger().with_mut(|li| li.timestamp = 10_000 + HEALTH_CHECK_INTERVAL);
        assert!(!client.check_yield_health().check_executed);
    }

    #[test]
    fn test_health_check_runs_again_after_interval_and_new_ledger() {
        let (env, _admin, client) = setup();
        env.ledger().with_mut(|li| {
            li.timestamp = 10_000;
            li.sequence_number = 42;
        });
        assert!(client.check_yield_health().check_executed);

        // New ledger but within the interval → skipped.
        env.ledger().with_mut(|li| {
            li.timestamp = 10_000 + HEALTH_CHECK_INTERVAL - 1;
            li.sequence_number = 43;
        });
        assert!(!client.check_yield_health().check_executed);

        // New ledger and interval elapsed → executes and updates HEALTH_TS.
        env.ledger().with_mut(|li| {
            li.timestamp = 10_000 + HEALTH_CHECK_INTERVAL;
            li.sequence_number = 44;
        });
        let health = client.check_yield_health();
        assert!(health.check_executed);
        assert_eq!(health.last_checked_at, 10_000 + HEALTH_CHECK_INTERVAL);
    }

    #[test]
    #[should_panic(expected = "health check in progress")]
    fn test_health_check_rejects_call_while_locked() {
        let (env, _admin, client) = setup();
        env.as_contract(&client.address, || {
            env.storage().instance().set(&HEALTH_LOCK, &true);
        });
        client.check_yield_health();
    }
}
