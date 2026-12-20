#![no_std]

use soroban_sdk::{
    contract, contractclient, contractimpl, contracttype, symbol_short, Address, Env, Symbol, Vec,
};

const DAY_SECS: u64 = 86_400;
const MONTH_SECS: u64 = 30 * DAY_SECS;

use shared::params::{get_param, key_hold_duration_secs, DEFAULT_HOLD_DURATION_SECS};

/// Governance-managed hold duration in seconds (`HOLD_DURATION_SECS`).
fn hold_duration_secs(env: &Env) -> u64 {
    let secs = get_param(env, &key_hold_duration_secs(), DEFAULT_HOLD_DURATION_SECS);
    if secs < 0 {
        DEFAULT_HOLD_DURATION_SECS as u64
    } else {
        secs as u64
    }
}

#[contracttype]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd)]
pub enum KycLevel {
    None = 0,
    Basic = 1,
    Enhanced = 2,
    Institutional = 3,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LimitTier {
    Basic,
    Enhanced,
    Institutional,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
/// Velocity limits for a tier. `None` means the limit is unlimited: the
/// check is skipped entirely and no arithmetic is performed against it.
pub struct LimitConfig {
    pub per_tx_limit: Option<i128>,
    pub daily_limit: Option<i128>,
    pub monthly_limit: Option<i128>,
}

/// True when `used + amount` would exceed `limit`. Unlimited (`None`) limits
/// are never exceeded and never take part in arithmetic. A sum that would
/// overflow `i128` necessarily exceeds any finite limit.
fn exceeds(limit: Option<i128>, used: i128, amount: i128) -> bool {
    match limit {
        None => false,
        Some(limit) => match used.checked_add(amount) {
            Some(total) => total > limit,
            None => true,
        },
    }
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TxRecord {
    pub timestamp: u64,
    pub amount_usd: i128,
}

/// A velocity hold: placed at `placed_at`, treated as cleared once the ledger
/// time passes `expires_at`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UserHoldRecord {
    pub placed_at: u64,
    pub expires_at: u64,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    /// Contract-isolated storage namespace root (#826).
    NamespaceRoot,
    Admin,
    KycRegistry,
    LastDailyReset,
    UserTxs(Address),
    UserOnHold(Address),
}

#[contractclient(name = "KycRegistryClient")]
pub trait KycRegistryTrait {
    fn get_kyc_level(env: Env, user: Address) -> KycLevel;
}

#[contract]
pub struct VelocityLimitsContract;

#[contractimpl]
impl VelocityLimitsContract {
    pub fn initialize(env: Env, admin: Address, kyc_registry: Address) {
        if env.storage().instance().has(&DataKey::Admin) {
            panic!("already initialized");
        }
        admin.require_auth();
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage()
            .instance()
            .set(&DataKey::KycRegistry, &kyc_registry);
        env.storage()
            .instance()
            .set(&DataKey::LastDailyReset, &0u64);
    }

    pub fn set_kyc_registry(env: Env, kyc_registry: Address) {
        Self::require_admin(&env);
        env.storage()
            .instance()
            .set(&DataKey::KycRegistry, &kyc_registry);
    }

    /// Admin-only: record the RBAC contract that authorizes governance
    /// parameter updates (see `shared::params`).
    pub fn init_protocol_params(env: Env, rbac_contract: Address) {
        Self::require_admin(&env);
        shared::params::init_protocol_params(&env, &rbac_contract);
    }

    /// Governance-only: set how long a hold lasts, in seconds.
    pub fn set_hold_duration(env: Env, caller: Address, secs: u64) {
        shared::params::set_param(&env, &caller, &key_hold_duration_secs(), secs as i128);
    }

    /// Current hold duration in seconds.
    pub fn get_hold_duration(env: Env) -> u64 {
        hold_duration_secs(&env)
    }

    /// The stored hold for a user, if any (it may already be expired).
    pub fn get_hold(env: Env, user: Address) -> Option<UserHoldRecord> {
        env.storage().persistent().get(&DataKey::UserOnHold(user))
    }

    pub fn clear_hold(env: Env, user: Address) {
        Self::require_admin(&env);
        env.storage()
            .persistent()
            .remove(&DataKey::UserOnHold(user.clone()));
        env.events()
            .publish((symbol_short!("hold"), symbol_short!("cleared"), user), ());
    }

    pub fn check_and_record(env: Env, user: Address, amount_usd: i128) -> bool {
        if amount_usd <= 0 {
            env.events().publish(
                (Symbol::new(&env, "limit_exceeded"), user),
                (symbol_short!("invalid"), amount_usd),
            );
            return false;
        }

        if Self::is_on_hold(env.clone(), user.clone()) {
            env.events().publish(
                (Symbol::new(&env, "limit_exceeded"), user),
                (symbol_short!("on_hold"), amount_usd),
            );
            return false;
        }

        let now = env.ledger().timestamp();
        let (mut txs, daily_used, monthly_used) = Self::load_usage(&env, &user, now);
        let config = Self::limit_config_for(&env, &user);

        if exceeds(config.per_tx_limit, 0, amount_usd) {
            // Per-transaction cap breach is treated as suspicious activity and auto-holds user.
            env.storage().persistent().set(
                &DataKey::UserOnHold(user.clone()),
                &UserHoldRecord {
                    placed_at: now,
                    expires_at: now.saturating_add(hold_duration_secs(&env)),
                },
            );
            env.events().publish(
                (Symbol::new(&env, "limit_exceeded"), user.clone()),
                (symbol_short!("per_tx"), amount_usd),
            );
            return false;
        }

        if exceeds(config.daily_limit, daily_used, amount_usd) {
            env.events().publish(
                (Symbol::new(&env, "limit_exceeded"), user.clone()),
                (symbol_short!("daily"), amount_usd),
            );
            return false;
        }

        if exceeds(config.monthly_limit, monthly_used, amount_usd) {
            env.events().publish(
                (Symbol::new(&env, "limit_exceeded"), user.clone()),
                (symbol_short!("monthly"), amount_usd),
            );
            return false;
        }

        txs.push_back(TxRecord {
            timestamp: now,
            amount_usd,
        });
        env.storage()
            .persistent()
            .set(&DataKey::UserTxs(user.clone()), &txs);

        env.events().publish(
            (Symbol::new(&env, "limit_checked"), user),
            (
                amount_usd,
                daily_used.saturating_add(amount_usd),
                monthly_used.saturating_add(amount_usd),
            ),
        );
        true
    }

    pub fn get_usage(env: Env, user: Address) -> (i128, i128) {
        let now = env.ledger().timestamp();
        let (_txs, daily_used, monthly_used) = Self::load_usage(&env, &user.clone(), now);
        (daily_used, monthly_used)
    }

    pub fn reset_daily(env: Env) {
        Self::require_admin(&env);

        let now = env.ledger().timestamp();
        let last: u64 = env
            .storage()
            .instance()
            .get(&DataKey::LastDailyReset)
            .unwrap_or(0);

        if last != 0 && now < last.saturating_add(DAY_SECS) {
            panic!("reset too early");
        }

        env.storage().instance().set(&DataKey::LastDailyReset, &now);
        env.events().publish(
            (symbol_short!("daily"), symbol_short!("reset")),
            (last, now),
        );
    }

    pub fn get_tier(env: Env, user: Address) -> LimitTier {
        Self::tier_for_kyc(Self::kyc_level_for(&env, &user))
    }

    pub fn is_on_hold(env: Env, user: Address) -> bool {
        let hold: Option<UserHoldRecord> =
            env.storage().persistent().get(&DataKey::UserOnHold(user));
        match hold {
            // A hold is cleared once the ledger time is past its expiry.
            Some(record) => env.ledger().timestamp() <= record.expires_at,
            None => false,
        }
    }

    fn require_admin(env: &Env) {
        let admin: Address = env
            .storage()
            .instance()
            .get(&DataKey::Admin)
            .expect("not initialized");
        admin.require_auth();
    }

    fn kyc_level_for(env: &Env, user: &Address) -> KycLevel {
        let kyc_registry: Address = env
            .storage()
            .instance()
            .get(&DataKey::KycRegistry)
            .expect("not initialized");
        KycRegistryClient::new(env, &kyc_registry).get_kyc_level(user)
    }

    fn tier_for_kyc(level: KycLevel) -> LimitTier {
        match level {
            KycLevel::Institutional => LimitTier::Institutional,
            KycLevel::Enhanced => LimitTier::Enhanced,
            _ => LimitTier::Basic,
        }
    }

    fn limit_config_for(env: &Env, user: &Address) -> LimitConfig {
        match Self::tier_for_kyc(Self::kyc_level_for(env, user)) {
            LimitTier::Basic => LimitConfig {
                per_tx_limit: Some(500),
                daily_limit: Some(1_000),
                monthly_limit: Some(30_000),
            },
            LimitTier::Enhanced => LimitConfig {
                per_tx_limit: Some(5_000),
                daily_limit: Some(10_000),
                monthly_limit: Some(300_000),
            },
            LimitTier::Institutional => LimitConfig {
                per_tx_limit: None,
                daily_limit: None,
                monthly_limit: None,
            },
        }
    }

    fn load_usage(env: &Env, user: &Address, now: u64) -> (Vec<TxRecord>, i128, i128) {
        let txs: Vec<TxRecord> = env
            .storage()
            .persistent()
            .get(&DataKey::UserTxs(user.clone()))
            .unwrap_or(Vec::new(env));

        let day_start = now.saturating_sub(DAY_SECS);
        let month_start = now.saturating_sub(MONTH_SECS);

        let mut retained = Vec::new(env);
        let mut daily_used = 0i128;
        let mut monthly_used = 0i128;

        for tx in txs.iter() {
            if tx.timestamp >= month_start {
                monthly_used = monthly_used.saturating_add(tx.amount_usd);
                retained.push_back(tx.clone());
                if tx.timestamp >= day_start {
                    daily_used = daily_used.saturating_add(tx.amount_usd);
                }
            }
        }

        (retained, daily_used, monthly_used)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use soroban_sdk::testutils::{Address as _, Ledger};
    use soroban_sdk::{contract, contractimpl};

    #[contracttype]
    #[derive(Clone)]
    enum MockDataKey {
        Level(Address),
    }

    #[contract]
    struct MockKyc;

    #[contractimpl]
    impl MockKyc {
        pub fn set_level(env: Env, user: Address, level: KycLevel) {
            env.storage()
                .persistent()
                .set(&MockDataKey::Level(user), &level);
        }

        pub fn get_kyc_level(env: Env, user: Address) -> KycLevel {
            env.storage()
                .persistent()
                .get(&MockDataKey::Level(user))
                .unwrap_or(KycLevel::None)
        }
    }

    struct Fixture {
        env: Env,
        velocity_id: Address,
        kyc_id: Address,
        user: Address,
    }

    impl Fixture {
        fn setup() -> Self {
            let env = Env::default();
            env.mock_all_auths();

            let admin = Address::generate(&env);
            let user = Address::generate(&env);

            let kyc_id = env.register_contract(None, MockKyc);
            let velocity_id = env.register_contract(None, VelocityLimitsContract);

            let velocity = VelocityLimitsContractClient::new(&env, &velocity_id);
            velocity.initialize(&admin, &kyc_id);

            let kyc = MockKycClient::new(&env, &kyc_id);
            kyc.set_level(&user, &KycLevel::Basic);

            Self {
                env,
                velocity_id,
                kyc_id,
                user,
            }
        }

        fn velocity(&self) -> VelocityLimitsContractClient {
            VelocityLimitsContractClient::new(&self.env, &self.velocity_id)
        }

        fn kyc(&self) -> MockKycClient {
            MockKycClient::new(&self.env, &self.kyc_id)
        }
    }

    #[test]
    fn test_under_limit_passes() {
        let f = Fixture::setup();
        f.env.ledger().set_timestamp(1_000);

        assert!(f.velocity().check_and_record(&f.user, &400));
        let usage = f.velocity().get_usage(&f.user);
        assert_eq!(usage.0, 400);
        assert_eq!(usage.1, 400);
    }

    #[test]
    fn test_over_limit_fails() {
        let f = Fixture::setup();
        f.env.ledger().set_timestamp(1_000);

        assert!(f.velocity().check_and_record(&f.user, &500));
        assert!(!f.velocity().check_and_record(&f.user, &600)); // 500 + 600 > 1000/day

        let usage = f.velocity().get_usage(&f.user);
        assert_eq!(usage.0, 500);
    }

    #[test]
    fn test_daily_reset() {
        let f = Fixture::setup();
        f.env.ledger().set_timestamp(1_000);

        assert!(f.velocity().check_and_record(&f.user, &500));
        assert_eq!(f.velocity().get_usage(&f.user).0, 500);

        // Move past 24h and run the admin-only reset.
        f.env.ledger().set_timestamp(1_000 + DAY_SECS + 1);
        f.velocity().reset_daily();

        // Daily usage drops to zero due to rolling 24h window expiry, monthly stays.
        let usage = f.velocity().get_usage(&f.user);
        assert_eq!(usage.0, 0);
        assert_eq!(usage.1, 500);
    }

    #[test]
    fn test_daily_usage_expires_without_reset() {
        let f = Fixture::setup();
        f.env.ledger().set_timestamp(1_000);

        assert!(f.velocity().check_and_record(&f.user, &500));
        assert_eq!(f.velocity().get_usage(&f.user).0, 500);

        f.env.ledger().set_timestamp(1_000 + DAY_SECS + 1);

        let usage = f.velocity().get_usage(&f.user);
        assert_eq!(usage.0, 0);
        assert_eq!(usage.1, 500);
    }

    #[test]
    fn test_kyc_tier_upgrade_increases_limit() {
        let f = Fixture::setup();
        f.env.ledger().set_timestamp(1_000);

        // Basic: daily 1000
        assert!(f.velocity().check_and_record(&f.user, &500));
        assert!(f.velocity().check_and_record(&f.user, &500));
        assert!(!f.velocity().check_and_record(&f.user, &1));

        // Upgrade to Enhanced and verify higher allowance.
        f.kyc().set_level(&f.user, &KycLevel::Enhanced);
        assert_eq!(f.velocity().get_tier(&f.user), LimitTier::Enhanced);
        assert!(f.velocity().check_and_record(&f.user, &2_000));
    }

    #[test]
    fn test_kyc_expiry_drops_velocity_tier_to_basic() {
        // Simulates issue #678: an Enhanced-tier user whose KYC expires mid-test
        // must immediately fall back to Basic limits on the next check, since
        // velocity_limits re-queries kyc_level_for on every call (no caching).
        let f = Fixture::setup();
        f.env.ledger().set_timestamp(1_000);

        f.kyc().set_level(&f.user, &KycLevel::Enhanced);
        assert_eq!(f.velocity().get_tier(&f.user), LimitTier::Enhanced);
        assert!(f.velocity().check_and_record(&f.user, &5_000));

        // Simulate KYC expiry: mock registry now reports None once "expired".
        f.kyc().set_level(&f.user, &KycLevel::None);

        assert_eq!(f.velocity().get_tier(&f.user), LimitTier::Basic);
        // Enhanced-tier amount now exceeds the Basic per-tx limit (500).
        assert!(!f.velocity().check_and_record(&f.user, &600));
    }

    #[contract]
    struct MockRbac;

    #[contractimpl]
    impl MockRbac {
        pub fn has_role(_env: Env, _role: Symbol, _caller: Address) -> bool {
            true
        }
    }

    #[test]
    fn test_hold_expires_and_user_can_transact_again() {
        let f = Fixture::setup();
        f.env.ledger().set_timestamp(1_000);

        // Exceed the Basic per-tx limit (500): user is put on hold.
        assert!(!f.velocity().check_and_record(&f.user, &600));
        assert!(f.velocity().is_on_hold(&f.user));
        let hold = f.velocity().get_hold(&f.user).unwrap();
        assert_eq!(hold.placed_at, 1_000);
        assert_eq!(hold.expires_at, 1_000 + 86_400);

        // Still held at the expiry boundary; transactions are rejected.
        f.env.ledger().set_timestamp(1_000 + 86_400);
        assert!(f.velocity().is_on_hold(&f.user));
        assert!(!f.velocity().check_and_record(&f.user, &100));

        // Past expiry the hold is cleared and the user can transact.
        f.env.ledger().set_timestamp(1_000 + 86_400 + 1);
        assert!(!f.velocity().is_on_hold(&f.user));
        assert!(f.velocity().check_and_record(&f.user, &100));
    }

    #[test]
    fn test_hold_duration_is_governance_configurable() {
        let f = Fixture::setup();
        f.env.ledger().set_timestamp(1_000);
        let rbac = f.env.register_contract(None, MockRbac);
        let governance = Address::generate(&f.env);
        f.velocity().init_protocol_params(&rbac);

        assert_eq!(f.velocity().get_hold_duration(), 86_400);
        f.velocity().set_hold_duration(&governance, &60);
        assert_eq!(f.velocity().get_hold_duration(), 60);

        assert!(!f.velocity().check_and_record(&f.user, &600));
        assert_eq!(f.velocity().get_hold(&f.user).unwrap().expires_at, 1_060);

        f.env.ledger().set_timestamp(1_061);
        assert!(!f.velocity().is_on_hold(&f.user));
    }

    #[test]
    fn test_admin_clear_hold_removes_hold_immediately() {
        let f = Fixture::setup();
        f.env.ledger().set_timestamp(1_000);

        assert!(!f.velocity().check_and_record(&f.user, &600));
        assert!(f.velocity().is_on_hold(&f.user));

        f.velocity().clear_hold(&f.user);
        assert!(!f.velocity().is_on_hold(&f.user));
        assert_eq!(f.velocity().get_hold(&f.user), None);
    }

    // ── #1553: unlimited tier must not overflow ────────────────────────────

    #[test]
    fn test_institutional_user_can_transact_max_amount_without_panic() {
        let f = Fixture::setup();
        f.env.ledger().set_timestamp(1_000);
        f.kyc().set_level(&f.user, &KycLevel::Institutional);
        assert_eq!(f.velocity().get_tier(&f.user), LimitTier::Institutional);

        assert!(f.velocity().check_and_record(&f.user, &i128::MAX));
        // Usage is already i128::MAX; further transfers must still succeed
        // because no arithmetic is performed against an unlimited limit.
        assert!(f.velocity().check_and_record(&f.user, &i128::MAX));
        assert!(f.velocity().check_and_record(&f.user, &1));
        assert!(!f.velocity().is_on_hold(&f.user));
    }

    #[test]
    fn test_institutional_user_large_repeated_transfers() {
        let f = Fixture::setup();
        f.env.ledger().set_timestamp(1_000);
        f.kyc().set_level(&f.user, &KycLevel::Institutional);

        let big = i128::MAX / 2;
        for _ in 0..4 {
            assert!(f.velocity().check_and_record(&f.user, &big));
        }
    }

    #[test]
    fn test_limited_tier_overflowing_sum_is_rejected_not_panicking() {
        let f = Fixture::setup();
        f.env.ledger().set_timestamp(1_000);
        f.kyc().set_level(&f.user, &KycLevel::Institutional);
        assert!(f.velocity().check_and_record(&f.user, &i128::MAX));

        // Downgrade: usage near i128::MAX + any amount would overflow; the
        // limit check must reject cleanly instead of panicking.
        f.kyc().set_level(&f.user, &KycLevel::Enhanced);
        assert!(!f.velocity().check_and_record(&f.user, &100));
    }

    #[test]
    fn test_exceeds_helper() {
        assert!(!exceeds(None, i128::MAX, i128::MAX));
        assert!(exceeds(Some(100), i128::MAX, 1));
        assert!(exceeds(Some(100), 50, 51));
        assert!(!exceeds(Some(100), 50, 50));
    }
}
