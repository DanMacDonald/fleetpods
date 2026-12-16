# Lifecycle design goals

Apply these goals when changing connection, audio, media-control or resource-lifetime code:

- **One explicit lifecycle:** clear sequential states from discovering the pods through hearing audio.
- **Visible parallel work:** obvious launch points for connection, profile and codec tasks, and clear rules for when their completion blocks progress.
- **Single ownership:** one place responsible for starting, cancelling, retrying and releasing each resource.
- **Shared retry mechanics:** consistent timeouts, backoff and attempt tracking, while keeping recovery decisions with the component that understands them.
- **Less production logic:** remove duplicate state, overlapping workers and redundant transition paths.
- **Preserved behavior:** fast connections and takeovers, correct media controls, and no unnecessary interruptions.

The measure of success is fewer places to understand or change a connection's lifetime, not more labels describing the existing flow. New abstractions should earn their place by replacing duplicated decisions or bookkeeping, rather than wrapping them.

See [the connection lifecycle documentation](docs/connection-lifecycle.md) for the current ownership, launch points and transition rules.

# Hardware & controller constraints

Apply these constraints whenever changing BLE advertising/scanning, `FleetBeacon` / `pod_state` wire formats, BlueZ setup, or adding Apple SKUs:

- **180-byte BLE `ServiceData` cap:** Every encoded BLE advertisement must stay `<= 180` bytes (`fleet::MAX_BLE_SERVICE_DATA_BYTES`). Intel Core Ultra CNVi (`btintel_pcie`) reports `MaxAdvLen = 251` via BlueZ but hard-caps `HCI_OP_LE_SET_EXT_ADV_DATA` (`0x2037`) at 200 bytes total (182 bytes with our 128-bit `FLEET_SERVICE_UUID`), rejecting larger payloads with `-12` / `No Resources (0x07)`.
- **Keep confirmation proofs unblocked:** Expanding `pod_state::State` (`COMPACT_STATE_LEN`) or beacon sections for new Apple SKUs must never push steady-state beacons over `180` bytes or starve peer confirmation proofs (`pod_state` defers to unacked proofs).
- **Adapter compatibility:** Stay at `<= 3` simultaneous `LEAdvertisement1` channels (`SupportedInstances = 5` on LG Gram), always use `SecondaryChannel = "1M"` (not `"Coded"`), preserve the `DeviceID = bluetooth:004C:0000:0000` check and kernel RPA `Privacy` guard, and treat BlueZ A2DP `Busy` races as retryable.
- **Apple SKU onboarding:** Only enable 64 kHz AAC-ELD mic in `src/audio/mic.rs` after hardware verification, and follow the full SKU checklist before adding new models.

See [the Bluetooth controller & Apple SKU constraints](docs/hardware-constraints.md) for the tested controller matrix, probe commands, and SKU onboarding checklist.
