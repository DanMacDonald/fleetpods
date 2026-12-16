# Bluetooth Controller & Apple SKU Hardware Constraints

This document records verified controller firmware limits, Linux/BlueZ quirks, and the onboarding checklist for adding additional Apple AirPods / Beats SKUs. Keep changes within these limits; the BLE payload ceilings are also enforced at compile time in [src/fleet/mod.rs](../src/fleet/mod.rs).

## Tested Bluetooth controllers

| Host | Controller / Driver / Firmware | BlueZ `MaxAdvLen` | Empirical 128-bit `ServiceData` cap | `SupportedInstances` | Verified quirks |
| --- | --- | --- | --- | --- | --- |
| Dell XPS 16 (`omarchy-xps`) | Intel Core Ultra Series 3 CNVi (`btintel_pcie`, `ibt-00a0-01a1-iml.sfi`) | `251` *(inaccurate)* | **`182` bytes** (`200` bytes total AD) | `11` | Firmware rejects `HCI_OP_LE_SET_EXT_ADV_DATA` (`0x2037`) with `-12` (`ENOMEM` / BlueZ `No Resources (0x07)`) at `183+` bytes of 128-bit `ServiceData`, even though BlueZ reports `MaxAdvLen = 251`. Three simultaneous `180`-byte instances work cleanly. |
| LG Gram (`lg-gram`) | Intel CNVi/USB (`ibt-17-16-1.sfi`, fw `201-12.24`) | `251` | `230+` bytes | **`5`** | Lowest tested `SupportedInstances`; `HCI LE Coded PHY` feature bit is set in firmware but unsupported (`Opcode 0x2039` / `0x203c` `-38`). |
| MacBook Pro (`omarchy-mbp`, Asahi Linux) | Apple Broadcom (`BCM4377`) | `251` | `230+` bytes | `7` | `LE Coded PHY` unsupported. Continuous LE scanning can starve BLE mice/keyboards (`le-connection-abort-by-local`) without `[LE]` scan window tuning or `FLEETPODS_SCAN_ON_SECS`/`FLEETPODS_SCAN_OFF_SECS`. Uses Asahi speaker DSP sink (`asahi_speaker_dsp`). |

## Non-negotiable BLE & BlueZ rules

