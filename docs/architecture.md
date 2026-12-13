# Architecture

One process. One composition root. Each fact has one module that changes it. The status file is a picture of those modules, taken once, and nothing reads the picture back.

There is no platform-trait layer. Linux is the first delivery. A later macOS or Android participant is a separate program that speaks the fleet wire, not a generic adapter inside this crate.

The Quickshell panel lives in `plugin/` at the repository root, next to `src/`. Omarchy loads `plugin/Panel.qml`. That QML reads the status file and sends socket commands. It does not call into `pods`, `fleet`, or `audio`. `src/panel/` is only the daemon's writer of those two compatibility surfaces.

## Modules

| Module | Changes | Leaves alone |
| --- | --- | --- |
| `types` | Nothing. Shared words: identity, time, evidence, model capabilities | Decisions that change over time |
| `pods::link` | BlueZ observation, control socket, setup stage, the local retry, connection generation | A second recovery loop from the fleet |
| `pods::reports` | Decoded telemetry, confirmed settings, direct ownership and source reports | The user's saved preference |
| `pods::air` | Nothing. Proximity-pairing parse, address resolution, and the encrypted battery block | Which advertisement belongs to this accessory |
| `pods::prefs` | Selected accessory and saved preferences | Accessory-confirmed settings |
| `fleet::nearby` | Nearby hosts and their expiry | Membership |
| `fleet::roster` | Authenticated roster reports, bound to reporter, accessory, session, and sequence | Direct accessory reports |
| `fleet::revalidation` | Pairwise proof that two devices share the exact signed membership roster | Activation, storage, and retry timing |
| `fleet::members` | Fleet records and accessory keys | The invitation in progress |
| `fleet::enroll` | One invitation: role, attempt, phase, expiry, tentative keys | A durable fleet |
| `fleet::activity` | The durable preferred connector, authenticated activity gossip, and one wake request per availability cycle | Playback ownership, Bluetooth retries, or a fallback election |
| `fleet::route` | Handoff intent and one admission transaction | The local Bluetooth retry |
| `fleet::wire` | Service UUID and the enrollment context string | Enrollment outcome |
| `audio::play` | Profile choice, player observations, ear pause, volume ducking | Stream mute/volume holds |
| `audio::route` | Routing, original stream mute/volume state, handoff drain, recovery and ordered restoration work | Seat ownership and opening PipeWire |
| `audio::mic` | Capture while the hidden source is streaming and not muted, the restart budget, and the verified format table | Playback profile policy |
| `audio::seat` | Nothing. Who is playing, read from the pods and the fleet | The reports it reads |
| `panel::status` | Nothing. The JSON document | Decisions |
| `panel::ipc` | Nothing. Framing and verb parsing | What a verb means |
| `daemon` | Nothing of its own. One `step` sends each input to one module | A second copy of that module's fields |

`linux` is the edge: hostname, random bytes, signals, the two filesystem locations, BlueZ, the Secret Service, and PipeWire. `fleetpodsd` calls `Daemon::step` and performs the effects. The daemon chooses each version-1 letter fragment and each version-2 public presence frame. A letter takes the next slot. Presence airs for 500 ms every 3 s. An open fleet sends version 4, sealed with the fleet key and the routing session. A roster snapshot alternates with presence on the same cadence. A routing packet takes the idle slot before either of them. Discovery stays up while this host has a controller address; releasing the advertisement leaves that scan running. A proximity-pairing advertisement is a separate input. The daemon accepts it when the stored resolving key matches, or when no key is stored and the model is recognized. Once the control link is ready, bud battery stays with that link; the lid and the case battery still follow the advertisement. The BlueZ thread only writes the service data, forwards Apple manufacturer data, and starts or stops the scan it was given. It also forwards logind sleep, bluetoothd leaving or returning, and the controller's power. The audio thread reports when its server context dies. The hidden source `fleetpods.hires-microphone` is published while a Pro 3 link is ready. Capture starts when that source is streaming and not muted. A format other than 32-bit float, mono, at the delivery rate is not played. A failed stream is opened again after five seconds. The WirePlumber hook in `wireplumber/` keeps playback on A2DP and is not installed. Those inputs run the existing interrupt path: a link that was up is dropped, the ownership report is cleared, and the playback claim stays. The radio stays quiet until the machine can use the controller again. A return waits two seconds before that link is opened again, and a second interruption during the wait does not cancel it. The BlueZ thread does not attach the control socket during that wait. A disconnect the user asked for is not opened again. A control-socket drop clears the local report and leaves the fleet transaction alone. The control socket is polled on its own with the bus; a BlueZ call does not stop that read. Adapters do not grow a second connection state machine.

