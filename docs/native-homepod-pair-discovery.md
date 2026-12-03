# Native HomePod stereo discovery

## Scope

AirPlay 2 playback and native HomePod stereo discovery are separate problems.
This change does not modify PCM channel mapping, encoding, PTP, RTP or the
synchronized audio pump. A native pair receives the existing full stereo stream
on both connections; HomePod owns its channel configuration.

## Evidence and limits

- A matching explicit tight-sync UUID (TSID) on exactly two distinct physical
  HomePods remains the automatic route. Conflicting routes and more than two
  claimants are not accepted as a stereo pair. Empty, nil, malformed and
  compound TSIDs do not establish native stereo. Contradictory duplicate TXT
  keys or malformed TSIDs on alternate live routes also block grouping.
  Conflicting gid/pgid variants retain all recognizable roots so a third
  physical receiver cannot disappear from the ambiguity check.
- Compound `gid`, parent-group membership, discoverable-leader flags and an
  output group of two devices do not by themselves prove native stereo. A
  temporary multiroom group can advertise the same shape. Do not invent a
  TSID, infer stereo from device names, or derive channel roles from the leader.
- For devices with no explicit TSID, a bounded read-only RTSP GET /info
  using a compatible AirPlay User-Agent provides current group observations.
  This requires no HAP credentials, pairing, playback setup, or Python.
  Hardware identity and model must match the discovered route. Original mDNS
  data remains unchanged. Timeout, invalid identity or expired observations
  prevent a local candidate; a third device's raw group claim still counts,
  even when a successful direct observation replaces that device's group fields.
  This conservative check may delay grouping until contradictory advertisements
  disappear; it never uses the old root as positive evidence of membership.
- A matching compound group with one leader and one follower is only a
  *possible* Home pair. The native Windows UI requests confirmation that the
  user already has a functioning stereo pair in Apple Home. It does not create
  a group or change Apple Home settings. The confirmation is stored locally
  against the two physical receiver identities and leading group component.
  A rotating secondary group component does not require confirmation again.
  The UI labels this fallback "Locally confirmed Home pair".
- If the live topology no longer matches, the local card is not usable.
  Confirmation cannot distinguish a later, identically advertised multiroom
  group of the same two receivers; forget the local confirmation when unlinking
  a Home pair. The group settings also provide a Forget local pairs action
that works even when the previous pair is no longer visible. A complete
automatic solution requires additional trustworthy
  native cluster/Home metadata that is not available in these observations.

## Playback

The grouping toggle is saved locally and defaults to enabled. While disabled,
periodic /info polling for group candidates is skipped. An ordinary stream
start or Stop invalidates an in-flight optional background probe so that a
slow HomePod does not hold the streaming-operation lock until its timeout.
Optional probes also skip pending standby/resume sessions. Forced validation
before local pair playback and resume remains unchanged. When an explicit
TSID was only observed through /info and the cached observation has expired,
a restart can refresh the observations and retry the exact original binding.
A changed TSID or different physical member is still rejected. Confirming a pair
does not start playback; select the new card and use the existing Send action.
An active or selected individual remains visible until explicitly switched.
The group is revalidated against live identities and routes at start.
Descriptor construction checks the bound physical identity, current route and
endpoint uniqueness again; no group connection uses an IP-only descriptor
lookup. A third group claim sharing the leading UUID also blocks the fallback.
Network topology changes invalidate in-flight /info observations.
The RTSP reader rejects non-200, ambiguous framing, oversized and truncated
responses. Delayed individual-volume events carry the original session
generation and physical receiver identity, so a stale slider cannot change
a replacement group's volume. Session generation checks are performed after
acquiring the operation lock and before replacing a pending resume or a
recovered stream. Starting a group or changing latency advances the session
generation only if the originally observed generation is still current.
Adding an individual receiver also checks for a pending standby resume
before advancing the generation. Removing the final output does not cancel
a newer queued command. Stop cancels queued master-volume changes. The native Cancel action keeps the UI
busy until in-flight preparation and cleanup finish. UI group starts carry the
selected physical member identities as well as the expected pair ID; a stale
card cannot silently switch to different speakers with the same advertised ID.
Local confirmations get a fresh /info check before an idle start, including
after cached metadata expires. Switching directly from an active session to
a local pair requires Stop first. The
existing two-receiver synchronized playback path is used. A retained card
for a disappearing active group permits Stop, not a stale new start.
Standby resume, latency renegotiation and transport recovery preserve the
original physical group binding, resolve current routes and reject changed
pair identities. The native UI tracks the actual endpoints returned by the
engine. Native automatic reconnect policy is unchanged. The selected local
pair is retained but unavailable during missing or expired observations,
rather than being silently replaced by a single receiver. Idle master-volume
changes are persisted atomically for both physical receivers and the pair;
active group volume persistence uses the original binding, not a possibly
reassigned IP address. Idle volume and pair-selection writes also verify
both expected physical identities before changing stored preferences.
The native UI remembers the last explicitly selected stereo pair using its
pair ID and both physical member IDs. At startup it restores selection only
when a complete matching card is found in the initial discovery window;
it never starts playback or falls back to one member. Saving a single
receiver or explicitly disconnecting clears the saved pair selection.
Forgetting a local confirmation also clears its saved selection.
The legacy Tauri interface does not expose local confirmation.

