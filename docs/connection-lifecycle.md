# Connection lifecycle

`Lifecycle::advance` drives one sequence. A single forward pass checks its launch
points and transition gates; diagnostics read the first unmet gate. Pending tasks
retain their identity and budget across phases. Resource loss goes through the
same gates, without a separate phase-repair path.

```mermaid
flowchart LR
    A[Availability] -->|admission| B[Linking: OpenLink]
    B -->|Bluetooth up| C[PreparingPaths: A2DP and codec]
    C -->|profile succeeds or output already exists| D[CompletingProfiles: arm HFP]
    D -->|output exists| E[Routing]
    E -->|routed, output running and transport active| F[Streaming]
```

A fast observation can cross several phases in one step. Background control
settles at ControlReady without claiming audio. Link retry, failure and
interruption have explicit states. Output disappearance returns to acquisition;
recovery returns to Routing. These transitions add no sleeps.

## Who owns what

| Owner | Lifetime and work |
| --- | --- |
| `daemon::session` | Admission cancellation, claim/release and rejoin operations; private background intent, deferred claims, ownership timing, player resumes and recovery bookkeeping |
| `Lifecycle` | Connection phases, once-per-generation OpenLink request, A2DP/codec launch conditions and success observations, optional HFP, resource cancellation |
| `retry::Task` | Control setup, A2DP, codec and output-verification attempt identity, retry timing and budget, callback/confirmation deadlines, stale-reply rejection; fleet advertisement registration budgets |
| `pods::link` / `pods::setup` | Control socket setup, AACP exchange, bounded link retries and interruption; Connection contains the sole Apple reconnect sequence |
| `audio::route::Router` | Saved stream identities, speaker muting, stream moves/restoration and output recovery |
| Linux Bluetooth/PipeWire adapters | Actual handles and asynchronous calls; report observations and tagged completions |

Admission/preference/pairing rules supply permission to open. The lifecycle
issues the request in Linking; there is no separate daemon launch flag. BlueZ
service discovery runs with the physical connection and reports its result.
Fleet admission reserves a connection slot; it does not imply playback intent.
The handoff's reconnect indicator reads Connection's Apple reconnect operation
directly. The audio seat only records the yield, so cancellation by Bluetooth
service loss, suspend or adapter shutdown cannot leave a stale reconnect spinner.
A background join must not pause the current owner or create a speculative resume
hold. The authenticated roster's playback-intent flag is the single early-yield
trigger, preserving advance release for actual takeovers before a control claim
can arrive.

The router decides when a temporary stream mute is needed and when to release
it. The Linux audio worker owns every possibly applied `softMute`, including
when the fast command succeeded but its confirmation failed. Release is sent
once by the router; the worker's shared retry task retains cleanup through
failure or cancellation, with backoff capped at five seconds until success or
confirmed node disappearance. A new hold cancels pending release for that node.
Live graphs distinguish this hold from the user's mute. Releasing it only clears
`softMute`; it never writes a saved Pulse mute or volume over a user's changes.
Routing still waits for the temporary hold to clear before completing recovery.
Pulse reconnection releases surviving owned nodes using fresh stream identities;
incomplete inventories do not prove removal, and replacement serials are not
unmuted. Normal shutdown stops the fast writer and makes a bounded cleanup attempt.

An established AirPods route yields to an external default-output change while
both outputs remain present. Session records this manual output preference and
uses the existing non-pausing release to retire routing, recovery and queued
player work; the output picker owns its stream moves. Player starts, new streams,
continued wear and desktop activity cannot automatically reclaim playback.
Selecting the AirPods output again, an explicit FleetPods connection/takeover, or
putting the AirPods back on after taking them off clears the preference; the
last one also takes the output back even with nothing playing. It survives audio-server reconnection within the daemon session.
Initial acquisition, disappearing outputs and the router's own recovery parking
are not interpreted as manual choices.

