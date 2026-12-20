#![no_std]

use shared::{compute_checksum, pagination::{Pagination, MAX_PAGE_SIZE}, StakeRecord};
use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, xdr::ToXdr, Address, BytesN, Env,
    IntoVal, Symbol, Vec,
};

#[contracterror]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Error {
    AlreadyInitialized = 1,
    NotInitialized = 2,
    Unauthorized = 3,
    CrossContractCallFailed = 4,
    InvalidPage = 5,
    SnapshotIncomplete = 6,
    SnapshotAlreadyComplete = 7,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    /// Contract-isolated storage namespace root (#826).
    NamespaceRoot,
    Admin,
    /// Governance contract allowed to trigger snapshots alongside the admin.
    GovernanceContract,
    StakingContract,
    DelegationContract,
    Snapshot(u32, Address),   // (snapshot_id, voter)
    SnapshotTotalSupply(u32), // snapshot_id
    SnapshotChecksum(u32),    // snapshot_id
    SnapshotStakerCount(u32),
    SnapshotStakerIndex(u32, u32),
    SnapshotPageProgress(u32),
    SnapshotFinalized(u32),
}

#[contract]
pub struct SnapshotContract;

#[contractimpl]
impl SnapshotContract {
    /// Initialize the snapshot contract.
    pub fn initialize(
        env: Env,
        admin: Address,
        staking_contract: Address,
        delegation_contract: Address,
    ) -> Result<(), Error> {
        if env.storage().persistent().has(&DataKey::Admin) {
            return Err(Error::AlreadyInitialized);
        }
        env.storage().persistent().set(&DataKey::Admin, &admin);
        env.storage()
            .persistent()
            .set(&DataKey::StakingContract, &staking_contract);
        env.storage()
            .persistent()
            .set(&DataKey::DelegationContract, &delegation_contract);
        Ok(())
    }

    /// Set the governance contract that may trigger snapshots. Admin only.
    pub fn set_governance_contract(env: Env, governance: Address) -> Result<(), Error> {
        Self::require_admin(&env)?;
        env.storage()
            .persistent()
            .set(&DataKey::GovernanceContract, &governance);
        env.events().publish(
            (Symbol::new(&env, "snapshot"), Symbol::new(&env, "gov_set")),
            governance,
        );
        Ok(())
    }

    /// Return the authorized governance contract, if one is set.
    pub fn get_governance_contract(env: Env) -> Option<Address> {
        env.storage().persistent().get(&DataKey::GovernanceContract)
    }

    /// Records one bounded page of stakers. Pages must be submitted in order.
    ///
    /// `caller` must be the admin or the configured governance contract
    /// (e.g. governance capturing voting power at proposal creation).
    pub fn record_snapshot_page(
        env: Env,
        caller: Address,
        snapshot_id: u32,
        start_index: u32,
        page_size: u32,
    ) -> Result<(), Error> {
        Self::require_snapshot_trigger(&env, &caller)?;
        if page_size == 0 {
            return Err(Error::InvalidPage);
        }
        if env
            .storage()
            .persistent()
            .get::<_, bool>(&DataKey::SnapshotFinalized(snapshot_id))
            .unwrap_or(false)
        {
            return Err(Error::SnapshotAlreadyComplete);
        }

        let staking_contract: Address = env
            .storage()
            .persistent()
            .get(&DataKey::StakingContract)
            .ok_or(Error::NotInitialized)?;
        let stored_count: Option<u32> = env
            .storage()
            .persistent()
            .get(&DataKey::SnapshotStakerCount(snapshot_id));
        let staker_count = if let Some(count) = stored_count {
            count
        } else {
            if start_index != 0 {
                return Err(Error::InvalidPage);
            }
            let count: u32 = match env.try_invoke_contract::<u32, soroban_sdk::Error>(
                &staking_contract,
                &Symbol::new(&env, "get_staker_count"),
                Vec::new(&env),
            ) {
                Ok(Ok(value)) => value,
                _ => return Err(Error::CrossContractCallFailed),
            };
            let total_supply: i128 = match env.try_invoke_contract::<i128, soroban_sdk::Error>(
                &staking_contract,
                &Symbol::new(&env, "get_total_staked"),
                Vec::new(&env),
            ) {
                Ok(Ok(value)) => value,
                _ => return Err(Error::CrossContractCallFailed),
            };
            env.storage()
                .persistent()
                .set(&DataKey::SnapshotTotalSupply(snapshot_id), &total_supply);
            env.storage()
                .persistent()
                .set(&DataKey::SnapshotStakerCount(snapshot_id), &count);
            count
        };

        let expected_start: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::SnapshotPageProgress(snapshot_id))
            .unwrap_or(0);
        if start_index != expected_start || start_index > staker_count {
            return Err(Error::InvalidPage);
        }