## One step

`Daemon::step(input, now)` is the only way the platform changes the daemon. The clock on that call is the clock for every decision inside it. The call returns effects: open this link generation, send these bytes, advertise one chosen frame, release that advertisement, keep discovery running, announce presence, restore these streams, or write this fleet to the keyring. The adapter runs the effects. It does not pick a profile, start a route, decide who owns playback, or choose which fragment is on the air.

A play asks for the link and records when it asked. When that link is already up, or when accessory reports finish setup, the daemon writes the local accessory report if no newer remote report has arrived. `PodsConfirmed` is the platform's report that someone else owns playback. A remote report that arrives after the play wins. A remote report that was already stored is older, even at the same millisecond. Connection decisions match `Stage`, and the status file prints `Stage::wire`.

The acceptance world answers an open link the same way the BlueZ thread does: BlueZ up, control socket up, then the handshake, feature, and notification bytes. A packet is either a setup reply or a report. Reports parse the same way before and after the link is ready. `ConnectAudio`, `Disconnect`, and `WriteControl` name the accessory. `ConnectAudio` also carries the profile the daemon selected. A play claims the seat. PipeWire reports a sink graph when it changes, and `Tick` re-plans that graph on the daemon clock. The daemon mutes managed streams on the current default, then selects the accessory sink, then moves those streams. Each move carries the stream serial. Streams already on another sink stay there. MPRIS is a signal, not a poll: the startup picture does not claim, and one player pausing does not clear another that is still playing. Membership is applied only after `KeyringStored`. A refused write is `KeyringFailed`, and the fleet stays uncommitted.

Enrollment letters are bytes from the moment they leave the daemon (`pf1` plus one JSON object, encoded in `fleet::postcard`). The platform never sees the in-memory `Letter` enum. That frame is not the C++ advertisement; A30 still needs captured fixtures. SPAKE2 itself lives in `fleet::crypto`, and the conversation that uses it lives in `handshake`.

The acceptance world is a clock, a mailbox, and a log of those effects. Each scenario has its own world. The world answers `OpenLink` with `LinkOpened` or `LinkFailed` and forwards bytes. It does not finish a link on the daemon's behalf.

## Fleet confirmation and bounded revocation

Loading a saved roster suspends fleet operations and starts with no outstanding requests. If the signed roster lists a single member, the daemon resumes only when its device key and Bluetooth controller address match that member. The controller can arrive before or after the keyring loads.

In a larger fleet, a sealed presence from a listed peer can trigger a challenge. A roster delivery receipt can only acknowledge a sync once the fleet is active.

Wire v2 tags 17 and 18 carry a challenge and its confirmation. Each carries one random 16-byte challenge encrypted with ChaCha20-Poly1305. HKDF-SHA256 uses the two device keys' X25519 shared secret and the current fleet key as salt. The derivation context and authenticated data include the protocol label, message tag, fleet ID, epoch, full signed envelope hash and ordered Bluetooth addresses. Each device checks both endpoints against its own signed roster.

A laptop needs a live confirmation from every other member of the exact signed roster to use a multi-member fleet. Each confirmation lasts **30 seconds from local challenge issuance**. The requester allows 6 seconds for the response and starts renewing on the first sealed presence after 15 seconds. A later sighting can retry a lost exchange. Each check repeats briefly (2 s) on air without displacing an enrollment, terminal message or roster sync. Answering a challenge never extends the responder's own access. Two suspended peers can confirm each other.