While a remote device owns the AirPods and this laptop has no playback claim,
session advancement uses the router's existing speaker-return path to keep the
local default and lingering application streams off the AirPods. Starting A2DP
can interrupt the remote owner even without an ownership command, so this applies
to unlabelled sounds as well as notification/event roles and corked streams. The
router preserves an already-selected local output, otherwise restores a live
saved output or falls back to the laptop speakers. Speaker-processing streams
stay in place. A deliberate playback claim supersedes this background routing.

Permission to open is not permission to take audio: `Facts.intent` is
`JoinInBackground` until the router holds a playback claim (`TakeAudio`), and
only `TakeAudio` pursues profiles, routing and streaming. Ownership claims are
written in one place (`Session::emit_ownership_claim`); desktop activity may
claim an idle fleet owner immediately, but an outside device that only just
reported not playing is still joining and cannot be claimed for 10 s.

Desktop activity uses one event path. The shell timestamps an observed idle-to-active
transition (or a panel-open action) before its screensaver check, and sends
`desktop-activity:UNIX_MS`. The daemon converts it to monotonic time, rejects stale,
future or repeated observations, and keeps the original timestamp when deciding
whether input followed a yield. Remaining active generates no input heartbeat.
Repeated unsolicited player starts do not become takeover intent; fresh input
expires after 15 seconds. Bare CLI `activity` remains an explicit request made now.
The timestamped verb has a distinct prefix and requires a newline; any partial
read waits for the complete message instead of turning it into fresh activity.
The shell also sends each idle-monitor edge, ungated, as `desktop-idle:1|0:UNIX_MS`.
It only tells a play started by a removed accessory's own button (an idle desk)
from one started at the keyboard or mouse; it never claims or opens anything.

