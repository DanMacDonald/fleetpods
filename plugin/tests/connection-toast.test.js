const source = Deno.readTextFileSync(new URL('../ConnectionToast.js', import.meta.url)).replace(/^\.(?:pragma|import)[^\n]*\n/gm, '')
const Model = new Function(Deno.readTextFileSync(new URL('../Model.js', import.meta.url)) + '; return {parseStatus,routeRequesting,acquiringPlayback,playingOn,peerInfo}')()
const T = new Function('Model', source + '; return {initial,step,project,presentation,text,label,acquire,release,advance,preview,previewVolume,previewInvite,needsTick,reset,LIMIT_MS}')(Model)
const eq = (a, e, m) => { if (JSON.stringify(a) !== JSON.stringify(e)) throw Error(m + ': ' + JSON.stringify(a)) }

const idle = {connected: true, ownershipIntent: 'release', connectionLifecycle: {state: 'control_ready'}, modelName: 'AirPods Max 2', isHeadset: true, headset: {level: 93}}
const linking = {...idle, ownershipIntent: 'claim', connectionLifecycle: {state: 'linking'}}
const playing = {...linking, connectionLifecycle: {state: 'streaming'}, audioTransportActive: true}
const waiting = {...linking, connectionLifecycle: {state: 'routing', waiting_for: 'output_running'}}
const p = (s, now = 1000) => T.project(s, true, now), att = {attached: true}

eq(/[<>&\n]/.test(p({...linking, modelName: '<img src="https://example.invalid"> &lt;b&gt; --exec\n'}).name), false, 'Dynamic names cannot become native markup or entities')
eq([T.acquire('a', 1000), T.acquire('b', 1500)], [true, false], 'Only first panel owns publisher while lease is fresh')
T.release('b'); eq(T.acquire('b', 2000), false, 'Nonowner cannot release publisher')
eq(T.acquire('b', 3000), true, 'Live panel reclaims stale lease after hot reload')
T.release('b'); eq(T.acquire('a', 3100), true, 'Next monitor takes over after release'); T.release('a')

let s = T.step(T.initial(), p(idle), 1000); eq(s.visible, false, 'Background connection stays quiet')
s = T.step(s, p(linking), 2000); eq(s.visible, true, 'Playback attempt opens toast')
s = T.step(s, p({...linking, connectionLifecycle: {state: 'retrying'}}), 3000); eq(s.started, 2000, 'Retry keeps episode')
s = T.step(s, p(playing), 4000); eq([s.phase, s.visible], ['playing', true], 'Confirmed transport completes toast')
eq(T.step(s, p(playing), 5000).visible, false, 'Completion dismisses')
eq(T.step(T.initial(), p(playing), 1000).visible, false, 'Startup during playback stays quiet')
eq(T.step(T.initial(), p(waiting), 1000).visible, false, 'Initial paused route stays quiet')

const redeployRouting = {...linking, connectionLifecycle: {state: 'routing', waiting_for: 'stream_route'}, audioTransportActive: true}
s = T.step(T.initial(), p(redeployRouting), 1000); eq([s.visible, s.target], [false, 'AirPods Max 2'], 'QML startup with already-active transport stays quiet during transient routing')
eq(T.step(s, p(playing), 1200).visible, false, 'Transition from startup active transport into streaming stays quiet')
const redeployPreClaim = {...idle, ownershipIntent: 'none', connectionLifecycle: {state: 'control_ready'}, audioTransportActive: true}
s = T.step(T.initial(), p(redeployPreClaim), 2000); eq(s.visible, false, 'Pre-claim startup with active transport stays quiet')
s = T.step(s, p(redeployRouting), 2050); eq(s.visible, false, 'Subsequent transient routing while transport stays active remains quiet')
s = T.step(s, p(playing), 2100); eq(s.visible, false, 'Settling into streaming after daemon restart remains quiet')
s = T.step(T.step(s, T.project(playing, false, 3000), 3000), p(redeployRouting), 3500); eq(s.visible, false, 'Daemon reconnect with active transport stays quiet')
eq(T.step(s, p(playing), 3700).visible, false, 'Daemon reconnect settling into streaming stays quiet')