**The bound applies to use of the old roster.** Once the removing laptop commits a rotation, it no longer answers challenges for the previous roster. A reply sent before the rotation may still combine with another peer's later reply. Even then, the first reply expires at most 30 seconds after that commit. Late delivery, a lagging peer, and a delivery receipt cannot extend it. The signed removal notice suspends access immediately on receipt. A removed device cannot decrypt the new roster or traffic encrypted with its new key. The bound assumes the rotating member keeps its committed state and all machines run the enforcing version. It does not erase keys from an offline device.

The daemon checks expiry before processing inputs, including commands and status publication. Its Linux clock counts time asleep. Suspend and keyring lock also discard in-memory confirmations. At expiry the daemon stops fleet routing and administrative actions, retires queued fleet traffic and keeps the saved roster for recovery. Local AirPods audio stays independent. A later confirmation can restore access when every member is current again.

A laptop on a newer roster can relay the saved, signed and encrypted envelope to a listed peer advertising with a previous fleet key even while both are suspended. A removed peer can receive only its revocation notice. The returning laptop must verify and commit the new roster before using it for confirmation. A failed write leaves the previous roster in place. Every roster change invalidates existing confirmations, so a delayed successor cannot give a laptop a new period of access on its own.

## Remembered connector

`fleet::activity::Preference` owns one record scoped to the fleet ID and paired accessory: owner address and activity time. Physical desktop activity, a new accepted Play, and explicit Connect/HandoffClaim update it, including while the pods are stowed. Startup player snapshots, case advertisements, heartbeats, and reconnects do not create activity. Equal timestamps use address bytes as a deterministic tie break; subsequent local input advances past a just-heard timestamp. Preference does not expire when its owner sleeps or leaves discovery.

Version 9 advertisements gossip this record independently of roster/audio ownership. The 63-byte frame is `9 || seal_fleet("fleetpods-activity-v1", fleet_id, fleet_key, body)`, with a 34-byte body: relay address (6), accessory (6), owner (6), activity Unix milliseconds (8, big endian), envelope Unix milliseconds (8, big endian). Both relay and owner must be current fleet members (or the local device); wrong-accessory, unauthenticated, expired-envelope, and excessive-future-time frames are rejected. Envelopes expire after 15 seconds with the existing 5-second skew allowance; the remembered activity does not expire. Relaying a record refreshes only the envelope. Refreshes use a bounded radio slot every three seconds; new activity can be offered immediately. Existing presence and roster formats stay compatible.

The Linux adapter atomically saves changes in `activity.preference` beside the status file under the user's state directory and restores them on startup. Resetting the fleet, changing the accessory, or removing the preferred member clears the record. Status exposes `fleet_preference` for diagnosis. An enrolled fleet with no valid record waits for fresh activity or explicit Connect.

When the case opens or a pod becomes available, the preferred device waits two seconds, then asks the existing `pods::link::Connection` to connect in the background. The preference module never retries Bluetooth itself. Every automatic open and unsolicited attach is gated by the preference; a newer remote preference cancels an opening attempt and releases any held speaker audio. An established connection is not evicted merely by a preference change. Existing Apple playback protection, pairing holds, user disconnects, and explicit Apple reconnect transactions still apply. Availability alone never claims audio.

All fleet daemons must be upgraded for this policy: older versions ignore version 9 and retain their old reconnect behavior. BLE gossip provides convergence when packets arrive, not distributed consensus during a radio partition. A device that has not received newer activity can temporarily have an outdated preference; there is no timeout-based fallback to a known nonpreferred host. Validate cross-device behavior on hardware as well as in the two-daemon tests.

## Audio handoffs

`audio::route::Router` owns saved stream state from acquisition through routing,
handoff drain and recovery. `daemon::session` coordinates claim/release intent,
graph observations and the clock. Its `finish_session` plans and drains routing
once per step after ownership and recovery decisions. Mutes execute ahead of
player pauses and control writes. Recovery can cancel a queued restore before it reaches Linux;
a new claim inherits a handoff's originals before reading a muted graph. An
audio-server restart discards the router's saved serials and queued work. The
Linux audio worker retains cleanup of its own temporary mutes until fresh
inventory confirms release or disappearance. It does not restore persistent
user mute or volume settings; those remain separate from its temporary holds.
`Audio` keeps player observations, not a second copy of routing holds.
Deferred claims, background/rejoin intent, ownership timing, player resumes and
recovery bookkeeping are private to `Session`.
Claim and release operations retire pending setup and player work together;
input dispatch forwards observations without manipulating those fields.