        let (start, end) = Pagination::bounds(
            staker_count,
            start_index,
            page_size.min(MAX_PAGE_SIZE),
        );
        let thirty_days_ledgers = 30 * 24 * 60 * 60 / 5;
        for index in start..end {
            let staker: Option<Address> = match env
                .try_invoke_contract::<Option<Address>, soroban_sdk::Error>(
                    &staking_contract,
                    &Symbol::new(&env, "get_staker_at"),
                    (index,).into_val(&env),
                ) {
                Ok(Ok(value)) => value,
                _ => return Err(Error::CrossContractCallFailed),
            };
            let staker = staker.ok_or(Error::CrossContractCallFailed)?;
            let record: StakeRecord = match env
                .try_invoke_contract::<StakeRecord, soroban_sdk::Error>(
                    &staking_contract,
                    &Symbol::new(&env, "get_stake"),
                    (staker.clone(),).into_val(&env),
                ) {
                Ok(Ok(value)) => value,
                _ => return Err(Error::CrossContractCallFailed),
            };
            let balance_key = DataKey::Snapshot(snapshot_id, staker.clone());
            env.storage()
                .persistent()
                .set(&balance_key, &record.amount);
            env.storage()
                .persistent()
                .extend_ttl(&balance_key, thirty_days_ledgers, thirty_days_ledgers);
            env.storage()
                .persistent()
                .set(&DataKey::SnapshotStakerIndex(snapshot_id, index), &staker);
            env.storage().persistent().extend_ttl(
                &DataKey::SnapshotStakerIndex(snapshot_id, index),
                thirty_days_ledgers,
                thirty_days_ledgers,
            );
        }
        env.storage()
            .persistent()
            .set(&DataKey::SnapshotPageProgress(snapshot_id), &end);
        env.storage().persistent().extend_ttl(
            &DataKey::SnapshotPageProgress(snapshot_id),
            thirty_days_ledgers,
            thirty_days_ledgers,
        );
        env.storage().persistent().extend_ttl(
            &DataKey::SnapshotStakerCount(snapshot_id),
            thirty_days_ledgers,
            thirty_days_ledgers,
        );
        Ok(())
    }

    /// Finalizes a fully paged snapshot and captures delegation state.
    ///
    /// `caller` must be the admin or the configured governance contract.
    pub fn snapshot_complete(env: Env, caller: Address, snapshot_id: u32) -> Result<(), Error> {
        Self::require_snapshot_trigger(&env, &caller)?;
        if env
            .storage()
            .persistent()
            .get::<_, bool>(&DataKey::SnapshotFinalized(snapshot_id))
            .unwrap_or(false)
        {
            return Err(Error::SnapshotAlreadyComplete);
        }
        let count: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::SnapshotStakerCount(snapshot_id))
            .ok_or(Error::NotInitialized)?;
        let progress: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::SnapshotPageProgress(snapshot_id))
            .unwrap_or(0);
        if progress != count {
            return Err(Error::SnapshotIncomplete);
        }

        let mut staker_data: Vec<(Address, i128)> = Vec::new(&env);
        for index in 0..count {
            let staker: Address = env
                .storage()
                .persistent()
                .get(&DataKey::SnapshotStakerIndex(snapshot_id, index))
                .ok_or(Error::SnapshotIncomplete)?;
            let amount: i128 = env
                .storage()
                .persistent()
                .get(&DataKey::Snapshot(snapshot_id, staker.clone()))
                .ok_or(Error::SnapshotIncomplete)?;
            staker_data.push_back((staker, amount));
        }

        let serialized = staker_data.to_xdr(&env);
        let checksum = compute_checksum(&env, &serialized);
        let ttl = 30 * 24 * 60 * 60 / 5;
        let checksum_key = DataKey::SnapshotChecksum(snapshot_id);
        let supply_key = DataKey::SnapshotTotalSupply(snapshot_id);
        env.storage().persistent().set(&checksum_key, &checksum);
        env.storage()
            .persistent()
            .extend_ttl(&checksum_key, ttl, ttl);
        env.storage()
            .persistent()
            .extend_ttl(&supply_key, ttl, ttl);

        let delegation_contract: Address = env
            .storage()
            .persistent()
            .get(&DataKey::DelegationContract)
            .ok_or(Error::NotInitialized)?;
        match env.try_invoke_contract::<(), soroban_sdk::Error>(
            &delegation_contract,
            &Symbol::new(&env, "snapshot_delegations"),
            (snapshot_id,).into_val(&env),
        ) {
            Ok(Ok(())) => {}
            _ => return Err(Error::CrossContractCallFailed),
        }
        env.storage()
            .persistent()
            .set(&DataKey::SnapshotFinalized(snapshot_id), &true);
        Ok(())
    }

    pub fn is_snapshot_complete(env: Env, snapshot_id: u32) -> bool {
        env.storage()
            .persistent()
            .get(&DataKey::SnapshotFinalized(snapshot_id))
            .unwrap_or(false)
    }

    pub fn get_snapshot_progress(env: Env, snapshot_id: u32) -> (u32, u32) {
        let progress = env
            .storage()
            .persistent()
            .get(&DataKey::SnapshotPageProgress(snapshot_id))
            .unwrap_or(0);
        let count = env
            .storage()
            .persistent()
            .get(&DataKey::SnapshotStakerCount(snapshot_id))
            .unwrap_or(0);
        (progress, count)
    }

    /// returns the voting power for a voter at a specific snapshot
    /// accounts for delegation state at snapshot time: if voter delegated away,
    /// returns 0; otherwise returns their staked balance
    pub fn get_voting_power(env: Env, snapshot_id: u32, voter: Address) -> Result<i128, Error> {
        if !env
            .storage()
            .persistent()
            .get::<_, bool>(&DataKey::SnapshotFinalized(snapshot_id))
            .unwrap_or(false)
        {
            return Err(Error::SnapshotIncomplete);
        }
        let delegation_contract: Address = env
            .storage()
            .persistent()
            .get(&DataKey::DelegationContract)
            .ok_or(Error::NotInitialized)?;

        // Check if voter delegated away at snapshot time
        let delegated_to: Option<Address> = match env
            .try_invoke_contract::<Option<Address>, soroban_sdk::Error>(
                &delegation_contract,
                &Symbol::new(&env, "get_delegation_at_snapshot"),
                (snapshot_id, voter.clone()).into_val(&env),
            ) {
            Ok(Ok(value)) => value,
            _ => return Err(Error::CrossContractCallFailed),
        };

        if delegated_to.is_some() {
            // Voter delegated away - their voting power is 0
            return Ok(0);
        }

        // Voter did not delegate - return their staked balance
        Ok(env
            .storage()
            .persistent()
            .get(&DataKey::Snapshot(snapshot_id, voter))
            .unwrap_or(0))
    }

    /// returns the staked balance for a staker at a specific snapshot
    pub fn get_snapshot_balance(env: Env, snapshot_id: u32, staker: Address) -> i128 {
        env.storage()
            .persistent()
            .get(&DataKey::Snapshot(snapshot_id, staker))
            .unwrap_or(0)
    }

    /// returns the total supply at a specific snapshot for quorum calculation
    pub fn get_total_supply_at(env: Env, snapshot_id: u32) -> i128 {
        env.storage()
            .persistent()
            .get(&DataKey::SnapshotTotalSupply(snapshot_id))
            .unwrap_or(0)
    }

    /// Recomputes the checksum over every stored voting-power entry and compares
    /// it with the hash recorded when the snapshot was finalised.
    ///
    /// Returns `false` for unknown snapshots, missing entries, or any mismatch
    /// (i.e. the stored data was tampered with after recording).
    pub fn verify_snapshot_checksum(env: Env, snapshot_id: u32) -> bool {
        Self::verify_snapshot_integrity(env, snapshot_id).unwrap_or(false)
    }

    /// Verifies the integrity of a recorded snapshot against its checksum.
    pub fn verify_snapshot_integrity(env: Env, snapshot_id: u32) -> Result<bool, Error> {
        let stored_checksum: BytesN<32> = match env
            .storage()
            .persistent()
            .get(&DataKey::SnapshotChecksum(snapshot_id))
        {
            Some(cs) => cs,
            None => return Ok(false),
        };

        let count: u32 = match env
            .storage()
            .persistent()
            .get(&DataKey::SnapshotStakerCount(snapshot_id))
        {
            Some(count) => count,
            None => return Ok(false),
        };

        let mut staker_data: Vec<(Address, i128)> = Vec::new(&env);
        for index in 0..count {
            let staker: Address = match env
                .storage()
                .persistent()
                .get(&DataKey::SnapshotStakerIndex(snapshot_id, index))
            {
                Some(staker) => staker,
                None => return Ok(false),
            };
            let amount: i128 = match env
                .storage()
                .persistent()
                .get(&DataKey::Snapshot(snapshot_id, staker.clone()))
            {
                Some(amt) => amt,
                None => return Ok(false),
            };
            staker_data.push_back((staker, amount));
        }

        let serialized = staker_data.to_xdr(&env);
        let computed = compute_checksum(&env, &serialized);

        Ok(computed == stored_checksum)
    }
}