s = T.step(T.step(T.initial(), p(linking), 1000), p(linking), 2000, {dismissed: true})
eq(T.step(s, p(linking), 3000).visible, false, 'Dismissed attempt stays closed')
eq(T.step(T.step(s, p(playing), 4000), p(linking), 5000).visible, true, 'Next attempt can notify')
s = T.step(T.step(T.initial(), p(linking), 1000), p(linking), 35000)
eq([s.visible, T.step(s, p(linking), 36000).visible], [false, false], 'Stalled attempt expires without restarting')
eq(p({...playing, audioTransportActive: false}).phase === 'playing', false, 'Connected != playing')
eq([p({...idle, connected: false, lastAdvertisementMs: 1}, 400000).battery, p({...idle, isHeadset: false, left: {level: 70}, right: {level: 60}}).battery], [-1, 60], 'Battery freshness & min bud')

s = T.step(T.step(T.initial(), p(linking), 1000), T.project(linking, false, 2000), 2000)
eq([s.phase, T.step(s, T.project(linking, false, 5000), 5000).visible], ['offline', false], 'Daemon loss interrupts then dismisses')
s = T.step(T.step(T.initial(), p(linking), 1000), p(playing), 2000); eq(s.artworkStarted, null, 'Unattached playing waits for card')
s = T.step(s, p(playing), 2500, {episode: 1000, attached: true})
eq([s.artworkStarted, T.presentation(s, 2999, 1000).artworkProgress, T.presentation(s, 3500, 1000).artworkProgress], [2500, 0, 0.5], 'Unified artwork clock')
s = T.step(T.step(s, p(linking), 3600, att), p(playing), 3700, att)
eq([s.artworkStarted, T.step(s, p(playing), 4999, att).visible, T.step(s, p(playing), 5000, att).visible], [2500, true, false], 'Recovery keeps clock & final hold')
s = T.step(T.step(T.initial(), p(linking), 1000), p(playing), 2000, att, 0)
eq([T.presentation(s, 2000, 0).artworkProgress, T.step(s, p(playing), 3499, att, 0).visible, T.step(s, p(playing), 3500, att, 0).visible], [1, true, false], 'Reduced motion')
s = T.step(T.initial(), p(linking), 1000)
eq(T.step(s, p(linking), 2000, {episode: 500, failed: true, dismissed: true}).visible, true, 'Stale feedback ignored')
eq(T.step(s, p(linking), 2100, {episode: 1000, failed: true}).visible, false, 'Current failure closes')

