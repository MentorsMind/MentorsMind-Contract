#![no_std]
use soroban_sdk::{
    contract, contractimpl, contracttype, symbol_short, Address, Bytes, BytesN, Env, Vec,
};
use shared::{PERSISTENT_LIFETIME_THRESHOLD, PERSISTENT_BUMP_AMOUNT};

const MAX_BATCH: u32 = 100;
const SANCTIONS_REMOVAL_QUORUM: u32 = 2;
const PROPOSAL_EXPIRY_SECS: u64 = 7 * 24 * 60 * 60;

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SanctionRecord {
    /// `None` means the sanction does not expire.
    pub expiry: Option<u64>,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemovalProposal {
    pub address_hash: BytesN<32>,
    pub approvals: Vec<Address>,
    pub expiry: u64,
}

#[contracttype]
pub enum DataKey {
    /// Contract-isolated storage namespace root (#826).
    NamespaceRoot,
    Admin,
    /// BytesN<32> hash -> SanctionRecord (present = sanctioned)
    Sanctioned(BytesN<32>),
    /// Removal proposal for a sanctioned address
    RemovalProposal(BytesN<32>),
    /// Quorum required for sanction removal (default: 2)
    SanctionRemovalQuorum,
}

#[contract]
pub struct Sanctions;

#[contractimpl]
impl Sanctions {
    pub fn initialize(env: Env, admin: Address) {
        if env.storage().persistent().has(&DataKey::Admin) {
            panic!("already initialized");
        }
        env.storage().persistent().set(&DataKey::Admin, &admin);
        env.storage().persistent().set(&DataKey::SanctionRemovalQuorum, &SANCTIONS_REMOVAL_QUORUM);
        env.storage().persistent().extend_ttl(
            &DataKey::Admin,
            PERSISTENT_LIFETIME_THRESHOLD,
            PERSISTENT_BUMP_AMOUNT,
        );
    }

    /// Add a single SHA-256 hash to the sanctions list. Admin only.
    /// `expiry` of `None` records a sanction that does not expire.
    pub fn add_to_list(env: Env, address_hash: BytesN<32>, expiry: Option<u64>) {
        Self::require_admin(&env);
        let key = DataKey::Sanctioned(address_hash.clone());
        env.storage()
            .persistent()
            .set(&key, &SanctionRecord { expiry });
        env.storage().persistent().extend_ttl(
            &key,
            PERSISTENT_LIFETIME_THRESHOLD,
            PERSISTENT_BUMP_AMOUNT,
        );
        env.events()
            .publish((symbol_short!("addr_add"),), address_hash);
    }

    /// Propose removal of a hash from the sanctions list. Admin only.
    pub fn propose_removal(env: Env, admin: Address, address_hash: BytesN<32>) {
        Self::require_admin(&env, &admin);

        let key = DataKey::Sanctioned(address_hash.clone());
        if !env.storage().persistent().has(&key) {
            panic!("address not sanctioned");
        }

        let proposal_key = DataKey::RemovalProposal(address_hash.clone());
        let mut proposal: RemovalProposal = env
            .storage()
            .persistent()
            .get(&proposal_key)
            .unwrap_or(RemovalProposal {
                address_hash: address_hash.clone(),
                approvals: Vec::new(&env),
                expiry: env.ledger().timestamp().saturating_add(PROPOSAL_EXPIRY_SECS),
            });

        // Check if proposal has expired
        if env.ledger().timestamp() >= proposal.expiry {
            proposal = RemovalProposal {
                address_hash: address_hash.clone(),
                approvals: Vec::new(&env),
                expiry: env.ledger().timestamp().saturating_add(PROPOSAL_EXPIRY_SECS),
            };
        }

        // Add approval if not already present
        let mut already_approved = false;
        for approval in proposal.approvals.iter() {
            if approval == admin {
                already_approved = true;
                break;
            }
        }

        if !already_approved {
            proposal.approvals.push_back(admin.clone());
        }

        env.storage().persistent().set(&proposal_key, &proposal);
        env.events()
            .publish((symbol_short!("rem_prop"),), address_hash);
    }

    /// Approve and execute removal if quorum is reached. Admin only.
    pub fn approve_removal(env: Env, admin: Address, address_hash: BytesN<32>) {
        Self::require_admin(&env, &admin);

        let proposal_key = DataKey::RemovalProposal(address_hash.clone());
        let proposal: RemovalProposal = env
            .storage()
            .persistent()
            .get(&proposal_key)
            .expect("no removal proposal");

        if env.ledger().timestamp() >= proposal.expiry {
            panic!("proposal expired");
        }

        // Ensure this admin hasn't already approved
        let mut already_approved = false;
        for approval in proposal.approvals.iter() {
            if approval == admin {
                already_approved = true;
                break;
            }
        }

        if already_approved {
            panic!("already approved by this admin");
        }

        let quorum: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::SanctionRemovalQuorum)
            .unwrap_or(SANCTIONS_REMOVAL_QUORUM);

        let approval_count = proposal.approvals.len() as u32;
        if approval_count + 1 >= quorum {
            env.storage()
                .persistent()
                .remove(&DataKey::Sanctioned(address_hash.clone()));
            env.storage().persistent().remove(&proposal_key);
            env.events()
                .publish((symbol_short!("addr_rem"),), address_hash);
        } else {
            let mut updated_proposal = proposal.clone();
            updated_proposal.approvals.push_back(admin);
            env.storage().persistent().set(&proposal_key, &updated_proposal);
        }
    }

    /// Remove a hash from the sanctions list. Requires multisig quorum approval.
    pub fn remove_from_list(env: Env, address_hash: BytesN<32>) {
        Self::require_admin(&env);
        panic!("use propose_removal and approve_removal for multisig removal");
    }

    /// Batch add up to 100 hashes. Admin only.
    pub fn add_batch(env: Env, hashes: Vec<BytesN<32>>, expiry: Option<u64>) {
        Self::require_admin(&env);
        if hashes.len() > MAX_BATCH {
            panic!("batch exceeds 100");
        }
        for hash in hashes.iter() {
            let key = DataKey::Sanctioned(hash.clone());
            env.storage()
                .persistent()
                .set(&key, &SanctionRecord { expiry });
            env.storage().persistent().extend_ttl(
                &key,
                PERSISTENT_LIFETIME_THRESHOLD,
                PERSISTENT_BUMP_AMOUNT,
            );
            env.events()
                .publish((symbol_short!("addr_add"),), hash);
        }
    }

    /// Extend or replace the expiry of an active sanction. Admin only.
    pub fn renew_sanction(env: Env, address_hash: BytesN<32>, expiry: Option<u64>) {
        Self::require_admin(&env);
        let key = DataKey::Sanctioned(address_hash);
        let record: SanctionRecord = env
            .storage()
            .persistent()
            .get(&key)
            .expect("sanction not found");
        if record.expiry.map_or(false, |old| old < env.ledger().timestamp()) {
            panic!("sanction already expired");
        }
        env.storage()
            .persistent()
            .set(&key, &SanctionRecord { expiry });
    }

    /// Hash the Address via SHA-256 of its XDR encoding and check the list.
    pub fn is_sanctioned(env: Env, address: Address) -> bool {
        let hash = hash_address(&env, &address);
        let key = DataKey::Sanctioned(hash);
        let record: Option<SanctionRecord> = env.storage().persistent().get(&key);
        let now = env.ledger().timestamp();

        match record {
            Some(record) if record.expiry.map_or(false, |expiry| expiry < now) => {
                env.storage().persistent().remove(&key);
                false
            }
            Some(_) => {
                env.storage().persistent().extend_ttl(
                    &key,
                    PERSISTENT_LIFETIME_THRESHOLD,
                    PERSISTENT_BUMP_AMOUNT,
                );
                true
            }
            None => false,
        }
    }

    fn require_admin(env: &Env) {
        let admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .expect("not initialized");
        admin.require_auth();
    }
}

