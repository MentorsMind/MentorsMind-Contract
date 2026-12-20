#![no_std]

pub use shared::{
    InfringementRecord, IPRecord, IPStatus, IPType, IPUsageRecord, OwnershipProof,
};
use shared::{IPVerification, SharedError};
use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, Address, BytesN, Env, Symbol,
};

#[contracterror]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Error {
    AlreadyInitialized = 1,
    NotInitialized = 2,
    Unauthorized = 3,
    DuplicateEntry = 4,
    NotFound = 5,
    InvalidState = 6,
    InvalidOwnershipProof = 7,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    NamespaceRoot,
    Admin,
    IPRecord(Symbol),
    ContentOwnership(Symbol),
    IPUsage(Symbol, Address),
    InfringementCase(Symbol),
    TakedownRequest(Symbol),
    RecoveryAction(Symbol),
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContentOwnership {
    pub content_id: Symbol,
    pub ip_id: Symbol,
    pub owner: Address,
    pub registered_at: u64,
}

#[contracttype]
#[derive(Clone, Debug)]
pub struct TakedownRequest {
    pub request_id: Symbol,
    pub content_id: Symbol,
    pub ip_id: Symbol,
    pub requester: Address,
    pub target_platform: Symbol,
    pub reason: Symbol,
    pub evidence_hash: BytesN<32>,
    pub requested_at: u64,
    pub status: Symbol,
    pub processed_by: Option<Address>,
    pub processed_at: Option<u64>,
}

#[contracttype]
#[derive(Clone, Debug)]
pub struct RecoveryAction {
    pub action_id: Symbol,
    pub ip_id: Symbol,
    pub recovery_type: Symbol,
    pub target: Address,
    pub initiated_by: Address,
    pub initiated_at: u64,
    pub completed_at: Option<u64>,
    pub status: Symbol,
    pub outcome: Option<Symbol>,
}

#[contract]
pub struct IPRegistry;

#[contractimpl]
impl IPRegistry {
    pub fn initialize(env: Env, admin: Address) -> Result<(), Error> {
        if env.storage().persistent().has(&DataKey::Admin) {
            return Err(Error::AlreadyInitialized);
        }
        env.storage().persistent().set(&DataKey::Admin, &admin);
        Ok(())
    }

    pub fn register_ip(
        env: Env,
        owner: Address,
        ip_id: Symbol,
        ip_type: IPType,
        title: Symbol,
        description_hash: BytesN<32>,
        ownership_proof: OwnershipProof,
    ) -> Result<(), Error> {
        owner.require_auth();
        let key = DataKey::IPRecord(ip_id.clone());
        if env.storage().persistent().has(&key) {
            return Err(Error::DuplicateEntry);
        }
        let record = IPVerification::create_ip_record(
            &env,
            ip_id,
            owner,
            ip_type,
            title,
            description_hash,
            ownership_proof,
        )
        .map_err(Self::map_shared_error)?;
        env.storage().persistent().set(&key, &record);
        Ok(())
    }

    pub fn verify_ip(env: Env, ip_id: Symbol) -> Result<(), Error> {
        Self::require_admin(&env)?;
        let mut record = Self::load_ip(&env, &ip_id)?;
        let admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .ok_or(Error::NotInitialized)?;
        IPVerification::verify_ownership(&env, &mut record, admin)
            .map_err(Self::map_shared_error)?;
        env.storage()
            .persistent()
            .set(&DataKey::IPRecord(ip_id), &record);
        Ok(())
    }

    pub fn get_ip_record(env: Env, ip_id: Symbol) -> Option<IPRecord> {
        env.storage().persistent().get(&DataKey::IPRecord(ip_id))
    }

    pub fn get_ip_status(env: Env, ip_id: Symbol) -> Option<IPStatus> {
        Self::get_ip_record(env, ip_id).map(|record| record.status)
    }

    pub fn is_ip_verified(env: Env, ip_id: Symbol) -> bool {
        Self::get_ip_status(env, ip_id) == Some(IPStatus::Verified)
    }

    pub fn authorize_user(
        env: Env,
        ip_id: Symbol,
        owner: Address,
        user: Address,
    ) -> Result<(), Error> {
        owner.require_auth();
        let mut record = Self::load_ip(&env, &ip_id)?;
        IPVerification::authorize_user(&env, &mut record, user, &owner)
            .map_err(Self::map_shared_error)?;
        env.storage()
            .persistent()
            .set(&DataKey::IPRecord(ip_id), &record);
        Ok(())
    }

    pub fn revoke_user(
        env: Env,
        ip_id: Symbol,
        owner: Address,
        user: Address,
    ) -> Result<(), Error> {
        owner.require_auth();
        let mut record = Self::load_ip(&env, &ip_id)?;
        IPVerification::revoke_authorization(&env, &mut record, &user, &owner)
            .map_err(Self::map_shared_error)?;
        env.storage()
            .persistent()
            .set(&DataKey::IPRecord(ip_id), &record);
        Ok(())
    }

    pub fn record_usage(
        env: Env,
        ip_id: Symbol,
        user: Address,
        usage_type: Symbol,
        context: Symbol,
    ) -> Result<IPUsageRecord, Error> {
        user.require_auth();
        let mut record = Self::load_ip(&env, &ip_id)?;
        let usage = IPVerification::track_usage(
            &env,
            ip_id.clone(),
            user.clone(),
            usage_type,
            context,
            IPVerification::is_authorized_user(&record, &user),
        );
        IPVerification::update_usage_stats(&env, &mut record);
        env.storage()
            .persistent()
            .set(&DataKey::IPRecord(ip_id.clone()), &record);
        env.storage()
            .persistent()
            .set(&DataKey::IPUsage(ip_id, user), &usage);
        Ok(usage)
    }