1. **180-byte `ServiceData` ceiling on every BLE advertisement (`MAX_BLE_SERVICE_DATA_BYTES = 180`):**
   - `FLEET_SERVICE_UUID` is a 128-bit UUID, which consumes **18 bytes** of AD framing (`len(1) + type(1) + uuid128(16)`).
   - Broadcast advertisements must stay `<= 180` bytes (2 bytes below Intel CNVi's `182`-byte / `200`-byte total AD firmware wall).
   - Current ceilings enforced at compile time in [src/fleet/mod.rs](../src/fleet/mod.rs):
     - `FleetBeacon` (`beacon::MAX_BEACON_BYTES`): `180` bytes (`decode` stays at `230` for wire compatibility).
     - `Control` fragments (`radio::HEADER + radio::CHUNK`): `31 + 112 = 143` bytes.
     - `Control` route frames (`route::PACKET_LEN`): `111` bytes.
     - `Setup` discovery frames (`presence::MAX_ADVERTISEMENT`): `123` bytes.
   - Never rely on BlueZ `SupportedCapabilities.MaxAdvLen` to assume `251` bytes is safe.
2. **At most 3 simultaneous `LEAdvertisement1` channels:**
   - Keep active channels within `Beacon`, `Control`, and `Setup` (`<= 3`) so adapters with `SupportedInstances = 5` (like LG Gram) retain headroom for other system services.
3. **Always use `SecondaryChannel = "1M"`:**
   - Do not use `"Coded"` (multiple Intel and Broadcom controllers advertise the LE Coded PHY bit without implementing it).
4. **Always require `DeviceID = bluetooth:004C:0000:0000` in `/etc/bluetooth/main.conf`:**
   - Without Apple Vendor ID `0x004C` (`Modalias: bluetooth:v004Cp0000d0000`), AirPods treat Omarchy laptops as non-Apple hosts and evict other Omarchy peers instead of sharing the dual-connection seat.
5. **Respect the kernel RPA privacy guard (CVE-2026-143309):**
   - On Linux kernels `< 6.12.120`, `< 6.18.66`, `< 7.3.7`, and `< 7.4`, active `Privacy` modes in `/etc/bluetooth/main.conf` trigger kernel RPA timer crashes during BLE advertising; `setup` and `src/linux/bluez.rs` guard against this and retire automatically on patched kernels.
6. **Handle BlueZ auto-connect `Busy` races gracefully:**
   - BlueZ `policy_grace_timeout` can race `ConnectProfile(A2DP_SINK)` with `Device or resource busy (16)` (`br-connection-busy` / `InProgress`). Treat `Busy` as retryable without aborting audio setup.
7. **Enable `mpris-proxy.service` for stem/Digital Crown AVRCP controls:**
   - Required by BlueZ to bridge AirPods AVRCP play/pause taps to desktop MPRIS players.

## Probing a new Bluetooth controller

When testing FleetPods on a new laptop or Bluetooth adapter, check both BlueZ's reported capabilities and the empirical 128-bit `ServiceData` limit:

```bash
busctl introspect org.bluez /org/bluez/hci0 org.bluez.LEAdvertisingManager1 \
  | grep -E 'ActiveInstances|SupportedInstances|SupportedCapabilities|SupportedSecondaryChannels'
journalctl -k -b --no-pager | grep -iE 'Bluetooth: hci0:|btintel|btrtl|btbcm|qca'
```

If `journalctl -k` shows `Bluetooth: hci0: Opcode 0x2037 failed: -12` or `bluetoothd` logs `Failed to add advertisement: No Resources (0x07)`, the controller's real extended advertising buffer is smaller than `MaxAdvLen`.

## Apple SKU onboarding checklist

When adding support for additional AirPods or Beats SKUs (e.g. AirPods 2/3/4, AirPods Pro 1/2, AirPods Max 1, Beats):

1. **BLE proximity & model identification ([src/pods/air.rs](../src/pods/air.rs), [src/pods/nearby.rs](../src/pods/nearby.rs)):**
   - Add the Apple Continuity 16-bit model ID, pairing-mode header handling, and `Model::is_headset()` classification (over-ear headset without charging case/lid vs. dual-bud + case).
   - Verify whether battery/wear telemetry comes from encrypted proximity advertisements, AAP control reports, or both.
2. **Wear & placement semantics ([src/pods/setup.rs](../src/pods/setup.rs), [src/pods/reports.rs](../src/pods/reports.rs)):**
   - Confirm whether the SKU reports per-bud `BudPlace` (`InEar`/`Out`/`InCase`) or headset `HeadWear` (single or dual-cup, as on AirPods Max 2), and verify removal/re-wear pause/resume behavior and debounce.
   - Confirm whether the SKU reports lid state and case battery, or omits them (headsets).
3. **BLE beacon payload budget ([src/fleet/pod_state.rs](../src/fleet/pod_state.rs), [src/fleet/beacon.rs](../src/fleet/beacon.rs), [src/fleet/mod.rs](../src/fleet/mod.rs)):**
   - Any new telemetry field added to `pod_state::State` (`COMPACT_STATE_LEN`) **must** keep:
     - Steady-state full beacon (`base + roster + activity + pod_state + challenge`) `<= MAX_BEACON_BYTES` (`180` bytes).
     - Proof beacon (with `pod_state` deferred) fitting at least 2 peer confirmation proofs (`max_proofs_for(true, true, false, true) >= 2`).
   - Do not raise `MAX_BEACON_BYTES` above `180` without verifying on Intel CNVi (`ibt-00a0-01a1-iml.sfi`) and all other supported controllers.
4. **High-resolution 64 kHz AAC-ELD microphone ([src/audio/mic.rs](../src/audio/mic.rs)):**
   - Only add a SKU to `format_for_sku` after hardware-verifying its AAP mic stream format, packet bounds, 64 kHz mono AAC-ELD decode, and simultaneous A2DP stereo playback. Unverified SKUs must stay on the stock Bluetooth HFP input.
5. **UI artwork, labels, & tests ([plugin/Model.js](../plugin/Model.js), [plugin/MeshArtwork.qml](../plugin/MeshArtwork.qml), [plugin/ConnectionToast.js](../plugin/ConnectionToast.js), [docs/support.md](support.md)):**
   - Map the new model to the appropriate icon/artwork variant (`pro`/`pods` vs. `max`), add model/parser/UI tests, and record tested vs. untested capabilities in [docs/support.md](support.md).