## Artwork ownership

`Model` interprets physical pod placement and `Service` retains that evidence.
Neither schedules illustration changes. `AirPodsIcon` owns confirmation of the
last departure, pod motion, empty-case hold and exit, standalone entrance,
interruption, and renderer lifetime. Hidden artwork settles without replaying
old transitions. The icon publishes connector positions so `SeatsView` does not
interpret animation flags. Qt's scene-graph animator still moves the entrance
texture independently of shading work.

`MeshArtwork` owns the case and standalone frames, display-scale clearance,
palette, camera and resting connector anchors. Popup and preview both use it.
`DotPods` paints coverage separately from surface shading; the grid, mesh and
light/dark rasterizers remain internal implementations. Framing tests capture
the actual artwork at the same interface used by those callers.

## Rules that the types enforce

Unknown, absent, stale, and fresh are different enum variants. A missing battery is not level 0. A BlueZ report that has not arrived is not "disconnected"; the JSON layer is the only place that collapses that into the legacy `false`.

A connection attempt is one enum. Retry-scheduled and terminally failed cannot both be true. Enrollment phases and connection phases are different types. An enrollment attempt's code is a SPAKE2 password held by `fleet::enroll`. That module does not compare codes. A repeated delivery of the same attempt does not burn another try.

Host identity, accessory address, operation id, invitation id, and session id are different types. A callback carries the connection generation it started with. A newer generation ignores it.

Tentative fleet keys live on the enrollment attempt. Cancellation, expiry, authentication failure, and restart drop them. Membership changes only when `Daemon::persist_enrollment` is called after a keyring write has returned. An unreadable keyring is not an empty fleet. A different fleet id does not overwrite an open one.

## How a fact is added

1. Put the value in the module that already changes that kind of fact.
2. If it is a new kind of fact, add one file under `pods`, `fleet`, or `audio`, and one field on `Daemon`.
3. Feed it from `Daemon::step`. Do not let a second module store a writable copy.
4. If the panel needs it, project it in `panel::status` and name the source in `docs/status-fields.md`. The QML reads that field. It does not gain a second copy of the fact.

Do not add an event bus, an actor framework, or a trait per operating system to do this.

## Clocks

`pods`, `fleet`, and `audio` use `MonoMs` for local deadlines. Cross-device activity ordering and authenticated envelope timestamps use `UnixMs`; the preference survives reboot. The status file uses Unix milliseconds. `Clock` is a paired reading taken by the runtime, and it is the only conversion.

## What is deliberately absent

- A generic `Platform` trait.
- A second implementation of profile selection, stream hold, or the local connect loop.
- Serde on the state structs. The wire format is built in `panel::status` so a JSON key cannot become an internal field by accident.
- A claim that the `pf1` postcard matches the C++ daemon's advertisement bytes. The context string and service UUID stay fixed in `fleet::wire`.
- Microphone PCM, packet bytes copied from the AGPL decoder, and any recording of the user.


## Shared pod telemetry

`fleet::pod_state::Sharing` owns version 10 pod-state packets, publication cadence,
replay tracking, expiry, and the panel's source selection. The connected fleet
seat owner alone publishes its direct observations. The remembered preferred
connector is not the telemetry authority; a connected follower or a machine
without the seat does not publish. Existing packet versions are unchanged.

The 133-byte frame is `10 || seal_fleet("fleetpods-pod-state-v1", fleet_id,
fleet_key, body)`. Its 104-byte body contains reporter (6), accessory (6), the
presence/roster session (16), sequence (8), sent Unix milliseconds (8), followed
by six 10-byte readings: left battery, right battery, left placement, right
placement, case battery, and lid. Each reading has two value bytes and its
original observation Unix milliseconds (8); integers are big endian. Batteries
use level/charging; placements use in-ear/in-case. Optional booleans use 255 for
unknown. Lid uses 0=open, 1=closed and a reserved 255 byte. An absent reading is
`255,255` with timestamp zero. Refreshing the envelope never refreshes those
observation times.

