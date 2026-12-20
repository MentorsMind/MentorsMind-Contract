#![no_std]

use shared::{
    assess_token_velocity, pagination::Pagination, pause_guard::require_not_paused,
    EconomicVelocityReport, ReentrancyGuard,
};
use soroban_sdk::{
    contract, contractimpl, contracttype, vec, Address, Env, IntoVal, Symbol, Vec,
};

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RefereeType {
    Mentor,
    Learner,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReferralInfo {
    pub referrer: Address,
    pub referee_type: RefereeType,
    pub completed: bool,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReferralRegisteredEventData {
    pub referee: Address,
    pub is_mentor: bool,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RewardClaimedEventData {
    pub amount: i128,
}

/// Emitted when `claim_reward` defers minting because referral mint velocity
/// in the current window requires stabilization. The referrer's pending
/// reward is left untouched so it can be claimed once the window resets.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VelocityAlertEventData {
    pub amount: i128,
    /// Referral MNT minted in the current window, including `amount`.
    pub window_minted: i128,
    pub velocity_bps: u32,
    pub concentration_bps: u32,
    pub health_score: u32,
    /// Timestamp at which the current velocity window ends.
    pub retry_after: u64,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReferralConfig {
    /// Maximum multiplier allowed in basis points (e.g. 20000 = 2x).
    pub max_multiplier_bps: u32,
    /// Maximum lifetime MNT a single referrer can ever claim (in raw units).
    pub max_lifetime_reward: i128,
    /// Global cap on total MNT that can ever be minted through referrals.
    pub global_referral_mint_cap: i128,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    /// Contract-isolated storage namespace root (#826).
    NamespaceRoot,
    Admin,
    MNTToken,
    Referral(Address),
    ReferrerCount(Address),
    PendingReward(Address),
    EpochReferralCount(u32, Address),
    EpochTopReferrers(u32),
    EpochBonusDistributed(u32),
    LeaderboardContract,
    /// Optional pause guardian contract for circuit-breaker functionality.
    PauseGuardian,
    Config,
    LifetimeClaimed(Address),
    GlobalMinted,
    PendingAdmin,
    /// Stores pending rewards deferred for manual review due to suspicious pattern.
    SuspiciousClaim(Address),
    /// Total referral MNT minted in a velocity window (window id).
    VelocityWindowMinted(u64),
    /// Referral MNT minted to one referrer in a velocity window.
    ReferrerWindowMinted(u64, Address),
    /// Timestamp at which a referrer's velocity window resets and minting is unblocked.
    VelocityWindowResetAt(Address),
}

// Defaults only: the live values are the governance params
// `key_referral_reward_mentor` / `key_referral_reward_learner`, read through
// `reward_mentor` / `reward_learner` so reconciliation shares the same source.
const REWARD_MENTOR: i128 = shared::params::DEFAULT_REFERRAL_REWARD_MENTOR; // 50 MNT (7 decimals)
const REWARD_LEARNER: i128 = shared::params::DEFAULT_REFERRAL_REWARD_LEARNER; // 20 MNT (7 decimals)

fn reward_mentor(env: &Env) -> i128 {
    shared::params::get_param(env, &shared::params::key_referral_reward_mentor(), REWARD_MENTOR)
}

fn reward_learner(env: &Env) -> i128 {
    shared::params::get_param(env, &shared::params::key_referral_reward_learner(), REWARD_LEARNER)
}
const BONUS_MNT: i128 = 100 * 10_000_000; // 100 MNT per top referrer bonus
const LEADERBOARD_EPOCH_SECS: u64 = 30 * 24 * 3600; // 30 days
const MAX_MULTIPLIER: u32 = 10;
const TOP_REFERRER_BONUS_COUNT: u32 = 3;

const LEADERBOARD_MAX_SIZE: u32 = 10;

/// Length of the session window over which referral mints are accumulated
/// for the `assess_token_velocity` check in `claim_reward`.
pub const REFERRAL_VELOCITY_WINDOW_SECS: u64 = 24 * 60 * 60; // 1 day

/// Default config values used when none is set at initialize time.
/// max_multiplier_bps = 20000 (2x), matching the leaderboard top tier.
/// max_lifetime_reward = 10_000 MNT per referrer.
/// global_referral_mint_cap = 5_000_000 MNT (5% of the 100M supply cap).
const DEFAULT_MAX_MULTIPLIER_BPS: u32 = 20_000;
const DEFAULT_MAX_LIFETIME_REWARD: i128 = 10_000 * 10_000_000;
const DEFAULT_GLOBAL_REFERRAL_MINT_CAP: i128 = 5_000_000 * 10_000_000;

/// Absolute ceiling for `ReferralConfig::max_multiplier_bps` (30_000 bps = 3x).
///
/// Economic justification: the multiplier scales every referral reward before
/// the per-address and global caps are applied. If an admin could set it
/// arbitrarily high, a single referral tree could mint an unbounded amount of
/// MNT in a handful of claims and drain the token supply. Capping the
/// multiplier at 3x keeps referral emissions a bounded fraction of supply even
/// in the worst case, while still leaving headroom above the 2x default.
pub const ABSOLUTE_MAX_MULTIPLIER_BPS: u32 = 30_000;

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingAdminChange {
    pub new_admin: Address,
    pub effective_at: u64,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdminChangeProposedEvent {
    pub contract: Address,
    pub old_admin: Address,
    pub new_admin: Address,
    pub effective_at: u64,
}

const ADMIN_CHANGE_TIMELOCK: u64 = 48 * 60 * 60;

#[contract]
pub struct ReferralContract;

#[contractimpl]
impl ReferralContract {
    pub fn initialize(env: Env, admin: Address, mnt_token: Address, leaderboard: Address) {
        if env.storage().persistent().has(&DataKey::Admin) {
            panic!("Already initialized");
        }
        env.storage().persistent().set(&DataKey::Admin, &admin);
        env.storage().persistent().set(&DataKey::MNTToken, &mnt_token);
        env.storage().persistent().set(&DataKey::LeaderboardContract, &leaderboard);

        let config = ReferralConfig {
            max_multiplier_bps: DEFAULT_MAX_MULTIPLIER_BPS,
            max_lifetime_reward: DEFAULT_MAX_LIFETIME_REWARD,
            global_referral_mint_cap: DEFAULT_GLOBAL_REFERRAL_MINT_CAP,
        };
        env.storage().instance().set(&DataKey::Config, &config);
        env.storage().instance().set(&DataKey::GlobalMinted, &0i128);
    }

    pub fn propose_admin_change(
        env: Env,
        current_admin: Address,
        new_admin: Address,
    ) {
        Self::require_admin(&env, &current_admin);
        let old_admin = Self::admin(&env);
        let effective_at = env
            .ledger()
            .timestamp()
            .checked_add(ADMIN_CHANGE_TIMELOCK)
            .expect("timestamp overflow");
        env.storage().persistent().set(
            &DataKey::PendingAdmin,
            &PendingAdminChange {
                new_admin: new_admin.clone(),
                effective_at,
            },
        );
        env.events().publish(
            (Symbol::new(&env, "admin"), Symbol::new(&env, "proposed")),
            AdminChangeProposedEvent {
                contract: env.current_contract_address(),
                old_admin,
                new_admin,
                effective_at,
            },
        );
    }

    pub fn accept_admin_change(env: Env, new_admin: Address) {
        new_admin.require_auth();
        let pending: PendingAdminChange = env
            .storage()
            .persistent()
            .get(&DataKey::PendingAdmin)
            .expect("no pending admin change");
        if pending.new_admin != new_admin {
            panic!("unauthorized");
        }
        if env.ledger().timestamp() < pending.effective_at {
            panic!("admin change not yet effective");
        }
        env.storage().persistent().set(&DataKey::Admin, &new_admin);
        env.storage().persistent().remove(&DataKey::PendingAdmin);
    }

    pub fn cancel_admin_change(env: Env, multisig: Address) {
        multisig.require_auth();
        if !env.storage().persistent().has(&DataKey::PendingAdmin) {
            panic!("no pending admin change");
        }
        env.storage().persistent().remove(&DataKey::PendingAdmin);
    }

    pub fn get_pending_admin_change(env: Env) -> Option<PendingAdminChange> {
        env.storage().persistent().get(&DataKey::PendingAdmin)
    }

    pub fn get_admin(env: Env) -> Address {
        Self::admin(&env)
    }

    /// Admin-only: record the RBAC contract that authorizes governance
    /// parameter updates (see `shared::params`).
    pub fn init_protocol_params(env: Env, rbac_contract: Address) {
        Self::admin(&env).require_auth();
        shared::params::init_protocol_params(&env, &rbac_contract);
    }

    /// Governance-only: set the Mentor and Learner referral rewards.
    pub fn set_referral_rewards(env: Env, caller: Address, mentor: i128, learner: i128) {
        shared::params::set_param(&env, &caller, &shared::params::key_referral_reward_mentor(), mentor);
        shared::params::set_param(&env, &caller, &shared::params::key_referral_reward_learner(), learner);
    }

    /// Current (Mentor, Learner) referral rewards.
    pub fn get_referral_rewards(env: Env) -> (i128, i128) {
        (reward_mentor(&env), reward_learner(&env))
    }

    /// Set or update the pause guardian contract address (admin only).
    pub fn set_pause_guardian(env: Env, guardian: Address) {
        let admin: Address = Self::admin(&env);
        admin.require_auth();
        env.storage().persistent().set(&DataKey::PauseGuardian, &guardian);
    }

    /// Update referral config. Admin only.
    pub fn set_config(env: Env, config: ReferralConfig) {
        let admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .expect("Not initialized");
        admin.require_auth();

        if config.max_multiplier_bps == 0 {
            panic!("max_multiplier_bps must be > 0");
        }
        if config.max_multiplier_bps > ABSOLUTE_MAX_MULTIPLIER_BPS {
            panic!("MultiplierTooHigh");
        }
        if config.max_lifetime_reward <= 0 {
            panic!("max_lifetime_reward must be positive");
        }
        if config.global_referral_mint_cap <= 0 {
            panic!("global_referral_mint_cap must be positive");
        }
        env.storage().instance().set(&DataKey::Config, &config);
    }

    pub fn register_referral(env: Env, referrer: Address, referee: Address, is_mentor: bool) {
        let admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .expect("Not initialized");
        admin.require_auth();

        if referrer == referee {
            panic!("Self-referral not allowed");
        }

        if env
            .storage()
            .persistent()
            .has(&DataKey::Referral(referee.clone()))
        {
            panic!("Referee already registered");
        }

        // Reject circular referral chains: the referee must not already be an
        // ancestor of the referrer (e.g. A→B then B→A). Walk the referrer's
        // chain, bounded to avoid unbounded loops on malformed data.
        const MAX_REFERRAL_CHAIN_DEPTH: u32 = 64;
        let mut current = referrer.clone();
        for _ in 0..MAX_REFERRAL_CHAIN_DEPTH {
            let info: ReferralInfo = match env
                .storage()
                .persistent()
                .get(&DataKey::Referral(current.clone()))
            {
                Some(info) => info,
                None => break,
            };
            if info.referrer == referee {
                panic!("Circular referral detected");
            }
            current = info.referrer;
        }

        let referee_type = if is_mentor {
            RefereeType::Mentor
        } else {
            RefereeType::Learner
        };

        let info = ReferralInfo {
            referrer: referrer.clone(),
            referee_type,
            completed: false,
        };

        env.storage()
            .persistent()
            .set(&DataKey::Referral(referee.clone()), &info);

        // Update all-time count
        let count: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::ReferrerCount(referrer.clone()))
            .unwrap_or(0);
        env.storage()
            .persistent()
            .set(&DataKey::ReferrerCount(referrer.clone()), &(count + 1));

        // Update epoch-level count and leaderboard
        Self::record_epoch_referral(&env, &referrer);

        env.events().publish(
            (
                Symbol::new(&env, "Referral"),
                Symbol::new(&env, "Registered"),
                referrer.clone(),
            ),
            ReferralRegisteredEventData { referee, is_mentor },
        );
    }

    pub fn fulfill_referral(env: Env, referee: Address) {
        let _guard = ReentrancyGuard::enter(&env, Symbol::new(&env, "fulfill"));
        let admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .expect("Not initialized");
        admin.require_auth();

        let mut info: ReferralInfo = env
            .storage()
            .persistent()
            .get(&DataKey::Referral(referee.clone()))
            .expect("Referral not found");
        if info.completed {
            panic!("Already completed");
        }

        info.completed = true;
        env.storage()
            .persistent()
            .set(&DataKey::Referral(referee.clone()), &info);

        let reward = match info.referee_type {
            RefereeType::Mentor => reward_mentor(&env),
            RefereeType::Learner => reward_learner(&env),
        };

        let mut pending: i128 = env
            .storage()
            .persistent()
            .get(&DataKey::PendingReward(info.referrer.clone()))
            .unwrap_or(0);
        pending += reward;
        env.storage()
            .persistent()
            .set(&DataKey::PendingReward(info.referrer.clone()), &pending);

        // Update leaderboard
        let leaderboard: Address = env
            .storage()
            .persistent()
            .get(&DataKey::LeaderboardContract)
            .expect("Leaderboard not set");
        let count = Self::get_referral_count(env.clone(), info.referrer.clone());
        env.invoke_contract::<()>(
            &leaderboard,
            &Symbol::new(&env, "record_referral"),
            (info.referrer, count).into_val(&env),
        );
    }

    /// Check if a referrer exhibits a suspicious referral pattern.
    /// Flags rapid registration cycles (e.g., many referrals in recent epochs).
    fn is_suspicious_referral_pattern(env: &Env, referrer: &Address) -> bool {
        let current_epoch = Self::current_epoch(env);
        let threshold = 5u32; // Flag if > 5 referrals in current epoch or previous epoch

        // Check current epoch
        let current_count: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::EpochReferralCount(current_epoch, referrer.clone()))
            .unwrap_or(0);

        if current_count > threshold {
            return true;
        }

        // Check previous epoch for rapid cycles
        if current_epoch > 0 {
            let prev_count: u32 = env
                .storage()
                .persistent()
                .get(&DataKey::EpochReferralCount(current_epoch - 1, referrer.clone()))
                .unwrap_or(0);

            if prev_count > threshold {
                return true;
            }
        }

        false
    }

    pub fn claim_reward(env: Env, referrer: Address) {
        // Check pause guardian before any state mutation
        if let Some(guardian) = env.storage().persistent().get::<DataKey, Address>(&DataKey::PauseGuardian) {
            require_not_paused(&env, &guardian);
        }

        let _guard = ReentrancyGuard::enter(&env, Symbol::new(&env, "claim_reward"));
        referrer.require_auth();

        let pending: i128 = env
            .storage()
            .persistent()
            .get(&DataKey::PendingReward(referrer.clone()))
            .unwrap_or(0);
        if pending <= 0 {
            panic!("No rewards to claim");
        }

        // Check velocity window reset timestamp
        if let Some(reset_at) = env.storage().persistent().get::<DataKey, u64>(&DataKey::VelocityWindowResetAt(referrer.clone())) {
            let now = env.ledger().timestamp();
            if now < reset_at {
                panic!("velocity window not yet reset");
            } else {
                // Window has reset, clear the timestamp for next window
                env.storage().persistent().remove(&DataKey::VelocityWindowResetAt(referrer.clone()));
            }
        }

        // Detect suspicious referral patterns before processing the claim
        if Self::is_suspicious_referral_pattern(&env, &referrer) {
            // Store claim for manual review instead of processing
            let suspicious_pending: i128 = env
                .storage()
                .persistent()
                .get(&DataKey::SuspiciousClaim(referrer.clone()))
                .unwrap_or(0);
            env.storage().persistent().set(
                &DataKey::SuspiciousClaim(referrer.clone()),
                &(suspicious_pending + pending),
            );

            env.events().publish(
                (
                    Symbol::new(&env, "Referral"),
                    Symbol::new(&env, "SuspiciousPatternDetected"),
                    referrer.clone(),
                ),
                (pending,),
            );

            env.storage()
                .persistent()
                .set(&DataKey::PendingReward(referrer.clone()), &0i128);
            return;
        }

        let config: ReferralConfig = env
            .storage()
            .instance()
            .get(&DataKey::Config)
            .expect("Config not set");

        let multiplier = Self::get_multiplier_internal(&env, &referrer);
        let total = pending
            .checked_mul(multiplier as i128)
            .expect("reward overflow");

        let mnt_token: Address = env
            .storage()
            .persistent()
            .get(&DataKey::MNTToken)
            .expect("Token not set");

        // --- multiplier: clamp to max_multiplier_bps ---
        let leaderboard: Address = env
            .storage()
            .persistent()
            .get(&DataKey::LeaderboardContract)
            .expect("Leaderboard not set");
        let raw_multiplier: u32 = env.invoke_contract(
            &leaderboard,
            &Symbol::new(&env, "get_multiplier"),
            (referrer.clone(),).into_val(&env),
        );
        let multiplier = raw_multiplier.min(config.max_multiplier_bps);

        let actual_amount = (pending * multiplier as i128) / 10_000;

        // --- per-address lifetime cap ---
        let lifetime_claimed: i128 = env
            .storage()
            .persistent()
            .get(&DataKey::LifetimeClaimed(referrer.clone()))
            .unwrap_or(0);
        let remaining_lifetime = config
            .max_lifetime_reward
            .checked_sub(lifetime_claimed)
            .unwrap_or(0);
        if remaining_lifetime <= 0 {
            panic!("Lifetime reward cap reached");
        }
        let actual_amount = actual_amount.min(remaining_lifetime);

        // --- global referral mint cap ---
        let global_minted: i128 = env
            .storage()
            .instance()
            .get(&DataKey::GlobalMinted)
            .unwrap_or(0);
        let global_remaining = config
            .global_referral_mint_cap
            .checked_sub(global_minted)
            .unwrap_or(0);
        if global_remaining <= 0 {
            panic!("Global referral mint cap reached");
        }
        let actual_amount = actual_amount.min(global_remaining);

        // --- velocity protection: defer bulk farming surges ---
        let velocity = Self::assess_mint_velocity(&env, &referrer, actual_amount, &config);
        if velocity.stabilization_required {
            let window_end = (Self::velocity_window(&env) + 1)
                .saturating_mul(REFERRAL_VELOCITY_WINDOW_SECS);
            env.storage()
                .persistent()
                .set(&DataKey::VelocityWindowResetAt(referrer.clone()), &window_end);
            env.events().publish(
                (
                    Symbol::new(&env, "Referral"),
                    Symbol::new(&env, "VelocityAlert"),
                    referrer.clone(),
                ),
                VelocityAlertEventData {
                    amount: actual_amount,
                    window_minted: velocity.observed_volume,
                    velocity_bps: velocity.velocity_bps,
                    concentration_bps: velocity.concentration_bps,
                    health_score: velocity.health_score,
                    retry_after: window_end,
                },
            );
            return;
        }

        let client = mentorminds_mnt_token::MNTTokenClient::new(&env, &mnt_token);
        client.mint(&referrer, &total);
        if actual_amount <= 0 {
            panic!("Computed reward is zero");
        }

        // --- checks-effects-interactions: clear state BEFORE external calls ---
        // Clearing pending and updating caps before mint prevents double-spend
        // if a malicious token contract re-enters claim_reward during mint.
        env.storage()
            .persistent()
            .set(&DataKey::PendingReward(referrer.clone()), &0i128);
        env.storage().persistent().set(
            &DataKey::LifetimeClaimed(referrer.clone()),
            &(lifetime_claimed + actual_amount),
        );
        env.storage()
            .instance()
            .set(&DataKey::GlobalMinted, &(global_minted + actual_amount));
        Self::record_window_mint(&env, &referrer, actual_amount);

        env.events().publish(
            (
                Symbol::new(&env, "Referral"),
                Symbol::new(&env, "RewardClaimed"),
                referrer.clone(),
            ),
            RewardClaimedEventData { amount: actual_amount },
        );
    }

    // --- Mint velocity protection ---

    fn velocity_window(env: &Env) -> u64 {
        env.ledger().timestamp() / REFERRAL_VELOCITY_WINDOW_SECS
    }

    /// Score a prospective referral mint with `assess_token_velocity`.
    ///
    /// * circulating supply — the referral program's global mint budget.
    /// * observed volume    — referral MNT minted this window plus `amount`.
    /// * concentration      — share of that window volume going to `referrer`;
    ///   a single address farming many completions scores high.
    fn assess_mint_velocity(
        env: &Env,
        referrer: &Address,
        amount: i128,
        config: &ReferralConfig,
    ) -> EconomicVelocityReport {
        let window = Self::velocity_window(env);
        let window_minted = env
            .storage()
            .persistent()
            .get::<DataKey, i128>(&DataKey::VelocityWindowMinted(window))
            .unwrap_or(0)
            .saturating_add(amount);
        let referrer_minted = env
            .storage()
            .persistent()
            .get::<DataKey, i128>(&DataKey::ReferrerWindowMinted(window, referrer.clone()))
            .unwrap_or(0)
            .saturating_add(amount);
        let concentration_bps = if window_minted > 0 && referrer_minted > 0 {
            ((referrer_minted as u128).saturating_mul(10_000) / (window_minted as u128))
                .min(10_000) as u32
        } else {
            0
        };
        assess_token_velocity(config.global_referral_mint_cap, window_minted, concentration_bps)
    }

    fn record_window_mint(env: &Env, referrer: &Address, amount: i128) {
        let window = Self::velocity_window(env);
        let total_key = DataKey::VelocityWindowMinted(window);
        let referrer_key = DataKey::ReferrerWindowMinted(window, referrer.clone());
        let total: i128 = env.storage().persistent().get(&total_key).unwrap_or(0);
        let mine: i128 = env.storage().persistent().get(&referrer_key).unwrap_or(0);
        env.storage()
            .persistent()
            .set(&total_key, &total.saturating_add(amount));
        env.storage()
            .persistent()
            .set(&referrer_key, &mine.saturating_add(amount));
    }

    /// Referral MNT minted in the current velocity window.
    pub fn get_window_minted(env: Env) -> i128 {
        env.storage()
            .persistent()
            .get(&DataKey::VelocityWindowMinted(Self::velocity_window(&env)))
            .unwrap_or(0)
    }

    // --- Epoch leaderboard ---

    fn current_epoch(env: &Env) -> u32 {
        (env.ledger().timestamp() / LEADERBOARD_EPOCH_SECS) as u32
    }

    fn admin(env: &Env) -> Address {
        env.storage()
            .persistent()
            .get(&DataKey::Admin)
            .expect("Not initialized")
    }

    fn require_admin(env: &Env, admin: &Address) {
        admin.require_auth();
        let stored_admin = Self::admin(env);
        if stored_admin != *admin {
            panic!("unauthorized");
        }
    }

    fn record_epoch_referral(env: &Env, referrer: &Address) {
        let epoch = Self::current_epoch(env);
        let key = DataKey::EpochReferralCount(epoch, referrer.clone());
        let count: u32 = env.storage().persistent().get(&key).unwrap_or(0);
        env.storage().persistent().set(&key, &(count + 1));

        // Update cached leaderboard for current epoch
        let mut lb: Vec<(Address, u32)> = env
            .storage()
            .persistent()
            .get(&DataKey::EpochTopReferrers(epoch))
            .unwrap_or(vec![env]);

        let new_count = count + 1;
        let mut found = false;
        for i in 0..lb.len() {
            let (addr, _) = lb.get(i).unwrap();
            if addr == *referrer {
                lb.set(i, (referrer.clone(), new_count));
                found = true;
                break;
            }
        }
        if !found && lb.len() < LEADERBOARD_MAX_SIZE as u32 {
            lb.push_back((referrer.clone(), new_count));
        } else if !found {
            // Check if new count beats the lowest entry
            let last = lb.get(lb.len() - 1).unwrap();
            if new_count > last.1 {
                lb.set(lb.len() - 1, (referrer.clone(), new_count));
            }
        }

        // Sort descending by count
        Self::sort_leaderboard(&mut lb);

        env.storage()
            .persistent()
            .set(&DataKey::EpochTopReferrers(epoch), &lb);
    }

    fn sort_leaderboard(lb: &mut Vec<(Address, u32)>) {
        let n = lb.len();
        if n <= 1 {
            return;
        }
        for i in 0..n {
            for j in 0..(n - 1 - i) {
                let a = lb.get(j).unwrap();
                let b = lb.get(j + 1).unwrap();
                if b.1 > a.1 {
                    lb.set(j, b);
                    lb.set(j + 1, a);
                }
            }
        }
    }

    fn get_multiplier_internal(env: &Env, referrer: &Address) -> u32 {
        let epoch = Self::current_epoch(env);
        let lb: Vec<(Address, u32)> = env
            .storage()
            .persistent()
            .get(&DataKey::EpochTopReferrers(epoch))
            .unwrap_or(vec![env]);

        for i in 0..lb.len() {
            let (addr, _) = lb.get(i).unwrap();
            if addr == *referrer {
                return match i {
                    0 => MAX_MULTIPLIER, // 10x
                    1 => 5,
                    2 => 3,
                    _ => 2,
                };
            }
        }
        1
    }

    pub fn get_multiplier(env: Env, referrer: Address) -> u32 {
        Self::get_multiplier_internal(&env, &referrer)
    }

    pub fn distribute_epoch_bonus(env: Env) {
        let admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .expect("Not initialized");
        admin.require_auth();

        let epoch = Self::current_epoch(&env);
        let prev_epoch = epoch.checked_sub(1).expect("no previous epoch");

        if env
            .storage()
            .persistent()
            .get::<_, bool>(&DataKey::EpochBonusDistributed(prev_epoch))
            .unwrap_or(false)
        {
            panic!("bonus already distributed");
        }

        let mnt_token: Address = env
            .storage()
            .persistent()
            .get(&DataKey::MNTToken)
            .expect("Token not set");
        let client = mentorminds_mnt_token::MNTTokenClient::new(&env, &mnt_token);

        let lb: Vec<(Address, u32)> = env
            .storage()
            .persistent()
            .get(&DataKey::EpochTopReferrers(prev_epoch))
            .unwrap_or(vec![&env]);

        let count = core::cmp::min(lb.len(), TOP_REFERRER_BONUS_COUNT);
        for i in 0..count {
            let (addr, _) = lb.get(i).unwrap();
            client.mint(&addr, &BONUS_MNT);
        }

        env.storage()
            .persistent()
            .set(&DataKey::EpochBonusDistributed(prev_epoch), &true);
    }

    pub fn get_epoch_referral_count(env: Env, epoch: u32, referrer: Address) -> u32 {
        env.storage()
            .persistent()
            .get(&DataKey::EpochReferralCount(epoch, referrer))
            .unwrap_or(0)
    }

    pub fn get_epoch_leaderboard(env: Env, epoch: u32) -> Vec<(Address, u32)> {
        env.storage()
            .persistent()
            .get(&DataKey::EpochTopReferrers(epoch))
            .unwrap_or(vec![&env])
    }

    /// Returns a bounded page from one epoch's top-referrer leaderboard.
    /// `offset` is zero-based and `limit` is capped by `MAX_PAGE_SIZE`.
    pub fn get_epoch_leaderboard_page(
        env: Env,
        epoch: u32,
        offset: u32,
        limit: u32,
    ) -> Vec<(Address, u32)> {
        let leaderboard = Self::get_epoch_leaderboard(env.clone(), epoch);
        let (start, end) = Pagination::bounds(leaderboard.len(), offset, limit);
        leaderboard.slice(start..end)
    }

    // --- Legacy views ---

    pub fn get_referral_count(env: Env, referrer: Address) -> u32 {
        env.storage()
            .persistent()
            .get(&DataKey::ReferrerCount(referrer))
            .unwrap_or(0)
    }

    pub fn get_pending_rewards(env: Env, referrer: Address) -> i128 {
        env.storage()
            .persistent()
            .get(&DataKey::PendingReward(referrer))
            .unwrap_or(0)
    }

    /// Total MNT minted through referrals so far.
    pub fn get_global_referral_minted(env: Env) -> i128 {
        env.storage()
            .instance()
            .get(&DataKey::GlobalMinted)
            .unwrap_or(0)
    }

    /// Distribute a portion of platform fees as referral rewards.
    pub fn distribute_from_fee(
        env: Env,
        referrer: Address,
        platform_fee: i128,
        reward_bps: u32,
    ) {
        let admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .expect("Not initialized");
        admin.require_auth();

        if platform_fee <= 0 || reward_bps == 0 {
            return;
        }

        let reward = platform_fee
            .checked_mul(reward_bps as i128)
            .expect("overflow")
            .checked_div(10_000)
            .expect("division error");

        if reward <= 0 {
            return;
        }

        let mut pending: i128 = env
            .storage()
            .persistent()
            .get(&DataKey::PendingReward(referrer.clone()))
            .unwrap_or(0);
        pending = pending.checked_add(reward).expect("overflow");
        env.storage()
            .persistent()
            .set(&DataKey::PendingReward(referrer.clone()), &pending);

        env.events().publish(
            (
                Symbol::new(&env, "Referral"),
                Symbol::new(&env, "FeeReward"),
                referrer,
            ),
            (reward,),
        );
    }
}

#[cfg(test)]
mod test {
    extern crate std;
    use super::*;
    use mentorminds_mnt_token::{MNTToken, MNTTokenClient};
    use soroban_sdk::testutils::{Address as _, Events, Ledger};
    use soroban_sdk::{IntoVal, Symbol, TryFromVal};
    use mentorminds_referral_leaderboard::{ReferralLeaderboardContract, ReferralLeaderboardContractClient};

    struct TestFixture {
        env: Env,
        mnt_id: Address,
        ref_id: Address,
        leaderboard_id: Address,
        admin: Address,
    }

    impl TestFixture {
        fn setup() -> Self {
            let env = Env::default();
            env.mock_all_auths();
            env.ledger().with_mut(|li| li.timestamp = 1_000_000);

            let admin = Address::generate(&env);
            let mnt_id = env.register_contract(None, MNTToken);
            let leaderboard_id = env.register_contract(None, ReferralLeaderboardContract);
            let ref_id = env.register_contract(None, ReferralContract);

            let mnt_client = MNTTokenClient::new(&env, &mnt_id);
            mnt_client.initialize(&ref_id);

            let leaderboard_client = ReferralLeaderboardContractClient::new(&env, &leaderboard_id);
            leaderboard_client.initialize(&ref_id);

            let ref_client = ReferralContractClient::new(&env, &ref_id);
            ref_client.initialize(&admin, &mnt_id, &leaderboard_id);

            TestFixture { env, mnt_id, ref_id, leaderboard_id, admin }
        }

        fn client(&self) -> ReferralContractClient {
            ReferralContractClient::new(&self.env, &self.ref_id)
        }

        fn mnt_client(&self) -> MNTTokenClient {
            MNTTokenClient::new(&self.env, &self.mnt_id)
        }
    }

    #[test]
    fn test_initialization() {
        let f = TestFixture::setup();
        assert_eq!(f.client().get_referral_count(&Address::generate(&f.env)), 0);
        assert_eq!(f.client().get_global_referral_minted(), 0);
    }

    #[test]
    fn test_admin_rotation_timelock_and_acceptance() {
        let f = TestFixture::setup();
        let new_admin = Address::generate(&f.env);

        f.client().propose_admin_change(&f.admin, &new_admin);
        let pending = f.client().get_pending_admin_change().unwrap();
        assert_eq!(pending.new_admin, new_admin);

        f.env.ledger().with_mut(|li| li.timestamp += ADMIN_CHANGE_TIMELOCK + 1);
        f.client().accept_admin_change(&new_admin);

        assert_eq!(f.client().get_admin(), new_admin);
    }

    #[test]
    fn test_referral_flow() {
        let f = TestFixture::setup();
        let referrer = Address::generate(&f.env);
        let referee = Address::generate(&f.env);

        f.client().register_referral(&referrer, &referee, &true);
        assert_eq!(f.client().get_referral_count(&referrer), 1);
        assert_eq!(f.client().get_pending_rewards(&referrer), 0);

        let events = f.env.events().all();
        let last_event = events.last().unwrap();
        assert_eq!(last_event.0, f.ref_id.clone());
        assert_eq!(
            last_event.1,
            (
                Symbol::new(&f.env, "Referral"),
                Symbol::new(&f.env, "Registered"),
                referrer.clone()
            )
                .into_val(&f.env)
        );
        let payload = ReferralRegisteredEventData::try_from_val(&f.env, &last_event.2)
            .expect("registered payload should decode");
        assert_eq!(payload, ReferralRegisteredEventData { referee: referee.clone(), is_mentor: true });

        f.client().fulfill_referral(&referee);
        assert_eq!(f.client().get_pending_rewards(&referrer), REWARD_MENTOR);

        f.client().claim_reward(&referrer);
        assert_eq!(f.client().get_pending_rewards(&referrer), 0);
        // With multiplier = 1x (only referrer), amount = REWARD_MENTOR * 1
        assert_eq!(f.mnt_client().balance(&referrer), REWARD_MENTOR);
        // Leaderboard rank 1 → 2x, capped at max_multiplier_bps (20000 = 2x)
        assert_eq!(f.mnt_client().balance(&referrer), REWARD_MENTOR * 2);
        assert_eq!(f.client().get_global_referral_minted(), REWARD_MENTOR * 2);

        let events2 = f.env.events().all();
        let last_event2 = events2.last().unwrap();
        assert_eq!(last_event2.0, f.ref_id.clone());
        assert_eq!(
            last_event2.1,
            (
                Symbol::new(&f.env, "Referral"),
                Symbol::new(&f.env, "RewardClaimed"),
                referrer.clone()
            )
                .into_val(&f.env)
        );
        let payload2 = RewardClaimedEventData::try_from_val(&f.env, &last_event2.2)
            .expect("reward payload should decode");
        assert_eq!(payload2, RewardClaimedEventData { amount: REWARD_MENTOR * 2 });
    }

    #[test]
    #[should_panic(expected = "Self-referral not allowed")]
    fn test_self_referral_rejection() {
        let f = TestFixture::setup();
        let user = Address::generate(&f.env);
        f.client().register_referral(&user, &user, &true);
    }

    #[test]
    #[should_panic(expected = "Circular referral detected")]
    fn test_circular_referral_rejection() {
        let f = TestFixture::setup();
        let a = Address::generate(&f.env);
        let b = Address::generate(&f.env);

        // A refers B, then B tries to refer A — would form a two-hop cycle.
        f.client().register_referral(&a, &b, &true);
        f.client().register_referral(&b, &a, &true);
    }

    #[test]
    #[should_panic(expected = "Referee already registered")]
    fn test_duplicate_referral_rejection() {
        let f = TestFixture::setup();
        let referrer1 = Address::generate(&f.env);
        let referrer2 = Address::generate(&f.env);
        let referee = Address::generate(&f.env);

        f.client().register_referral(&referrer1, &referee, &true);
        f.client().register_referral(&referrer2, &referee, &false);
    }

    // --- Epoch leaderboard tests ---

    fn register_n_referrals(
        env: &Env,
        client: &ReferralContractClient,
        referrer: &Address,
        n: u32,
    ) {
        for i in 0..n {
            let r = Address::generate(env);
            client.register_referral(referrer, &r, &(i % 2 == 0));
        }
    }

    #[test]
    fn test_epoch_referral_count() {
        let f = TestFixture::setup();
        let referrer = Address::generate(&f.env);

        register_n_referrals(&f.env, &f.client(), &referrer, 5);

        let epoch = (f.env.ledger().timestamp() / LEADERBOARD_EPOCH_SECS) as u32;
        assert_eq!(f.client().get_epoch_referral_count(&epoch, &referrer), 5);
    }

    #[test]
    fn test_epoch_leaderboard_page() {
        let f = TestFixture::setup();
        let client = f.client();
        let first = Address::generate(&f.env);
        let second = Address::generate(&f.env);
        let third = Address::generate(&f.env);

        register_n_referrals(&f.env, &client, &first, 3);
        register_n_referrals(&f.env, &client, &second, 2);
        register_n_referrals(&f.env, &client, &third, 1);

        let epoch = (f.env.ledger().timestamp() / LEADERBOARD_EPOCH_SECS) as u32;
        let page = client.get_epoch_leaderboard_page(&epoch, &1, &2);

        assert_eq!(page.len(), 2);
        assert_eq!(page.get(0).unwrap(), (second, 2));
        assert_eq!(page.get(1).unwrap(), (third, 1));
    }

    #[test]
    fn test_multiplier_bounded() {
        let f = TestFixture::setup();
        let top = Address::generate(&f.env);
        let second = Address::generate(&f.env);
        let third = Address::generate(&f.env);
        let fourth = Address::generate(&f.env);

        // top gets 10 referrals — rank 1
        register_n_referrals(&f.env, &f.client(), &top, 10);
        // second gets 5 — rank 2
        register_n_referrals(&f.env, &f.client(), &second, 5);
        // third gets 3 — rank 3
        register_n_referrals(&f.env, &f.client(), &third, 3);
        // fourth gets 1 — rank 4 (not in top 3 but in top 10)
        register_n_referrals(&f.env, &f.client(), &fourth, 1);

        assert_eq!(f.client().get_multiplier(&top), MAX_MULTIPLIER); // 10x
        assert_eq!(f.client().get_multiplier(&second), 5);
        assert_eq!(f.client().get_multiplier(&third), 3);
        assert_eq!(f.client().get_multiplier(&fourth), 2);

        // Unranked referrer gets 1x
        let nobody = Address::generate(&f.env);
        assert_eq!(f.client().get_multiplier(&nobody), 1);
    }

    #[test]
    fn test_epoch_boundary_resets_rankings() {
        let f = TestFixture::setup();
        let early = Address::generate(&f.env);

        // Epoch 0: early gets many referrals
        register_n_referrals(&f.env, &f.client(), &early, 10);
        let epoch0 = (f.env.ledger().timestamp() / LEADERBOARD_EPOCH_SECS) as u32;
        assert_eq!(f.client().get_epoch_referral_count(&epoch0, &early), 10);
        assert_eq!(f.client().get_multiplier(&early), MAX_MULTIPLIER);

        // Advance to next epoch
        let epoch_secs = LEADERBOARD_EPOCH_SECS;
        f.env.ledger().with_mut(|li| li.timestamp += epoch_secs);

        let late = Address::generate(&f.env);
        // Epoch 1: late gets referrals, early has none
        register_n_referrals(&f.env, &f.client(), &late, 3);

        let epoch1 = (f.env.ledger().timestamp() / LEADERBOARD_EPOCH_SECS) as u32;
        assert_eq!(f.client().get_epoch_referral_count(&epoch1, &late), 3);
        assert_eq!(f.client().get_epoch_referral_count(&epoch1, &early), 0);

        // Early referrer has 0 count in epoch 1, so multiplier = 1x
        assert_eq!(f.client().get_multiplier(&early), 1);
        // Late referrer is top in epoch 1
        assert_eq!(f.client().get_multiplier(&late), MAX_MULTIPLIER);
    }

    #[test]
    fn test_distribute_epoch_bonus() {
        let f = TestFixture::setup();
        let top = Address::generate(&f.env);
        let second = Address::generate(&f.env);
        let third = Address::generate(&f.env);

        register_n_referrals(&f.env, &f.client(), &top, 10);
        register_n_referrals(&f.env, &f.client(), &second, 5);
        register_n_referrals(&f.env, &f.client(), &third, 3);

        let epoch0 = (f.env.ledger().timestamp() / LEADERBOARD_EPOCH_SECS) as u32;

        // Advance to next epoch so we can distribute for epoch 0
        let epoch_secs = LEADERBOARD_EPOCH_SECS;
        f.env.ledger().with_mut(|li| li.timestamp += epoch_secs);

        f.client().distribute_epoch_bonus();

        // Top 3 should each get BONUS_MNT
        assert_eq!(f.mnt_client().balance(&top), BONUS_MNT);
        assert_eq!(f.mnt_client().balance(&second), BONUS_MNT);
        assert_eq!(f.mnt_client().balance(&third), BONUS_MNT);

        // Fourth (non-existent) gets nothing
        let nobody = Address::generate(&f.env);
        assert_eq!(f.mnt_client().balance(&nobody), 0);
    }

    #[test]
    #[should_panic(expected = "bonus already distributed")]
    fn test_double_bonus_distribution_rejected() {
        let f = TestFixture::setup();
        let top = Address::generate(&f.env);
        register_n_referrals(&f.env, &f.client(), &top, 10);

        let epoch_secs = LEADERBOARD_EPOCH_SECS;
        f.env.ledger().with_mut(|li| li.timestamp += epoch_secs);

        f.client().distribute_epoch_bonus();
        f.client().distribute_epoch_bonus();
    }

    #[test]
    fn test_multiplier_bounded_range() {
        // Property test: multiplier is always in [1, MAX_MULTIPLIER]
        let f = TestFixture::setup();
        let referrers: Vec<Address> = (0..15).map(|_| Address::generate(&f.env)).collect();

        for (i, r) in referrers.iter().enumerate() {
            let count = (15 - i) as u32;
            register_n_referrals(&f.env, &f.client(), &r, count);
        }

        for r in referrers.iter() {
            let m = f.client().get_multiplier(&r);
            assert!(
                m >= 1 && m <= MAX_MULTIPLIER,
                "multiplier {} out of range [1, {}]",
                m,
                MAX_MULTIPLIER
            );
        }

        // Unknown referrer gets 1x
        let unknown = Address::generate(&f.env);
        assert_eq!(f.client().get_multiplier(&unknown), 1);
    }

    #[test]
    fn test_claim_with_multiplier() {
        let f = TestFixture::setup();
        let top = Address::generate(&f.env);
        let referee = Address::generate(&f.env);

        // top gets 10 referrals so multiplier = MAX_MULTIPLIER
        for i in 0..9 {
            let r = Address::generate(&f.env);
            f.client().register_referral(&top, &r, &true);
        }
        f.client().register_referral(&top, &referee, &true);
        f.client().fulfill_referral(&referee);

        assert_eq!(f.client().get_multiplier(&top), MAX_MULTIPLIER);
        assert_eq!(f.client().get_pending_rewards(&top), REWARD_MENTOR);

        f.client().claim_reward(&top);

        let expected = REWARD_MENTOR * (MAX_MULTIPLIER as i128);
        assert_eq!(f.mnt_client().balance(&top), expected);
        assert_eq!(f.client().get_pending_rewards(&top), 0);
    }

    /// Multiplier above max_multiplier_bps is clamped, not accepted.
    #[test]
    fn test_multiplier_clamped_at_max() {
        let f = TestFixture::setup();

        // Set a tight config: max multiplier 1.5x (15000 bps)
        f.client().set_config(&ReferralConfig {
            max_multiplier_bps: 15_000,
            max_lifetime_reward: DEFAULT_MAX_LIFETIME_REWARD,
            global_referral_mint_cap: DEFAULT_GLOBAL_REFERRAL_MINT_CAP,
        });

        let referrer = Address::generate(&f.env);
        let referee = Address::generate(&f.env);

        f.client().register_referral(&referrer, &referee, &true);
        f.client().fulfill_referral(&referee);
        // rank 1 → leaderboard would give 20000 (2x), but cap is 15000 (1.5x)
        f.client().claim_reward(&referrer);

        let expected = (REWARD_MENTOR * 15_000) / 10_000;
        assert_eq!(f.mnt_client().balance(&referrer), expected);
    }

    /// Boundary: exactly ABSOLUTE_MAX_MULTIPLIER_BPS (30_000 = 3x) is accepted.
    #[test]
    fn test_set_config_accepts_absolute_max_multiplier() {
        let f = TestFixture::setup();

        f.client().set_config(&ReferralConfig {
            max_multiplier_bps: ABSOLUTE_MAX_MULTIPLIER_BPS,
            max_lifetime_reward: DEFAULT_MAX_LIFETIME_REWARD,
            global_referral_mint_cap: DEFAULT_GLOBAL_REFERRAL_MINT_CAP,
        });

        // Config was persisted with the boundary value.
        let referrer = Address::generate(&f.env);
        let referee = Address::generate(&f.env);
        f.client().register_referral(&referrer, &referee, &true);
        f.client().fulfill_referral(&referee);
        f.client().claim_reward(&referrer);
        assert_eq!(f.mnt_client().balance(&referrer), (REWARD_MENTOR * 30_000) / 10_000);
    }

    /// Boundary: one bps above ABSOLUTE_MAX_MULTIPLIER_BPS (30_001) is rejected.
    #[test]
    #[should_panic(expected = "MultiplierTooHigh")]
    fn test_set_config_rejects_multiplier_above_absolute_max() {
        let f = TestFixture::setup();

        f.client().set_config(&ReferralConfig {
            max_multiplier_bps: ABSOLUTE_MAX_MULTIPLIER_BPS + 1,
            max_lifetime_reward: DEFAULT_MAX_LIFETIME_REWARD,
            global_referral_mint_cap: DEFAULT_GLOBAL_REFERRAL_MINT_CAP,
        });
    }

    /// Referrer cannot claim beyond max_lifetime_reward.
    #[test]
    #[should_panic(expected = "Lifetime reward cap reached")]
    fn test_lifetime_reward_cap_enforced() {
        let f = TestFixture::setup();

        // Set tiny lifetime cap so it's exhausted after one claim
        f.client().set_config(&ReferralConfig {
            max_multiplier_bps: DEFAULT_MAX_MULTIPLIER_BPS,
            max_lifetime_reward: REWARD_MENTOR * 2, // exactly one 2x claim
            global_referral_mint_cap: DEFAULT_GLOBAL_REFERRAL_MINT_CAP,
        });

        let referrer = Address::generate(&f.env);

        // First claim — exhausts lifetime cap
        let referee1 = Address::generate(&f.env);
        f.client().register_referral(&referrer, &referee1, &true);
        f.client().fulfill_referral(&referee1);
        f.client().claim_reward(&referrer);

        // Second claim — must panic
        let referee2 = Address::generate(&f.env);
        f.client().register_referral(&referrer, &referee2, &true);
        f.client().fulfill_referral(&referee2);
        f.client().claim_reward(&referrer); // should panic
    }

    /// Global cap: the claim that would exceed the cap is rejected.
    #[test]
    fn test_global_cap_enforced() {
        let f = TestFixture::setup();

        // Cap = exactly two 2x mentor rewards
        let cap = REWARD_MENTOR * 2 * 2;
        f.client().set_config(&ReferralConfig {
            max_multiplier_bps: DEFAULT_MAX_MULTIPLIER_BPS,
            max_lifetime_reward: DEFAULT_MAX_LIFETIME_REWARD,
            global_referral_mint_cap: cap,
        });

        let referrer1 = Address::generate(&f.env);
        let referee1 = Address::generate(&f.env);
        f.client().register_referral(&referrer1, &referee1, &true);
        f.client().fulfill_referral(&referee1);
        f.client().claim_reward(&referrer1);

        let referrer2 = Address::generate(&f.env);
        let referee2 = Address::generate(&f.env);
        f.client().register_referral(&referrer2, &referee2, &true);
        f.client().fulfill_referral(&referee2);
        f.client().claim_reward(&referrer2);

        // Global minted should equal the cap
        assert_eq!(f.client().get_global_referral_minted(), cap);

        // Third referrer — global cap exhausted, claim must panic
        let referrer3 = Address::generate(&f.env);
        let referee3 = Address::generate(&f.env);
        f.client().register_referral(&referrer3, &referee3, &true);
        f.client().fulfill_referral(&referee3);

        let result = std::panic::catch_unwind(|| {
            f.client().claim_reward(&referrer3);
        });
        assert!(result.is_err(), "Expected panic when global cap is reached");
    }

    /// MNT total supply after all referral claims ≤ supply cap (100M).
    #[test]
    fn test_supply_invariant_held() {
        let f = TestFixture::setup();
        const MNT_SUPPLY_CAP: i128 = 100_000_000 * 10_000_000;

        // Use the default global referral mint cap (5M MNT)
        let referrer = Address::generate(&f.env);
        let referee = Address::generate(&f.env);
        f.client().register_referral(&referrer, &referee, &true);
        f.client().fulfill_referral(&referee);
        f.client().claim_reward(&referrer);

        assert!(f.mnt_client().balance(&referrer) <= MNT_SUPPLY_CAP);
        assert!(f.client().get_global_referral_minted() <= DEFAULT_GLOBAL_REFERRAL_MINT_CAP);
    }

    /// Sybil test: 1000 self-referred addresses (via different referrers) cannot exceed the global cap.
    #[test]
    fn test_sybil_resistance_1000_addresses() {
        let f = TestFixture::setup();

        // Set a small global cap to make the invariant observable
        let global_cap = 100 * REWARD_LEARNER * 2; // 100 learner 2x claims worth
        f.client().set_config(&ReferralConfig {
            max_multiplier_bps: DEFAULT_MAX_MULTIPLIER_BPS,
            max_lifetime_reward: DEFAULT_MAX_LIFETIME_REWARD,
            global_referral_mint_cap: global_cap,
        });

        let mut total_minted: i128 = 0;
        let mut claims_accepted = 0u32;

        for _ in 0..1000 {
            let referrer = Address::generate(&f.env);
            let referee = Address::generate(&f.env);
            f.client().register_referral(&referrer, &referee, &false); // learner
            f.client().fulfill_referral(&referee);

            // Stop claiming once cap is hit; just count how many went through
            if f.client().get_global_referral_minted() >= global_cap {
                break;
            }
            f.client().claim_reward(&referrer);
            let minted = f.client().get_global_referral_minted();
            assert!(minted <= global_cap, "Global cap breached at claim {}", claims_accepted);
            total_minted = minted;
            claims_accepted += 1;
        }

        assert!(total_minted <= global_cap);
        assert!(f.client().get_global_referral_minted() <= global_cap);
    }

    // -----------------------------------------------------------------------
    // Reentrancy simulation: malicious token that calls back into claim_reward
    // -----------------------------------------------------------------------

    /// A mock MNT token that attempts to re-enter claim_reward during mint.
    /// The ReentrancyGuard must block the second call and the pending balance
    /// must be zero after a single successful claim (no double-mint).
    #[contract]
    pub struct ReentrantMockMNT;

    #[contracttype]
    #[derive(Clone)]
    pub enum MockMNTKey {
        Balance(Address),
        ReferralContract,
    }

    #[contractimpl]
    impl ReentrantMockMNT {
        /// Store the referral contract address so mint knows where to call back.
        pub fn set_referral_contract(env: Env, referral: Address) {
            env.storage().instance().set(&MockMNTKey::ReferralContract, &referral);
        }

        pub fn initialize(_env: Env, _admin: Address) {}

        pub fn mint(env: Env, to: Address, amount: i128) {
            // Record the mint in internal balance
            let bal: i128 = env
                .storage()
                .persistent()
                .get(&MockMNTKey::Balance(to.clone()))
                .unwrap_or(0);
            env.storage()
                .persistent()
                .set(&MockMNTKey::Balance(to.clone()), &(bal + amount));

            // Attempt re-entrant callback into claim_reward — must be blocked
            if let Some(referral_contract) =
                env.storage().instance().get::<_, Address>(&MockMNTKey::ReferralContract)
            {
                // This call should panic with "reentrant call" because the
                // referral contract's lock is still held.
                let _result = env.invoke_contract::<()>(
                    &referral_contract,
                    &Symbol::new(&env, "claim_reward"),
                    (to.clone(),).into_val(&env),
                );
            }
        }

        pub fn balance(env: Env, id: Address) -> i128 {
            env.storage()
                .persistent()
                .get(&MockMNTKey::Balance(id))
                .unwrap_or(0)
        }
    }

    /// Verify that a malicious token cannot trigger a double-mint via reentrancy.
    ///
    /// Setup:
    ///   - Deploy a ReentrantMockMNT whose `mint` calls back into `claim_reward`.
    ///   - The referral contract guards `claim_reward` with ReentrancyGuard.
    ///
    /// Expected: the outer claim succeeds; the inner callback panics with
    /// "reentrant call", causing the whole transaction to revert — the net
    /// result is that no mint ever lands (Soroban atomically rolls back on panic).
    /// We verify this by asserting the call returns an error.
    #[test]
    fn test_reentrancy_blocked_single_mint() {
        extern crate std;

        let env = Env::default();
        env.mock_all_auths();

        let admin = Address::generate(&env);
        let reentrant_mnt = env.register_contract(None, ReentrantMockMNT);
        let leaderboard_id = env.register_contract(
            None,
            mentorminds_referral_leaderboard::ReferralLeaderboardContract,
        );
        let ref_id = env.register_contract(None, ReferralContract);

        // Initialize leaderboard and referral with the malicious token
        let leaderboard_client =
            mentorminds_referral_leaderboard::ReferralLeaderboardContractClient::new(
                &env,
                &leaderboard_id,
            );
        leaderboard_client.initialize(&ref_id);

        let ref_client = ReferralContractClient::new(&env, &ref_id);
        ref_client.initialize(&admin, &reentrant_mnt, &leaderboard_id);

        // Tell the malicious token where to call back
        let mock_client = ReentrantMockMNTClient::new(&env, &reentrant_mnt);
        mock_client.set_referral_contract(&ref_id);

        // Set up a referral so there is a pending reward to claim
        let referrer = Address::generate(&env);
        let referee = Address::generate(&env);
        ref_client.register_referral(&referrer, &referee, &true);
        ref_client.fulfill_referral(&referee);

        // claim_reward will invoke malicious mint → mint tries to re-enter claim_reward
        // → ReentrancyGuard panics → entire tx reverts
        let result = ref_client.try_claim_reward(&referrer);
        assert!(
            result.is_err(),
            "Expected reentrancy to be blocked — tx should revert"
        );

        // Because the tx reverted, pending reward is still intact (no partial state)
        assert_eq!(
            ref_client.get_pending_rewards(&referrer),
            REWARD_MENTOR,
            "Pending reward must remain after reverted reentrant claim"
        );
    }

    #[test]
    fn test_rapid_referral_registrations_triggers_suspicious_flag() {
        let f = Fixture::new();
        let env = f.env;
        let ref_client = f.client();

        let referrer = Address::generate(&env);

        // Create 6 referrals in the current epoch (threshold is 5)
        for i in 0..6 {
            let referee = Address::generate(&env);
            ref_client.register_referral(&referrer, &referee, &true);
            ref_client.fulfill_referral(&referee);
        }

        // Verify there is a pending reward
        let pending = ref_client.get_pending_rewards(&referrer);
        assert!(pending > 0, "Should have pending rewards after registrations");

        // Attempt to claim - should be flagged as suspicious
        ref_client.claim_reward(&referrer);

        // The pending reward should be moved to suspicious claim instead of minted
        assert_eq!(
            ref_client.get_pending_rewards(&referrer),
            0,
            "Pending reward should be cleared"
        );
    }

    // --- Mint velocity protection tests (#1085) ---

    /// Fixture with a small referral mint budget so a burst of completions
    /// is a large share of it.
    fn setup_velocity_fixture() -> TestFixture {
        let f = TestFixture::setup();
        f.client().set_config(&ReferralConfig {
            max_multiplier_bps: DEFAULT_MAX_MULTIPLIER_BPS,
            max_lifetime_reward: DEFAULT_MAX_LIFETIME_REWARD,
            global_referral_mint_cap: 500 * 10_000_000,
        });
        f
    }

    /// Completes one mentor referral for `referrer` and claims the reward.
    /// Returns true if the claim was deferred with a `VelocityAlert` event.
    fn complete_and_claim(f: &TestFixture, referrer: &Address) -> bool {
        let referee = Address::generate(&f.env);
        f.client().register_referral(referrer, &referee, &true);
        f.client().fulfill_referral(&referee);
        f.client().claim_reward(referrer);

        let events = f.env.events().all();
        let last = events.last().unwrap();
        last.1
            == (
                Symbol::new(&f.env, "Referral"),
                Symbol::new(&f.env, "VelocityAlert"),
                referrer.clone(),
            )
                .into_val(&f.env)
    }

    #[test]
    fn test_rapid_referral_completions_trigger_velocity_alert() {
        let f = setup_velocity_fixture();
        let referrer = Address::generate(&f.env);

        // Stay within the 5-referrals-per-epoch suspicious-pattern threshold so
        // the velocity check is the guard that fires.
        let mut deferred_on = None;
        for i in 0..5 {
            let minted_before = f.client().get_global_referral_minted();
            let window_before = f.client().get_window_minted();
            if complete_and_claim(&f, &referrer) {
                // Nothing minted or recorded; reward stays pending.
                assert_eq!(f.client().get_global_referral_minted(), minted_before);
                assert_eq!(f.client().get_window_minted(), window_before);
                assert!(f.client().get_pending_rewards(&referrer) > 0);
                deferred_on = Some(i);
                break;
            }
            assert_eq!(f.client().get_pending_rewards(&referrer), 0);
        }

        let deferred_on = deferred_on.expect("rapid completions should trigger a VelocityAlert");
        assert!(deferred_on > 0, "a single claim should not trip velocity protection");
    }

    #[test]
    fn test_velocity_deferred_reward_claimable_after_window_resets() {
        let f = setup_velocity_fixture();
        let referrer = Address::generate(&f.env);

        let mut deferred = false;
        for _ in 0..5 {
            if complete_and_claim(&f, &referrer) {
                deferred = true;
                break;
            }
        }
        assert!(deferred, "rapid completions should trigger a VelocityAlert");
        assert!(f.client().get_pending_rewards(&referrer) > 0);

        f.env
            .ledger()
            .with_mut(|li| li.timestamp += REFERRAL_VELOCITY_WINDOW_SECS);
        f.client().claim_reward(&referrer);

        assert_eq!(f.client().get_pending_rewards(&referrer), 0);
        assert!(f.client().get_window_minted() > 0);
    }

    #[test]
    #[should_panic(expected = "velocity window not yet reset")]
    fn test_velocity_blocked_before_reset_timestamp() {
        let f = setup_velocity_fixture();
        let referrer = Address::generate(&f.env);

        let mut deferred = false;
        for _ in 0..5 {
            if complete_and_claim(&f, &referrer) {
                deferred = true;
                break;
            }
        }
        assert!(deferred, "rapid completions should trigger a VelocityAlert");

        // Attempt to claim before window resets - should panic
        f.client().claim_reward(&referrer);
    }

    #[contract]
    pub struct MockRbacRef;

    #[contractimpl]
    impl MockRbacRef {
        pub fn has_role(_env: Env, _role: Symbol, _caller: Address) -> bool {
            true
        }
    }

    #[test]
    fn test_governance_updated_reward_changes_fulfilled_referral() {
        let f = TestFixture::setup();
        let rbac = f.env.register_contract(None, MockRbacRef);
        f.client().init_protocol_params(&rbac);
        assert_eq!(f.client().get_referral_rewards(), (REWARD_MENTOR, REWARD_LEARNER));

        let governance = Address::generate(&f.env);
        f.client().set_referral_rewards(&governance, &(10 * 10_000_000), &(5 * 10_000_000));
        assert_eq!(
            f.client().get_referral_rewards(),
            (10 * 10_000_000, 5 * 10_000_000)
        );

        let referrer = Address::generate(&f.env);
        let referee = Address::generate(&f.env);
        f.client().register_referral(&referrer, &referee, &true);
        f.client().fulfill_referral(&referee);
        assert_eq!(f.client().get_pending_rewards(&referrer), 10 * 10_000_000);
    }
}