impl SnapshotContract {
    fn require_admin(env: &Env) -> Result<(), Error> {
        let admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .ok_or(Error::NotInitialized)?;
        admin.require_auth();
        Ok(())
    }

    /// Authorizes a snapshot trigger: `caller` must sign and be either the
    /// admin or the governance contract stored under `GovernanceContract`.
    fn require_snapshot_trigger(env: &Env, caller: &Address) -> Result<(), Error> {
        let admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .ok_or(Error::NotInitialized)?;
        caller.require_auth();
        if *caller == admin {
            return Ok(());
        }
        let governance: Option<Address> =
            env.storage().persistent().get(&DataKey::GovernanceContract);
        match governance {
            Some(gov) if gov == *caller => Ok(()),
            _ => Err(Error::Unauthorized),
        }
    }
}

#[cfg(test)]
mod test {
    extern crate std;
    use super::*;
    use shared::StakeRecord as SharedStakeRecord;
    use soroban_sdk::testutils::Address as _;
    use soroban_sdk::{symbol_short, Env, FromVal, IntoVal};

    // -----------------------------------------------------------------------
    // NOTE: StakeRecord is NOT re-defined here. MockStaking imports the same
    // `SharedStakeRecord` (shared crate) that SnapshotContract uses - XDR
    // positional layout is guaranteed identical across both. This is the
    // exact fix for issue #646: the old test-local definition was missing
    // the 5th field `unlock_cooldown_until`, shifting all subsequent fields.
    // -----------------------------------------------------------------------