/// SHA-256 of the address's XDR bytes.
pub fn hash_address(env: &Env, address: &Address) -> BytesN<32> {
    let xdr: Bytes = address.clone().to_xdr(env);
    env.crypto().sha256(&xdr)
}

#[cfg(test)]
mod test {
    use super::*;
    use soroban_sdk::testutils::{Address as _, Ledger};

    fn deploy(env: &Env) -> (SanctionsClient, Address) {
        let contract_id = env.register_contract(None, Sanctions);
        let c = SanctionsClient::new(env, &contract_id);
        let admin = Address::generate(env);
        c.initialize(&admin);
        (c, admin)
    }

    #[test]
    fn test_add_and_check_match() {
        let env = Env::default();
        env.mock_all_auths();
        let (c, _) = deploy(&env);

        let bad_actor = Address::generate(&env);
        let hash = hash_address(&env, &bad_actor);

        assert!(!c.is_sanctioned(&bad_actor));
        c.add_to_list(&hash, &None);
        assert!(c.is_sanctioned(&bad_actor));
    }

    #[test]
    fn test_check_non_match() {
        let env = Env::default();
        env.mock_all_auths();
        let (c, _) = deploy(&env);

        let bad_actor = Address::generate(&env);
        let innocent = Address::generate(&env);
        let hash = hash_address(&env, &bad_actor);

        c.add_to_list(&hash, &None);
        assert!(!c.is_sanctioned(&innocent));
    }

