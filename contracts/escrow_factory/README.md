# MentorsMind Escrow Factory

A factory contract for deploying isolated escrow instances using the minimal proxy pattern. This contract improves security isolation and upgradeability by creating separate escrow contract instances for each mentoring session.

## Features

- **Factory Pattern**: Deploys new escrow contract instances on demand
- **Minimal Proxy**: Each deployed escrow is a minimal proxy (clone) of the implementation contract
- **Session Isolation**: Each session gets its own isolated escrow contract instance
- **Upgradeability**: Factory admin can upgrade the implementation for future deployments (existing escrows unaffected)
- **Pagination**: Efficient retrieval of all deployed escrows with pagination support
- **Events**: Emits events for escrow deployment and implementation upgrades

## Contract Functions

### Core Functions

- `initialize(admin, implementation_address)` - Initialize the factory
- `deploy_escrow(mentor, learner, amount, token, session_id) -> Address` - Deploy new escrow instance
- `get_escrow_address(session_id) -> Option<Address>` - Get escrow address by session ID
- `get_all_escrows(page, page_size) -> Vec<EscrowInfo>` - Get all escrows with pagination

### Admin Functions

- `upgrade_implementation(new_implementation)` - Upgrade implementation for future deployments
- `get_admin() -> Address` - Get admin address
- `get_implementation() -> Address` - Get current implementation address

### Query Functions

- `get_escrow_count() -> u64` - Get total number of deployed escrows

## Health Dashboard Reporting

The health dashboard is optional. `initialize` does not take a dashboard address; the admin registers one afterwards with `set_health_dashboard(health_dashboard)`. Calling it again replaces the address.

While a dashboard is registered, each completed deployment calls its `record_metric` function with:

| Field | Value |
|-------|-------|
| `name` | `escrow_created` |
| `category` | `Throughput` |
| `value` | Total escrows deployed by this factory, including this one |

Things to know:

- With no dashboard registered, deployment proceeds and nothing is reported. Escrows deployed before registration are not reported retroactively, although they are included in later `value` totals.
- A high-value session is reported when `approve_high_value_session` deploys it, not when `deploy_escrow` queues it for approval.
- The report is a direct cross-contract call. If it fails, for example because the registered address is not a health dashboard, the whole deployment fails.
- Only escrow creation is reported.

## Data Structures

### EscrowInfo
```rust
pub struct EscrowInfo {
    pub address: Address,      // Escrow contract address
    pub session_id: Symbol,     // Unique session identifier
    pub mentor: Address,        // Mentor address
    pub learner: Address,       // Learner address
    pub created_at: u64,        // Creation timestamp
}
```

## Events

- `escrow_deployed(session_id, contract_address)` - Emitted when new escrow is deployed
- `implementation_upgraded(new_implementation, timestamp)` - Emitted when implementation is upgraded

## Usage

1. Initialize the factory with admin and implementation contract addresses
2. Deploy new escrow instances using `deploy_escrow`
3. Look up escrow addresses using session IDs
4. Retrieve paginated lists of all escrows
5. Upgrade implementation when needed (only affects future deployments)

## Security Considerations

- Each escrow instance is isolated from others
- Factory admin controls implementation upgrades
- Session IDs must be unique to prevent conflicts
- Only admin can upgrade implementation contract

### Sanctions Screening

The factory does not screen for sanctioned parties. `deploy_escrow` does not query the sanctions contract for the mentor or the learner, and the factory has no function for configuring a sanctions contract, either on itself or on the escrow instances it deploys.

Do not treat a successful deployment as evidence that either party passed screening. Integrators that need screening should call `is_sanctioned(address)` on the sanctions contract for both the mentor and the learner before calling `deploy_escrow`. Such an off-chain or caller-side check is not enforced by the factory.

## Testing

Run the comprehensive test suite:

```bash
cargo test --package mentorminds-escrow-factory
```

The test suite covers:
- Factory initialization
- Escrow deployment and lookup
- Pagination functionality
- Implementation upgrades
- Error handling and edge cases