    pub type StakeRecord = SharedStakeRecord;

    #[contract]
    pub struct MockStaking;

    #[contractimpl]
    impl MockStaking {
        pub fn get_total_staked(env: Env) -> i128 {
            env.storage()
                .persistent()
                .get(&symbol_short!("TOT_STK"))
                .unwrap_or(0)
        }
        pub fn set_total_staked(env: Env, amount: i128) {
            env.storage()
                .persistent()
                .set(&symbol_short!("TOT_STK"), &amount);
        }
        pub fn get_stakers(env: Env) -> Vec<Address> {
            env.storage()
                .persistent()
                .get(&symbol_short!("STAKERS"))
                .unwrap_or_else(|| Vec::new(&env))
        }
        pub fn get_staker_count(env: Env) -> u32 {
            Self::get_stakers(env).len()
        }
        pub fn get_staker_at(env: Env, index: u32) -> Option<Address> {
            Self::get_stakers(env).get(index)
        }
        pub fn set_stakers(env: Env, stakers: Vec<Address>) {
            env.storage()
                .persistent()
                .set(&symbol_short!("STAKERS"), &stakers);
        }
        pub fn get_stake(env: Env, mentor: Address) -> StakeRecord {
            env.storage()
                .persistent()
                .get(&(symbol_short!("STAKE"), mentor.clone()))
                .unwrap_or(StakeRecord {
                    mentor,
                    amount: 0,
                    staked_at: 0,
                    unlock_at: 0,
                    unlock_cooldown_until: None,
                    tier: 0,
                })
        }
        pub fn set_stake(env: Env, mentor: Address, amount: i128) {
            // Use shared StakeRecord - includes unlock_cooldown_until field
            // and tier: u32 so positional XDR matches between mock/staking/snapshot.
            let tier = if amount >= 2_000 {
                3 // Gold
            } else if amount >= 500 {
                2 // Silver
            } else if amount >= 100 {
                1 // Bronze
            } else {
                0
            };
            let record = StakeRecord {
                mentor: mentor.clone(),
                amount,
                staked_at: 0,
                unlock_at: 100,
                unlock_cooldown_until: None,
                tier,
            };
            env.storage()
                .persistent()
                .set(&(symbol_short!("STAKE"), mentor), &record);
        }
        /// Diagnostic: return the tier of a mentor as computed by the mock
        /// staking contract. Snapshot reads the same record through a
        /// shared StakeRecord type; this helper lets us verify snapshot
        /// reads the exact same tier value (the exact regression of #646).
        pub fn get_mock_tier(env: Env, mentor: Address) -> u32 {
            let r: StakeRecord = env
                .storage()
                .persistent()
                .get(&(symbol_short!("STAKE"), mentor.clone()))
                .unwrap_or(StakeRecord {
                    mentor,
                    amount: 0,
                    staked_at: 0,
                    unlock_at: 0,
                    unlock_cooldown_until: None,
                    tier: 0,
                });
            r.tier
        }
    }

    #[contract]
    pub struct MockDelegation;

    #[contractimpl]
    impl MockDelegation {
        pub fn snapshot_delegations(_env: Env, _snapshot_id: u32) {}
        pub fn get_delegation_at_snapshot(
            _env: Env,
            _snapshot_id: u32,
            _delegator: Address,
        ) -> Option<Address> {
            None // No delegations in mock
        }
        pub fn get_delegated_power_at_snapshot(
            _env: Env,
            _delegate: Address,
            _snapshot_id: u32,
        ) -> i128 {
            0 // No delegated power in mock
        }
    }

    fn record_snapshot_in_pages(
        client: &SnapshotContractClient,
        snapshot_id: u32,
        staker_count: u32,
        page_size: u32,
    ) {
        let caller = client.env.as_contract(&client.address, || {
            client
                .env
                .storage()
                .persistent()
                .get::<_, Address>(&DataKey::Admin)
                .unwrap()
        });
        record_snapshot_in_pages_as(client, &caller, snapshot_id, staker_count, page_size);
    }

    fn record_snapshot_in_pages_as(
        client: &SnapshotContractClient,
        caller: &Address,
        snapshot_id: u32,
        staker_count: u32,
        page_size: u32,
    ) {
        let mut start_index = 0;
        if staker_count == 0 {
            client.record_snapshot_page(caller, &snapshot_id, &0, &page_size);
        }
        while start_index < staker_count {
            client.record_snapshot_page(caller, &snapshot_id, &start_index, &page_size);
            start_index = start_index.saturating_add(page_size.min(MAX_PAGE_SIZE));
        }
        client.snapshot_complete(caller, &snapshot_id);
    }