    #[test]
    fn test_removal_requires_quorum() {
        let env = Env::default();
        env.mock_all_auths();
        let (c, admin) = deploy(&env);

        let addr = Address::generate(&env);
        let hash = hash_address(&env, &addr);

        c.add_to_list(&hash, &None);
        assert!(c.is_sanctioned(&addr));

        // Single admin proposes but cannot unilaterally remove
        c.propose_removal(&admin, &hash);
        assert!(c.is_sanctioned(&addr));
    }

    #[test]
    fn test_batch_add() {
        let env = Env::default();
        env.mock_all_auths();
        let (c, _) = deploy(&env);

        let addrs: Vec<Address> = (0..5).map(|_| Address::generate(&env)).collect();
        let mut hashes: soroban_sdk::Vec<BytesN<32>> = soroban_sdk::Vec::new(&env);
        for a in &addrs {
            hashes.push_back(hash_address(&env, a));
        }

        c.add_batch(&hashes, &None);
        for a in &addrs {
            assert!(c.is_sanctioned(a));
        }
    }

    #[test]
    #[should_panic(expected = "batch exceeds 100")]
    fn test_batch_over_limit_panics() {
        let env = Env::default();
        env.mock_all_auths();
        let (c, _) = deploy(&env);

        let mut hashes: soroban_sdk::Vec<BytesN<32>> = soroban_sdk::Vec::new(&env);
        for _ in 0..101 {
            hashes.push_back(BytesN::from_array(&env, &[0u8; 32]));
        }
        c.add_batch(&hashes, &None);
    }

    #[test]
    fn test_ttl_extension_on_add_and_read() {
        let env = Env::default();
        env.mock_all_auths();
        let (c, _) = deploy(&env);

        let addr = Address::generate(&env);
        let hash = hash_address(&env, &addr);

        // Add to list with TTL extension
        c.add_to_list(&hash, &None);
        assert!(c.is_sanctioned(&addr));

        // Verify entry is still readable after TTL extension on read
        assert!(c.is_sanctioned(&addr));

        // Verify batch add also extends TTL
        let addr2 = Address::generate(&env);
        let mut hashes: soroban_sdk::Vec<BytesN<32>> = soroban_sdk::Vec::new(&env);
        hashes.push_back(hash_address(&env, &addr2));
        c.add_batch(&hashes, &None);
        assert!(c.is_sanctioned(&addr2));

        // Multiple reads should keep TTL extended
        assert!(c.is_sanctioned(&addr));
        assert!(c.is_sanctioned(&addr2));
    }

    #[test]
    fn test_expired_sanction_is_cleared() {
        let env = Env::default();
        env.mock_all_auths();
        let (c, _) = deploy(&env);
        let bad_actor = Address::generate(&env);
        let hash = hash_address(&env, &bad_actor);

        c.add_to_list(&hash, &Some(1000));
        env.ledger().set_timestamp(1000);
        assert!(c.is_sanctioned(&bad_actor));

        env.ledger().set_timestamp(1001);
        assert!(!c.is_sanctioned(&bad_actor));
        assert!(env.as_contract(&c.address, || {
            !env.storage()
                .persistent()
                .has(&DataKey::Sanctioned(hash.clone()))
        }));
    }

    #[test]
    fn test_renew_sanction_before_expiry() {
        let env = Env::default();
        env.mock_all_auths();
        let (c, _) = deploy(&env);
        let bad_actor = Address::generate(&env);
        let hash = hash_address(&env, &bad_actor);

        c.add_to_list(&hash, &Some(1000));
        env.ledger().set_timestamp(900);
        c.renew_sanction(&hash, &Some(5000));

        env.ledger().set_timestamp(2000);
        assert!(c.is_sanctioned(&bad_actor));
    }

    #[test]
    fn test_removal_with_quorum_succeeds() {
        let env = Env::default();
        env.mock_all_auths();
        let (c, admin1) = deploy(&env);
        let admin2 = Address::generate(&env);
        let bad_actor = Address::generate(&env);
        let hash = hash_address(&env, &bad_actor);

        c.add_to_list(&hash, &None);
        assert!(c.is_sanctioned(&bad_actor));

        c.propose_removal(&admin1, &hash);
        c.approve_removal(&admin2, &hash);

        assert!(!c.is_sanctioned(&bad_actor));
    }

    #[test]
    fn test_removal_proposal_expires() {
        let env = Env::default();
        env.mock_all_auths();
        let (c, admin) = deploy(&env);
        let bad_actor = Address::generate(&env);
        let hash = hash_address(&env, &bad_actor);

        c.add_to_list(&hash, &None);
        env.ledger().set_timestamp(1000);
        c.propose_removal(&admin, &hash);

        env.ledger().set_timestamp(1000 + 7 * 24 * 60 * 60 + 1);

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            c.approve_removal(&admin, &hash);
        }));
        assert!(result.is_err(), "expired proposal should panic");
    }
}