Only authenticated current members for the selected accessory enter the cache.
Sequences reject repeats/reordering within a session; replacement sessions must
have a later sent time. A report is usable for ten seconds, bounded by both the
sender's envelope and the local reception clock, with the existing five-second
future-clock allowance. The panel additionally requires a matching fresh roster
session that names the reporter as connected and holding the seat. Telemetry
cannot nominate its own reporter. A roster withdrawal, fleet reset, accessory
change, or loss of membership prevents selection immediately.

Direct observations remain in `pods::reports::Accessory`. Status resolves a
separate view: disconnected hosts prefer the fresh owner's bud readings, and a
ready local control link keeps its own unless the owner observed them later. A
link can sit silent for its 20 s supervision timeout after the buds swap roles.
Lid and case battery only replace older local observations and never outlive
their observation freshness window.
Missing remote readings leave the local source available. Expired or unavailable
fleet reports fall back to local BLE evidence. The diagnostic `fleet_pod_state`
field identifies the report and which fields were used. This projection updates
the plugin's telemetry, not connection admission, local ear-triggered player
control, or ownership. Received reports are never re-advertised.

Changed values coalesce into at most one offered snapshot per second; unchanged
values refresh every three seconds. One replaceable queue slot prevents a backlog
of intermediate states. The existing 500 ms radio slots and requested 100–150 ms
advertising interval are unchanged. Pairing fragments and urgent roster/activity
traffic retain precedence. While a route exchange is live, telemetry waits for
its completion/retry window. This keeps handoff traffic ahead of display updates;
it is not a guarantee of subsecond delivery over BLE. Both hosts need the new
version to share telemetry; older hosts continue with direct BLE observations.


## Rejoin after an eviction

Putting the buds back in can make an Apple device reconnect, and the pods
then reset this laptop's ready link even though they afterwards hold both.
When the reset hits a laptop that was playing, with no fleet laptop in the
pods' last list, no route or Apple reconnect transaction, no outside device
playing, and this laptop still the preferred connector, the daemon steps back
as usual (mute, pause) and remembers the players it paused. Two seconds later
it reopens the link alongside the newcomer, ignoring the passive slot hold.
At control readiness it claims the seat and resumes those players. A newer
play, a disconnect, docking the buds, a preference change, or outside
playback cancels the rejoin. One rejoin runs per 20 s; a second reset in that
window waits for the user's next play.

## Seat order

The pods' own device list is not in join order. The daemon keeps one: a
first list soon after this laptop's Bluetooth link came up puts the devices
already there ahead of this laptop, and a device that appears later goes
last. The order survives a control socket reset and ends with the Bluetooth
link. The roster carries it, so a laptop off the pods draws the same order.
A daemon that restarted onto a live link did not see the order form: it
uses address order until the other laptop's roster names the same devices,
then follows that. Status lists `connected_peers` in this order, and the
panel draws the Omarchy seat oldest left, newest right on every laptop.

## Connection-to-playback lifecycle

`daemon::session` collects claim, release, disconnect, reconnect and recovery
coordination. Callers request an operation rather than resetting each owner.
`step` applies the input and calls `advance_session` once. That method owns the
order of timed work, intent decisions, fleet effects, final routing/setup and
announcement. Its helpers are private; dispatch does not schedule them separately.
The common release operation distinguishes handoff pauses, speaker playback,
preference release and waiting for availability.
Admission queries are read-only; one cancellation operation retires attempts
for pairing, stowage or superseded preference. Connection contains the sole
Apple reconnect sequence and applies its link transitions. Router's recovery
enum owns parking, reset, relink, settling and Start, replacing separate optional
phase fields.

`pods::lifecycle::Lifecycle` owns one ordered sequence of launch and transition
gates. Linking issues `OpenLink` under the existing admission/backoff policy;
PreparingPaths starts A2DP and
codec work; CompletingProfiles arms optional HFP and waits for output; Routing
joins the router and transport observations before Streaming. Resource-owned
tasks retain in-flight work across later phases. Control setup, A2DP, codec
selection and session-owned output verification share `retry::Task` for attempt identity,
deadlines, backoff and budgets; resource policies and success observations
remain explicit in their owners. Status reads those states
without constructing another task/dependency model. See [the lifecycle](connection-lifecycle.md).

