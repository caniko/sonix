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

`goxlr-nexus` loads Pkl via the native `pklr` crate from
`${XDG_CONFIG_HOME}/goxlr-nexus/config.pkl`, or
`~/.config/goxlr-nexus/config.pkl` when `XDG_CONFIG_HOME` is unset. Override it
with `--config` or `GOXLR_NEXUS_CONFIG`; see
[`config.example.pkl`](config.example.pkl) for a complete starting point. The
NixOS and Home Manager modules generate the same Pkl format directly. Existing
default-path `config.toml` files are rejected with a migration message rather
than ignored.

`discover` gives people and tools a read-only view of the PipeWire graph,
current defaults, GoXLR status, and OBS input/device catalog. `--json` emits
versioned `goxlr-nexus.observation/v1` (schema checked in at
`schemas/observation-v1.schema.json`): input for a future resolver, not
hand-edited config.

`adopt` reads the live graph and prints a reviewable Home Manager fragment when
product labels identify exactly one desk DAC, dock, GoXLR source, and mixer. It
reports missing or ambiguous matches as diagnostics and never writes
configuration. `adopt --json` emits the versioned `goxlr-nexus.adopt/v1` report
(`schemas/adopt-v1.schema.json`).

The read-only `plan --json` evaluates current defaults, the GoXLR/fallback
path, PipeWire links, and, when enabled, OBS source mutations. Only `apply`
executes the proposed mutations. The versioned `goxlr-nexus.plan/v2` document
(`schemas/plan-v2.schema.json`) reports `requiresApply` as false once the live
graph has converged.

`follow` coalesces PipeWire events, resyncs periodically, applies only observed
deltas, and verifies the graph on its next observation. Use `--observe-only`
as a non-mutating canary. Its watcher caches stable GoXLR device status in an
`Arc`-backed cache, refreshing on mixer/card changes and periodic resyncs
instead of launching a status probe for every sink/source event.

The Home Manager module owns the card profile and GoXLR daemon. The UCM
SplitPCM split stays enabled: only then does GoXLR expose `HiFi` and the
`HiFi__*` nodes routing needs. With the split on, WirePlumber 0.5.16+ builds
split loopbacks during device activation and deadlocks the session manager. A
WirePlumber rule pins a single-PCM verb (`activationProfile`, default `Direct`).
Once the session manager is up, the controller transitions from `off` to
`goxlrProfile`. On stop, it restores the activation verb so that is the profile
persisted for the next boot and cannot deadlock. `doctor` warns if a rule
disables the split.

The module supervises the long-lived USB session as `goxlr-daemon.service` and
shadows the package's XDG autostart entry. Otherwise, a deploy leaves the old
daemon holding the IPC socket; the new instance fails with "already running",
`goxlr-client` hangs on the stale process, and `follow` idles without device
status. If GoXLR endpoints are present but the daemon stays unhealthy, `follow`
exits non-zero after exhausting retries. Unplugged devices still use the
normal fallback; observe-only mode doesn't restart routing.

If the daemon loses the device, it stays `active`, holds the IPC socket, and
hangs `goxlr-client`; `Restart=` never fires. A 30 s health timer probes the
configured device while GoXLR is present, restarting a wedged daemon at most
once per five minutes. `daemon-check` validates the configured serial and device
type, not just client exit status. The probe is hard-bounded even when clients
ignore SIGTERM. The controller is `WantedBy=` that daemon unit, so it comes
back when the daemon returns.

`cargo test -p sonix` and `nix flake check` cover daemon-check status cases,
follow failure accounting, real module evaluation, and the packaged watchdog
without audio hardware. The separate `goxlr-systemd-vm` package tests service
recovery under real systemd in KVM-enabled CI with a mocked GoXLR; it doesn't
certify USB hardware stability or Chromium microphone permissions.

`obs sync` uses obs-websocket v5 to create or update dedicated GoXLR audio
sources in the active OBS scene, leaving global Desktop Audio and Mic/Aux
devices untouched. "GoXLR Mic" uses `default` to track `follow`'s selected
source: processed when healthy, raw otherwise. `doctor` checks the websocket
handshake, that each configured input exists, and that its device exists in
PipeWire; two sources on one device fail as doubled audio.

## Embedded microphone processing

When enabled, the GoXLR Nexus process also publishes a PipeWire virtual mic at
the configured sample rates and channel counts. It uses
`nexus-audio-processing` for Sonora's current WebRTC noise suppression and AEC3,
feeding the render monitor to AEC before processing GoXLR capture. Top-level
Sonix settings control both stages; state persists separately in the XDG state
directory:

```sh
goxlr-nexus processing noise on
goxlr-nexus processing echo on
goxlr-nexus processing status --json
```

Routing selects the processed source only if the embedded runtime is healthy,
its virtual node is present, and its capture/render targets match the
configured GoXLR nodes. Runtime, PipeWire endpoint, or DSP failures trigger
fallback to the configured raw GoXLR mic, as do shutdown and service failure.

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

`follow` samples GoXLR FX/button state and Sonix health/counters once per
second, plus defaults and PipeWire presence every 5 s. It writes `sample` on
state changes (with a heartbeat every 60 s), `fxTransition` on every FX
enable/button change, and `topology` when defaults or PipeWire presence change,
to `$XDG_STATE_HOME/sonix/telemetry/telemetry.jsonl` (2×16 MiB rotation, 0600
files). Serials, profile/preset names, and USB topology are redacted. Telemetry
records no audio and sends nothing off-host. Compare the distorted state with
the state after a manual FX cycle; telemetry never toggles FX.

## Declarative GoXLR Utility artifacts

The `goxlr-config` companion binary and `homeModules.goxlr-utility` module
preserve Utility-owned files losslessly as content-addressed artifacts: native
settings, profiles, presets, samples, and icons.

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
files. Each write is staged atomically, then hash-verified. The manifest stays
opaque so new Utility fields remain reproducible before a typed schema exists.
Machine contracts are checked in under `schemas/config-*-v1.schema.json`.

## Publishing

Validate and publish the workspace's reusable library before the application:
uploaded `goxlr-nexus` metadata depends on `nexus-audio-processing` from
crates.io.

```sh
cargo publish -p nexus-audio-processing --dry-run
cargo publish -p nexus-audio-processing
# wait for the registry index to expose version 0.1.0
cargo publish -p goxlr-nexus --dry-run
cargo publish -p goxlr-nexus
```

The library dry-run is locally verifiable; the application dry-run cannot pass
until the uploaded library version propagates through the configured registry.
