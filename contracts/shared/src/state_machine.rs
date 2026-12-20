use soroban_sdk::{contracttype, Env, Symbol, BytesN};

pub trait StateMachine {
    type State: Clone;

    /// Checks if a transition from `from` to `to` is valid.
    fn is_valid_transition(env: &Env, from: &Self::State, to: &Self::State) -> bool;

    /// Transitions from `from` to `to`, panicking on invalid transitions.
    fn transition(env: &Env, from: &Self::State, to: &Self::State) -> Self::State {
        if !Self::is_valid_transition(env, from, to) {
            panic!("Invalid state transition");
        }
        to.clone()
    }

    /// Contract-overridable pre-condition hook, run by `atomic_transition`
    /// when `pre_checks` is true. Default: always `Ok(())`.
    fn validate_pre_condition(
        _env: &Env,
        _from: &Self::State,
        _to: &Self::State,
    ) -> Result<(), &'static str> {
        Ok(())
    }

    /// Contract-overridable post-condition hook, run by `atomic_transition`
    /// when `post_checks` is true. Default: always `Ok(())`.
    fn validate_post_condition(
        _env: &Env,
        _from: &Self::State,
        _to: &Self::State,
    ) -> Result<(), &'static str> {
        Ok(())
    }

    /// Atomic transition with validation checkpoints (enhanced for safety).
    /// `pre_checks` / `post_checks` opt into the `validate_pre_condition` and
    /// `validate_post_condition` hooks. Contracts can override the hooks.
    fn atomic_transition(
        env: &Env,
        from: &Self::State,
        to: &Self::State,
        pre_checks: bool,
        post_checks: bool,
    ) -> Result<Self::State, &'static str> {
        // Pre-condition: current state must be valid
        if !Self::is_valid_transition(env, from, to) {
            return Err("Invalid state transition");
        }

        // Opt-in pre-condition hook: a failure blocks the transition.
        if pre_checks {
            Self::validate_pre_condition(env, from, to)?;
        }

        // Perform transition
        let new_state = to.clone();

        // Opt-in post-condition hook: checked against the resulting state.
        if post_checks {
            Self::validate_post_condition(env, from, &new_state)?;
        }

        Ok(new_state)
    }
}

/// Atomic state transition control structure
#[contracttype]
#[derive(Clone, Debug)]
pub struct AtomicTransitionControl {
    /// Unique ID for this transition
    pub control_id: BytesN<32>,
    /// Entity being transitioned
    pub entity_id: u64,
    /// Lock is held by this address
    pub lock_holder: Symbol,
    /// Current checkpoint index
    pub checkpoint_index: u32,
    /// Total checkpoints required
    pub total_checkpoints: u32,
    /// Transition timed out at this timestamp
    pub timeout_at: u64,
}

// ---------------------------------------------------------------------------
// EscrowStatus state machine
// ---------------------------------------------------------------------------

pub use crate::escrow::EscrowStatus;

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SubscriptionStatus {
    Trial,
    Active,
    GracePeriod,
    Paused,
    Cancelled,
    Expired,
}

impl StateMachine for SubscriptionStatus {
    type State = Self;
    fn is_valid_transition(_env: &Env, from: &Self::State, to: &Self::State) -> bool {
        matches!(
            (from, to),
            (SubscriptionStatus::Trial, SubscriptionStatus::Active)
                | (SubscriptionStatus::Trial, SubscriptionStatus::Cancelled)
                | (SubscriptionStatus::Active, SubscriptionStatus::GracePeriod)
                | (SubscriptionStatus::Active, SubscriptionStatus::Paused)
                | (SubscriptionStatus::Active, SubscriptionStatus::Cancelled)
                | (SubscriptionStatus::GracePeriod, SubscriptionStatus::Active)
                | (SubscriptionStatus::GracePeriod, SubscriptionStatus::Expired)
                | (SubscriptionStatus::Paused, SubscriptionStatus::Active)
                | (SubscriptionStatus::Paused, SubscriptionStatus::Cancelled)
        )
    }
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LoanStatus {
    Pending,
    Active,
    Repaid,
    Defaulted,
    Cancelled,
}

impl StateMachine for LoanStatus {
    type State = Self;
    fn is_valid_transition(_env: &Env, from: &Self::State, to: &Self::State) -> bool {
        matches!(
            (from, to),
            (LoanStatus::Pending, LoanStatus::Active)
                | (LoanStatus::Pending, LoanStatus::Cancelled)
                | (LoanStatus::Active, LoanStatus::Repaid)
                | (LoanStatus::Active, LoanStatus::Defaulted)
        )
    }
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ISAStatus {
    Pending,
    StudyPeriod,
    GracePeriod,
    Repayment,
    Completed,
    Defaulted,
}

impl StateMachine for ISAStatus {
    type State = Self;
    fn is_valid_transition(_env: &Env, from: &Self::State, to: &Self::State) -> bool {
        matches!(
            (from, to),
            (ISAStatus::Pending, ISAStatus::StudyPeriod)
                | (ISAStatus::StudyPeriod, ISAStatus::GracePeriod)
                | (ISAStatus::GracePeriod, ISAStatus::Repayment)
                | (ISAStatus::Repayment, ISAStatus::Completed)
                | (ISAStatus::Repayment, ISAStatus::Defaulted)
        )
    }
}

#[cfg(test)]
mod atomic_hook_tests {
    use super::*;

    #[derive(Clone, Debug, PartialEq)]
    enum Light {
        Off,
        On,
        Broken,
    }

    struct Switch;

    impl StateMachine for Switch {
        type State = Light;

        fn is_valid_transition(_env: &Env, from: &Light, to: &Light) -> bool {
            matches!(
                (from, to),
                (Light::Off, Light::On) | (Light::On, Light::Off) | (Light::On, Light::Broken)
            )
        }

        fn validate_pre_condition(
            _env: &Env,
            _from: &Light,
            to: &Light,
        ) -> Result<(), &'static str> {
            if *to == Light::Broken {
                return Err("pre blocked");
            }
            Ok(())
        }

        fn validate_post_condition(
            _env: &Env,
            _from: &Light,
            to: &Light,
        ) -> Result<(), &'static str> {
            if *to == Light::On {
                return Err("post blocked");
            }
            Ok(())
        }
    }

    #[test]
    fn test_failing_pre_condition_blocks_transition() {
        let env = Env::default();
        let blocked = Switch::atomic_transition(&env, &Light::On, &Light::Broken, true, false);
        assert_eq!(blocked, Err("pre blocked"));
        // Without pre_checks the hook is not consulted.
        let allowed = Switch::atomic_transition(&env, &Light::On, &Light::Broken, false, false);
        assert_eq!(allowed, Ok(Light::Broken));
    }

    #[test]
    fn test_failing_post_condition_blocks_transition() {
        let env = Env::default();
        let blocked = Switch::atomic_transition(&env, &Light::Off, &Light::On, false, true);
        assert_eq!(blocked, Err("post blocked"));
        let allowed = Switch::atomic_transition(&env, &Light::Off, &Light::On, false, false);
        assert_eq!(allowed, Ok(Light::On));
    }

    #[test]
    fn test_invalid_transition_still_rejected_with_checks() {
        let env = Env::default();
        let result = Switch::atomic_transition(&env, &Light::Off, &Light::Broken, true, true);
        assert_eq!(result, Err("Invalid state transition"));
    }
}
