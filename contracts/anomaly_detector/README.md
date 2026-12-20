# Anomaly Detector

Tracks per-address activity in fixed time windows and reports whether an action is `Clear`, raises a `Warning`, or places the address on `Hold`.

## Detection Rules

| Action | Window | Default threshold | Result when the threshold is exceeded |
|--------|--------|-------------------|----------------------------------------|
| `CreateEscrow` (0) | 1 hour | 10 escrows | `Warning` |
| `OpenDispute` (1) | 24 hours | 3 disputes | `Hold` |
| `LargeTransfer` (2) | 1 hour | 50,000 × 1,000,000 token units (total volume) | `Hold` |

A threshold must be exceeded, not just reached: with the defaults, the 11th escrow in a window is the first to return `Warning`.

A hold applies to every action type. While it is set, checks return `Hold` without updating metrics. The admin removes it with `clear_hold`, which does not reset the window counters.

## Entry Points

- `check_anomaly(user, action, amount)`: records the action and returns the result. Intended for trusted callers.
- `trigger_anomaly_check(caller, user, action, amount)`: manual variant. Requires the caller's authorization and a configured rate limiter (`set_rate_limiter`). The default limit is 5 calls per 60 seconds.

## Configuration

- `set_thresholds(admin, config)`: admin updates all three thresholds at once.
- `set_param(caller, key, value)`: governance updates one threshold (`ANM_ESC`, `ANM_DSP` or `ANM_VOL`). The admin must first call `set_protocol_rbac`.

## Monitoring

The contract publishes events when it returns a `Warning`, places a hold, or a hold is cleared. Use `is_on_hold` and `get_metrics` to query a single address.

The contract does not report to the health dashboard, so anomaly rates are not visible there. Operators need to index the events or query this contract directly.