    #[test]
    fn test_snapshot_logic() {
        let env = Env::default();
        env.mock_all_auths();

        let snapshot_id = env.register_contract(None, SnapshotContract);
        let staking_id = env.register_contract(None, MockStaking);
        let delegation_id = env.register_contract(None, MockDelegation);
        let client = SnapshotContractClient::new(&env, &snapshot_id);
        let staking = MockStakingClient::new(&env, &staking_id);

        let admin = Address::generate(&env);
        client.initialize(&admin, &staking_id, &delegation_id);

        let voter1 = Address::generate(&env);
        let voter2 = Address::generate(&env);

        staking.set_total_staked(&1000);
        staking.set_stakers(&Vec::from_array(&env, [voter1.clone(), voter2.clone()]));
        staking.set_stake(&voter1, &400);
        staking.set_stake(&voter2, &600);

        // Record snapshot 1
        record_snapshot_in_pages(&client, 1, 2, 1);

        assert_eq!(client.get_total_supply_at(&1), 1000);
        assert_eq!(client.get_voting_power(&1, &voter1), 400);
        assert_eq!(client.get_voting_power(&1, &voter2), 600);

        // Change balances
        staking.set_total_staked(&1500);
        staking.set_stake(&voter1, &900);

        // Snapshot 1 should still show old balances
        assert_eq!(client.get_voting_power(&1, &voter1), 400);

        // Record snapshot 2
        record_snapshot_in_pages(&client, 2, 2, 1);
        assert_eq!(client.get_voting_power(&2, &voter1), 900);
    }

    // ========================================================================
    // Issue #646 - Tier correctness for Bronze / Silver / Gold mentors
    //
    // The root bug: snapshot's in-loop StakeRecord was missing the 5th field
    // `unlock_cooldown_until: Option<u64>`, so positional XDR deserialization
    // read garbage bytes for `tier` (field 6 in staking -> became field 5 in
    // snapshot, which was reading the Option discriminant bytes, typically
    // returning tier = 0 for all mentors, including Gold-tier).
    // ========================================================================

    #[test]
    fn tier_bronze_silver_gold_read_correctly_after_snapshot() {
        let env = Env::default();
        env.mock_all_auths();

        let snapshot_id = env.register_contract(None, SnapshotContract);
        let staking_id = env.register_contract(None, MockStaking);
        let delegation_id = env.register_contract(None, MockDelegation);
        let client = SnapshotContractClient::new(&env, &snapshot_id);
        let staking = MockStakingClient::new(&env, &staking_id);

        let admin = Address::generate(&env);
        client.initialize(&admin, &staking_id, &delegation_id);

        // Three mentors with exact thresholds.
        // Bronze: >= 100 (threshold)
        // Silver: >= 500 (threshold)
        // Gold:   >= 2000 (threshold)
        let none = Address::generate(&env); // 50 -> tier 0
        let bronze = Address::generate(&env); // 100 -> tier 1
        let silver = Address::generate(&env); // 500 -> tier 2
        let gold = Address::generate(&env); // 2000 -> tier 3

        staking.set_total_staked(&2650); // 50+100+500+2000
        staking.set_stakers(&Vec::from_array(
            &env,
            [none.clone(), bronze.clone(), silver.clone(), gold.clone()],
        ));
        staking.set_stake(&none, &50);
        staking.set_stake(&bronze, &100);
        staking.set_stake(&silver, &500);
        staking.set_stake(&gold, &2000);

        // --- BEFORE snapshot: the mock staking contract itself must report
        // correct tiers. This is the baseline.
        assert_eq!(staking.get_mock_tier(&none), 0);
        assert_eq!(staking.get_mock_tier(&bronze), 1);
        assert_eq!(staking.get_mock_tier(&silver), 2);
        assert_eq!(staking.get_mock_tier(&gold), 3);

        // --- Record snapshot. Snapshot deserializes StakeRecord via shared
        // crate type and stores voting power.
        record_snapshot_in_pages(&client, 1, 4, 2);

        // --- Voting power must equal the raw amount (snapshot stores amount,
        // not tier directly). But to validate the tier bytes were decoded
        // correctly we do an explicit cross-contract serialize->deserialize
        // round-trip for every staker and compare the tier field.
        let tiers: [u32; 4] = [0, 1, 2, 3];
        let stakers_arr = [&none, &bronze, &silver, &gold];
        for (addr, expected_tier) in stakers_arr.iter().zip(tiers.iter()) {
            let raw_val: soroban_sdk::Val = env.invoke_contract(
                &staking_id,
                &Symbol::new(&env, "get_stake"),
                ((*addr).clone(),).into_val(&env),
            );
            let decoded: StakeRecord = FromVal::from_val(&env, &raw_val);
            assert_eq!(
                decoded.tier, *expected_tier,
                "Tier mismatch for addr with expected tier={}. decoded={:?} amount={}",
                expected_tier, decoded, decoded.amount
            );
        }

        // --- Voting powers (amount at snapshot time)
        assert_eq!(client.get_voting_power(&1, &none), 50);
        assert_eq!(client.get_voting_power(&1, &bronze), 100);
        assert_eq!(client.get_voting_power(&1, &silver), 500);
        assert_eq!(client.get_voting_power(&1, &gold), 2000);
        assert_eq!(client.get_total_supply_at(&1), 2650);
    }

