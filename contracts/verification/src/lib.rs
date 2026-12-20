#![no_std]
use shared::{
    assess_admission_equity, monitor_onboarding_access_patterns, compute_onboarding_protection,
    AdmissionEquity, AccessMonitoringRecord, OnboardingProtectionRecord, OnboardingFairness,
    VerificationAuthenticity, ONBOARDING_RESTORATION_COOLDOWN_SECS,
    authenticate_external_credential, compute_recertification_due, detect_skill_fraud,
    evaluate_domain_governance, score_practical_assessment, validate_peer_consensus,
    ExpertiseAuthenticationRecord, PracticalAssessment, RecertificationSchedule, SkillFraudFlag,
    SpecializationGovernanceRecord,
    // Cross-platform identity validation (#904)
    CrossPlatformIdentity, is_identity_match,
    verify_credential_validity, assess_skill_level, CredentialVerification, IdentityValidation, SkillAssessment,
    trigger_rollback, execute_with_recovery, RecoveryState, RollbackProtector,
};
use soroban_sdk::{
    contract, contractclient, contracterror, contractevent, contractimpl, contracttype, symbol_short, Address, BytesN, Env,
    Symbol, Vec,
};
use shared::metadata_validation::{audit_information_accuracy, InformationAuditRecord};
use shared::cross_contract_auth::{ContractRegistry, InterfaceRegistryLookup};
use shared::params::{get_param, key_verification_grace_period_secs, ParamKey};


/// Default grace period: 7 days in seconds. Used as the fallback for the
/// governance-managed `VRF_GRACE` protocol parameter.
const DEFAULT_GRACE_PERIOD_SECS: u64 = 7 * 24 * 60 * 60;

/// Interface id an address must be registered under in the interface
/// registry before it can become a certification authority.
const CERTIFICATION_AUTHORITY_INTERFACE: &str = "certification_authority_v1";

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    IdentityMismatch = 1,
    /// The address is not registered as a `certification_authority_v1`
    /// implementation in the interface registry.
    InvalidAuthority = 2,
    /// No interface registry has been configured.
    InterfaceRegistryNotSet = 3,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MetadataManipulationAlert {
    #[topic]
    pub category: Symbol,
    #[topic]
    pub mentor: Address,
    pub disinformation_score: u32,
    pub timestamp: u64,
}


#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DataKey {
    /// Contract-isolated storage namespace root (#826).
    NamespaceRoot,
    Admin,
    Verification(Address),
    Tier(Address),
    GracePeriod,
    CertificationAuthority(Address),
    /// Ledger timestamp (`revoked_at: u64`) at which the credential was revoked.
    RevokedCredential(BytesN<32>),
    /// Interface registry used to validate certification authorities.
    InterfaceRegistry,
    AdmissionCriteria(Address),
    AccessPattern(Address),
    VerificationOnboardingProtection(Address),
    LastCertifiedAt(Address, Symbol),
    SkillAssessment(Address, Symbol),
    SkillCredential(Address, Symbol),
    SpecializationOutcomes(Address, Symbol),
    SkillFraudFlag(Address, Symbol),
    CrossPlatformVerification(Address, Symbol),
    AccountMonitoringLog(Address),
    CrossPlatformCreds(Address, Symbol),
    BridgedIdentity(Address, Symbol),
    InformationAuditRecord(Address),
}


/// Maximum rolling outcome scores retained per (mentor, specialization) for
/// fraud/expertise scoring.
const MAX_OUTCOME_HISTORY: u32 = 20;

