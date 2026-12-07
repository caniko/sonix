# Sonix

<!-- simit:badges:start -->

![CI](https://img.shields.io/badge/CI-managed-2088ff) [![crates.io](https://img.shields.io/badge/crates.io-publishable-f46623)](https://crates.io/crates/nexus-audio-processing) ![artifacts](https://img.shields.io/badge/artifacts-configured-2ea44f)

<!-- simit:badges:end -->

Use the `sonix` package and module directly for reusable external-input audio
processing; the GoXLR router composes the same module. Sonix enables noise
suppression and echo cancellation when its configured capture input is
connected, and idles and fails open when it disappears. Independent capture and
render channel layouts let mono laptop mics use stereo render references while
external mics keep their native layouts.

On atlas, `goxlr-nexus` coordinates GoXLR, the JDS Labs Element DAC, PipeWire,
and OBS. GoXLR stays the mixer and effects source; the DAC stays the listening
output. The router discovers the live PipeWire graph, checks GoXLR Utility
status, sets defaults, and links the GoXLR stream mix to the JDS sink.

## Commands

```sh
goxlr-nexus discover
goxlr-nexus discover --json
goxlr-nexus adopt
goxlr-nexus adopt --json
goxlr-nexus plan --json
goxlr-nexus doctor
goxlr-nexus status
goxlr-nexus apply --dry-run
goxlr-nexus apply
goxlr-nexus profile stream
goxlr-nexus profile desktop
goxlr-nexus obs sync --dry-run
goxlr-nexus obs sync
goxlr-nexus processing status
goxlr-nexus processing noise on
goxlr-nexus processing echo on
goxlr-nexus processing noise off
goxlr-nexus processing echo off
goxlr-nexus processing reset
```

## Pkl configuration

`goxlr-nexus` loads Pkl via the native `pklr` crate in precedence order:
`--config`, `SONIX_GOXLR_CONFIG`, then
`${XDG_CONFIG_HOME}/sonix/goxlr-config.pkl` (or
`~/.config/sonix/goxlr-config.pkl` when `XDG_CONFIG_HOME` is unset). If the
selected file is missing, it falls back to defaults. See
[`config.example.pkl`](config.example.pkl) for a complete starting point. The
NixOS and Home Manager modules generate the same Pkl format directly.

`discover` gives people and tools a read-only view of the PipeWire graph,
current defaults, GoXLR status, and OBS input/device catalog. `--json` emits
versioned `sonix.goxlr.observation/v1` (schema checked in at
`schemas/observation-v1.schema.json`): input for a future resolver, not
hand-edited config.

`adopt` reads the live graph, matches PipeWire nodes by label, sets the mixer
serial only when `goxlr-client` status reports exactly one mixer and it is
`Full`, and prints a reviewable (potentially partial) Home Manager fragment
alongside diagnostics for any missing or ambiguous matches without writing
configuration. `adopt --json` emits the versioned `sonix.goxlr.adopt/v1` report
(checked-in schema at `schemas/adopt-v1.schema.json`; note that the schema
currently expects `producer.name: "sonix-goxlr"` while `adopt` emits
`"goxlr-nexus"`).

The read-only `plan --json` evaluates current defaults, the GoXLR/fallback
path, PipeWire links, and, when enabled, OBS source create/update mutations
(note that `plan --json` omits the retired `GoXLR Desktop Mix` input deletion
that `obs sync` performs). `apply` executes
only the audio-routing operations, while `obs sync` executes OBS changes. The
versioned `sonix.goxlr.plan/v2` document (checked-in schema at
`schemas/plan-v2.schema.json`, which likewise expects `producer.name:
"sonix-goxlr"` while `plan` emits `"goxlr-nexus"`) sets `requiresApply`
whenever the plan lists at least one operation (OBS planning proposes setting
existing input settings even when they already match, so `requiresApply` is not
a pure convergence signal when OBS is enabled).

`follow` coalesces PipeWire events, resyncs periodically, applies only observed
deltas, and verifies the graph on its next observation. Use `--observe-only`
as a canary that leaves audio routing unchanged (runtime status publishing and
enabled telemetry still run). Its watcher caches stable GoXLR device status in
an `Arc`-backed cache, refreshing on periodic resync/retry and—in active mode
only, when the two configured GoXLR endpoints transition between both present
and not both present (observe-only mode skips this invalidation branch)—rather
than launching a status probe for every sink/source or card event.

The Home Manager module owns the card profile and GoXLR daemon. The UCM
SplitPCM split stays enabled: only then does GoXLR expose `HiFi` and the
`HiFi__*` nodes routing needs. With the split on, WirePlumber 0.5.16+ builds
split loopbacks during device activation and deadlocks the session manager.
When `goxlrCard` is configured, Home Manager installs a WirePlumber rule that
pins a single-PCM verb (`activationProfile`, default `Direct`). Once the
session manager is up, the controller transitions from `off` to `goxlrProfile`.
On stop, the unit makes a best-effort attempt (ignoring profile-change command
failures) to restore `activationProfile` for the next boot to avoid the known
SplitPCM activation deadlock. `doctor` warns if a rule disables the split.

The module supervises the long-lived USB session as `goxlr-daemon.service` and
shadows the package's XDG autostart entry. Otherwise, a deploy leaves the old
daemon holding the IPC socket; the new instance fails with "already running",
`goxlr-client` hangs on the stale process, and `follow` idles without device
status. Outside `--observe-only`, when both configured GoXLR endpoints are
present and a nonblank serial is configured, `follow` exits non-zero if the
daemon stays unhealthy past its retry budget. Unplugged devices still use the
normal fallback; observe-only mode does not mutate routing or exit on the
daemon retry budget.

If the daemon loses the device, it stays `active`, holds the IPC socket, and
hangs `goxlr-client`; `Restart=` never fires. After a two-minute boot delay, a
30 s health timer probes the configured device while GoXLR is present (a no-op
when the configured serial is null/unset), restarting a wedged daemon at most
once per five minutes. `daemon-check` validates the configured serial and device
type, not just client exit status. The probe is hard-bounded even when clients
ignore SIGTERM. The controller is `WantedBy=` that daemon unit, so it comes
back when the daemon returns.

`cargo test -p sonix` and `nix flake check` cover daemon-check status cases,
follow failure accounting, real module evaluation, and the packaged watchdog
without audio hardware. The separate `goxlr-systemd-vm` package tests service
recovery under real systemd in KVM-enabled CI with a mocked GoXLR; it doesn't
certify USB hardware stability or Chromium microphone permissions.

When OBS integration is enabled, `obs sync` uses obs-websocket v5 to create or
update dedicated GoXLR audio sources in the active OBS scene (falling back to
the first scene), removes the retired `GoXLR Desktop Mix` input if present and
not explicitly configured, and leaves global Desktop Audio and Mic/Aux devices
untouched. "GoXLR Mic" uses `default` to track `follow`'s selected source:
processed when healthy, raw otherwise. When OBS integration is enabled,
`doctor` checks the websocket handshake, that each configured input exists, and
that each explicit device exists in PipeWire (for `default`, it compares against
the selected source name); two sources on one device fail as doubled audio.

## Embedded microphone processing

When enabled, the GoXLR Nexus process also publishes a PipeWire virtual mic at
the configured sample rates and channel counts. It uses
`nexus-audio-processing` for Sonora's current WebRTC noise suppression and AEC3,
feeding the monitor of `profile.defaultSink` to AEC before processing the
configured GoXLR capture source. Top-level Sonix settings control both stages;
state persists separately in the XDG state directory:

```sh
goxlr-nexus processing noise on
goxlr-nexus processing echo on
goxlr-nexus processing status --json
```

When GoXLR status is usable, reconciliation attempts the full routing plan:
Sonix selects the processed source when the control socket reports a running,
healthy, active processor and the reported virtual node exists in PipeWire (it
does not compare reported capture/render targets against config), and otherwise
selects the configured raw GoXLR mic. When GoXLR status is unusable (for
example, unplugged or a wedged daemon even while both endpoints remain present),
reconciliation can only change the default sink, and only if a configured output
is available. Separately, `follow` makes a best-effort fail-open attempt to
restore the configured raw GoXLR mic if present when an endpoint disappears
while the processor is running, as do shutdown and service failure hooks
(skipping the write and leaving the default to WirePlumber if the raw source is
absent).

The processor writes state atomically under an advisory lock to
`$XDG_STATE_HOME/sonix/processing-v1.json` (or
`$HOME/.local/state/sonix/processing-v1.json`). Control IPC uses
`$XDG_RUNTIME_DIR/sonix/processing.sock`, created with user-only permissions.
Both environment directories must be absolute; there's no shared `/tmp`
fallback.

## FX telemetry for crackling/distortion

Local-only diagnostics, off by default, for audio issues cleared by toggling
the physical GoXLR FX button (such as crackling or distortion):

```sh
# Nix: programs.sonix.goxlr.telemetry.enable = true
# Pkl: telemetry = new { enable = true }
```

`follow` targets one-second samples of GoXLR FX/button state and Sonix
health/counters, refreshing defaults and PipeWire presence/node-and-link counts
every 5 samples (about 5 s). It writes `sample` on state changes (with a
heartbeat after 60 samples without a written sample, about 60 s), `fxTransition`
on FX enable/button changes observed between samples, and `topology` when
defaults, PipeWire presence, or node/link counts change, to
`$XDG_STATE_HOME/sonix/telemetry/telemetry.jsonl`
(falling back to `$HOME/.local/state/sonix/telemetry/telemetry.jsonl`; 2×16 MiB
rotation, 0600 files). Serials, profile/preset names, and USB topology are
redacted from the structured GoXLR summary (probe error strings are not redacted
and may include `goxlr-client` stderr). Telemetry records no audio and
sends nothing off-host. Compare the distorted state with the state after a
manual FX cycle; telemetry never toggles FX.

## Declarative GoXLR Utility artifacts

The `goxlr-config` companion binary and `homeModules.goxlr-utility` module
preserve Utility-owned files losslessly as opaque files verified by SHA-256:
native settings, profiles, presets, samples, and icons.

```nix
inputs.goxlr-nexus.homeModules.goxlr-utility

programs.goxlr-utility = {
  enable = true;
  applyOnActivation = true;
  settingsFile = ./goxlr/settings.json;
  profileFiles = { "HiFi.goxlr" = ./goxlr/profiles/HiFi.goxlr; };
  micProfileFiles = { "Default.goxlrMicProfile" = ./goxlr/mic-profiles/Default.goxlrMicProfile; };
  presetFiles = { "Broadcast.preset" = ./goxlr/presets/Broadcast.preset; };
};
```

`goxlr-config plan` is read-only; only `apply` and `reconcile --apply` mutate
files. Each write is staged atomically, then hash-verified. The versioned
manifest describes source and target paths, while Utility file contents are
copied opaquely without interpreting their internal fields. Machine contracts
are checked in under `schemas/config-*-v1.schema.json`.

## Publishing

Validate and publish the workspace's reusable library before the application:
uploaded `sonix` package metadata depends on `nexus-audio-processing` from
crates.io.

```sh
cargo publish -p nexus-audio-processing --dry-run
cargo publish -p nexus-audio-processing
# wait for the registry index to expose version 0.1.0
cargo publish -p sonix --dry-run
cargo publish -p sonix
```

The library dry-run is locally verifiable; the application dry-run cannot pass
until the uploaded library version propagates through the configured registry.