s = T.step(T.step(T.initial(), p(idle), 1000), p(playing), 1100, att)
eq([s.visible, s.phase, T.step(s, p(playing), 3600, att).visible], [true, 'playing', false], 'Fast takeover notifies then dismisses')
s = T.step(T.step(T.initial(), p(idle), 1000), p(waiting), 1100, att); eq(s.visible, false, 'Brief audio that already finished into waiting stays quiet')
s = T.step(s, p(playing), 2000, att); eq([s.visible, s.phase], [true, 'playing'], 'Real playback after quiet waiting still notifies')
s = T.step(T.step(T.initial(), p(linking), 1000), p(waiting), 1200, att); eq([s.visible, T.text(s.input).detail], [true, 'Routing audio…'], 'Brief waiting gap during resume never says Waiting for audio')
eq(T.step(s, p(waiting), 2000, att).visible, false, 'Sustained waiting without playback closes quickly')
eq([T.step(T.step(s, p(waiting), 2000, att), p(playing), 2500, att).visible, T.step(T.step(s, p(waiting), 2000, att), p(playing), 2500, att).phase], [true, 'playing'], 'Later real playback still notifies after quiet waiting dismissal')
s = T.step(T.initial(), p(playing), 1000)
s = T.step(s, p({...waiting, audioTransportActive: true}), 2000); eq(s.visible, false, 'Video stopping into idle sink stays quiet')
s = T.step(s, p(waiting), 7000); eq([s.visible, s.target], [false, 'AirPods Max 2'], 'Idle A2DP transport suspend after video stops stays quiet and preserves target')
eq(T.step(s, p(playing), 12000).visible, false, 'Resuming playback on the same already-owning host stays quiet')
s = T.step(s, p(idle), 15000); eq(T.step(s, p(playing), 16000).visible, true, 'Takeover after losing ownership still notifies')
const silentUnclaimed = {...playing, ownershipIntent: 'none', nativeHandoff: {enabled: true, audio_active: false}}
const silentClaimed = {...playing, nativeHandoff: {enabled: true, audio_active: false}}
const audibleClaimed = {...playing, nativeHandoff: {enabled: true, audio_active: true}}
s = T.step(T.initial(), p(idle), 1000)
s = T.step(s, p(silentUnclaimed), 2000); eq([s.visible, s.target], [false, ''], 'Silent unclaimed autoplay stays quiet and does not claim target')
s = T.step(s, p(silentClaimed), 3000); eq([s.visible, s.target], [false, ''], 'Silent stream with audio_active=false stays quiet even under claim')
eq([T.step(s, p(audibleClaimed), 4000).visible, T.step(s, p(audibleClaimed), 4000).phase], [true, 'playing'], 'Subsequent audible playback still notifies')
s = T.step(T.step(T.initial(), p(audibleClaimed), 1000), p(waiting), 2000)
s = T.step(s, p(silentClaimed), 3000); eq([s.visible, s.target], [false, 'AirPods Max 2'], 'Silent autoplay or chirp while paused keeps target')
eq(T.step(s, p(audibleClaimed), 4000).visible, false, 'Resuming playback after silent autoplay on already-owned host stays quiet')
s = T.step(T.initial(), p(waiting), 1000); eq([s.visible, s.target], [false, 'AirPods Max 2'], 'Startup on paused route seeds target')
s = T.step(s, p({...linking, connectionLifecycle: {state: 'routing', waiting_for: 'stream_route'}}), 2000); eq(s.visible, false, 'Transient stream_route while already owning paused route stays quiet')
eq(T.step(s, p(audibleClaimed), 3000).visible, false, 'Playback after transient routing on already-owned host stays quiet')
const bg = {...idle, connected: false, ownershipIntent: 'none', wantOmarchySeat: false, connectionLifecycle: {state: 'availability', waiting_for: 'link_admission'}, fleet: {routing: {phase: 'waiting_admission', busy: true}}}
eq(T.step(T.step(T.initial(), p(idle), 1000), p(bg), 2000).visible, false, 'Background join stays quiet')
const adm = {...bg, ownershipIntent: 'claim', wantOmarchySeat: true}
s = T.step(T.initial(), p(adm), 1000); eq([s.visible, s.phase], [true, 'connecting'], 'Claim during admission starts toast')
eq(T.step(s, p(playing), 3000).started, 1000, 'Admission continues into playback')
eq(T.step(T.initial(), p({...adm, fleet: {routing: {phase: 'admitting', busy: true}}}), 1000).visible, false, 'Helper stays quiet')
eq(T.step(T.step(T.initial(), p(adm), 1000), p({...adm, fleet: {routing: {phase: 'failed', busy: false}}}), 2000).phase, 'failed', 'Admission failure shown')
eq(Model.parseStatus(JSON.stringify({schema_version: 1, want_omarchy_seat: true, connection_lifecycle: {state: 'streaming', waiting_for: ''}})).wantOmarchySeat, true, 'Status parse contract')

T.preview(2000); let shown = T.advance(p(idle), 2000, {}, 1000)
eq([shown.visible, shown.phase, shown.preview], [true, 'connecting', true], 'Preview starts')
eq(T.advance(p(idle), 5000, {}, 1000).phase, 'preparing', 'Preview advances')
T.advance(p(idle), 7500, {episode: shown.episode, attached: true}, 1000); T.advance(p(idle), 10000, {episode: shown.episode, attached: true}, 1000)
eq(T.advance(p(idle), 10250, {}, 1000).preview, false, 'Preview ends cleanly')
s = T.step(T.step(T.initial(), p(idle), 1000, {}, 1000, false), p(playing), 2000, {}, 1000, false)
eq([s.visible, T.step(s, p(playing), 3000, {}, 1000, true).visible, T.LIMIT_MS], [false, false, 30000], 'Disabled & limit')