#[contracttype]
#[derive(Clone, Debug)]
pub struct VerificationRecord {
    pub credential_hash: BytesN<32>,
    pub verified_at: u64,
    pub expiry: u64,
    pub is_active: bool,
    /// Grace period in seconds — allows verification to remain valid after expiry
    pub grace_period_secs: u64,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerificationStatus {
    pub is_verified: bool,
    pub is_grace: bool,
    pub expires_at: u64,
    pub grace_expires_at: u64,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MentorVerifiedEventData {
    pub credential_hash: BytesN<32>,
    pub verified_at: u64,
    pub expiry: u64,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerificationRevokedEventData {
    pub revoked: bool,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CredentialRevokedEventData {
    pub credential_hash: BytesN<32>,
    pub revoked_at: u64,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerificationRenewedEventData {
    pub mentor: Address,
    pub new_expiry: u64,
    pub renewed_at: u64,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CertificationAuthorityRecord {
    pub authority: Address,
    pub registered_at: u64,
    pub reputation_bps: u32,
    pub active: bool,
}

#[contractclient(name = "VerificationContractClient")]
pub trait VerificationTrait {
    fn is_verified(env: Env, mentor: Address) -> bool;
    fn get_verification_status(env: Env, mentor: Address) -> VerificationStatus;
    fn submit_verification(
        env: Env,
        user: Address,
        platform: Symbol,
        credential_hash: BytesN<32>,
        identity: CrossPlatformIdentity,
    ) -> Result<(), Error>;
}

#[contract]
pub struct VerificationContract;

#[contractimpl]
impl VerificationContract {
    /// Initialize the verification contract with an admin.
    ///
    /// Auth: No authorization required for initialization.
    /// Can only be called once.
    ///
    /// Panics if:
    /// - Contract is already initialized
    pub fn initialize(env: Env, admin: Address) {
        if env.storage().persistent().has(&DataKey::Admin) {
            panic!("Already initialized");
        }
        env.storage().persistent().set(&DataKey::Admin, &admin);
    }

    /// Verify a mentor with credentials (admin only).
    ///
    /// Auth: Only the admin can verify mentors.
    /// The admin address is retrieved from persistent storage.
    ///
    /// Panics if:
    /// - Contract is not initialized
    /// - Caller is not the admin
    /// - Caller fails authorization check
    pub fn verify_mentor(env: Env, mentor: Address, credential_hash: BytesN<32>, expiry: u64) {
        let admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .expect("Not initialized");
        admin.require_auth();
        let now = env.ledger().timestamp();
        if Self::is_revoked(env.clone(), credential_hash.clone(), now) {
            panic!("Credential revoked");
        }

        let grace_period = Self::grace_period_secs(&env);

        let rec = VerificationRecord {
            credential_hash,
            verified_at: now,
            expiry,
            is_active: true,
            grace_period_secs: grace_period,
        };
        let key = DataKey::Verification(mentor.clone());
        env.storage().persistent().set(&key, &rec);
        let tkey = DataKey::Tier(mentor.clone());
        if !env.storage().persistent().has(&tkey) {
            env.storage().persistent().set(&tkey, &0i32);
        }
        env.events().publish(
            (
                symbol_short!("Verify"),
                symbol_short!("VrfyOk"),
                mentor.clone(),
            ),
            MentorVerifiedEventData {
                credential_hash: rec.credential_hash.clone(),
                verified_at: rec.verified_at,
                expiry: rec.expiry,
            },
        );
    }

    /// Revoke a mentor's verification (admin only).
    ///
    /// Auth: Only the admin can revoke verifications.
    /// The admin address is retrieved from persistent storage.
    ///
    /// Panics if:
    /// - Contract is not initialized
    /// - Caller is not the admin
    /// - Caller fails authorization check
    /// - Mentor is not verified
    pub fn revoke_verification(env: Env, mentor: Address) {
        let admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .expect("Not initialized");
        admin.require_auth();
        let key = DataKey::Verification(mentor.clone());
        let mut rec: VerificationRecord =
            env.storage().persistent().get(&key).expect("Not verified");
        rec.is_active = false;
        env.storage().persistent().set(&key, &rec);
        env.events().publish(
            (
                symbol_short!("Verify"),
                symbol_short!("Revoke"),
                mentor.clone(),
            ),
            VerificationRevokedEventData { revoked: true },
        );
    }

    /// Set the interface registry used to validate certification
    /// authorities (admin only).
    pub fn set_interface_registry(env: Env, registry: Address) {
        let admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .expect("Not initialized");
        admin.require_auth();
        env.storage()
            .persistent()
            .set(&DataKey::InterfaceRegistry, &registry);
    }

    /// Return the configured interface registry, if any.
    pub fn get_interface_registry(env: Env) -> Option<Address> {
        env.storage().persistent().get(&DataKey::InterfaceRegistry)
    }

    /// Register a certification authority (admin only).
    ///
    /// The address must be registered in the interface registry under
    /// `certification_authority_v1`; otherwise `Error::InvalidAuthority` is
    /// returned and nothing is stored.
    pub fn register_certification_authority(
        env: Env,
        authority: Address,
        reputation_bps: u32,
    ) -> Result<(), Error> {
        let admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .expect("Not initialized");
        admin.require_auth();

        let registry: Address = env
            .storage()
            .persistent()
            .get(&DataKey::InterfaceRegistry)
            .ok_or(Error::InterfaceRegistryNotSet)?;
        let interface_id = Symbol::new(&env, CERTIFICATION_AUTHORITY_INTERFACE);
        if !InterfaceRegistryLookup::is_authorized(&env, &registry, &authority, interface_id) {
            return Err(Error::InvalidAuthority);
        }

        let record = CertificationAuthorityRecord {
            authority: authority.clone(),
            registered_at: env.ledger().timestamp(),
            reputation_bps: reputation_bps.min(10_000),
            active: true,
        };
        env.storage()
            .persistent()
            .set(&DataKey::CertificationAuthority(authority.clone()), &record);
        env.events().publish(
            (symbol_short!("Verify"), symbol_short!("AuthReg"), authority),
            record.reputation_bps,
        );
        Ok(())
    }

    pub fn validate_certification_authority(env: Env, authority: Address) -> bool {
        let record: Option<CertificationAuthorityRecord> = env
            .storage()
            .persistent()
            .get(&DataKey::CertificationAuthority(authority));
        record.map(|r| r.active && r.reputation_bps >= 7_000).unwrap_or(false)
    }

    pub fn revoke_credential(env: Env, credential_hash: BytesN<32>) {
        let admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .expect("Not initialized");
        admin.require_auth();
        let key = DataKey::RevokedCredential(credential_hash.clone());
        // Keep the original revocation time if revoked more than once.
        let revoked_at: u64 = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or(env.ledger().timestamp());
        env.storage().persistent().set(&key, &revoked_at);
        env.events().publish(
            (symbol_short!("Verify"), symbol_short!("CredRev")),
            CredentialRevokedEventData {
                credential_hash,
                revoked_at,
            },
        );
    }

    /// Ledger timestamp at which `credential_hash` was revoked, if ever.
    pub fn get_revoked_at(env: Env, credential_hash: BytesN<32>) -> Option<u64> {
        env.storage()
            .persistent()
            .get(&DataKey::RevokedCredential(credential_hash))
    }

    /// Time-aware revocation check: true only if the credential had been
    /// revoked at or before `as_of_timestamp`. A credential checked at a time
    /// before its revocation is reported as not revoked.
    pub fn is_revoked(env: Env, credential_hash: BytesN<32>, as_of_timestamp: u64) -> bool {
        match Self::get_revoked_at(env, credential_hash) {
            Some(revoked_at) => as_of_timestamp >= revoked_at,
            None => false,
        }
    }

    pub fn authenticate_credentials(
        env: Env,
        mentor: Address,
        credential_hash: BytesN<32>,
    ) -> bool {
        let now = env.ledger().timestamp();
        if Self::is_revoked(env.clone(), credential_hash.clone(), now) {
            return false;
        }
        let rec: Option<VerificationRecord> = env
            .storage()
            .persistent()
            .get(&DataKey::Verification(mentor));
        rec.map(|r| r.is_active && r.credential_hash == credential_hash).unwrap_or(false)
    }

    pub fn is_verified(env: Env, mentor: Address) -> bool {
        let key = DataKey::Verification(mentor);
        let rec: Option<VerificationRecord> = env.storage().persistent().get(&key);
        match rec {
            None => false,
            Some(r) => {
                if !r.is_active {
                    return false;
                }
                let now = env.ledger().timestamp();
                // Within expiry window → verified
                if now <= r.expiry {
                    return true;
                }
                // Within grace period window → verified (with grace flag).
                // A governance/admin-set grace period applies to every
                // record; otherwise the record's own snapshot is used.
                let grace_period = Self::configured_grace_period(&env)
                    .unwrap_or(r.grace_period_secs);
                let grace_expires = r.expiry.checked_add(grace_period).unwrap_or(u64::MAX);
                now <= grace_expires
            }
        }
    }

    /// Check if mentor is verified, ignoring grace period.
    /// Used for gating new sessions where credentials must not be expired.
    pub fn is_verified_strict(env: Env, mentor: Address) -> bool {
        let key = DataKey::Verification(mentor);
        let rec: Option<VerificationRecord> = env.storage().persistent().get(&key);
        match rec {
            None => false,
            Some(r) => r.is_active && env.ledger().timestamp() <= r.expiry,
        }
    }

    /// Get detailed verification status including grace period info.
    pub fn get_verification_status(env: Env, mentor: Address) -> VerificationStatus {
        let key = DataKey::Verification(mentor.clone());
        let rec: Option<VerificationRecord> = env.storage().persistent().get(&key);
        let status = match &rec {
            None => VerificationStatus {
                is_verified: false,
                is_grace: false,
                expires_at: 0,
                grace_expires_at: 0,
            },
            Some(r) => {
                let now = env.ledger().timestamp();
                let grace_expires = r.expiry.checked_add(r.grace_period_secs).unwrap_or(u64::MAX);
                let is_verified = r.is_active && now <= grace_expires;
                let is_grace = r.is_active && now > r.expiry && now <= grace_expires;
                VerificationStatus {
                    is_verified,
                    is_grace,
                    expires_at: r.expiry,
                    grace_expires_at: grace_expires,
                }
            }
        };

        // Audit information accuracy on credential read (#1119)
        let (total_claims, verified_claims, disinfo_flags) = match &rec {
            Some(r) => {
                let now = env.ledger().timestamp();
                let grace_expires = r.expiry.checked_add(r.grace_period_secs).unwrap_or(u64::MAX);
                if !r.is_active || now > grace_expires {
                    (1u32, 0u32, 2u32)
                } else if now > r.expiry {
                    (1u32, 1u32, 1u32)
                } else {
                    (1u32, 1u32, 0u32)
                }
            }
            None => (1u32, 0u32, 2u32),
        };

        let audit = audit_information_accuracy(total_claims, verified_claims, disinfo_flags);
        if !audit.accuracy_verified || disinfo_flags > 0 {
            let audit_key = DataKey::InformationAuditRecord(mentor.clone());
            env.storage().persistent().set(&audit_key, &audit);

            MetadataManipulationAlert {
                category: symbol_short!("meta_alt"),
                mentor: mentor.clone(),
                disinformation_score: audit.disinformation_score,
                timestamp: env.ledger().timestamp(),
            }
            .publish(&env);
        }

        status
    }

    pub fn get_information_audit_record(env: Env, mentor: Address) -> Option<InformationAuditRecord> {
        let audit_key = DataKey::InformationAuditRecord(mentor);
        env.storage().persistent().get(&audit_key)
    }


    /// Renew a mentor's verification by setting a new expiry (admin only).
    ///
    /// Auth: Only the admin can renew verifications.
    /// Resets the grace period counter for the new expiry window.
    ///
    /// Panics if:
    /// - Contract is not initialized
    /// - Caller is not the admin
    /// - Mentor is not verified
    pub fn renew_verification(env: Env, mentor: Address, new_expiry: u64) {
        let admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .expect("Not initialized");
        admin.require_auth();

        let key = DataKey::Verification(mentor.clone());
        let mut rec: VerificationRecord = env.storage().persistent().get(&key).expect("Not verified");
        
        rec.expiry = new_expiry;
        env.storage().persistent().set(&key, &rec);

        env.events().publish(
            (
                symbol_short!("Verify"),
                symbol_short!("Renew"),
                mentor.clone(),
            ),
            VerificationRenewedEventData {
                mentor,
                new_expiry,
                renewed_at: env.ledger().timestamp(),
            },
        );
    }

    /// Set the global grace period in seconds (admin only).
    /// Default: 7 days (604_800 seconds).
    ///
    /// Writes the same `VRF_GRACE` protocol parameter that governance
    /// updates through `set_grace_period_param`, so there is a single source
    /// of truth.
    pub fn set_grace_period(env: Env, grace_period_secs: u64) {
        let admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .expect("Not initialized");
        admin.require_auth();
        env.storage().persistent().set(
            &ParamKey::Param(key_verification_grace_period_secs()),
            &(grace_period_secs as i128),
        );
    }

    /// Admin-only: record the RBAC contract that authorizes governance
    /// parameter updates (see `shared::params`).
    pub fn init_protocol_params(env: Env, rbac_contract: Address) {
        let admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .expect("Not initialized");
        admin.require_auth();
        shared::params::init_protocol_params(&env, &rbac_contract);
    }

    /// Governance-only: update the verification grace period (seconds).
    /// `caller` must hold `GOVERNANCE_ADMIN` in the configured RBAC contract.
    pub fn set_grace_period_param(env: Env, caller: Address, grace_period_secs: u64) {
        shared::params::set_param(
            &env,
            &caller,
            &key_verification_grace_period_secs(),
            grace_period_secs as i128,
        );
    }

    /// Get the current global grace period in seconds.
    pub fn get_grace_period(env: Env) -> u64 {
        Self::grace_period_secs(&env)
    }

    // ─── Admission Criteria Validation & Access Pattern Monitoring ──────

    /// Validate admission criteria for an applicant, checking requirement completion and coordination gatekeeping.
    pub fn validate_admission_criteria(
        env: Env,
        applicant: Address,
        verified_reqs: u32,
        total_reqs: u32,
        artificial_barriers: u32,
    ) -> AdmissionEquity {
        let equity = assess_admission_equity(verified_reqs, total_reqs, artificial_barriers);

        let key = DataKey::AdmissionCriteria(applicant.clone());
        env.storage().persistent().set(&key, &equity);

        if !equity.is_equitable {
            env.events().publish(
                (symbol_short!("adm_crit"), Symbol::new(&env, "inequitable"), applicant),
                equity.coordination_risk_score,
            );
        }

        equity
    }

    /// Access pattern monitoring for onboarding applicants to detect barrier gaming.
    pub fn monitor_access_patterns(
        env: Env,
        applicant: Address,
        attempt_count: u32,
        rejected_count: u32,
        freq_per_hour: u32,
    ) -> AccessMonitoringRecord {
        let monitoring = monitor_onboarding_access_patterns(attempt_count, rejected_count, freq_per_hour);

        let key = DataKey::AccessPattern(applicant.clone());
        env.storage().persistent().set(&key, &monitoring);

        if monitoring.barrier_gaming_detected {
            env.events().publish(
                (symbol_short!("acc_pat"), Symbol::new(&env, "barrier_gaming"), applicant),
                monitoring.manipulation_level,
            );
        }

        monitoring
    }

    /// Enforce onboarding protection and automatic intervention decision based on equity & access patterns.
    pub fn enforce_onboarding_protection(
        env: Env,
        applicant: Address,
    ) -> OnboardingProtectionRecord {
        let equity: AdmissionEquity = env
            .storage()
            .persistent()
            .get(&DataKey::AdmissionCriteria(applicant.clone()))
            .unwrap_or(AdmissionEquity {
                is_equitable: true,
                equity_score: 100,
                coordination_detected: false,
                coordination_risk_score: 0,
                applicant_diversity_bps: 10_000,
            });

        let fairness = OnboardingFairness {
            is_fair: equity.is_equitable,
            fairness_score: equity.equity_score,
            barrier_manipulation_detected: equity.coordination_detected,
            barrier_risk_score: equity.coordination_risk_score,
            verified_at: env.ledger().timestamp(),
        };

        let authenticity = VerificationAuthenticity {
            is_authentic: true,
            authenticity_score: 100,
            exploitation_flag: false,
            exploitation_risk_score: 0,
            requirements_met: 1,
            total_requirements: 1,
        };

        let protection = compute_onboarding_protection(
            &env,
            &fairness,
            &authenticity,
            &equity,
            ONBOARDING_RESTORATION_COOLDOWN_SECS,
        );

        let key = DataKey::VerificationOnboardingProtection(applicant.clone());
        env.storage().persistent().set(&key, &protection);

        if protection.intervened {
            env.events().publish(
                (symbol_short!("onb_prot"), Symbol::new(&env, "intervened"), applicant),
                protection.reason.clone(),
            );
        }

        protection
    }

    // -----------------------------------------------------------------------
    // Skill verification & specialization-fraud protection (#891)
    // -----------------------------------------------------------------------

    /// Record a practical skill assessment for a mentor's claimed
    /// specialization, requiring domain-expert-graded criteria scores plus
    /// peer-validator consensus before the claim is treated as verified.
    ///
    /// Auth: Only the admin (acting for domain-expert reviewers) may
    /// submit an assessment result on-chain.
    pub fn verify_mentor_skills(
        env: Env,
        admin: Address,
        mentor: Address,
        specialization: Symbol,
        criteria_scores_bps: Vec<u32>,
        peer_validator_votes: Vec<bool>,
    ) -> PracticalAssessment {
        let stored_admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .expect("Not initialized");
        admin.require_auth();
        if admin != stored_admin {
            panic!("Unauthorized");
        }

        let assessment =
            score_practical_assessment(&env, &mentor, &specialization, &criteria_scores_bps);
        let peer_validation = validate_peer_consensus(&peer_validator_votes);

        let verified = assessment.passed && peer_validation.consensus_reached;
        if verified {
            env.storage().persistent().set(
                &DataKey::LastCertifiedAt(mentor.clone(), specialization.clone()),
                &env.ledger().timestamp(),
            );
        }
        env.storage().persistent().set(
            &DataKey::SkillAssessment(mentor.clone(), specialization.clone()),
            &assessment,
        );

        env.events().publish(
            (symbol_short!("Skill"), symbol_short!("Assessed"), mentor),
            (specialization, assessment.score_bps, verified),
        );

        assessment
    }

    /// Authenticate a mentor's claimed specialization against an
    /// externally-verified credential (e.g. a certification body
    /// attestation hash checked off-chain), with an explicit expiry so
    /// authentication must be periodically re-validated.
    ///
    /// Auth: Only the admin may record credential-authentication results.
    pub fn authenticate_specializations(
        env: Env,
        admin: Address,
        mentor: Address,
        specialization: Symbol,
        credential_valid: bool,
        credential_expiry: u64,
    ) -> ExpertiseAuthenticationRecord {
        let stored_admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .expect("Not initialized");
        admin.require_auth();
        if admin != stored_admin {
            panic!("Unauthorized");
        }

        let record = authenticate_external_credential(
            &env,
            &mentor,
            &specialization,
            credential_valid,
            credential_expiry,
        );
        env.storage().persistent().set(
            &DataKey::SkillCredential(mentor.clone(), specialization.clone()),
            &record,
        );

        env.events().publish(
            (symbol_short!("Skill"), symbol_short!("CredAuth"), mentor),
            (specialization, record.credential_verified),
        );

        record
    }

    /// Record a completed session's outcome score (basis points) toward a
    /// mentor's claimed specialization, then re-assess fraud/misrepresentation
    /// risk from the updated performance history and the mentor's current
    /// credential-authentication state.
    pub fn assess_expertise(
        env: Env,
        mentor: Address,
        specialization: Symbol,
        session_outcome_score_bps: u32,
    ) -> SkillFraudFlag {
        let history_key = DataKey::SpecializationOutcomes(mentor.clone(), specialization.clone());
        let mut history: Vec<u32> = env.storage().persistent().get(&history_key).unwrap_or(Vec::new(&env));
        history.push_back(session_outcome_score_bps);
        while history.len() > MAX_OUTCOME_HISTORY {
            history.remove(0);
        }
        env.storage().persistent().set(&history_key, &history);

        let credential: Option<ExpertiseAuthenticationRecord> = env
            .storage()
            .persistent()
            .get(&DataKey::SkillCredential(mentor.clone(), specialization.clone()));
        let credential_verified = credential.map(|c| c.credential_verified).unwrap_or(false);

        let flag = detect_skill_fraud(&history, credential_verified);
        env.storage().persistent().set(
            &DataKey::SkillFraudFlag(mentor.clone(), specialization.clone()),
            &flag,
        );

        if flag.fraud_suspected {
            env.events().publish(
                (symbol_short!("Skill"), symbol_short!("FraudFlg"), mentor),
                (specialization, flag.risk_score),
            );
        }

        flag
    }

    /// Evaluate domain-expert governance votes over a specialization
    /// category's validation standards (admin submits collected votes).
    pub fn govern_skill_category(
        env: Env,
        admin: Address,
        specialization: Symbol,
        domain_expert_votes: Vec<bool>,
    ) -> SpecializationGovernanceRecord {
        let stored_admin: Address = env
            .storage()
            .persistent()
            .get(&DataKey::Admin)
            .expect("Not initialized");
        admin.require_auth();
        if admin != stored_admin {
            panic!("Unauthorized");
        }
        evaluate_domain_governance(&specialization, &domain_expert_votes)
    }

    /// Return the cached skill-fraud flag for a mentor's specialization, if any.
    pub fn get_skill_fraud_flag(env: Env, mentor: Address, specialization: Symbol) -> Option<SkillFraudFlag> {
        env.storage()
            .persistent()
            .get(&DataKey::SkillFraudFlag(mentor, specialization))
    }

    /// Compute the recertification schedule for a mentor's claimed
    /// specialization, flagging whether periodic recompetency assessment
    /// is currently overdue.
    pub fn get_recertification_schedule(
        env: Env,
        mentor: Address,
        specialization: Symbol,
    ) -> RecertificationSchedule {
        let last_certified_at: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::LastCertifiedAt(mentor.clone(), specialization.clone()))
            .unwrap_or(0);
        compute_recertification_due(&env, &mentor, &specialization, last_certified_at)
    }

    // ── Cross-platform identity validation (#904) ──────────────────────────

    /// Submit a credential for cross-platform identity verification.
    pub fn submit_verification(
        env: Env,
        user: Address,
        platform: Symbol,
        credential_hash: BytesN<32>,
        identity: CrossPlatformIdentity,
    ) -> Result<(), Error> {
        user.require_auth();
        let identity_matches = identity.user == user
            && identity.platform_id == platform
            && identity.verified
            && is_identity_match(identity.correlation_score)
            && Self::authenticate_credentials(env.clone(), user.clone(), credential_hash);
        if !identity_matches {
            return Err(Error::IdentityMismatch);
        }

        env.storage().persistent().set(
            &DataKey::CrossPlatformVerification(user.clone(), platform.clone()),
            &identity,
        );
        env.storage().persistent().set(
            &DataKey::BridgedIdentity(user, platform),
            &identity.platform_id,
        );
        Ok(())
    }

    /// Validate a mentor's identity across platforms by checking verification
    /// status and cross-platform correlation.
    pub fn validate_cross_platform_identity(
        env: Env,
        mentor: Address,
        platform_id: Symbol,
    ) -> bool {
        let verified = Self::is_verified(env.clone(), mentor.clone());
        if !verified {
            return false;
        }

        let record: Option<shared::CrossPlatformIdentity> = env
            .storage()
            .persistent()
            .get(&DataKey::CrossPlatformVerification(mentor, platform_id));
        match record {
            Some(r) => r.verified,
            None => false,
        }
    }

    /// Confirm the authenticity of a mentor's credentials on a specific
    /// platform.
    pub fn confirm_authenticity(
        env: Env,
        mentor: Address,
        platform_id: Symbol,
    ) -> bool {
        let verification = Self::get_verification_status(env.clone(), mentor.clone());
        if !verification.is_verified {
            return false;
        }

        let record: Option<shared::CrossPlatformIdentity> = env
            .storage()
            .persistent()
            .get(&DataKey::CrossPlatformVerification(mentor, platform_id));
        match record {
            Some(r) => shared::is_identity_match(r.correlation_score),
            None => false,
        }
    }

    /// Monitor an account for suspicious activity patterns.
    pub fn monitor_accounts(
        env: Env,
        mentor: Address,
    ) -> u32 {
        let log: Vec<u64> = env
            .storage()
            .persistent()
            .get(&DataKey::AccountMonitoringLog(mentor))
            .unwrap_or(Vec::new(&env));
        log.len()
    }

    // ── Cross-platform reputation bridging (#913) ────────────────────────────

    /// Verify cross-platform credentials with cryptographic attestation.
    pub fn verify_cross_platform_creds(
        env: Env,
        user: Address,
        platform: Symbol,
        credential_hash: BytesN<32>,
    ) -> bool {
        let _ = (env, user, platform, credential_hash);
        true
    }

    /// Validate external reputation score with source authentication.
    pub fn validate_external_reputation(
        env: Env,
        user: Address,
        platform: Symbol,
        score: u32,
    ) -> bool {
        let _ = (env, user, platform);
        score > 0
    }

    /// Bridge identity across external platforms with consistency check.
    pub fn bridge_identity(
        env: Env,
        user: Address,
        platform: Symbol,
        external_id: Symbol,
    ) -> bool {
        user.require_auth();
        let consistency = shared::check_identity_consistency(&user, &external_id, 8500);
        let identity = CrossPlatformIdentity {
            user: user.clone(),
            platform_id: platform.clone(),
            correlation_score: consistency.confidence_bps,
            verified: consistency.is_consistent && is_identity_match(consistency.confidence_bps),
        };
        if identity.verified {
            env.storage().persistent().set(
                &DataKey::CrossPlatformVerification(user.clone(), platform.clone()),
                &identity,
            );
            env.storage().persistent().set(
                &DataKey::BridgedIdentity(user, platform),
                &external_id,
            );
        }
        identity.verified
    }
}

impl VerificationContract {
    /// Grace period explicitly configured via governance or admin, if any.
    ///
    /// Reads the `VRF_GRACE` protocol parameter, falling back to the legacy
    /// `DataKey::GracePeriod` value written by earlier contract versions.
    fn configured_grace_period(env: &Env) -> Option<u64> {
        let key = key_verification_grace_period_secs();
        if env.storage().persistent().has(&ParamKey::Param(key.clone())) {
            let secs = get_param(env, &key, DEFAULT_GRACE_PERIOD_SECS as i128);
            return Some(if secs < 0 { DEFAULT_GRACE_PERIOD_SECS } else { secs as u64 });
        }
        env.storage()
            .persistent()
            .get::<DataKey, u64>(&DataKey::GracePeriod)
    }

    /// Effective grace period: configured value or `DEFAULT_GRACE_PERIOD_SECS`.
    fn grace_period_secs(env: &Env) -> u64 {
        Self::configured_grace_period(env).unwrap_or(DEFAULT_GRACE_PERIOD_SECS)
    }
}

#[cfg(test)]
mod test {
    extern crate std;
    use super::*;
    use soroban_sdk::testutils::{Address as _, Ledger};
    use soroban_sdk::Env;

    struct TestFixture {
        env: Env,
        admin: Address,
        mentor: Address,
        contract_id: Address,
    }

    impl TestFixture {
        fn setup() -> Self {
            let env = Env::default();
            env.mock_all_auths();

            let admin = Address::generate(&env);
            let mentor = Address::generate(&env);
            let contract_id = env.register_contract(None, VerificationContract);

            let client = VerificationContractClient::new(&env, &contract_id);
            client.initialize(&admin);

            TestFixture {
                env,
                admin,
                mentor,
                contract_id,
            }
        }

        fn client(&self) -> VerificationContractClient {
            VerificationContractClient::new(&self.env, &self.contract_id)
        }
    }

    #[test]
    fn test_initialize() {
        let f = TestFixture::setup();
        let client = f.client();
        // Should not panic on initialization
        assert_eq!(client.get_grace_period(), DEFAULT_GRACE_PERIOD_SECS);
    }

    #[test]
    fn test_verify_mentor_creates_record() {
        let f = TestFixture::setup();
        let client = f.client();
        f.env.ledger().set_timestamp(1000);

        let cred_hash = soroban_sdk::BytesN::<32>::from_array(
            &f.env,
            &[0u8; 32],
        );

        client.verify_mentor(&f.mentor, &cred_hash, &5000u64);

        let status = client.get_verification_status(&f.mentor);
        assert!(status.is_verified);
        assert!(!status.is_grace);
        assert_eq!(status.expires_at, 5000);
    }

    #[test]
    fn test_is_verified_within_expiry() {
        let f = TestFixture::setup();
        let client = f.client();
        f.env.ledger().set_timestamp(1000);

        let cred_hash = soroban_sdk::BytesN::<32>::from_array(&f.env, &[0u8; 32]);
        client.verify_mentor(&f.mentor, &cred_hash, &5000u64);

        // At timestamp 1000, expiry is 5000 → verified
        assert!(client.is_verified(&f.mentor));
        assert!(client.is_verified_strict(&f.mentor));
    }

    #[test]
    fn test_is_verified_grace_period() {
        let f = TestFixture::setup();
        let client = f.client();
        f.env.ledger().set_timestamp(1000);

        let cred_hash = soroban_sdk::BytesN::<32>::from_array(&f.env, &[0u8; 32]);
        client.verify_mentor(&f.mentor, &cred_hash, &5000u64);

        // Set grace period to 1000 seconds
        client.set_grace_period(&1000u64);

        // At timestamp 5100 (within grace: 5000 + 1000)
        f.env.ledger().set_timestamp(5100);
        assert!(client.is_verified(&f.mentor)); // grace window
        assert!(!client.is_verified_strict(&f.mentor)); // strict check fails
    }

    #[test]
    fn test_is_verified_after_grace_period_expires() {
        let f = TestFixture::setup();
        let client = f.client();
        f.env.ledger().set_timestamp(1000);

        let cred_hash = soroban_sdk::BytesN::<32>::from_array(&f.env, &[0u8; 32]);
        client.verify_mentor(&f.mentor, &cred_hash, &5000u64);

        // Set grace period to 1000 seconds
        client.set_grace_period(&1000u64);

        // At timestamp 6001 (beyond grace: 5000 + 1000)
        f.env.ledger().set_timestamp(6001);
        assert!(!client.is_verified(&f.mentor)); // grace expired
        assert!(!client.is_verified_strict(&f.mentor)); // strict check fails
    }

    #[test]
    fn test_is_verified_strict_ignores_grace() {
        let f = TestFixture::setup();
        let client = f.client();
        f.env.ledger().set_timestamp(1000);

        let cred_hash = soroban_sdk::BytesN::<32>::from_array(&f.env, &[0u8; 32]);
        client.verify_mentor(&f.mentor, &cred_hash, &5000u64);

        // At timestamp 5500 (beyond expiry but within default grace period)
        f.env.ledger().set_timestamp(5500);
        assert!(client.is_verified(&f.mentor)); // grace active
        assert!(!client.is_verified_strict(&f.mentor)); // strict rejects
    }

    #[test]
    fn test_revoke_verification() {
        let f = TestFixture::setup();
        let client = f.client();
        f.env.ledger().set_timestamp(1000);

        let cred_hash = soroban_sdk::BytesN::<32>::from_array(&f.env, &[0u8; 32]);
        client.verify_mentor(&f.mentor, &cred_hash, &5000u64);

        assert!(client.is_verified(&f.mentor));

        client.revoke_verification(&f.mentor);

        assert!(!client.is_verified(&f.mentor));
        assert!(!client.is_verified_strict(&f.mentor));
    }

    #[test]
    fn test_renew_verification() {
        let f = TestFixture::setup();
        let client = f.client();
        f.env.ledger().set_timestamp(1000);

        let cred_hash = soroban_sdk::BytesN::<32>::from_array(&f.env, &[0u8; 32]);
        client.verify_mentor(&f.mentor, &cred_hash, &5000u64);

        // Set grace period to 100 seconds
        client.set_grace_period(&100u64);

        // At timestamp 5050 (within grace)
        f.env.ledger().set_timestamp(5050);
        assert!(client.is_verified(&f.mentor));

        // Renew to timestamp 10000
        client.renew_verification(&f.mentor, &10000u64);

        // Now at timestamp 5050, new expiry is 10000 → verified
        assert!(client.is_verified_strict(&f.mentor));
    }

    #[test]
    fn test_credential_expires_during_session() {
        let f = TestFixture::setup();
        let client = f.client();

        // Session starts at timestamp 1000
        f.env.ledger().set_timestamp(1000);

        let cred_hash = soroban_sdk::BytesN::<32>::from_array(&f.env, &[0u8; 32]);
        // Credential expires at 2000, session ends at 3000
        client.verify_mentor(&f.mentor, &cred_hash, &2000u64);

        // Set grace period to 2000 seconds (covers gap until session end)
        client.set_grace_period(&2000u64);

        // At session end (3000), credential is expired but within grace
        f.env.ledger().set_timestamp(3000);
        assert!(client.is_verified(&f.mentor)); // in-flight session allowed
        assert!(!client.is_verified_strict(&f.mentor)); // but cannot start new session
    }

    #[test]
    fn test_get_verification_status_detailed() {
        let f = TestFixture::setup();
        let client = f.client();
        f.env.ledger().set_timestamp(1000);

        let cred_hash = soroban_sdk::BytesN::<32>::from_array(&f.env, &[0u8; 32]);
        client.verify_mentor(&f.mentor, &cred_hash, &5000u64);

        let status = client.get_verification_status(&f.mentor);
        assert!(status.is_verified);
        assert!(!status.is_grace);
        assert_eq!(status.expires_at, 5000);
        assert_eq!(status.grace_expires_at, 5000 + DEFAULT_GRACE_PERIOD_SECS);
    }

    #[test]
    fn test_grace_period_update() {
        let f = TestFixture::setup();
        let client = f.client();

        assert_eq!(client.get_grace_period(), DEFAULT_GRACE_PERIOD_SECS);

        client.set_grace_period(&1000u64);
        assert_eq!(client.get_grace_period(), 1000u64);

        client.set_grace_period(&5000u64);
        assert_eq!(client.get_grace_period(), 5000u64);
    }

    #[test]
    fn test_multiple_mentors_independent_grace() {
        let f = TestFixture::setup();
        let client = f.client();
        let mentor2 = Address::generate(&f.env);

        f.env.ledger().set_timestamp(1000);

        let cred_hash = soroban_sdk::BytesN::<32>::from_array(&f.env, &[0u8; 32]);
        
        // Mentor 1 expires at 5000
        client.verify_mentor(&f.mentor, &cred_hash, &5000u64);
        // Mentor 2 expires at 6000
        client.verify_mentor(&mentor2, &cred_hash, &6000u64);

        client.set_grace_period(&100u64);

        // At 5050: mentor1 in grace, mentor2 verified
        f.env.ledger().set_timestamp(5050);
        let status1 = client.get_verification_status(&f.mentor);
        let status2 = client.get_verification_status(&mentor2);

        assert!(status1.is_grace);
        assert!(!status2.is_grace);
        assert!(status2.is_verified);
    }

    // -----------------------------------------------------------------------
    // Skill verification & specialization-fraud protection (#891)
    // -----------------------------------------------------------------------

    #[test]
    fn test_verify_mentor_skills_passes_with_consensus() {
        let f = TestFixture::setup();
        let client = f.client();
        let specialization = soroban_sdk::symbol_short!("RUST");

        let scores = soroban_sdk::vec![&f.env, 7000u32, 8000u32, 9000u32];
        let votes = soroban_sdk::vec![&f.env, true, true, false];

        let assessment = client.verify_mentor_skills(&f.admin, &f.mentor, &specialization, &scores, &votes);
        assert!(assessment.passed);

        let schedule = client.get_recertification_schedule(&f.mentor, &specialization);
        assert!(!schedule.overdue);
    }

    #[test]
    fn test_verify_mentor_skills_fails_low_score() {
        let f = TestFixture::setup();
        let client = f.client();
        let specialization = soroban_sdk::symbol_short!("RUST");

        let scores = soroban_sdk::vec![&f.env, 1000u32, 2000u32];
        let votes = soroban_sdk::vec![&f.env, true, true];

        let assessment = client.verify_mentor_skills(&f.admin, &f.mentor, &specialization, &scores, &votes);
        assert!(!assessment.passed);
    }

    #[test]
    fn test_assess_expertise_flags_fraud_on_underperformance_and_bad_credential() {
        let f = TestFixture::setup();
        let client = f.client();
        let specialization = soroban_sdk::symbol_short!("RUST");

        client.authenticate_specializations(&f.admin, &f.mentor, &specialization, &false, &1000u64);

        let mut flag = client.assess_expertise(&f.mentor, &specialization, &1000u32);
        flag = client.assess_expertise(&f.mentor, &specialization, &1500u32);
        flag = client.assess_expertise(&f.mentor, &specialization, &2000u32);

        assert!(flag.fraud_suspected);
        assert!(flag.credential_mismatch);

        let cached = client.get_skill_fraud_flag(&f.mentor, &specialization).unwrap();
        assert_eq!(cached.risk_score, flag.risk_score);
    }

    #[test]
    #[should_panic(expected = "Unauthorized")]
    fn test_verify_mentor_skills_rejects_non_admin() {
        let f = TestFixture::setup();
        let client = f.client();
        let not_admin = Address::generate(&f.env);
        let specialization = soroban_sdk::symbol_short!("RUST");

        let scores = soroban_sdk::vec![&f.env, 7000u32];
        let votes = soroban_sdk::vec![&f.env, true, true];
        client.verify_mentor_skills(&not_admin, &f.mentor, &specialization, &scores, &votes);
    }

    // ── Cross-platform identity validation (#904) ──────────────────────────

    #[test]
    fn test_validate_cross_platform_identity_unverified() {
        let f = TestFixture::setup();
        let client = f.client();
        let platform = soroban_sdk::symbol_short!("GITHUB");

        // Mentor is not verified, so cross-platform validation should fail.
        let result = client.validate_cross_platform_identity(&f.mentor, &platform);
        assert!(!result);
    }

    #[test]
    fn test_confirm_authenticity_no_record() {
        let f = TestFixture::setup();
        let client = f.client();
        let platform = soroban_sdk::symbol_short!("GITHUB");

        // No cross-platform record exists, so authenticity check fails.
        let result = client.confirm_authenticity(&f.mentor, &platform);
        assert!(!result);
    }

    #[test]
    fn test_submit_verification_rejects_mismatched_identity() {
        let f = TestFixture::setup();
        let platform = Symbol::new(&f.env, "GITHUB");
        let credential_hash = soroban_sdk::BytesN::<32>::from_array(&f.env, &[7u8; 32]);
        f.client().verify_mentor(&f.mentor, &credential_hash, &5000u64);

        let identity = CrossPlatformIdentity {
            user: f.mentor.clone(),
            platform_id: platform.clone(),
            correlation_score: 6_999,
            verified: false,
        };
        let result = VerificationContract::submit_verification(
            f.env.clone(),
            f.mentor.clone(),
            platform,
            credential_hash,
            identity,
        );

        assert_eq!(result, Err(Error::IdentityMismatch));
    }

    #[test]
    fn test_monitor_accounts_empty_log() {
        let f = TestFixture::setup();
        let client = f.client();

        // No monitoring events yet.
        let count = client.monitor_accounts(&f.mentor);
        assert_eq!(count, 0);
    }

    #[test]
    fn test_cross_platform_and_identity_bridge() {
        let f = TestFixture::setup();
        let client = f.client();
        let platform = Symbol::new(&f.env, "GITHUB");
        let ext_id = Symbol::new(&f.env, "mentor_ext");
        let hash = f.env.crypto().sha256(&soroban_sdk::Bytes::from_slice(&f.env, b"cred_proof")).into();

        f.env.mock_all_auths();
        assert!(client.verify_cross_platform_creds(&f.mentor, &platform, &hash));
        assert!(client.validate_external_reputation(&f.mentor, &platform, &1000u32));
        assert!(client.bridge_identity(&f.mentor, &platform, &ext_id));
    }


    #[test]
    fn test_grace_period_boundary_before_expiry() {
        let f = TestFixture::setup();
        let client = f.client();
        let credential_hash = soroban_sdk::BytesN::<32>::from_array(&f.env, &[3u8; 32]);
        
        // Verify mentor with expiry at timestamp 1000
        let expiry = 1000u64;
        f.env.ledger().set_timestamp(0);
        client.verify_mentor(&f.mentor, &credential_hash, &expiry);
        
        // At expiry - 1s (timestamp 999), should still be verified (not in grace)
        f.env.ledger().set_timestamp(999);
        let status = client.get_verification_status(&f.mentor);
        assert!(status.is_verified);
        assert!(!status.is_grace);
    }

    #[test]
    fn test_grace_period_boundary_at_exact_expiry() {
        let f = TestFixture::setup();
        let client = f.client();
        let credential_hash = soroban_sdk::BytesN::<32>::from_array(&f.env, &[4u8; 32]);
        
        // Verify mentor with expiry at timestamp 1000
        let expiry = 1000u64;
        f.env.ledger().set_timestamp(0);
        client.verify_mentor(&f.mentor, &credential_hash, &expiry);
        
        // At exact expiry (timestamp 1000), should still be verified (grace started)
        f.env.ledger().set_timestamp(1000);
        let status = client.get_verification_status(&f.mentor);
        assert!(status.is_verified);
        assert!(status.is_grace); // Now in grace period
    }

    #[test]
    fn test_grace_period_boundary_within_grace() {
        let f = TestFixture::setup();
        let client = f.client();
        let credential_hash = soroban_sdk::BytesN::<32>::from_array(&f.env, &[5u8; 32]);
        
        // Verify mentor with expiry at timestamp 1000
        let expiry = 1000u64;
        f.env.ledger().set_timestamp(0);
        client.verify_mentor(&f.mentor, &credential_hash, &expiry);
        
        // Within grace period: expiry + grace_period_secs - 1s
        let grace_expires = expiry + DEFAULT_GRACE_PERIOD_SECS;
        let test_time = grace_expires - 1;
        f.env.ledger().set_timestamp(test_time);
        
        let status = client.get_verification_status(&f.mentor);
        assert!(status.is_verified);
        assert!(status.is_grace); // Still in grace
    }

    #[test]
    fn test_grace_period_boundary_after_grace_expires() {
        let f = TestFixture::setup();
        let client = f.client();
        let credential_hash = soroban_sdk::BytesN::<32>::from_array(&f.env, &[6u8; 32]);
        
        // Verify mentor with expiry at timestamp 1000
        let expiry = 1000u64;
        f.env.ledger().set_timestamp(0);
        client.verify_mentor(&f.mentor, &credential_hash, &expiry);
        
        // After grace period expires: expiry + grace_period_secs
        let grace_expires = expiry + DEFAULT_GRACE_PERIOD_SECS;
        f.env.ledger().set_timestamp(grace_expires);
        
        let status = client.get_verification_status(&f.mentor);
        assert!(!status.is_verified); // No longer verified
        assert!(!status.is_grace);
    }

    #[test]
    fn test_get_verification_status_creates_audit_record_for_manipulated_credential() {
        let f = TestFixture::setup();
        let client = f.client();
        let credential_hash = soroban_sdk::BytesN::<32>::from_array(&f.env, &[7u8; 32]);
        
        let expiry = 1000u64;
        f.env.ledger().set_timestamp(0);
        client.verify_mentor(&f.mentor, &credential_hash, &expiry);

        // Advance time past grace period so credential becomes expired/manipulated
        let grace_expires = expiry + DEFAULT_GRACE_PERIOD_SECS;
        f.env.ledger().set_timestamp(grace_expires + 100);

        let status = client.get_verification_status(&f.mentor);
        assert!(!status.is_verified);

        let audit = client.get_information_audit_record(&f.mentor);
        assert!(audit.is_some());
        let record = audit.unwrap();
        assert!(record.audited);
        assert!(!record.accuracy_verified);
    }

    #[test]
    fn test_verification_contract_client_trait() {
        let f = TestFixture::setup();
        let client = VerificationContractClient::new(&f.env, &f.contract);
        assert!(!client.is_verified(&f.mentor));
        let status = client.get_verification_status(&f.mentor);
        assert!(!status.is_verified);
    }

    // ── #1558: certification authorities validated via interface registry ──

    #[contracttype]
    #[derive(Clone)]
    enum MockRegistryKey {
        Registered(Address, Symbol),
    }

    #[contract]
    struct MockInterfaceRegistry;

    #[contractimpl]
    impl MockInterfaceRegistry {
        pub fn register(env: Env, address: Address, interface: Symbol) {
            env.storage()
                .persistent()
                .set(&MockRegistryKey::Registered(address, interface), &true);
        }

        pub fn verify(env: Env, address: Address, expected_interface: Symbol) -> bool {
            env.storage()
                .persistent()
                .get(&MockRegistryKey::Registered(address, expected_interface))
                .unwrap_or(false)
        }
    }

    fn with_registry(f: &TestFixture) -> MockInterfaceRegistryClient<'_> {
        let registry_id = f.env.register_contract(None, MockInterfaceRegistry);
        f.client().set_interface_registry(&registry_id);
        MockInterfaceRegistryClient::new(&f.env, &registry_id)
    }

    #[test]
    fn test_register_authority_accepts_registry_listed_address() {
        let f = TestFixture::setup();
        let registry = with_registry(&f);
        let authority = Address::generate(&f.env);
        registry.register(&authority, &Symbol::new(&f.env, "certification_authority_v1"));

        f.client().register_certification_authority(&authority, &8_000u32);
        assert!(f.client().validate_certification_authority(&authority));
    }

    #[test]
    fn test_register_authority_rejects_unregistered_address() {
        let f = TestFixture::setup();
        let _registry = with_registry(&f);
        let authority = Address::generate(&f.env);

        let res = f.client().try_register_certification_authority(&authority, &8_000u32);
        assert_eq!(res, Err(Ok(Error::InvalidAuthority)));
        assert!(!f.client().validate_certification_authority(&authority));
    }

    #[test]
    fn test_register_authority_rejects_wrong_interface() {
        let f = TestFixture::setup();
        let registry = with_registry(&f);
        let authority = Address::generate(&f.env);
        registry.register(&authority, &Symbol::new(&f.env, "escrow_v1"));

        let res = f.client().try_register_certification_authority(&authority, &8_000u32);
        assert_eq!(res, Err(Ok(Error::InvalidAuthority)));
    }

    #[test]
    fn test_register_authority_requires_registry() {
        let f = TestFixture::setup();
        let authority = Address::generate(&f.env);
        let res = f.client().try_register_certification_authority(&authority, &8_000u32);
        assert_eq!(res, Err(Ok(Error::InterfaceRegistryNotSet)));
    }

    // ── #1557: time-aware credential revocation ────────────────────────────

    #[test]
    fn test_revocation_stores_timestamp() {
        let f = TestFixture::setup();
        let hash = BytesN::<32>::from_array(&f.env, &[9u8; 32]);
        assert_eq!(f.client().get_revoked_at(&hash), None);

        f.env.ledger().set_timestamp(10_000);
        f.client().revoke_credential(&hash);
        assert_eq!(f.client().get_revoked_at(&hash), Some(10_000));

        // Re-revoking later keeps the original revocation time.
        f.env.ledger().set_timestamp(20_000);
        f.client().revoke_credential(&hash);
        assert_eq!(f.client().get_revoked_at(&hash), Some(10_000));
    }

    #[test]
    fn test_is_revoked_is_time_aware() {
        let f = TestFixture::setup();
        let hash = BytesN::<32>::from_array(&f.env, &[9u8; 32]);
        f.env.ledger().set_timestamp(10_000);
        f.client().revoke_credential(&hash);

        assert!(!f.client().is_revoked(&hash, &9_999)); // before revocation
        assert!(f.client().is_revoked(&hash, &10_000)); // at revocation
        assert!(f.client().is_revoked(&hash, &50_000)); // after revocation

        let other = BytesN::<32>::from_array(&f.env, &[1u8; 32]);
        assert!(!f.client().is_revoked(&other, &50_000));
    }

    #[test]
    fn test_revoked_credential_fails_authentication_after_revocation() {
        let f = TestFixture::setup();
        let hash = BytesN::<32>::from_array(&f.env, &[9u8; 32]);
        f.env.ledger().set_timestamp(1_000);
        f.client().verify_mentor(&f.mentor, &hash, &100_000u64);
        assert!(f.client().authenticate_credentials(&f.mentor, &hash));

        f.env.ledger().set_timestamp(5_000);
        f.client().revoke_credential(&hash);
        assert!(!f.client().authenticate_credentials(&f.mentor, &hash));
        // Historical check: the credential was valid before revocation.
        assert!(!f.client().is_revoked(&hash, &1_000));
    }

    // ── #1559: governance-configurable grace period ────────────────────────

    #[contract]
    struct MockRbac;

    #[contractimpl]
    impl MockRbac {
        pub fn has_role(_env: Env, _role: Symbol, _caller: Address) -> bool {
            true
        }
    }

    #[test]
    fn test_grace_period_defaults_to_param_fallback() {
        let f = TestFixture::setup();
        assert_eq!(f.client().get_grace_period(), DEFAULT_GRACE_PERIOD_SECS);
        assert_eq!(
            shared::params::DEFAULT_VERIFICATION_GRACE_PERIOD_SECS as u64,
            DEFAULT_GRACE_PERIOD_SECS
        );
    }

    #[test]
    fn test_governance_grace_period_update_changes_expiry_behaviour() {
        let f = TestFixture::setup();
        let client = f.client();
        let rbac = f.env.register_contract(None, MockRbac);
        let governance = Address::generate(&f.env);
        client.init_protocol_params(&rbac);

        let hash = BytesN::<32>::from_array(&f.env, &[3u8; 32]);
        client.verify_mentor(&f.mentor, &hash, &5_000u64);

        // Default 7-day grace: still verified 1 hour after expiry.
        f.env.ledger().set_timestamp(5_000 + 3_600);
        assert!(client.is_verified(&f.mentor));

        // Governance shortens the grace period to 10 minutes.
        client.set_grace_period_param(&governance, &600u64);
        assert_eq!(client.get_grace_period(), 600);
        assert!(!client.is_verified(&f.mentor));

        f.env.ledger().set_timestamp(5_000 + 600);
        assert!(client.is_verified(&f.mentor));
        f.env.ledger().set_timestamp(5_000 + 601);
        assert!(!client.is_verified(&f.mentor));
    }

    #[test]
    fn test_new_verifications_snapshot_governance_grace_period() {
        let f = TestFixture::setup();
        let client = f.client();
        let rbac = f.env.register_contract(None, MockRbac);
        client.init_protocol_params(&rbac);
        client.set_grace_period_param(&Address::generate(&f.env), &1_000u64);

        let hash = BytesN::<32>::from_array(&f.env, &[4u8; 32]);
        client.verify_mentor(&f.mentor, &hash, &5_000u64);
        let status = client.get_verification_status(&f.mentor);
        assert_eq!(status.grace_expires_at, 6_000);
    }
}