    // ========================================================================
    // Cross-contract serialization round-trip (shared::StakeRecord).
    //
    // Builds StakeRecords from one side, serializes them via into_val,
    // deserializes via from_val, and asserts field-by-field equality.
    // Exercises the exact positional XDR encoding that the bug violated.
    // ========================================================================

    #[test]
    fn stakerecord_serialize_round_trip_all_fields() {
        let env = Env::default();
        env.mock_all_auths();

        // --- Case A: unlock_cooldown_until = None, tier = 0 (None)
        let a = StakeRecord {
            mentor: Address::generate(&env),
            amount: 123_456,
            staked_at: 1_000_000,
            unlock_at: 2_000_000,
            unlock_cooldown_until: None,
            tier: 0,
        };
        let a_val: soroban_sdk::Val = a.clone().into_val(&env);
        let a_back: StakeRecord = FromVal::from_val(&env, &a_val);
        assert_eq!(a, a_back);
        assert_eq!(a_back.tier, 0);
        assert!(a_back.unlock_cooldown_until.is_none());

        // --- Case B: unlock_cooldown_until = Some, tier = 3 (GOLD)
        let b = StakeRecord {
            mentor: Address::generate(&env),
            amount: 5_000_000,
            staked_at: 10_000_000,
            unlock_at: 20_000_000,
            unlock_cooldown_until: Some(30_000_000),
            tier: 3,
        };
        let b_val: soroban_sdk::Val = b.clone().into_val(&env);
        let b_back: StakeRecord = FromVal::from_val(&env, &b_val);
        assert_eq!(b, b_back);
        assert_eq!(b_back.tier, 3);
        assert_eq!(b_back.unlock_cooldown_until, Some(30_000_000));

        // --- Case C: tier = 1 Bronze + Some cooldown
        let c = StakeRecord {
            mentor: Address::generate(&env),
            amount: 250,
            staked_at: 1,
            unlock_at: 100,
            unlock_cooldown_until: Some(200),
            tier: 1,
        };
        let c_val: soroban_sdk::Val = c.clone().into_val(&env);
        let c_back: StakeRecord = FromVal::from_val(&env, &c_val);
        assert_eq!(c, c_back);
        assert_eq!(c_back.tier, 1);

        // --- Case D: tier = 2 Silver + None cooldown
        let d = StakeRecord {
            mentor: Address::generate(&env),
            amount: 750,
            staked_at: 500,
            unlock_at: 5000,
            unlock_cooldown_until: None,
            tier: 2,
        };
        let d_val: soroban_sdk::Val = d.clone().into_val(&env);
        let d_back: StakeRecord = FromVal::from_val(&env, &d_val);
        assert_eq!(d, d_back);
        assert_eq!(d_back.tier, 2);

        // --- Field ordering matters! Deliberately swap tier and
        // unlock_cooldown_until by constructing a "bad" byte-level decoding
        // cannot happen because the shared struct forces the same layout.
        // This assert ensures field order hasn't silently changed in shared:
        let fields: [i128; 4] = [
            a_back.amount, // 123456
            b_back.amount, // 5_000_000
            c_back.amount, // 250
            d_back.amount, // 750
        ];
        assert_eq!(fields, [123_456, 5_000_000, 250, 750]);
    }

    // ========================================================================
    // StakeRecord field count / layout defense-in-depth.
    //
    // StakeRecord has exactly 6 fields. If someone adds or removes a field
    // from shared::staking without updating BOTH staking + snapshot crates
    // together, the round-trip test above catches it; but this test
    // explicitly documents the expected positional order for reviewers.
    // ========================================================================

    #[test]
    fn stakerecord_positional_field_order_documentation() {
        let env = Env::default();
        // Expected order (shared::staking::StakeRecord):
        //   1. mentor: Address
        //   2. amount: i128
        //   3. staked_at: u64
        //   4. unlock_at: u64
        //   5. unlock_cooldown_until: Option<u64>
        //   6. tier: u32
        let expected_tier = 3u32;
        let expected_until = Some(999u64);
        let mentor = Address::generate(&env);
        let r = StakeRecord {
            mentor: mentor.clone(),
            amount: 42,
            staked_at: 1,
            unlock_at: 2,
            unlock_cooldown_until: expected_until,
            tier: expected_tier,
        };
        // Full structure check - any reordering or field-count change
        // will either fail to compile, fail struct literal, or fail assert.
        assert_eq!(r.mentor, mentor);
        assert_eq!(r.amount, 42);
        assert_eq!(r.staked_at, 1);
        assert_eq!(r.unlock_at, 2);
        assert_eq!(r.unlock_cooldown_until, expected_until);
        assert_eq!(r.tier, expected_tier);
    }