    pub fn get_user_usage(env: Env, ip_id: Symbol, user: Address) -> Option<IPUsageRecord> {
        env.storage()
            .persistent()
            .get(&DataKey::IPUsage(ip_id, user))
    }

    pub fn register_content_ownership(
        env: Env,
        content_id: Symbol,
        ip_id: Symbol,
        owner: Address,
    ) -> Result<(), Error> {
        owner.require_auth();
        let record = Self::load_ip(&env, &ip_id)?;
        if record.owner != owner {
            return Err(Error::Unauthorized);
        }
        if record.status != IPStatus::Verified {
            return Err(Error::InvalidState);
        }
        let key = DataKey::ContentOwnership(content_id.clone());
        if env.storage().persistent().has(&key) {
            return Err(Error::DuplicateEntry);
        }
        env.storage().persistent().set(
            &key,
            &ContentOwnership {
                content_id,
                ip_id,
                owner,
                registered_at: env.ledger().timestamp(),
            },
        );
        Ok(())
    }

    pub fn get_content_ownership(env: Env, content_id: Symbol) -> Option<ContentOwnership> {
        env.storage()
            .persistent()
            .get(&DataKey::ContentOwnership(content_id))
    }

    pub fn report_infringement(
        env: Env,
        infringement_id: Symbol,
        ip_id: Symbol,
        alleged_infringer: Address,
        evidence_hash: BytesN<32>,
        reporter: Address,
    ) -> Result<(), Error> {
        reporter.require_auth();
        Self::load_ip(&env, &ip_id)?;
        let key = DataKey::InfringementCase(infringement_id.clone());
        if env.storage().persistent().has(&key) {
            return Err(Error::DuplicateEntry);
        }
        let record = IPVerification::report_infringement(
            &env,
            infringement_id,
            ip_id,
            alleged_infringer,
            evidence_hash,
            reporter,
        );
        env.storage().persistent().set(&key, &record);
        Ok(())
    }

    pub fn get_infringement_case(
        env: Env,
        infringement_id: Symbol,
    ) -> Option<InfringementRecord> {
        env.storage()
            .persistent()
            .get(&DataKey::InfringementCase(infringement_id))
    }

    pub fn request_takedown(
        env: Env,
        request_id: Symbol,
        content_id: Symbol,
        ip_id: Symbol,
        requester: Address,
        target_platform: Symbol,
        reason: Symbol,
        evidence_hash: BytesN<32>,
    ) -> Result<(), Error> {
        requester.require_auth();
        Self::load_ip(&env, &ip_id)?;
        let key = DataKey::TakedownRequest(request_id.clone());
        if env.storage().persistent().has(&key) {
            return Err(Error::DuplicateEntry);
        }
        env.storage().persistent().set(
            &key,
            &TakedownRequest {
                request_id,
                content_id,
                ip_id,
                requester,
                target_platform,
                reason,
                evidence_hash,
                requested_at: env.ledger().timestamp(),
                status: Symbol::new(&env, "pending"),
                processed_by: None,
                processed_at: None,
            },
        );
        Ok(())
    }

    pub fn get_takedown_request(env: Env, request_id: Symbol) -> Option<TakedownRequest> {
        env.storage()
            .persistent()
            .get(&DataKey::TakedownRequest(request_id))
    }
}

impl IPRegistry {
    fn require_admin(env: &Env) -> Result<(), Error> {
        let admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .ok_or(Error::NotInitialized)?;
        admin.require_auth();
        Ok(())
    }

    fn load_ip(env: &Env, ip_id: &Symbol) -> Result<IPRecord, Error> {
        env.storage()
            .persistent()
            .get(&DataKey::IPRecord(ip_id.clone()))
            .ok_or(Error::NotFound)
    }

    fn map_shared_error(error: SharedError) -> Error {
        match error {
            SharedError::Unauthorized => Error::Unauthorized,
            SharedError::DuplicateEntry => Error::DuplicateEntry,
            SharedError::IPOwnershipInvalid => Error::InvalidOwnershipProof,
            _ => Error::InvalidState,
        }
    }
}

#[cfg(test)]
mod test {
    extern crate std;

    use super::*;
    use soroban_sdk::{symbol_short, testutils::Address as _};

    #[test]
    fn ip_records_are_managed_and_queried_by_registry() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, IPRegistry);
        let client = IPRegistryClient::new(&env, &contract_id);
        let admin = Address::generate(&env);
        let owner = Address::generate(&env);
        client.initialize(&admin);

        let ip_id = symbol_short!("ip1");
        client.register_ip(
            &owner,
            &ip_id,
            &IPType::CourseContent,
            &symbol_short!("course"),
            &BytesN::from_array(&env, &[1; 32]),
            &OwnershipProof {
                proof_id: symbol_short!("proof"),
                ip_type: IPType::CourseContent,
                document_hash: BytesN::from_array(&env, &[2; 32]),
                registration_number: None,
                jurisdiction: symbol_short!("us"),
                created_at: 0,
                expires_at: None,
                verifier: admin.clone(),
            },
        );
        assert_eq!(client.get_ip_status(&ip_id), Some(IPStatus::Pending));
        client.verify_ip(&ip_id);
        assert!(client.is_ip_verified(&ip_id));

        let user = Address::generate(&env);
        client.authorize_user(&ip_id, &owner, &user);
        let usage = client.record_usage(
            &ip_id,
            &user,
            &symbol_short!("display"),
            &symbol_short!("course"),
        );
        assert!(usage.authorized);
    }
}