T.reset()
const quiet = {...playing, ownershipIntent: 'release', volume: {percent: 74, adjustedMs: 0}}, turned = (percent, at) => ({...quiet, volume: {percent, adjustedMs: at}})
eq(T.advance(p(quiet, 50000), 50000, {}, 1000, true).visible, false, 'Unchanged volume stays quiet')
let v = T.advance(p(turned(50, 50100), 50100), 50100, {}, 1000, true); eq([v.visible, v.phase, v.volume, v.battery], [true, 'volume', 50, 93], 'Volume adjustment opens card')
eq(T.advance(p(turned(42, 51500), 53600), 53600, {episode: v.episode}, 1000, true).visible, false, 'Volume card expires')
eq(T.advance(p(turned(60, 54000), 54000), 54000, {}, 1000, false).visible, false, 'Volume change during DND stays hidden')
eq(T.advance(p(turned(60, 54000), 54500), 54500, {}, 1000, true).visible, false, 'Suppressed volume change does not pop up retroactively when DND ends')
T.previewVolume(55000); T.previewInvite(55000); T.preview(55000)
eq(T.advance(p(quiet, 55000), 55000, {}, 1000, false).visible, false, 'Previews queued during DND stay hidden')
eq(T.advance(p(quiet, 55500), 55500, {}, 1000, true).visible, false, 'Dropped DND previews do not pop up when DND ends')

const reclaimed = {...idle, ownershipIntent: 'claim', audioOwner: {holder: 'remote', playing: true}, remoteSourceAddress: 'F0:2F:4B:14:DE:29', devices: {'F0:2F:4B:14:DE:29': {label: 'MacBook Pro', kind: 'apple'}}}
s = T.step(T.step(T.initial(), p(linking), 1000), p(reclaimed), 2000)
eq([s.phase, T.text(s.input).detail], ['cancelled', 'MacBook Pro took them back'], 'Reclaim names playing peer')
eq(T.text(p({...reclaimed, devices: {}})).detail, 'Audio connection cancelled', 'Unknown peer not named')

T.reset(); eq(T.needsTick(), false, 'Idle toast needs no periodic polling')
const invFor = (id) => ({...idle, fleet: {phase: 'incoming', id, peer_name: 'omarchy-xps'}})
let inv = T.advance(T.project(invFor('inv-1'), true, 60000, false), 60000, {}, 1000, true)
eq([inv.visible, inv.phase, inv.text.detail, inv.execArgv, T.needsTick()], [true, 'invite', 'omarchy-xps is inviting you to join their fleet', undefined, true], 'Closed panel shows invite notification without dead freedesktop fields')
eq(T.advance(T.project(invFor('inv-1'), true, 61000, true), 61000, {episode: inv.episode}, 1000, true).visible, false, 'Opening panel closes invite notification')
eq(T.advance(T.project(invFor('inv-1'), true, 62000, false), 62000, {}, 1000, true).visible, false, 'Closing panel does not re-notify same invite')
eq(T.advance(T.project(invFor('inv-2'), true, 63000, false), 63000, {}, 1000, true).visible, true, 'New invite notifies again')
eq(T.advance(T.project(invFor('inv-2'), true, 63500, false), 63500, {}, 1000, false).visible, false, 'Disabling notifications or enabling DND hides active invite')
eq(T.advance(T.project(invFor('inv-3'), true, 64000, false), 64000, {}, 1000, false).visible, false, 'New invite stays hidden while notifications disabled or DND active')
eq(T.advance(T.project(invFor('inv-3'), true, 64500, false), 64500, {}, 1000, true).visible, false, 'Suppressed invite does not pop up retroactively when re-enabled')
eq(T.advance(T.project(invFor('inv-4'), true, 65000, false), 65000, {}, 1000, true).visible, true, 'Subsequent invite notifies once re-enabled')
console.log('Connection toast checks passed')
