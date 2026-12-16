pub mod activity;
pub mod beacon;
pub mod cppmsg;
pub mod crypto;
pub mod enroll;
pub mod envelope;
pub mod members;
pub mod pod_state;
pub mod presence;
pub mod radio;
pub mod roster;
pub mod route;

/// Maximum BLE ServiceData payload bytes for FleetPods' 128-bit service UUID.
/// Intel Core Ultra CNVi (`btintel_pcie`) reports `MaxAdvLen = 251` via BlueZ
/// but hard-caps `HCI_OP_LE_SET_EXT_ADV_DATA` at 200 total AD bytes (182 bytes
/// after the 18-byte 128-bit ServiceData AD header). See `docs/hardware-constraints.md`.
pub const MAX_BLE_SERVICE_DATA_BYTES: usize = 180;

const _: () = {
    assert!(beacon::MAX_BEACON_BYTES <= MAX_BLE_SERVICE_DATA_BYTES);
    assert!(radio::HEADER + radio::CHUNK <= MAX_BLE_SERVICE_DATA_BYTES);
    assert!(presence::MAX_ADVERTISEMENT <= MAX_BLE_SERVICE_DATA_BYTES);
    assert!(route::PACKET_LEN <= MAX_BLE_SERVICE_DATA_BYTES);
    assert!(69 + 33 + 20 + 6 + pod_state::COMPACT_STATE_LEN + 21 <= beacon::MAX_BEACON_BYTES);
    assert!(beacon::max_proofs_for(true, true, false, true) >= 2);
};