## Manual acceptance checks (not executed by this change)

1. Verify native Apple Home stereo (one destination and correct L/R).
2. Open the Speakers tab with grouping enabled. Explicit pairs should group
   automatically; a plausible no-TSID group requires confirmation.
3. Confirm an existing pair, play from the single card, check L/R and audible
   timing. Restart AirSend and verify the saved confirmation.
4. Stop, change receiver IP or the secondary group identifier, rescan, and
   check that the correct physical members are selected.
5. Check single speakers, a missing member, a third grouped receiver, a
   temporary two-device multiroom group, a failed /info request, and the
   Forget action. None should silently create an unconfirmed stereo pair.
6. With a locally confirmed pair selected, disconnect one member and wait
   until the retained pair is unavailable. Use Forget on that card or Forget
   local pairs in settings; the retained row and selection should disappear
   even if the engine's discovery snapshot is unchanged or its next read fails.
   The master volume slider and its mute shortcut must both be disabled when
   a retained pair is unavailable or playback awaits Resume. Check that selecting
   a native pair uses a live HomePod AirPlay 2 route, not a secondary service
   that merely inherited its pair ID.
7. Verify standby/resume and Stop when discovery changes during playback.
   A queued Resume must not resume a replacement session that has since
   entered standby.
8. Verify mouse-wheel scrolling over empty areas, speaker cards and buttons,
   high-resolution wheels and open group-selection dropdowns. Repeated
   unchanged discovery notifications should not recreate the list or interrupt
   scrolling. Check a discovery refresh overlapping Connect/Stop and a
   successful Resume whose follow-up status request is interrupted.

Do not publish real device identifiers, names, local addresses, credentials,
or raw diagnostic captures. Regression fixtures use synthetic data.

## Self-hosted Windows preflight

For local dependency inventory, run `powershell -NoProfile -File scripts/check-self-hosted-windows.ps1 -Full` from the checkout. Omit `-Full` for the native-only toolchain check. The script emits only fixed component names and status, and never installs a missing toolchain, SDK or application. It is not a build or a complete dependency/cache check.

Do not route these public-repository workflows to a personal machine without first securing the runner's execution environment. GitHub Actions emits the runner and machine names during its own Set up job step, before workflow steps can mask them. A neutral, isolated Windows environment with a non-personal account and paths, or private CI with controlled log/artifact access, is necessary for the privacy requirement. Public PRs must not automatically execute on a persistent personal runner. Keep the existing hosted workflow configuration unchanged until a safe execution environment is verified. Missing prerequisites are reported for manual provisioning, not installed by CI.

The owner has accepted GitHub's built-in runner and computer-name output, but not personal paths. The branch-specific self-hosted validation workflow is deliberately limited to the trusted working branch, with no pull-request trigger, no toolchain installer and no raw compiler logs or artifact upload. It masks common local paths before checkout, checks installed prerequisites, executes core/engine regression tests and builds the native application. Project dependency restore is allowed as part of compilation; missing SDKs or system tools stop the run. The runner's own setup/diagnostic output is outside the workflow's control. Keep runner diagnostic mode disabled. A completed build is not yet a distributable artifact: its binary contents need a separate privacy check before publication.

## Portable test package

The branch validation build uses `-p:PortablePreview=true`. The native executable and Rust engine use a distinct portable configuration, with settings, local mute recovery journal and logs stored in the adjacent writable `data` folder. No installed settings are copied or migrated. The preview holds an exclusive lock in that folder, and the window/tray display AirSend Portable Preview. No installer or registry registration is performed. Quit the installed AirSend from the tray before transmitting with the preview: shared audio endpoints and receivers cannot be isolated by configuration directories alone. Remove the extracted folder to uninstall the preview. The self-hosted job refuses to publish a package containing a detected private build-machine path; raw logs remain suppressed.

## Disconnect / Stop regression

A locally confirmed pair is now represented independently from the live route snapshot. Existing boolean confirmation keys are read directly and validated against their encoded physical identities. Unverified cards remain visible after disconnect, loss of observations, or restart, and do not conceal individual speakers or provide stale endpoints for playback. Forget removes the stored card. Manual Scan restarts idle DNS-SD browsing and forces a read-only HomePod metadata probe; an older discovery pump cannot change the replacement cache. Stop immediately clears playback state and requests a fresh pair observation. An unavailable selected pair offers Recheck rather than a green disabled Send button. Recheck never starts playback or substitutes different receivers. Existing live membership requirements are unchanged.