Unattended starts never take the pods from a device that is playing. While the
desktop has been idle for three seconds and a remote device is playing or in use (see
[Another device in use](#another-device-in-use)), a new
MPRIS player start or a new audible stream (`may_claim_from_stream`) is ignored, the
same rule Apple applies when only deliberate playback moves AirPods. The post-yield
rebound window (ten seconds) covers the moments just after a handoff; this rule covers
everything later. Input, an explicit Play or an explicit connection still claims.

Startup player snapshots supply observations, never new takeover intent. For a
worn headset, the existing owned-playback routing path can restore playback only
when the pods directly confirm local ownership and playback has not been yielded.
The same owner handles newly observed streams. Explicit Play and insertion retain
their existing claim paths; snapshots cannot reclaim a released or remote seat.

Non-MPRIS playback is observed by the Linux PipeWire worker (`StreamMeters` in
`src/linux/pipewire.rs`) using passive 25 Hz `PA_STREAM_PEAK_DETECT` monitor
streams on eligible uncorked, unmuted playback streams (excluding event,
notification, pinned, speaker-tuning, and one-shot chime nodes such as `paplay`).
Because apps such as Ladybird can leave idle uncorked streams open sending zeros
and short effects briefly uncork, a stream must sustain non-zero peaks
(`>= 0.001`) for 750 ms before reporting audible, and holds through brief silent
pauses for 2 s while dropping immediately on cork, mute or removal. Raw uncork
edges without observed playback do not open A2DP when no AirPods sink exists,
and releasing FleetPods's own temporary `softMute` is never treated as a new
playback start. FleetPods's own temporary `softMute` freezes the silence
countdown during takeovers. Streams already audible during the initial
audio-server graph probe are tagged `initial` and supply observations without
claiming. Yielding marks continuing non-MPRIS streams
inactive so ongoing speaker playback neither advertises local playback nor
reclaims the seat; stepping aside on removal keeps `local_playing` available for
re-insertion. When the last playing MPRIS player pauses, `Audio` clears cached
stream holds immediately and requests `Effect::RecheckAudio` so ownership
re-assertion does not lag behind the silence window while any genuinely active
non-MPRIS stream re-confirms in 120 ms as `initial`. Audio-server loss clears
all monitored streams and resets startup probing.

Losing an idle control connection while sharing the pods with an Apple device
retains the existing displacement wait. The five-second settling delay does not
authorize passive reconnection: repeated worn advertisements and ACL attachment
cannot reopen that slot. This prevents two laptops with isolated preference
records from repeatedly evicting one another. Fresh desktop activity after the
settling delay, an explicit connection/playback request, a real case cycle, or
selecting another accessory can progress through the existing admission paths.

`ReopenHold` (`src/daemon.rs`) is the one record of why this laptop is not reopening
on its own: displacement, the timed slot hold, the owner-first order and whether another
device is using the AirPods. Passive openings ask `passive_blocked`; activity honors the
timed holds and the other-device record, since fresh input is what displacement waits for.

## Another device in use

A phone or Mac that holds the AirPods for music or a call is never interrupted by this
computer on its own. `OtherUse` (`src/audio/other_use.rs`) is the single record of that,
a deadline five seconds past the last sign of use. `refresh_other_use` reads the signs
once per step, and again as a link ends, before the reports that carry them are dropped:

- over the control link: the resolved holder, the fleet roster or the pods' per-peer
  playback report says a device outside the fleet is playing;
- without a link, while the pods' own advertisement is fresh: its connection state says
  something is playing (5 to 7), or a call is around (9, 13; 0 and 4 are idle);
- the link ended without this computer asking (`other_kicked`): six seconds are allowed
  for the advertisement to say who took it, as it arrives about four seconds later.

While the record is active, desktop activity, automatic eviction recovery, resuming the
link after a suspend or Bluetooth outage, a card appearing, a wake and the claim that
follows a rejoin all wait. A stream or player that starts unattended (desktop idle for
three seconds) is withheld (`Audio::withheld`, `Session::claim_waiting`) and plays on the
speakers; once nothing else is using the AirPods for five seconds, it claims them if it
is still playing. A start with the desktop attended, an explicit Play, Connect and the
seat button take the AirPods at once: `claim_seat` and `connect` clear the record.
After the other device stops, the AirPods are idle and the next computer to play takes
them. The record is in memory; restarting the daemon forgets it.

System sounds never decide where audio goes. `route::system_sound` names them: roles
`event`, `notification`, `alert`, `a11y` and `test`, and programs such as `pw-play`,
`paplay`, `canberra-gtk-play`, `quickshell`, `swayosd`, `mako` and `dunst`, by stream name
or process binary. The level meter and `playback_started` both skip them; they still follow
whichever output is in use. Browser and chat dings carry no role, so a new stream that
starts while `OtherUse` is active is always withheld and claims only if it keeps playing
for the meter's 1.5 s plus `STEAL_SUSTAIN_MS` (2.5 s) with the desk attended, or once the
other device has been idle for five seconds. A claim from a stream logs the stream's name,
binary, role and sink.

## Waiting for the AirPods

A claim that needs a connection (`!ready() || !owns_airpods()`) pauses the players that are
playing (`pause_until_connected`, `Session::connect_pause`), so nothing plays on the speakers or
is missed while the link and the pods' audio come up. The claim stays alive while they are
paused (`wants_playback`). `resolve_connect_pause` resumes them, in one place, when the pods are
granted and their output exists, after `CONNECT_PAUSE_MS` (12 s) on the speakers, or when the
claim is given up. A hand-off keeps them paused. The first pause report from a player is the
echo of ours; a later pause is the user's and cancels the resume, and a play cancels the pause.
After a timeout the same failing claim does not pause again for a minute. A claim while the
AirPods are already this computer's pauses nothing. Streams without an MPRIS player cannot be
paused and keep the sustain rule above.

## Giving the AirPods back

A computer that claimed the AirPods (`Session::played`) while a phone or Mac outside the fleet
used them gives them back after 5 seconds without playback (`RETURN_IDLE_MS`). The other device
is remembered (`Session::other_seen`, set wherever `refresh_other_use` reads evidence), because
the pods list only this computer once it has the link. It also counts if `pod_pair_other` names
an outside device. Nothing may be playing, withheld, waiting for a connection, resuming, routing
or capturing, and the pods must not report a local call. `advance_return` then steps back and
drops the link, and `ReopenHold::mark_handed_back` blocks passive reopens (desktop activity,
wake, resume after an outage, `attach_available`) so the link is not rebuilt before the other
device takes the pods. The unasked-drop wait (`other_kicked`) is skipped for this drop. While
a return is blocked the journal says why every 30 s. Play, Connect, the seat button and any
`claim_seat` call `take_over`, which clears the record at once; the first sound after a return
then connects from cold in a few seconds. With no other device seen the link is kept as before.
The daemon only lets go: whether the phone takes the AirPods back by itself is up to the phone.

Fleet advertisement intent belongs to the Linux radio worker. Pairing temporarily
blocks registration without clearing that intent, including a first request
received during pairing. While a registration is unanswered the worker neither
changes the payload nor withdraws the advertisement, so only one advertisement
operation is in flight. A change made meanwhile is sent once the registration
succeeds; withdrawal waits
for the reply or the call's timeout, and for one second after the last payload
change. One reconciler registers or retires the BlueZ object.
Its `retry::Task` allows five registration attempts, with 5/10/20/40-second waits;
the worker schedules those deadlines even without scan or socket traffic. Payload
updates and pairing holds preserve a failed attempt's budget. Explicit release
followed by new intent, removal of a successful registration, or a bluetoothd
restart starts a new registration lifetime. D-Bus call timeouts report failure to
the task; tagged late replies cannot complete a newer attempt.

Discovery belongs to that same radio worker. It waits for BlueZ to acknowledge
the transport and duplicate-report filter before starting discovery. Rejected,
timed-out or unsent filter requests use discovery's existing one-second retry
deadline; submitting a request never records the filter as configured. Updating
a live scan preserves its session. Filter requests use the same pending D-Bus
serials and timeout as discovery, so replies after timeout or a BlueZ restart
cannot configure a replacement session. Pairing still yields this client's scan.

Removal is a separate operation under that same radio owner, using the shared
retry task with the same five-attempt backoff. Failure, timeout or a failed submit
leaves cleanup pending and blocks registration, even if intent or pairing changes.
Only successful unregister, DoesNotExist, an authoritative Release, or BlueZ loss
confirms that the slot is gone. Exhausted cleanup remains blocked until an
authoritative removal or BlueZ restart; payload updates cannot replenish its budget.
A timed-out registration also needs confirmed cleanup before retrying. Removing
that uncertain slot preserves the failed registration's budget. Cleanup replies
are tagged so an old success cannot remove a replacement registration.

Max 2 wear is an observation, not another connection lifecycle. `pods::air` decodes
the model-specific aggregate bits; headset control reports preserve both cup
readings. `Accessory` owns that observation and source precedence: after a control
wear report arrives, advertisements cannot overwrite it until the link ends or the
selected accessory changes. Battery-only reports do not invent wear. `Accessory`
answers wear/availability queries. Existing saved-address and IRK checks
gate updates to a saved accessory. Tracked wear feeds the existing selection gates;
selected wear feeds the existing insertion and owned-player pause/resume debounce.
Lifting either headset cup settles after 100 ms; earbud reports and full re-wear
retain 400 ms. Both cups feed the existing configurable one/two-part removal
policy on Max 2; one cup still worn does not permit the off-head speaker fallback.
Older and unidentified headsets retain the primary-reading policy until their
two-cup layout is verified. Accessory owns that model decision and keeps both raw
readings; setup does not acquire a separate model lifetime.
Both use the same pending deadline and pause/resume owner. Wear events apply one
action from `Audio::ears`; timer ticks settle outstanding debounce deadlines.
A subsequent manual Play while the Max is confirmed off-head uses the existing
speaker fallback, just like Play while buds are docked. `Accessory::playback_blocked`
owns that decision for playback, deferred claims, peer intent and output repair.
Max 2 requires positive evidence that at least one cup is worn, even on an
already-ready link. An incomplete control report (off/unknown after off/off)
does not grant playback permission: browser seek/resume events stay on speakers
until positive wear returns. Unknown telemetry remains unknown; no separate
off-head latch or retry worker is introduced. Pairing snapshots and new player
events share the session's claim admission: an unidentified accessory without
placement evidence waits through the existing deferred claim, even if Bluetooth
is connected. Discovering a saved pairing alone must not move speaker playback.
Removal alone still pauses without rerouting. See the [wear transition audit](wear-transitions.md)
for equivalent behavior, deliberate case-only rules and remaining display gaps.
A new accessory's first report is not an insertion, and removal retires pending
insertion intent. No timer, retry loop or connection launch lives in the BLE
handler. Background admission uses the same availability query as preferred-host
reconnection and the published waiting/idle status, preserving fleet preference
and explicit-disconnect rules. `Accessory::connection_available` owns that query;
`playback_available` remains stricter because an open case alone must not mute
speaker playback.

For Max 2, proximity alone no longer authorizes automatic playback preparation:
a worn report must be fresh (ten seconds for availability). Missing reports become
unknown rather than generating removal. Advertisement wear expires even while the
control link is up; control wear stands until link loss, when it is cleared and fresh
advertisements may take over. Either BLE sensor counts as worn; one-cup removal is
not inferred from this aggregate report. Older Max advertisement behavior is unchanged until
its wear layout is verified.

BlueZ inventory reconciliation owns connection evidence for non-selected paired
accessories. Removal, loss of pairing or replacement of the BlueZ instance retires
that evidence; saved identity and keys remain in the daemon. Selecting an accessory
hands observations to its selected connection and retires the inventory dedup entry.
The daemon owns accessory selection through wear promotion and explicit commands.
The radio's paired report can establish the initial selection or update the current
accessory's identity; a delayed report for another accessory cannot undo a newer
selection and enqueue a switch back. Non-selected accessories remain in inventory.

Microphone support is selected by SKU in `audio::mic::format_for_sku`; Max 2
uses the existing format, source and capture lifetime. `pace_microphone` offers
one source for the selected ready control link. The PipeWire adapter observes
links from that source and reports demand only while it is streaming and has
a client, so `set_microphone` ends capture even if the playback graph is still
running. Stream binding and link observations share one PipeWire core connection,
and both are retired with that source lifetime. Demand starts capture;
mute, client departure or control loss stops it through the existing owner.
No Max-specific capture worker or retry policy is introduced.

## Where to change a connection's lifetime

`Daemon::step` applies an input, then calls `advance_session` once. That is the
single place to read or change advancement order. Clock inputs first expire
observations and advance deferred claims, admission, link and reconnect timers.
Every input then advances rejoin/preference/ownership decisions, peer and ear
actions, fleet effects, final routing/setup work, and the final announcement.
The tick-only distinction is passed to this call; it is not another stored flag.

`daemon::session` is the coordination point. Command handlers and input dispatch
call operations there instead of resetting setup, routing intent and player
queues separately. `apply_claim` starts a claim; `release_playback` retires its
setup requests and deferred player work together. Release behavior is explicit:

| Operation | Playback after release |
| --- | --- |
| Handoff or disconnect | Quiet the pods output and pause players |
| Apple reconnect | Quiet and pause, then hand the AirPods to the Apple device |
| Return to speakers | Keep players running on speakers |
| Release preference | Release the route without pausing players |
| Await availability | Return to speakers and retain intent for a deferred claim |

`finish_session` coordinates recovery, plans the route once, advances setup using
the final route facts, then drains work and resumes held players only after
recovery finishes. Handlers update intent and observations; they do not call
`replan` or replace queued routing work. It owns the effect ordering:
quieting precedes pauses and control writes. The input dispatcher does not
manage recovery fields or decide where setup effects must be inserted.

This is an implementation module on `Daemon`, with private `Session` fields,
not a second connection state machine. Fleet admission and physical availability
still supply policy; link setup and the router retain their own transactions.
Changing the coordination between them belongs here; changing an A2DP launch or
join belongs in `Lifecycle::advance`.

Admission queries (`connection_hold`, `wake_can_open`) are read-only.
`enforce_connection_admission` applies physical holds; preference loss uses the
same `cancel_connection_attempt` operation. Stowed pods may require a disconnect;
pairing and preference holds disconnect only if an open was actually requested.
An established control link and an explicit user disconnect keep their existing
rules. Playback release remains a separate operation: waiting for availability
must not pause media on the speakers.

Apple reconnect has one phase owner, `Reconnect`, contained by `Connection`:
pause local players, ask fleet peers to leave, then drop this computer's link so
the Apple device can take the AirPods. Connection applies the drop/failure
transitions and cancels the sequence when the link is interrupted. Session
supplies whether players are quiet and peers have left, then handles peer
requests and playback feedback. It does not maintain a second releasing flag.
Once the link is down the sequence ends (`Advance::Done`) and Session marks the
AirPods handed back (`ReopenHold::mark_handed_back`), the same hold used by
`advance_return`. This computer never rejoins on its own: no rejoin step, no
background reopen after a failure, and a pending eviction rejoin is dropped.
Desktop activity, wake, outage resume and attach stay blocked until Play,
Connect or the Omarchy seat take the AirPods back. A failed sequence (audio did
not pause, a peer stayed, the link did not drop) leaves any surviving link as it
is and reports `peer_reconnect_error`; it does not open a new one. Automatic
recovery from an unexpected eviction is a different operation: its saved
players and pending rejoin live in Session.

Control protocol progress and its deadline belong to `Setup`, contained by
`Connection`. The packet parser advances handshake → features → notifications;
callers no longer mirror those transitions or reset the parser separately.
`Connection` admits attempts and retries, and commits readiness after the
packet's reports are applied. Duplicate socket notifications cannot restart the
handshake. Reports use one `Observation` vocabulary; battery/ear correlation
still belongs to the parser. Current-generation reports remain usable outside
an active attempt, but cannot advance its handshake or issue setup writes.

## Forks and joins

PreparingPaths starts A2DP when the profile is missing and the authorized
Bluetooth link is up, so
control and audio never page the pods simultaneously. Codec setup can start
alongside it if control is ready and the card/profile exists. It advances once
per daemon step, including after routing starts. An existing hands-free sink
still needs an initial A2DP request; once acquisition has started, available
output satisfies the join without repeating a failed request.

CompletingProfiles arms HFP. Its resource state waits for both the successful
A2DP reply and service discovery, then an idle profile worker. It can start or
finish after the lifecycle reaches Routing or Streaming. Unsupported HFP is
skipped; failure does not block an available output. Codec selection likewise
does not introduce a playback barrier. The main joins are **output exists**,
then **routed, output running and transport active**—not "every setup task completed".

The router still owns acquisition muting and recovery. New codec requests wait
while recovery owns the card. During recovery the router waits
for restart, relink, settling and Start completion before resuming held players.
Control-ready ownership requests remain part of AACP integration; a sent claim
is not proof of ownership or streaming.

## Resource states

Control setup, A2DP, codec selection and output verification each own a
`retry::Task`. Its state enum is `Idle → Running → Succeeded`, with `Confirming`,
`Backoff`, `Deferred` (busy without spending another attempt) and `Exhausted`
branches. The former separate A2DP and codec progress enums have been removed;
status names are projections of this state, not additional bookkeeping.

A2DP's pending request survives control readiness. Busy/failure/timeout results
retain the existing two-second retry delay and thirty-second failure window,
measured from the first failed reply and checked on later failures. Its existing
BlueZ call timeout remains responsible for reporting an unanswered call. Early
exhaustion can start a fresh window once control becomes ready.

HFP uses `Idle → Waiting → Connecting → Finished`, or `Unsupported`.
Waiting carries the A2DP request it depends on; it is not a main-phase barrier.

Codec selection allows three attempts with one second between failed attempts.
Each request has five seconds for its callback, then a successful callback has
five seconds for graph confirmation. Only seeing the requested profile on the
card proves selection. A timeout retires that request even if recovery or a
missing card currently prevents another launch. Neither condition consumes
additional attempts. An existing usable output can keep streaming after codec
exhaustion; codec selection is not a new playback barrier.

A changed card or requested profile, a new claim, or audio-server loss starts a
new codec operation. A temporary missing graph/card does not replenish the same
target's retry budget. A later graph confirming the target is authoritative even
after exhaustion. If an already-selected profile changes externally, it requires
a fresh selection.

Output recovery uses `Idle → Parking → Resetting → Relinking → Settling → Starting
→ Idle`. Each variant carries only the request and deadlines valid in that
phase. Losing the settled route returns to Relinking. The 250 ms settle, 1.5 s
reset timeout and 5 s overall timeout are unchanged. Release or audio-server
loss retires the entire recovery; late reset and Start replies are ignored.

All three asynchronous result paths are scoped by request identity. New claims,
yield, link generations and accessory changes retire previous requests. Audio
server loss retires codec work while Bluetooth can remain connected. Physical
work already sent can finish; its stale completion cannot affect a replacement.
The existing Bluetooth-call timeout and audio-server disconnect reporting remain
the platform mechanisms for detecting lost work.

## Shared retry mechanics and failure policies

These are the current policies, not interchangeable forms of reconnect:

| Work | Failure handling |
| --- | --- |
| Control link and handshake | One shared task through control readiness; five attempts with 1/2/4/8-second backoff; Busy defers five seconds without spending another attempt; explicit setup stages keep their deadlines |
| A2DP profile | Two-second retry delay within a thirty-second failure window; early exhaustion can restart after control readiness |
| HFP completion | Optional one-shot; failure does not hold playback |
| Codec selection | Three attempts, one-second retry delay, five-second callback deadline and five-second graph-confirmation deadline |
| Output recovery | Router owns park/reset/relink/settle/Start; shared task allows three attempts total (a direct takeover uses the first), verifying running output and active transport 2.5 seconds after each successful Start. Reset/Start failure or router timeout ends recovery |
| Output health repair | Three-second stall grace and thirty-second cooldown; admitted repairs use the output recovery task and its attempt budget |

`retry::Task` is used by control setup, A2DP, codec selection and output recovery
verification. `Policy` selects fixed or staged delay, an attempt-count or
failure-window limit, and optional request/confirmation timeouts. `Requests` supplies identities shared by the lifecycle tasks; the
connection and session have their own sequences for control and output recovery.
No sequence rewinds on task reset. Tasks emit no platform effects: `launch` returns an ID at
the lifecycle's existing launch point, `reply` accepts only the live attempt,
and `observed_success` records an authoritative resource observation. `tick`
can retire an expired attempt without launching a replacement. `try_launch`
admits an attempt through a resource operation: a router that cannot yet park
the stream rejects admission without spending the retry budget. Owners classify
failures as retry, defer without another charge, or stop. Each deferred launch
gets a fresh request ID even though it reuses the same attempt budget.

The task owner must still define success: a callback acknowledgement, observed
profile, ready control link and active audio transport are different facts.
Recovery must finish before a retry is admitted, and released/superseded claims
must not be revived by a timer. Pure elapsed-time accounting cannot decide those
conditions.

Output verification lives in the session alongside the playback claim. Its
existing owner encapsulates Start acknowledgement, verification, retry admission
and cancellation; session orchestration does not inspect the shared task state.
One recovery-failure operation retires verification, held players, resume echoes
and the post-rebuild pause window for reset failure, Start failure or router
timeout. Player observations and rebuilds use the same deduplicating resume queue.
Connection intent is decided once for both failure callbacks and ticks; terminal
background intent is cleared once during session advancement. Its
Running state covers the router's entire rebuild. A successful Start reply
begins confirmation; a running output and active Bluetooth transport at the
2.5-second check complete it. A brief transport blip before that check is insufficient. Players
resume at Start completion, before confirmation, so verification cannot hold up the
very playback it needs to observe. Losing the grant, releasing or replacing the
claim, or losing the audio server retires verification. If the player is paused
at the confirmation deadline, that check is discarded without a deferred retry.
A new ownership recovery can start a fresh budget after success or exhaustion.

Connection retains explicit connecting/handshake/features/notifications stages
and their 25/2/25/22-second deadlines. Those stages belong to one task attempt;
only control readiness completes it. There are no separate link attempt counters
or backoff deadlines: status projects them from the task. Stale completions
cannot revive setup during backoff. An intentional Apple socket release has an
explicit state, timed by the reconnect cadence, rather than an infinite setup
deadline. A continuing playback claim can still open a fresh five-attempt
operation after the existing 16-second terminal-failure cooldown; background
intent is cleared on exhaustion and does not renew itself.

Takeover, steady-playback watchdog and manual output repair share
`OutputRecovery`: one retry budget, request identity and cancellation owner,
with the router executing park/reset/relink/settle/Start for every rebuild.
There is no separate suspend/resume worker or completion path. A new claim
retires any previous recovery, so its late reset/Start replies cannot advance
or resume players for the new claim. Already-issued platform operations are
not undone; the profile commands run in order on the Pulse connection.

Health detects a stall after three seconds and requests recovery, committing
its thirty-second cooldown only when the router admits a rebuild. It keeps
no separate retry counter. The watchdog cannot renew an exhausted recovery
budget. An explicit manual reset can supersede verification only when the
router is no longer recovering. Each rebuild pauses and later resumes the
players through the existing session lifetime; a successful Start begins the
2.5-second playback check rather than proving that sound reached the listener.

The direct takeover path is reserved for outputs without a known node failure.
Output observations retain an unlinked/error report (`-3`) across subsequent
suspension until that node runs, disappears, or is replaced (sink name and Pulse
index identify it). A grant for that failed output immediately parks streams
and rebuilds it, without spending the 2.5-second direct-path verification wait.
Ordinary suspension alone still permits direct startup. Lifecycle Streaming
and takeover verification both require a running output and active transport;
neither a successful Start command nor transport activity alone proves readiness.
Optional HFP remains one-shot. There are no unused generic recovery strategies
or a separate task scheduler; connection launch/join decisions stay in
`Lifecycle::advance`, and playback recovery stays in session advancement.

## Verification

Tests cover admission, background connections, bounded retries, late completion
across phases, discovery/A2DP ordering, optional HFP failure, cancellation,
replacement generations and codec targets, audio-server loss, and graph-confirmed
codec selection, callback/confirmation timeouts, bounded codec exhaustion,
staged link backoff, Busy waits on the final attempt, protocol-stage deadlines,
background exhaustion and cancellation during initial delay or Busy wait,
backoff cancellation and retry budgets surviving graph gaps. Output recovery
checks cover bounded verification, hard failures, release/server loss, paused
players, transient transport activity, and delayed admission when no speaker sink can park the stream. A release regression
covers stale profile callbacks and queued
resumes after handoff, speaker return, preference release, disconnect and Apple
reconnect. Additional regressions cover cancelling the entire Apple reconnect,
the Apple reconnect leaving the AirPods with the Apple device without a rejoin,
retiring callbacks and queued work in every recovery phase, and retaining the
speaker mute when a deferred claim starts during a tick. Existing handoff and
output recovery suites remain in force.
Hardware trials are still needed to establish connection speed and audio sync.

## XPS hardware trial — 2026-11-01

A short trial at 12:39–12:42 PST used the uncommitted `connection-lifecycle`
build on XPS (daemon SHA-256 prefix `ae106f146893`). Gram retained its installed
build, and iPhone Bluetooth stayed enabled. The trial exercised one case-to-ear
connection and one Gram-to-XPS playback takeover.

- Case-to-ear: one control connection attempt, without retry or setup failure.
  The first in-ear report was at 12:40:23.280; BlueZ reported active audio
  transport at 12:40:26.528, about 3.25 seconds later. The user reported that the
  iPhone connected first and XPS followed a few seconds later. The capture does
  not measure the iPhone connection time or first audible sample.
- Gram-to-XPS: XPS received Playing at 12:41:20.239 and performed one output
  rebuild. PipeWire Start completed at 12:41:21.631; only then did FleetPods send
  Play to resume the held player, about 1.39 seconds after the initial Playing
  report. There was no verification retry. The user described the result as
  “seems pretty good.” This is listening feedback, not a measured lip-sync offset.
- Before rollback, the trial daemon remained running with zero automatic service
  restarts, active audio transport and lifecycle state Streaming.

The previous XPS binary was restored after the trial; its service was confirmed
ready and streaming. Gram's installed binary was unchanged. This is limited
hardware evidence for these two paths, not validation of repeated switching,
suspend/resume, microphone behavior or failure recovery on both trial builds.
