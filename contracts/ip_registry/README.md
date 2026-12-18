# IP Registry

The `mentorminds-ip-registry` Soroban contract owns IP records, usage records,
content ownership links, infringement reports, and takedown requests. The
verification contract no longer contains IP storage keys or IP-specific types.

IP records use the shared `IPRecord`, `OwnershipProof`, `IPType`, and `IPStatus`
types. `is_ip_verified(ip_id)` is the cross-contract status view for consumers
that need to check an IP record before proceeding.

## Entry points

- `initialize(admin)` configures the registry administrator.
- `register_ip(owner, ip_id, ip_type, title, description_hash, ownership_proof)`
  creates a pending record. The owner authorizes the operation.
- `verify_ip(ip_id)` verifies a pending record as the registry administrator.
- `authorize_user` and `revoke_user` manage owner-authorized usage.
- `record_usage` stores a user's latest use and increments the usage count.
- `register_content_ownership` records a content-to-IP ownership link for a
  verified IP record.
- `report_infringement` and `request_takedown` store related enforcement
  records.
- `get_ip_record`, `get_ip_status`, `is_ip_verified`,
  `get_user_usage`, `get_content_ownership`, `get_infringement_case`, and
  `get_takedown_request` provide read access.

The contract depends on the workspace `shared` crate for IP verification
validation and shared serialized types.