The Linux adapters execute tagged requests and report results. Link/AACP retries
stay in `pods::link`, using one shared task through the explicit setup stages;
stream mute/move/recovery transactions stay in
`audio::route::Router`. The lifecycle owns launch order and the joins between
these existing owners, not duplicate retry/restoration loops. Failed Apple
reconnect recovery is one delayed, bounded operation in Connection: three
attempts after an initial three-second wait. Session admits or cancels it using
availability and preference; it has no separate reopen counter or timer.

## Audio before control readiness

AACP control setup and A2DP audio are separate connections. A playback claim can
open the missing audio profile alongside a control attempt that the existing
link lifecycle has already authorized. `pods::lifecycle` uses the current generation's
lifecycle-owned link request, an opening stage, the preferred-connector gate, and a
connected Bluetooth link. It waits for the link because a profile connect that
pages the pods alongside the control socket can collide with it: both fail as
"Host is down", the profile call goes unanswered, and BlueZ then answers every
later request "br-connection-busy" for most of a minute. Merely waiting for
admission, background control setup without a playback claim, and canceled
attempts cannot initiate early audio. Codec selection and disruptive output
recovery still require a ready control link. A running early profile request keeps its identity across control readiness.
A terminal early failure gets a ready-stage fallback, and transient refusals
keep the existing bounded retry window. An already present audio
profile is not reopened just because control setup completes.

The Linux edge reports each `ConnectProfile` answer, and a call that expires
unanswered, as `TransportReply`. A busy, failed or unanswered request is asked
again every two seconds while playback still wants the pods. The window opens
at the first refusal and lasts 30 seconds; after that, the next play starts a
new claim and a new window.

Taking playback back can require rebuilding an output damaged by the previous
handoff. The daemon pauses playing MPRIS players while retaining its playback
claim. Recovery includes the profile reset, stream relinking and mute restoration,
the existing 250 ms settling interval, and completion of the PipeWire node Start
command. Only then are the held players resumed. A profile-reset reply alone
does not release them. A browser that closes its stream while paused can resume
onto the prepared default sink. Failed starts, cancellation, audio-server loss
and the five-second recovery deadline retire pending resumes; stale Start replies
cannot release a later recovery. Command completion does not prove audible or
synchronized playback. A session-owned `retry::Task` checks for active
Bluetooth transport 2.5 seconds after Start, with the player already resumed,
allowing two further rebuilds if playback is still requested but transport never
starts. It replaces
the separate verification deadline, retry counter, forced-retry flag and request
serial. Router admission happens before an attempt consumes budget. Explicit
reset/Start failures and router timeouts end recovery; they are not retried by
verification.

While a play waits for the pods, its speaker streams stay muted for up to 12
seconds before they are given back to the speakers. Each step toward the pods
restarts that hold: a new claim, a ready control link, a connected audio
profile. A first connect that fails as "Host is down" therefore no longer runs
out the hold just before the AirPods output appears.

When both buds are docked, Play returns the default and media streams to the
laptop speakers immediately, including when the daemon has no active audio
claim. Activity may still open a background control connection. The deferred
playback claim requires fresh bud-out evidence; control readiness alone cannot
take audio from the speakers. Battery-only setup reports that leave placement
unknown do not satisfy that requirement.

Ownership-loss recovery applies to an existing audio output. When no output
exists, its recovery flags are cleared so a newly created output can be routed
immediately without first restarting it. Profile requests and BlueZ reply times
are logged separately from control setup and stream routing.

Status publishes the actual BlueZ `audio_transport_active` observation, initialized
from existing transports at startup as well as transport additions and changes. The
panel can show local Playing and its seated device before AACP finishes when
Bluetooth is connected, A2DP is active, local playback is routed to AirPods, and
there is no contradictory known owner or docked-pod report. A player or selected
sink alone is insufficient. The raw control stage and connected flag remain
unchanged; the diagram and headline describe working playback instead of an
ongoing control recovery. If the transport stops, ordinary control progress
becomes visible again. Legacy snapshots without transport evidence keep their
previous presentation behavior.