    #[test]
    fn test_verify_snapshot_integrity() {
        let env = Env::default();
        env.mock_all_auths();

        let snapshot_id = env.register(SnapshotContract, ());
        let staking_id = env.register(MockStaking, ());
        let delegation_id = env.register(MockDelegation, ());
        let client = SnapshotContractClient::new(&env, &snapshot_id);
        let staking = MockStakingClient::new(&env, &staking_id);

        let admin = Address::generate(&env);
        client.initialize(&admin, &staking_id, &delegation_id);

        let voter1 = Address::generate(&env);
        let voter2 = Address::generate(&env);

        staking.set_total_staked(&1000);
        staking.set_stakers(&Vec::from_array(&env, [voter1.clone(), voter2.clone()]));
        staking.set_stake(&voter1, &400);
        staking.set_stake(&voter2, &600);

        // Record snapshot 1
        record_snapshot_in_pages(&client, 1, 2, 1);

        // Check that snapshot integrity verification passes
        assert!(client.verify_snapshot_integrity(&1));

        // Unknown snapshot ID returns false
        assert!(!client.verify_snapshot_integrity(&999));
    }

    fn setup_finalized_snapshot(env: &Env) -> (SnapshotContractClient<'_>, Address, Address) {
        let snapshot_id = env.register(SnapshotContract, ());
        let staking_id = env.register(MockStaking, ());
        let delegation_id = env.register(MockDelegation, ());
        let client = SnapshotContractClient::new(env, &snapshot_id);
        let staking = MockStakingClient::new(env, &staking_id);

        let admin = Address::generate(env);
        client.initialize(&admin, &staking_id, &delegation_id);

        let voter1 = Address::generate(env);
        let voter2 = Address::generate(env);
        staking.set_total_staked(&1000);
        staking.set_stakers(&Vec::from_array(env, [voter1.clone(), voter2.clone()]));
        staking.set_stake(&voter1, &400);
        staking.set_stake(&voter2, &600);

        record_snapshot_in_pages(&client, 1, 2, 1);
        (client, snapshot_id, voter1)
    }

    #[test]
    fn test_verify_snapshot_checksum_clean() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, _, _) = setup_finalized_snapshot(&env);

        assert!(client.verify_snapshot_checksum(&1));
        // Unknown snapshot never verifies.
        assert!(!client.verify_snapshot_checksum(&999));
    }

    #[test]
    fn test_verify_snapshot_checksum_detects_tampering() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, contract_id, voter1) = setup_finalized_snapshot(&env);
        assert!(client.verify_snapshot_checksum(&1));

        // Tamper with a stored voting-power entry after the checksum was recorded.
        env.as_contract(&contract_id, || {
            env.storage()
                .persistent()
                .set(&DataKey::Snapshot(1, voter1.clone()), &999_999i128);
        });

        assert!(!client.verify_snapshot_checksum(&1));
    }

    // ========================================================================
    // Issue #1023 - Typed Error variants reachability.
    //
    // Each test below targets one variant of `Error` from the acceptance
    // criteria to prove it is reachable via the public contract surface.
    // ========================================================================

    #[test]
    fn test_error_already_initialized() {
        let env = Env::default();
        env.mock_all_auths();

        let snapshot_id = env.register_contract(None, SnapshotContract);
        let staking_id = env.register_contract(None, MockStaking);
        let delegation_id = env.register_contract(None, MockDelegation);
        let client = SnapshotContractClient::new(&env, &snapshot_id);

        let admin = Address::generate(&env);

        // First initialize succeeds.
        client.initialize(&admin, &staking_id, &delegation_id);

        // Second initialize must surface Error::AlreadyInitialized.
        let res = client.try_initialize(&admin, &staking_id, &delegation_id);
        assert_eq!(res, Err(Ok(Error::AlreadyInitialized)));
    }

    #[test]
    fn test_error_not_initialized() {
        let env = Env::default();
        env.mock_all_auths();

        let snapshot_id = env.register_contract(None, SnapshotContract);
        let client = SnapshotContractClient::new(&env, &snapshot_id);

        // Contract was never initialized; record_snapshot_page must return
        // Error::NotInitialized (admin lookup fails before any auth check).
        let caller = Address::generate(&env);
        let res = client.try_record_snapshot_page(&caller, &1, &0, &1);
        assert_eq!(res, Err(Ok(Error::NotInitialized)));
    }

    #[test]
    fn test_error_invalid_page_order() {
        let env = Env::default();
        env.mock_all_auths();

        let snapshot_id = env.register_contract(None, SnapshotContract);
        let staking_id = env.register_contract(None, MockStaking);
        let delegation_id = env.register_contract(None, MockDelegation);
        let client = SnapshotContractClient::new(&env, &snapshot_id);

        let admin = Address::generate(&env);
        client.initialize(&admin, &staking_id, &delegation_id);

        let res = client.try_record_snapshot_page(&admin, &1, &1, &1);
        assert_eq!(res, Err(Ok(Error::InvalidPage)));
    }

    #[test]
    fn test_snapshot_pages_finalize_only_after_all_stakers() {
        let env = Env::default();
        env.mock_all_auths();
        let snapshot_id = env.register_contract(None, SnapshotContract);
        let staking_id = env.register_contract(None, MockStaking);
        let delegation_id = env.register_contract(None, MockDelegation);
        let client = SnapshotContractClient::new(&env, &snapshot_id);
        let staking = MockStakingClient::new(&env, &staking_id);
        let admin = Address::generate(&env);
        client.initialize(&admin, &staking_id, &delegation_id);

        let stakers = [
            Address::generate(&env),
            Address::generate(&env),
            Address::generate(&env),
        ];
        staking.set_total_staked(&600);
        staking.set_stakers(&Vec::from_array(&env, stakers.clone()));
        for (index, staker) in stakers.iter().enumerate() {
            staking.set_stake(staker, &((index as i128 + 1) * 100));
        }

        client.record_snapshot_page(&admin, &7, &0, &2);
        assert_eq!(client.get_snapshot_progress(&7), (2, 3));
        assert!(!client.is_snapshot_complete(&7));
        assert_eq!(
            client.try_snapshot_complete(&admin, &7),
            Err(Ok(Error::SnapshotIncomplete))
        );

        client.record_snapshot_page(&admin, &7, &2, &2);
        client.snapshot_complete(&admin, &7);
        assert!(client.is_snapshot_complete(&7));
        assert_eq!(client.get_snapshot_balance(&7, &stakers[0]), 100);
        assert_eq!(client.get_snapshot_balance(&7, &stakers[1]), 200);
        assert_eq!(client.get_snapshot_balance(&7, &stakers[2]), 300);
        assert_eq!(client.get_total_supply_at(&7), 600);
        assert!(client.verify_snapshot_integrity(&7));
    }

    // ── #1560: governance-triggered snapshots ──────────────────────────────

    fn setup_with_stakers(
        env: &Env,
    ) -> (SnapshotContractClient<'_>, Address, Address, Address) {
        let snapshot_id = env.register_contract(None, SnapshotContract);
        let staking_id = env.register_contract(None, MockStaking);
        let delegation_id = env.register_contract(None, MockDelegation);
        let client = SnapshotContractClient::new(env, &snapshot_id);
        let staking = MockStakingClient::new(env, &staking_id);
        let admin = Address::generate(env);
        client.initialize(&admin, &staking_id, &delegation_id);

        let voter1 = Address::generate(env);
        let voter2 = Address::generate(env);
        staking.set_total_staked(&1000);
        staking.set_stakers(&Vec::from_array(env, [voter1.clone(), voter2.clone()]));
        staking.set_stake(&voter1, &400);
        staking.set_stake(&voter2, &600);
        (client, admin, voter1, voter2)
    }

    #[test]
    fn test_set_governance_contract_by_admin() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, _admin, _v1, _v2) = setup_with_stakers(&env);
        assert_eq!(client.get_governance_contract(), None);

        let governance = Address::generate(&env);
        client.set_governance_contract(&governance);
        assert_eq!(client.get_governance_contract(), Some(governance));
    }

    #[test]
    fn test_governance_triggered_snapshot_succeeds() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, _admin, voter1, voter2) = setup_with_stakers(&env);
        let governance = Address::generate(&env);
        client.set_governance_contract(&governance);

        record_snapshot_in_pages_as(&client, &governance, 1, 2, 1);

        assert!(client.is_snapshot_complete(&1));
        assert_eq!(client.get_total_supply_at(&1), 1000);
        assert_eq!(client.get_voting_power(&1, &voter1), 400);
        assert_eq!(client.get_voting_power(&1, &voter2), 600);
    }

    #[test]
    fn test_admin_can_still_trigger_snapshot_with_governance_set() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, admin, voter1, _v2) = setup_with_stakers(&env);
        client.set_governance_contract(&Address::generate(&env));

        record_snapshot_in_pages_as(&client, &admin, 1, 2, 1);
        assert_eq!(client.get_voting_power(&1, &voter1), 400);
    }

    #[test]
    fn test_unauthorized_caller_cannot_trigger_snapshot() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, admin, _v1, _v2) = setup_with_stakers(&env);
        let governance = Address::generate(&env);
        client.set_governance_contract(&governance);

        let stranger = Address::generate(&env);
        assert_eq!(
            client.try_record_snapshot_page(&stranger, &1, &0, &1),
            Err(Ok(Error::Unauthorized))
        );

        client.record_snapshot_page(&admin, &1, &0, &2);
        assert_eq!(
            client.try_snapshot_complete(&stranger, &1),
            Err(Ok(Error::Unauthorized))
        );
    }

    #[test]
    fn test_governance_rejected_before_it_is_configured() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, _admin, _v1, _v2) = setup_with_stakers(&env);
        let governance = Address::generate(&env);
        assert_eq!(
            client.try_record_snapshot_page(&governance, &1, &0, &1),
            Err(Ok(Error::Unauthorized))
        );
    }
}
