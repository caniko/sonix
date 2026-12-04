use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use clap::{Args, Parser, Subcommand, ValueEnum};
use nexus_audio_processing::{
    ControlClient, ProcessingRuntime, ProcessingRuntimeShutdown, RuntimeError, StateStore,
    StreamFormat, default_control_socket, default_state_path, offline_status,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::time::Instant;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};
use zeroize::Zeroizing;

mod observation;
mod processing;
mod telemetry;
use observation::{
    Facts, GoxlrFacts, ObsFacts, Observation, PipewireFacts, PipewireNode, Producer, SCHEMA,
    SourceStatus, facts_digest,
};
use processing::{
    ProcessingCommand, ProcessingSettings, processing_command, processing_runtime_config,
    restore_raw_microphone,
};
use telemetry::{TelemetryCollector, TelemetrySettings};

const GOXLR_SYSTEM: &str = "alsa_output.usb-TC-Helicon_GoXLR-00.HiFi__Speaker__sink";
const GOXLR_CHAT: &str = "alsa_output.usb-TC-Helicon_GoXLR-00.HiFi__Headphones__sink";
const GOXLR_GAME: &str = "alsa_output.usb-TC-Helicon_GoXLR-00.HiFi__Line1__sink";
const GOXLR_MUSIC: &str = "alsa_output.usb-TC-Helicon_GoXLR-00.HiFi__Line2__sink";
const GOXLR_SAMPLE: &str = "alsa_output.usb-TC-Helicon_GoXLR-00.HiFi__Line3__sink";
const GOXLR_CHAT_MIC: &str = "alsa_input.usb-TC-Helicon_GoXLR-00.HiFi__Headset__source";
const GOXLR_STREAM_MIX: &str = "alsa_input.usb-TC-Helicon_GoXLR-00.HiFi__Line4__source";
const GOXLR_SAMPLER: &str = "alsa_input.usb-TC-Helicon_GoXLR-00.HiFi__Line5__source";
/// OBS PulseAudio device id that follows the server's default source.
const OBS_DEFAULT_DEVICE: &str = "default";
/// Sources earlier defaults created that `obs sync` now removes.
const RETIRED_OBS_SOURCES: &[&str] = &["GoXLR Desktop Mix"];
const GOXLR_ALSA_CARD_PREFIX: &str = "alsa_card.usb-TC-Helicon_GoXLR";
const OBS_IO_TIMEOUT: Duration = Duration::from_secs(5);
const OBS_INPUT_KIND: &str = "pulse_input_capture";
const PLAN_SCHEMA: &str = "sonix.goxlr.plan/v2";
const ADOPT_SCHEMA: &str = "sonix.goxlr.adopt/v1";

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[arg(long)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: CommandKind,
}

#[derive(Subcommand)]
enum CommandKind {
    Discover {
        #[arg(long)]
        json: bool,
    },
    /// Suggest a reviewable config from uniquely identified live devices.
    Adopt {
        #[arg(long)]
        json: bool,
    },
    Doctor,
    /// Read-only check that the daemon can report a full GoXLR.
    DaemonCheck,
    /// Compute a read-only reconciliation plan from the live graph.
    Plan {
        #[arg(long)]
        json: bool,
    },
    Status {
        #[arg(long)]
        json: bool,
    },
    Apply(ApplyArgs),
    Follow {
        #[arg(long)]
        observe_only: bool,
    },
    Profile {
        profile: Profile,
        #[arg(long)]
        dry_run: bool,
    },
    Obs {
        #[command(subcommand)]
        command: ObsCommand,
    },
    /// Toggle and inspect the optional microphone processor.
    Processing {
        #[command(subcommand)]
        command: ProcessingCommand,
    },
}

#[derive(Args)]
struct ApplyArgs {
    #[arg(long)]
    dry_run: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum Profile {
    Stream,
    Desktop,
    Off,
}

#[derive(Subcommand)]
enum ObsCommand {
    Sync {
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct Config {
    jds_sink: Option<String>,
    fallback_sink: Option<String>,
    thinkpad_sink: Option<String>,
    output_sinks: Vec<String>,
    goxlr_serial: Option<String>,
    max_monitor_sink_volume: Option<f64>,
    observe_only: bool,
    profile: ProfileConfig,
    obs: ObsConfig,
    processing: ProcessingSettings,
    telemetry: TelemetrySettings,
}

impl Config {
    fn validate(&self) -> Result<()> {
        if self.profile.default_sink.trim().is_empty()
            || self.profile.default_source.trim().is_empty()
            || self.profile.monitor_source.trim().is_empty()
        {
            bail!("profile sink and source names must not be empty");
        }
        if self.profile.default_sink == "default" || self.profile.default_source == "default" {
            bail!("GoXLR Nexus requires concrete profile sink and source node names");
        }
        if self.output_sinks.iter().any(|sink| sink.trim().is_empty()) {
            bail!("outputSinks must not contain empty node names");
        }
        let unique = self
            .output_sinks
            .iter()
            .collect::<std::collections::BTreeSet<_>>();
        if unique.len() != self.output_sinks.len() {
            bail!("outputSinks must not contain duplicates");
        }
        if self
            .max_monitor_sink_volume
            .is_some_and(|value| !value.is_finite() || !(0.0..=1.0).contains(&value))
        {
            bail!("maxMonitorSinkVolume must be finite and between 0 and 1");
        }
        if self.processing.source_name.trim().is_empty()
            || self.processing.source_description.trim().is_empty()
        {
            bail!("processing sourceName and sourceDescription must not be empty");
        }
        StreamFormat::new(
            self.profile.capture_sample_rate,
            self.profile.capture_channels,
        )
        .map_err(|error| anyhow!("invalid capture format: {error}"))?;
        StreamFormat::new(
            self.profile.render_sample_rate,
            self.profile.render_channels,
        )
        .map_err(|error| anyhow!("invalid render format: {error}"))?;
        if self.obs.enable && self.obs.host.trim().is_empty() {
            bail!("OBS host must not be empty when OBS integration is enabled");
        }
        let mut source_names = std::collections::BTreeSet::new();
        for source in &self.obs.sources {
            if source.name.trim().is_empty() || source.device_id.trim().is_empty() {
                bail!("OBS source names and device IDs must not be empty");
            }
            if !source_names.insert(&source.name) {
                bail!("OBS source names must be unique: {}", source.name);
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct ProfileConfig {
    default_sink: String,
    default_source: String,
    monitor_source: String,
    capture_sample_rate: u32,
    render_sample_rate: u32,
    capture_channels: u16,
    render_channels: u16,
}

impl Default for ProfileConfig {
    fn default() -> Self {
        Self {
            default_sink: GOXLR_SYSTEM.to_string(),
            default_source: GOXLR_CHAT_MIC.to_string(),
            monitor_source: GOXLR_STREAM_MIX.to_string(),
            capture_sample_rate: 48_000,
            render_sample_rate: 48_000,
            capture_channels: 2,
            render_channels: 2,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct ObsConfig {
    enable: bool,
    host: String,
    port: u16,
    password_file: Option<PathBuf>,
    sources: Vec<ObsSourceConfig>,
}

impl Default for ObsConfig {
    fn default() -> Self {
        Self {
            enable: false,
            host: "127.0.0.1".to_string(),
            port: 4455,
            password_file: None,
            sources: default_obs_sources(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct ObsSourceConfig {
    name: String,
    device_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ObsSourcePlan {
    name: String,
    input_kind: String,
    device_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ObsHello {
    authentication: Option<ObsAuthentication>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ObsAuthentication {
    challenge: String,
    salt: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ObsRequestStatus {
    result: bool,
    code: Option<u16>,
    comment: Option<String>,
}

#[derive(Debug, Clone)]
struct Node {
    id: u32,
    name: String,
    description: Option<String>,
    media_class: Option<String>,
    properties: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Port {
    id: u32,
    node_id: u32,
    direction: String,
    name: String,
    channel: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Link {
    id: u32,
    output_node_id: u32,
    output_port_id: u32,
    input_node_id: u32,
    input_port_id: u32,
    state: Option<String>,
}

#[derive(Debug, Default)]
struct PipewireGraph {
    nodes: Vec<Node>,
    ports: Vec<Port>,
    links: Vec<Link>,
    /// `Some(enabled)` when a GoXLR ALSA card is present.
    goxlr_split_pcm: Option<bool>,
}

#[derive(Debug)]
struct Snapshot {
    nodes: Vec<Node>,
    ports: Vec<Port>,
    links: Vec<Link>,
    goxlr_split_pcm: Option<bool>,
    goxlr_status: Result<Arc<Value>, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AudioOperation {
    SetDefaultSink(String),
    SetDefaultSource(String),
    SetSinkVolume {
        sink: String,
        percent: u32,
    },
    Connect {
        source_node: String,
        source_port: String,
        sink_node: String,
        sink_port: String,
    },
    Disconnect {
        source_node: String,
        source_port: String,
        sink_node: String,
        sink_port: String,
    },
}

#[derive(Debug)]
struct RequiredNodes {
    outputs: OutputNodes,
    default_source: Node,
    monitor_source: Node,
}

#[derive(Debug)]
struct OutputNodes {
    output_sinks: Vec<Node>,
    fallback_sink: Node,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReconciliationPlan {
    schema: &'static str,
    producer: Producer,
    read_only: bool,
    requires_apply: bool,
    current: PlanCurrent,
    goxlr_status: String,
    operations: Vec<PlanOperation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    obs: Option<PlanObs>,
    diagnostics: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PlanCurrent {
    default_sink: String,
    default_source: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PlanOperation {
    action: String,
    target: Option<String>,
    arguments: Vec<String>,
    reason: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PlanObs {
    status: String,
    scene: Option<String>,
    choice_status: String,
    sources: Vec<PlanObsSource>,
    diagnostic: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PlanObsSource {
    name: String,
    device_id: String,
    action: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AdoptionReport {
    schema: &'static str,
    producer: Producer,
    read_only: bool,
    config: AdoptConfig,
    candidates: Vec<AdoptCandidate>,
    diagnostics: Vec<String>,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct AdoptConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    goxlr_serial: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    jds_sink: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback_sink: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinkpad_sink: Option<String>,
    output_sinks: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    monitor_source: Option<String>,
    obs_sources: Vec<AdoptObsSource>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AdoptCandidate {
    role: String,
    runtime_name: String,
    description: Option<String>,
    confidence: String,
    reason: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AdoptObsSource {
    name: String,
    device_id: String,
}

fn main() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        // from_default_env() defaults to ERROR, which hid every follow warning.
        .with_env_filter(
            tracing_subscriber::EnvFilter::builder()
                .with_default_directive(tracing_subscriber::filter::LevelFilter::WARN.into())
                .from_env_lossy(),
        )
        .with_target(false)
        .try_init();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to create command runtime")?;
    runtime.block_on(run_cli(Cli::parse()))?;
    Ok(())
}

async fn run_cli(cli: Cli) -> Result<()> {
    let config_path = cli.config;
    match cli.command {
        CommandKind::Discover { json } => {
            let config = match load_config(config_path.as_deref()).await {
                Ok(config) => config,
                Err(err) if config_path.is_none() => {
                    eprintln!("warn: ignoring invalid existing config during discovery: {err:#}");
                    Config::default()
                }
                Err(err) => return Err(err),
            };
            discover(config, json)?;
        }
        CommandKind::Adopt { json } => adopt(json)?,
        command => {
            let config = load_config(config_path.as_deref()).await?;
            match command {
                CommandKind::Discover { .. } | CommandKind::Adopt { .. } => {
                    unreachable!("handled before configuration loading")
                }
                CommandKind::Doctor => doctor(&config)?,
                CommandKind::DaemonCheck => daemon_check(&config)?,
                CommandKind::Plan { json } => plan(&config, json)?,
                CommandKind::Status { json } => status(&config, json)?,
                CommandKind::Apply(args) => apply(&config, args.dry_run)?,
                CommandKind::Follow { observe_only } => follow(&config, observe_only).await?,
                CommandKind::Profile { profile, dry_run } => {
                    apply_profile(&config, profile, dry_run)?
                }
                CommandKind::Obs {
                    command: ObsCommand::Sync { dry_run },
                } => obs_sync(&config, dry_run)?,
                CommandKind::Processing { command } => processing_command(&config, command)?,
            }
        }
    }
    Ok(())
}

fn discover(config: Config, json_output: bool) -> Result<()> {
    let mut sources = Vec::new();
    let mut nodes = match pipewire_nodes() {
        Ok(nodes) => {
            sources.push(SourceStatus {
                source: "pw-dump".to_string(),
                status: "ok".to_string(),
                diagnostic: None,
            });
            nodes
        }
        Err(err) => {
            sources.push(SourceStatus {
                source: "pw-dump".to_string(),
                status: "unavailable".to_string(),
                diagnostic: Some(format!("{err:#}")),
            });
            Vec::new()
        }
    };
    nodes.sort_by(|left, right| left.name.cmp(&right.name));

    let (default_sink, default_source) = match current_defaults() {
        Ok((sink, source)) => {
            for source_name in ["pactl.get-default-sink", "pactl.get-default-source"] {
                sources.push(SourceStatus {
                    source: source_name.to_string(),
                    status: "ok".to_string(),
                    diagnostic: None,
                });
            }
            (Some(sink), Some(source))
        }
        Err(err) => {
            let diagnostic = Some(format!("{err:#}"));
            sources.push(SourceStatus {
                source: "pactl.get-default-sink".to_string(),
                status: "unavailable".to_string(),
                diagnostic: diagnostic.clone(),
            });
            sources.push(SourceStatus {
                source: "pactl.get-default-source".to_string(),
                status: "unavailable".to_string(),
                diagnostic,
            });
            (None, None)
        }
    };

    let (goxlr, goxlr_source) = match goxlr_facts() {
        Ok(facts) => (
            facts,
            SourceStatus {
                source: "goxlr-client --status-json".to_string(),
                status: "ok".to_string(),
                diagnostic: None,
            },
        ),
        Err(err) => (
            GoxlrFacts {
                status: "unavailable".to_string(),
                mixers: BTreeMap::new(),
                diagnostic: Some(format!("{err:#}")),
            },
            SourceStatus {
                source: "goxlr-client --status-json".to_string(),
                status: "unavailable".to_string(),
                diagnostic: Some(format!("{err:#}")),
            },
        ),
    };
    sources.push(goxlr_source);

    let (obs, obs_source) = match obs_facts(&config) {
        Ok(facts) => {
            let status = facts.status.clone();
            let diagnostic = facts.diagnostic.clone();
            (
                facts,
                SourceStatus {
                    source: "obs-websocket".to_string(),
                    status,
                    diagnostic,
                },
            )
        }
        Err(err) => (
            unavailable_obs_facts(format!("{err:#}")),
            SourceStatus {
                source: "obs-websocket".to_string(),
                status: "unavailable".to_string(),
                diagnostic: Some(format!("{err:#}")),
            },
        ),
    };
    sources.push(obs_source);

    let facts = Facts {
        pipewire: PipewireFacts {
            default_sink,
            default_source,
            nodes: nodes.into_iter().map(pipewire_node).collect(),
        },
        goxlr,
        obs,
    };
    let observation = Observation {
        schema: SCHEMA,
        producer: Producer {
            name: "sonix-goxlr",
            version: env!("CARGO_PKG_VERSION"),
        },
        captured_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or_default(),
        host: std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown".to_string()),
        sources,
        facts_digest: facts_digest(&facts)?,
        facts,
    };

    if json_output {
        println!("{}", serde_json::to_string_pretty(&observation)?);
    } else {
        print_observation(&observation);
    }
    Ok(())
}

/// Suggest a human-readable Home Manager fragment from stable live labels.
/// Ambiguous or missing labels are reported instead of being guessed.
fn adopt(json_output: bool) -> Result<()> {
    let nodes = pipewire_nodes()?;
    let mut candidates = Vec::new();
    let mut diagnostics = Vec::new();
    let mut config = AdoptConfig::default();

    let jds = adopt_node(
        &nodes,
        "audio.output.desk",
        "Audio/Sink",
        |node| {
            node.description
                .as_deref()
                .is_some_and(|value| value.contains("JDS Labs Element"))
        },
        "description contains the JDS Labs Element DAC product label",
        &mut candidates,
        &mut diagnostics,
    );
    let thinkpad = adopt_node(
        &nodes,
        "audio.output.dock",
        "Audio/Sink",
        |node| {
            node.description
                .as_deref()
                .is_some_and(|value| value.contains("ThinkPad Thunderbolt 4 Dock"))
        },
        "description contains the ThinkPad Thunderbolt 4 Dock product label",
        &mut candidates,
        &mut diagnostics,
    );
    let default_source = adopt_node(
        &nodes,
        "audio.source.chat-mic",
        "Audio/Source",
        |node| node.description.as_deref() == Some("GoXLR Chat Mic"),
        "exact GoXLR Chat Mic description",
        &mut candidates,
        &mut diagnostics,
    );
    let monitor_source = adopt_node(
        &nodes,
        "audio.source.stream-mix",
        "Audio/Source",
        |node| {
            node.description
                .as_deref()
                .is_some_and(|value| value.starts_with("GoXLR Stream Mix"))
        },
        "GoXLR Stream Mix description",
        &mut candidates,
        &mut diagnostics,
    );
    let sampler = adopt_node(
        &nodes,
        "audio.source.sampler",
        "Audio/Source",
        |node| node.description.as_deref() == Some("GoXLR Sampler"),
        "exact GoXLR Sampler description",
        &mut candidates,
        &mut diagnostics,
    );

    if let Some(node) = jds {
        config.jds_sink = Some(node.name.clone());
        config.fallback_sink = Some(node.name.clone());
        config.output_sinks.push(node.name);
    }
    if let Some(node) = thinkpad {
        config.output_sinks.push(node.name.clone());
        config.thinkpad_sink = Some(node.name);
    }
    config.default_source = default_source.as_ref().map(|node| node.name.clone());
    config.monitor_source = monitor_source.as_ref().map(|node| node.name.clone());
    if default_source.is_some() {
        config.obs_sources.push(AdoptObsSource {
            name: "GoXLR Mic".to_string(),
            device_id: OBS_DEFAULT_DEVICE.to_string(),
        });
    }
    if let Some(node) = monitor_source.as_ref() {
        config.obs_sources.push(AdoptObsSource {
            name: "GoXLR Stream Mix".to_string(),
            device_id: node.name.clone(),
        });
    }
    if let Some(node) = sampler {
        config.obs_sources.push(AdoptObsSource {
            name: "GoXLR Sampler".to_string(),
            device_id: node.name,
        });
    }

    match goxlr_facts() {
        Ok(facts) if facts.mixers.len() == 1 => {
            if let Some((serial, mixer)) = facts.mixers.into_iter().next() {
                let device_type = mixer
                    .pointer("/hardware/device_type")
                    .and_then(Value::as_str);
                if device_type == Some("Full") {
                    candidates.push(AdoptCandidate {
                        role: "audio.mixer".to_string(),
                        runtime_name: serial.clone(),
                        description: Some("GoXLR Full mixer".to_string()),
                        confidence: "high".to_string(),
                        reason: "exactly one full GoXLR is reported by goxlr-client".to_string(),
                    });
                    config.goxlr_serial = Some(serial);
                } else {
                    diagnostics.push(format!(
                        "the only GoXLR mixer is not a full device (device_type={device_type:?})"
                    ));
                }
            }
        }
        Ok(facts) if facts.mixers.is_empty() => {
            diagnostics.push("goxlr-client reported no mixers".to_string());
        }
        Ok(facts) => {
            diagnostics.push(format!(
                "goxlr-client reported multiple mixers ({}); set goxlr-serial explicitly",
                facts.mixers.keys().cloned().collect::<Vec<_>>().join(", ")
            ));
        }
        Err(error) => diagnostics.push(format!("GoXLR serial discovery unavailable: {error:#}")),
    }

    let report = AdoptionReport {
        schema: ADOPT_SCHEMA,
        producer: Producer {
            name: "goxlr-nexus",
            version: env!("CARGO_PKG_VERSION"),
        },
        read_only: true,
        config,
        candidates,
        diagnostics,
    };
    if json_output {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_adoption(&report);
    }
    Ok(())
}

fn adopt_node<F>(
    nodes: &[Node],
    role: &str,
    media_class: &str,
    predicate: F,
    reason: &str,
    candidates: &mut Vec<AdoptCandidate>,
    diagnostics: &mut Vec<String>,
) -> Option<Node>
where
    F: Fn(&Node) -> bool,
{
    let matches: Vec<Node> = nodes
        .iter()
        .filter(|node| node.media_class.as_deref() == Some(media_class) && predicate(node))
        .cloned()
        .collect();
    match matches.as_slice() {
        [node] => {
            candidates.push(AdoptCandidate {
                role: role.to_string(),
                runtime_name: node.name.clone(),
                description: node.description.clone(),
                confidence: "high".to_string(),
                reason: reason.to_string(),
            });
            Some(node.clone())
        }
        [] => {
            diagnostics.push(format!(
                "no unique candidate for {role}: no {media_class} node matched"
            ));
            None
        }
        _ => {
            for node in &matches {
                candidates.push(AdoptCandidate {
                    role: role.to_string(),
                    runtime_name: node.name.clone(),
                    description: node.description.clone(),
                    confidence: "ambiguous".to_string(),
                    reason: reason.to_string(),
                });
            }
            diagnostics.push(format!(
                "no unique candidate for {role}: {} {media_class} nodes matched",
                matches.len()
            ));
            None
        }
    }
}

fn print_adoption(report: &AdoptionReport) {
    println!("{} on {}", report.schema, report.producer.name);
    println!("Review this Home Manager fragment before copying it:");
    println!("programs.sonix.goxlr = {{");
    if let Some(value) = &report.config.jds_sink {
        println!("  jdsSink = \"{}\";", nix_quote(value));
    }
    if let Some(value) = &report.config.fallback_sink {
        println!("  fallbackSink = \"{}\";", nix_quote(value));
    }
    if let Some(value) = &report.config.thinkpad_sink {
        println!("  thinkpadSink = \"{}\";", nix_quote(value));
    }
    if !report.config.output_sinks.is_empty() {
        println!("  outputSinks = [");
        for value in &report.config.output_sinks {
            println!("    \"{}\"", nix_quote(value));
        }
        println!("  ];");
    }
    if let Some(value) = &report.config.goxlr_serial {
        println!("  goxlrSerial = \"{}\";", nix_quote(value));
    }
    if let Some(value) = &report.config.default_source {
        println!("  defaultSource = \"{}\";", nix_quote(value));
    }
    if let Some(value) = &report.config.monitor_source {
        println!("  monitorSource = \"{}\";", nix_quote(value));
    }
    if !report.config.obs_sources.is_empty() {
        println!("  obs.sources = [");
        for source in &report.config.obs_sources {
            println!(
                "    {{ name = \"{}\"; deviceId = \"{}\"; }}",
                nix_quote(&source.name),
                nix_quote(&source.device_id)
            );
        }
        println!("  ];");
    }
    println!("}};");
    for candidate in &report.candidates {
        println!(
            "candidate {} [{}]: {} ({})",
            candidate.role, candidate.confidence, candidate.runtime_name, candidate.reason
        );
    }
    for diagnostic in &report.diagnostics {
        println!("diagnostic: {diagnostic}");
    }
}

fn nix_quote(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace("${", "\\${")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

fn pipewire_node(node: Node) -> PipewireNode {
    PipewireNode {
        runtime_name: node.name,
        description: node.description,
        media_class: node.media_class,
        properties: node.properties,
    }
}

fn goxlr_facts() -> Result<GoxlrFacts> {
    let status = goxlr_status()?;
    let mixers = status
        .get("mixers")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("goxlr-client JSON has no mixers object"))?
        .iter()
        .map(|(serial, mixer)| (serial.clone(), mixer.clone()))
        .collect();
    Ok(GoxlrFacts {
        status: "ok".to_string(),
        mixers,
        diagnostic: None,
    })
}

fn obs_facts(config: &Config) -> Result<ObsFacts> {
    let mut client = ObsClient::connect(config)?;
    let version = client.request("GetVersion", json!({}))?;
    let scene = client.target_scene().ok();
    let mut scene_sources = scene
        .as_deref()
        .and_then(|name| client.scene_source_names(name).ok());
    if let Some(sources) = &mut scene_sources {
        sources.sort();
    }
    let input_kind_response = client.request("GetInputKindList", json!({}))?;
    let input_kinds: Vec<String> = input_kind_response
        .get("inputKindList")
        .or_else(|| input_kind_response.get("inputKinds"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let existing_inputs = client
        .request("GetInputList", json!({}))?
        .get("inputs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let default_settings = client
        .request(
            "GetInputDefaultSettings",
            json!({"inputKind": OBS_INPUT_KIND}),
        )
        .ok();
    let pulse_input = existing_inputs
        .iter()
        .filter(|input| input.get("inputKind").and_then(Value::as_str) == Some(OBS_INPUT_KIND))
        .min_by_key(|input| input.get("inputName").and_then(Value::as_str).unwrap_or(""));
    let (input_settings, device_choices, choice_status, optional_diagnostic) = match pulse_input {
        Some(input) => {
            let input_name = input
                .get("inputName")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("OBS pulse input has no inputName"))?;
            let settings = client
                .request("GetInputSettings", json!({"inputName": input_name}))
                .ok();
            match client.request(
                "GetInputPropertiesListPropertyItems",
                json!({"inputName": input_name, "propertyName": "device_id"}),
            ) {
                Ok(choices) => (settings, Some(choices), "ok".to_string(), None),
                Err(err) => (
                    settings,
                    None,
                    "unavailable".to_string(),
                    Some(format!("device_id choices unavailable: {err:#}")),
                ),
            }
        }
        None => (None, None, "no-reference-input".to_string(), None),
    };

    let mut input_kinds = input_kinds;
    input_kinds.sort();
    let mut existing_inputs = existing_inputs;
    existing_inputs.sort_by(|left, right| {
        left.get("inputName")
            .and_then(Value::as_str)
            .cmp(&right.get("inputName").and_then(Value::as_str))
    });
    Ok(ObsFacts {
        status: if optional_diagnostic.is_some() {
            "partial"
        } else {
            "ok"
        }
        .to_string(),
        version: Some(version),
        current_scene: scene,
        scene_sources,
        input_kinds,
        existing_inputs,
        default_settings,
        input_settings,
        device_choices,
        choice_status,
        diagnostic: optional_diagnostic,
    })
}

fn unavailable_obs_facts(diagnostic: String) -> ObsFacts {
    ObsFacts {
        status: "unavailable".to_string(),
        version: None,
        current_scene: None,
        scene_sources: None,
        input_kinds: Vec::new(),
        existing_inputs: Vec::new(),
        default_settings: None,
        input_settings: None,
        device_choices: None,
        choice_status: "unavailable".to_string(),
        diagnostic: Some(diagnostic),
    }
}

fn print_observation(observation: &Observation) {
    println!("{} on {}", observation.schema, observation.host);
    for source in &observation.sources {
        match &source.diagnostic {
            Some(diagnostic) => println!("{}: {} ({diagnostic})", source.source, source.status),
            None => println!("{}: {}", source.source, source.status),
        }
    }
    println!("PipeWire nodes: {}", observation.facts.pipewire.nodes.len());
    for node in &observation.facts.pipewire.nodes {
        println!(
            "  {} — {}",
            node.runtime_name,
            node.description.as_deref().unwrap_or("unnamed")
        );
    }
    println!("GoXLR mixers: {}", observation.facts.goxlr.mixers.len());
    println!(
        "OBS input kinds: {}",
        observation.facts.obs.input_kinds.len()
    );
    println!(
        "OBS device choices: {}",
        observation.facts.obs.choice_status
    );
}

async fn load_config(explicit: Option<&Path>) -> Result<Config> {
    let configured_path = explicit
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("SONIX_GOXLR_CONFIG").map(PathBuf::from));
    let config_dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")));
    let path = configured_path.clone().or_else(|| {
        config_dir
            .as_ref()
            .map(|directory| directory.join("sonix/goxlr-config.pkl"))
    });

    let Some(path) = path else {
        return Ok(Config::default());
    };
    if !path.exists() {
        return Ok(Config::default());
    }

    let evaluation_path = path.clone();
    let value = tokio::task::spawn_blocking(move || pklr::eval_to_json(&evaluation_path))
        .await
        .context("Pkl config evaluation task failed")?
        .map_err(|error| anyhow!("failed to evaluate Pkl config {}: {error}", path.display()))?;
    let config: Config = serde_json::from_value(value)
        .with_context(|| format!("failed to decode Pkl config {}", path.display()))?;
    config.validate()?;
    Ok(config)
}

fn doctor(config: &Config) -> Result<()> {
    let snapshot = snapshot()?;
    let mut failed = false;
    if let Err(err) = doctor_goxlr(config, &snapshot) {
        println!("fail: {err:#}");
        failed = true;
    }
    if let Some(check) = split_pcm_check(snapshot.goxlr_split_pcm) {
        println!("{check}");
    }
    if config.obs.enable {
        for check in obs_health(config, &snapshot) {
            failed |= matches!(check, Check::Fail(_));
            println!("{check}");
        }
    }
    if failed {
        bail!("doctor found failures");
    }
    Ok(())
}

fn doctor_goxlr(config: &Config, snapshot: &Snapshot) -> Result<()> {
    let required = required_nodes(config, snapshot)?;
    let status = snapshot
        .goxlr_status
        .as_ref()
        .map_err(|err| anyhow!("{err}"))?;
    validate_goxlr_status(config, status)?;

    for output in &required.outputs.output_sinks {
        println!("ok: output sink {}", output.name);
    }
    println!("ok: GoXLR default source {}", required.default_source.name);
    println!("ok: GoXLR monitor source {}", required.monitor_source.name);
    println!(
        "ok: GoXLR serial {}",
        config.goxlr_serial.as_deref().unwrap_or("not configured")
    );
    Ok(())
}

/// Read-only daemon health for supervisors: no PipeWire, OBS or audio probes.
fn daemon_check(config: &Config) -> Result<()> {
    let status = goxlr_status()?;
    validate_goxlr_status(config, &status)?;
    println!(
        "ok: GoXLR daemon reports {} as a full device",
        config
            .goxlr_serial
            .as_deref()
            .unwrap_or("the configured serial")
    );
    Ok(())
}

/// One health finding; only `Fail` makes `doctor` exit non-zero.
#[derive(Debug, PartialEq, Eq)]
enum Check {
    Ok(String),
    Warn(String),
    Fail(String),
}

impl std::fmt::Display for Check {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ok(message) => write!(f, "ok: {message}"),
            Self::Warn(message) => write!(f, "warn: {message}"),
            Self::Fail(message) => write!(f, "fail: {message}"),
        }
    }
}

impl Check {
    fn to_json(&self) -> Value {
        let (level, message) = match self {
            Self::Ok(message) => ("ok", message),
            Self::Warn(message) => ("warn", message),
            Self::Fail(message) => ("fail", message),
        };
        json!({"level": level, "message": message})
    }
}

fn split_pcm_check(split_enabled: Option<bool>) -> Option<Check> {
    Some(if split_enabled? {
        Check::Ok("GoXLR UCM SplitPCM is enabled".into())
    } else {
        Check::Warn(
            "GoXLR UCM SplitPCM is disabled; the HiFi profile and its HiFi__* node names do not exist without it, so the routing sources are missing; drop any api.alsa.split-enable=false WirePlumber rule for this card"
                .into(),
        )
    })
}

/// Two sources capturing one device double its audio. `default` is resolved
/// to the live default source when known, so it collides with that node too.
fn duplicate_device_checks<'a>(
    sources: impl IntoIterator<Item = (&'a str, &'a str)>,
    default_source: Option<&'a str>,
) -> Vec<Check> {
    let mut seen = BTreeMap::new();
    let mut checks = Vec::new();
    for (name, device) in sources {
        let device = match default_source {
            Some(resolved) if device == OBS_DEFAULT_DEVICE => resolved,
            _ => device,
        };
        if let Some(previous) = seen.insert(device, name) {
            checks.push(Check::Fail(format!(
                "OBS sources {previous} and {name} both capture {device}; the audio is doubled"
            )));
        }
    }
    checks
}

/// A `default` OBS input must land on the microphone `follow` selected
/// (processed when healthy, raw otherwise), not whatever the system default is.
fn default_microphone_check(
    input: &str,
    default_source: Option<&str>,
    effective: &str,
) -> Option<Check> {
    match default_source {
        Some(current) if current == effective => None,
        Some(current) => Some(Check::Fail(format!(
            "OBS source {input} follows the default source {current}, but the selected microphone is {effective}; is `goxlr-nexus follow` running?"
        ))),
        None => Some(Check::Fail(format!(
            "OBS source {input} follows the default source, which cannot be read"
        ))),
    }
}

/// Sinks the Stream Mix is linked into right now (only the selected output).
fn stream_mix_sinks(config: &Config, snapshot: &Snapshot) -> Vec<String> {
    let Some(mix) = snapshot
        .nodes
        .iter()
        .find(|node| node.name == config.profile.monitor_source)
    else {
        return Vec::new();
    };
    snapshot
        .links
        .iter()
        .filter(|link| link.output_node_id == mix.id)
        .filter_map(|link| {
            snapshot
                .nodes
                .iter()
                .find(|node| node.id == link.input_node_id)
        })
        .map(|node| node.name.clone())
        .collect()
}

fn desktop_doubling_checks(
    config: &Config,
    desktops: &[(String, String)],
    inputs: &[(String, String)],
    default_sink: Option<&str>,
    mix_sinks: &[String],
) -> Vec<Check> {
    let Some((mix, _)) = inputs
        .iter()
        .find(|(_, device)| *device == config.profile.monitor_source)
    else {
        return Vec::new();
    };
    desktops
        .iter()
        .filter_map(|(name, device)| {
            let sink = match default_sink {
                Some(resolved) if device == OBS_DEFAULT_DEVICE => resolved,
                _ => device.as_str(),
            };
            mix_sinks.iter().any(|output| output == sink).then(|| {
                Check::Fail(format!(
                    "OBS {name} records {sink}, which plays the Stream Mix {mix} already captures; the audio is doubled"
                ))
            })
        })
        .collect()
}

fn obs_config_checks(config: &Config, default_source: Option<&str>) -> Vec<Check> {
    duplicate_device_checks(
        config
            .obs
            .sources
            .iter()
            .map(|source| (source.name.as_str(), source.device_id.as_str())),
        default_source,
    )
}

/// Live OBS checks: websocket handshake, configured inputs, and that every
/// input's actual device exists in PipeWire (a missing device is an errored,
/// silent OBS source). OBS not running is only a warning.
fn obs_health(config: &Config, snapshot: &Snapshot) -> Vec<Check> {
    let defaults = current_defaults().ok();
    let default_sink = defaults.as_ref().map(|(sink, _)| sink.clone());
    let default_source = defaults.map(|(_, source)| source);
    let mut checks = obs_config_checks(config, default_source.as_deref());
    if let Err(err) = obs_ready(config) {
        checks.push(Check::Warn(format!("OBS is not running: {err:#}")));
        return checks;
    }
    let mut client = match ObsClient::connect(config) {
        Ok(client) => client,
        Err(err) => {
            checks.push(Check::Fail(format!(
                "OBS websocket handshake failed: {err:#}"
            )));
            return checks;
        }
    };
    checks.push(Check::Ok(format!(
        "OBS websocket identified at {}:{}",
        config.obs.host, config.obs.port
    )));
    let result = (|| -> Result<()> {
        let scene = client.target_scene()?;
        let inputs = client.input_names()?;
        let scene_items = client.scene_source_names(&scene)?;
        let effective = effective_microphone_name(config);
        // Every live PulseAudio input counts, including ones no longer
        // configured (e.g. a Desktop Mix left by an older default).
        let mut live = Vec::new();
        for name in client.input_names_of_kind(OBS_INPUT_KIND)? {
            let device = client.input_device(&name)?;
            live.push((name, device));
        }
        // OBS's global Mic/Aux channels capture sources too. Its global
        // Desktop Audio captures a sink; on a sink `follow` feeds from the
        // Stream Mix it records that mix a second time.
        let mut microphones = live.clone();
        let mut desktops = Vec::new();
        let specials = client.request("GetSpecialInputs", json!({}))?;
        for (channel, name) in specials.as_object().into_iter().flatten() {
            let Some(name) = name.as_str() else {
                continue;
            };
            let device = client.input_device(name)?;
            if channel.starts_with("desktop") {
                desktops.push((name.to_string(), device));
            } else {
                microphones.push((name.to_string(), device));
            }
        }
        checks.extend(duplicate_device_checks(
            microphones
                .iter()
                .map(|(name, device)| (name.as_str(), device.as_str())),
            default_source.as_deref(),
        ));
        checks.extend(desktop_doubling_checks(
            config,
            &desktops,
            &live,
            default_sink.as_deref(),
            &stream_mix_sinks(config, snapshot),
        ));
        for source in obs_source_plan(config) {
            let Some((_, device)) = live.iter().find(|(name, _)| *name == source.name) else {
                checks.push(Check::Fail(if inputs.contains(&source.name) {
                    format!(
                        "OBS source {} is not a {OBS_INPUT_KIND} input; remove or rename it",
                        source.name
                    )
                } else {
                    format!(
                        "OBS source {} is missing; run `goxlr-nexus obs sync`",
                        source.name
                    )
                }));
                continue;
            };
            let device = device.clone();
            if device != source.device_id {
                checks.push(Check::Fail(format!(
                    "OBS source {} captures {device}, expected {}; run `goxlr-nexus obs sync`",
                    source.name, source.device_id
                )));
            } else if device == OBS_DEFAULT_DEVICE
                && let Some(check) =
                    default_microphone_check(&source.name, default_source.as_deref(), &effective)
            {
                checks.push(check);
            } else if device != OBS_DEFAULT_DEVICE
                && !snapshot.nodes.iter().any(|node| node.name == device)
            {
                checks.push(Check::Fail(format!(
                    "OBS source {} captures missing PipeWire node {device}",
                    source.name
                )));
            } else if !scene_items.contains(&source.name) {
                checks.push(Check::Warn(format!(
                    "OBS source {} is not in the current scene {scene}",
                    source.name
                )));
            } else {
                checks.push(Check::Ok(format!("OBS source {} -> {device}", source.name)));
            }
        }
        Ok(())
    })();
    if let Err(err) = result {
        checks.push(Check::Fail(format!("OBS inspection failed: {err:#}")));
    }
    checks
}

fn status(config: &Config, json: bool) -> Result<()> {
    let snapshot = snapshot()?;
    let required = required_nodes(config, &snapshot);
    let goxlr_status = snapshot
        .goxlr_status
        .as_ref()
        .map_err(|err| anyhow!("{err}"))
        .and_then(|status| validate_goxlr_status(config, status));
    let goxlr_ok = goxlr_status.is_ok();
    if json {
        let mut out = BTreeMap::new();
        out.insert(
            "jdsSink",
            config
                .jds_sink
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        out.insert(
            "fallbackSink",
            config
                .fallback_sink
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        out.insert(
            "thinkpadSink",
            config
                .thinkpad_sink
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        out.insert(
            "outputSinks",
            Value::Array(
                config
                    .output_sinks
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            ),
        );
        out.insert(
            "goxlrSerial",
            config
                .goxlr_serial
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        out.insert("doctorOk", Value::Bool(required.is_ok() && goxlr_ok));
        out.insert("goxlrOk", Value::Bool(goxlr_ok));
        out.insert("obsEnabled", Value::Bool(config.obs.enable));
        if config.obs.enable {
            let checks = obs_health(config, &snapshot);
            out.insert(
                "obsOk",
                Value::Bool(!checks.iter().any(|check| matches!(check, Check::Fail(_)))),
            );
            out.insert("obs", checks.iter().map(Check::to_json).collect());
        }
        out.insert(
            "effectiveMicrophone",
            Value::String(effective_microphone_name(config)),
        );
        let processing = default_control_socket()
            .ok()
            .and_then(|path| ControlClient::new(path).status().ok())
            .or_else(|| {
                let runtime = processing_runtime_config(config).ok()?;
                let state = StateStore::new(default_state_path().ok()?)
                    .load(runtime.processing())
                    .ok()?;
                Some(offline_status(
                    runtime.source().source_name(),
                    runtime.source().capture_source(),
                    runtime.source().render_target(),
                    runtime.format(),
                    &state,
                ))
            });
        if let Some(processing) = processing {
            out.insert("processing", serde_json::to_value(processing)?);
        }
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    println!(
        "JDS sink: {}",
        config.jds_sink.as_deref().unwrap_or("not configured")
    );
    println!(
        "Fallback sink: {}",
        config.fallback_sink.as_deref().unwrap_or("not configured")
    );
    println!(
        "ThinkPad TH4 sink: {}",
        config.thinkpad_sink.as_deref().unwrap_or("not configured")
    );
    println!("Selectable output sinks:");
    for sink in &config.output_sinks {
        println!("  {sink}");
    }
    println!(
        "GoXLR serial: {}",
        config.goxlr_serial.as_deref().unwrap_or("not configured")
    );
    println!(
        "Effective microphone: {}",
        effective_microphone_name(config)
    );
    println!("GoXLR channel sinks:");
    for name in [
        GOXLR_SYSTEM,
        GOXLR_CHAT,
        GOXLR_GAME,
        GOXLR_MUSIC,
        GOXLR_SAMPLE,
    ] {
        print_node(&snapshot, name);
    }
    println!("GoXLR sources:");
    for name in [GOXLR_CHAT_MIC, GOXLR_STREAM_MIX, GOXLR_SAMPLER] {
        print_node(&snapshot, name);
    }
    match required {
        Ok(_) if goxlr_ok => println!("doctor: ok"),
        Ok(_) => match goxlr_status {
            Ok(()) => println!("doctor: ok"),
            Err(err) => println!("doctor: failed: {err:#}"),
        },
        Err(err) => println!("doctor: failed: {err:#}"),
    }
    Ok(())
}

fn print_node(snapshot: &Snapshot, name: &str) {
    match snapshot.nodes.iter().find(|node| node.name == name) {
        Some(node) => println!(
            "  ok   {name} ({}, {})",
            node.description.as_deref().unwrap_or("unnamed"),
            node.media_class.as_deref().unwrap_or("unknown")
        ),
        None => println!("  miss {name}"),
    }
}

fn apply(config: &Config, dry_run: bool) -> Result<()> {
    let snapshot = snapshot()?;
    let (current_sink, current_source) = current_defaults()?;
    let (operations, _, _) =
        reconcile_operations(config, &snapshot, &current_sink, &current_source)?;
    execute_audio_operations(&operations, dry_run)
}

/// Compute the exact mutations that `apply` would perform without executing
/// any of them.  This is intentionally separate from the mutation helpers so
/// adding a plan cannot accidentally turn a read-only command into a write.
fn plan(config: &Config, json_output: bool) -> Result<()> {
    let snapshot = snapshot()?;
    let (default_sink, default_source) = current_defaults()?;
    let current = PlanCurrent {
        default_sink,
        default_source,
    };
    let mut operations = Vec::new();
    let mut diagnostics = Vec::new();

    let (audio_operations, goxlr_status, audio_diagnostics) = reconcile_operations(
        config,
        &snapshot,
        &current.default_sink,
        &current.default_source,
    )?;
    diagnostics.extend(audio_diagnostics);
    operations.extend(audio_operations.iter().map(audio_operation_plan));

    let obs = if config.obs.enable {
        match plan_obs(config, &mut operations) {
            Ok(obs) => Some(obs),
            Err(error) => {
                diagnostics.push(format!("OBS plan unavailable: {error:#}"));
                Some(PlanObs {
                    status: "unavailable".to_string(),
                    scene: None,
                    choice_status: "unavailable".to_string(),
                    sources: Vec::new(),
                    diagnostic: Some(format!("{error:#}")),
                })
            }
        }
    } else {
        None
    };

    let plan = ReconciliationPlan {
        schema: PLAN_SCHEMA,
        producer: Producer {
            name: "goxlr-nexus",
            version: env!("CARGO_PKG_VERSION"),
        },
        read_only: true,
        requires_apply: !operations.is_empty(),
        current,
        goxlr_status,
        operations,
        obs,
        diagnostics,
    };

    if json_output {
        println!("{}", serde_json::to_string_pretty(&plan)?);
    } else {
        print_plan(&plan);
    }
    Ok(())
}

fn reconcile_operations(
    config: &Config,
    snapshot: &Snapshot,
    current_sink: &str,
    current_source: &str,
) -> Result<(Vec<AudioOperation>, String, Vec<String>)> {
    match usable_goxlr_status(config, snapshot) {
        Ok(()) => Ok((
            ready_audio_operations(config, snapshot, current_sink, current_source)?,
            "ready".to_string(),
            Vec::new(),
        )),
        Err(error) => {
            let diagnostic = format!("GoXLR profile unavailable: {error:#}");
            let outputs = output_nodes(config, snapshot)?;
            let selected =
                selected_output_sink(&outputs, current_sink).unwrap_or(&outputs.fallback_sink);
            let operations = if selected.name != current_sink {
                vec![AudioOperation::SetDefaultSink(selected.name.clone())]
            } else {
                Vec::new()
            };
            Ok((operations, "fallback".to_string(), vec![diagnostic]))
        }
    }
}

fn ready_audio_operations(
    config: &Config,
    snapshot: &Snapshot,
    current_sink: &str,
    current_source: &str,
) -> Result<Vec<AudioOperation>> {
    let required = required_nodes(config, snapshot)?;
    let selected = selected_output_sink(&required.outputs, current_sink)
        .unwrap_or(&required.outputs.fallback_sink);
    let mut operations = Vec::new();

    if selected.name != current_sink {
        operations.push(AudioOperation::SetDefaultSink(selected.name.clone()));
    }
    if current_source != required.default_source.name {
        operations.push(AudioOperation::SetDefaultSource(
            required.default_source.name.clone(),
        ));
    }
    if let Some(maximum) = config.max_monitor_sink_volume {
        if !maximum.is_finite() || !(0.0..=1.0).contains(&maximum) {
            bail!("max-monitor-sink-volume must be finite and between 0 and 1");
        }
        if let Some(percent) = sink_volume_percent(&selected.name)? {
            let limit = (maximum * 100.0).round() as u32;
            if percent > limit {
                operations.push(AudioOperation::SetSinkVolume {
                    sink: selected.name.clone(),
                    percent: limit,
                });
            }
        }
    }

    let (connect, disconnect) = monitor_link_operations(snapshot, &required, selected)?;
    operations.extend(connect);
    operations.extend(disconnect);
    Ok(operations)
}

fn monitor_link_operations(
    snapshot: &Snapshot,
    required: &RequiredNodes,
    selected: &Node,
) -> Result<(Vec<AudioOperation>, Vec<AudioOperation>)> {
    let mut desired = Vec::new();
    for channel in ["FL", "FR"] {
        let source = find_port(snapshot, &required.monitor_source, "output", channel)?;
        let sink = find_port(snapshot, selected, "input", channel)?;
        desired.push((source, sink));
    }

    let mut connects = Vec::new();
    for (source, sink) in &desired {
        let present = snapshot.links.iter().any(|link| {
            link.output_node_id == source.node_id
                && link.output_port_id == source.id
                && link.input_node_id == sink.node_id
                && link.input_port_id == sink.id
                && link.state.as_deref() != Some("error")
        });
        if !present {
            connects.push(AudioOperation::Connect {
                source_node: required.monitor_source.name.clone(),
                source_port: source.name.clone(),
                sink_node: selected.name.clone(),
                sink_port: sink.name.clone(),
            });
        }
    }

    let managed_outputs = required
        .outputs
        .output_sinks
        .iter()
        .map(|node| (node.id, ()))
        .collect::<BTreeMap<_, _>>();
    let mut disconnects = Vec::new();
    let mut seen = BTreeMap::new();
    for link in &snapshot.links {
        if link.output_node_id != required.monitor_source.id
            || !managed_outputs.contains_key(&link.input_node_id)
        {
            continue;
        }
        let Some(source_port) = snapshot
            .ports
            .iter()
            .find(|port| port.id == link.output_port_id)
        else {
            continue;
        };
        let Some(sink_port) = snapshot
            .ports
            .iter()
            .find(|port| port.id == link.input_port_id)
        else {
            continue;
        };
        let is_desired = desired.iter().any(|(source, sink)| {
            source.id == link.output_port_id
                && sink.id == link.input_port_id
                && sink.node_id == link.input_node_id
        });
        if !is_desired {
            let key = (
                required.monitor_source.name.clone(),
                source_port.name.clone(),
                snapshot
                    .nodes
                    .iter()
                    .find(|node| node.id == link.input_node_id)
                    .map(|node| node.name.clone())
                    .unwrap_or_default(),
                sink_port.name.clone(),
            );
            if seen.insert(key.clone(), ()).is_none() {
                disconnects.push(AudioOperation::Disconnect {
                    source_node: key.0,
                    source_port: key.1,
                    sink_node: key.2,
                    sink_port: key.3,
                });
            }
        }
    }
    Ok((connects, disconnects))
}

fn find_port(snapshot: &Snapshot, node: &Node, direction: &str, channel: &str) -> Result<Port> {
    let matches = snapshot
        .ports
        .iter()
        .filter(|port| {
            port.node_id == node.id
                && port.direction == direction
                && (port.channel.as_deref() == Some(channel)
                    || port.name.to_ascii_uppercase().contains(channel))
        })
        .cloned()
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [port] => Ok(port.clone()),
        [] => bail!(
            "no unique {direction} {channel} port for PipeWire node {}",
            node.name
        ),
        _ => bail!(
            "ambiguous {direction} {channel} ports for PipeWire node {}",
            node.name
        ),
    }
}

fn audio_operation_plan(operation: &AudioOperation) -> PlanOperation {
    match operation {
        AudioOperation::SetDefaultSink(sink) => PlanOperation {
            action: "pactl.set-default-sink".to_string(),
            target: Some(sink.clone()),
            arguments: Vec::new(),
            reason: "current default sink is not one of the configured selectable outputs"
                .to_string(),
        },
        AudioOperation::SetDefaultSource(source) => PlanOperation {
            action: "pactl.set-default-source".to_string(),
            target: Some(source.clone()),
            arguments: Vec::new(),
            reason: "GoXLR profile requires its configured default source".to_string(),
        },
        AudioOperation::SetSinkVolume { sink, percent } => PlanOperation {
            action: "pactl.set-sink-volume".to_string(),
            target: Some(sink.clone()),
            arguments: vec![format!("{percent}%")],
            reason: "selected monitor sink exceeds the configured volume ceiling".to_string(),
        },
        AudioOperation::Connect {
            source_node,
            source_port,
            sink_node,
            sink_port,
        } => PlanOperation {
            action: "pw-link.connect".to_string(),
            target: Some(format!("{source_node}:{source_port}")),
            arguments: vec![format!("{sink_node}:{sink_port}")],
            reason: "route the GoXLR monitor mix to the selected output".to_string(),
        },
        AudioOperation::Disconnect {
            source_node,
            source_port,
            sink_node,
            sink_port,
        } => PlanOperation {
            action: "pw-link.disconnect".to_string(),
            target: Some(format!("{source_node}:{source_port}")),
            arguments: vec![format!("{sink_node}:{sink_port}")],
            reason: "remove an observed stale monitor link".to_string(),
        },
    }
}

fn execute_audio_operations(operations: &[AudioOperation], dry_run: bool) -> Result<()> {
    for operation in operations {
        match operation {
            AudioOperation::SetDefaultSink(sink) => {
                run_or_print(dry_run, "pactl", &["set-default-sink", sink])?;
            }
            AudioOperation::SetDefaultSource(source) => {
                run_or_print(dry_run, "pactl", &["set-default-source", source])?;
            }
            AudioOperation::SetSinkVolume { sink, percent } => {
                let volume = format!("{percent}%");
                run_or_print(dry_run, "pactl", &["set-sink-volume", sink, &volume])?;
            }
            AudioOperation::Connect {
                source_node,
                source_port,
                sink_node,
                sink_port,
            } => {
                let source = format!("{source_node}:{source_port}");
                let sink = format!("{sink_node}:{sink_port}");
                run_or_print(dry_run, "pw-link", &[&source, &sink])?;
            }
            AudioOperation::Disconnect {
                source_node,
                source_port,
                sink_node,
                sink_port,
            } => {
                let source = format!("{source_node}:{source_port}");
                let sink = format!("{sink_node}:{sink_port}");
                run_or_print(dry_run, "pw-link", &["--disconnect", &source, &sink])?;
            }
        }
    }
    Ok(())
}

fn plan_obs(config: &Config, operations: &mut Vec<PlanOperation>) -> Result<PlanObs> {
    let facts = obs_facts(config)?;
    let scene = facts
        .current_scene
        .as_deref()
        .ok_or_else(|| anyhow!("OBS did not expose a current scene"))?;
    let scene_sources = facts
        .scene_sources
        .as_ref()
        .ok_or_else(|| anyhow!("OBS scene items were unavailable for the current scene"))?;
    let sources = obs_source_plan(config)
        .into_iter()
        .map(|source| {
            let exists = facts.existing_inputs.iter().any(|input| {
                input.get("inputName").and_then(Value::as_str) == Some(source.name.as_str())
            });
            let in_scene = scene_sources.iter().any(|name| name == &source.name);
            let action = if exists {
                "obs.set-input-settings"
            } else {
                "obs.create-input-and-scene-item"
            };
            if exists {
                operations.push(PlanOperation {
                    action: action.to_string(),
                    target: Some(source.name.clone()),
                    arguments: vec![source.device_id.clone()],
                    reason: "synchronize the configured OBS source device".to_string(),
                });
                if !in_scene {
                    operations.push(PlanOperation {
                        action: "obs.create-scene-item".to_string(),
                        target: Some(source.name.clone()),
                        arguments: vec![scene.to_string()],
                        reason: "add the existing configured source to the current scene"
                            .to_string(),
                    });
                }
            } else {
                operations.push(PlanOperation {
                    action: action.to_string(),
                    target: Some(source.name.clone()),
                    arguments: vec![
                        scene.to_string(),
                        source.input_kind.clone(),
                        source.device_id.clone(),
                    ],
                    reason: "create the configured OBS source in the current scene".to_string(),
                });
            }
            PlanObsSource {
                name: source.name,
                device_id: source.device_id,
                action: action.to_string(),
            }
        })
        .collect();
    Ok(PlanObs {
        status: facts.status,
        scene: facts.current_scene,
        choice_status: facts.choice_status,
        sources,
        diagnostic: facts.diagnostic,
    })
}

fn print_plan(plan: &ReconciliationPlan) {
    println!("{} on {}", plan.schema, plan.producer.name);
    println!("GoXLR status: {}", plan.goxlr_status);
    println!(
        "Current defaults: sink={} source={}",
        plan.current.default_sink, plan.current.default_source
    );
    for operation in &plan.operations {
        let target = operation.target.as_deref().unwrap_or("-");
        println!("  {} {} ({})", operation.action, target, operation.reason);
    }
    if let Some(obs) = &plan.obs {
        println!("OBS: {} (choices: {})", obs.status, obs.choice_status);
        for source in &obs.sources {
            println!(
                "  {} {} -> {}",
                source.action, source.name, source.device_id
            );
        }
    }
    for diagnostic in &plan.diagnostics {
        println!("diagnostic: {diagnostic}");
    }
    println!(
        "read-only: {} (apply required: {})",
        plan.read_only, plan.requires_apply
    );
}

struct ProcessingTask {
    shutdown: ProcessingRuntimeShutdown,
    result: mpsc::Receiver<Result<(), RuntimeError>>,
    join: Option<JoinHandle<()>>,
}

impl ProcessingTask {
    fn start(config: &Config) -> Result<Self> {
        let runtime = ProcessingRuntime::new(processing_runtime_config(config)?)
            .map_err(|error| anyhow!(error))?;
        let shutdown = runtime.shutdown_handle();
        let (sender, result) = mpsc::channel();
        let join = thread::Builder::new()
            .name("sonix-processing".into())
            .spawn(move || {
                let _ = sender.send(runtime.run());
            })
            .context("failed to start embedded Sonix processing")?;
        Ok(Self {
            shutdown,
            result,
            join: Some(join),
        })
    }

    fn poll(&mut self) -> Result<Option<Result<(), RuntimeError>>> {
        match self.result.try_recv() {
            Ok(result) => {
                self.join
                    .take()
                    .ok_or_else(|| anyhow!("Sonix processing thread result was consumed twice"))?
                    .join()
                    .map_err(|_| anyhow!("Sonix processing thread panicked"))?;
                Ok(Some(result))
            }
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => {
                self.join
                    .take()
                    .ok_or_else(|| anyhow!("Sonix processing thread result was consumed twice"))?
                    .join()
                    .map_err(|_| anyhow!("Sonix processing thread panicked"))?;
                bail!("Sonix processing thread exited without a result")
            }
        }
    }

    fn stop(mut self) -> Result<()> {
        self.shutdown.shutdown();
        let result = self
            .result
            .recv_timeout(Duration::from_secs(5))
            .context("timed out waiting for embedded Sonix processing to stop")?;
        self.join
            .take()
            .ok_or_else(|| anyhow!("Sonix processing thread result was consumed twice"))?
            .join()
            .map_err(|_| anyhow!("Sonix processing thread panicked"))?;
        result.map_err(|error| anyhow!(error))
    }
}

/// Full resynchronization interval; `pactl subscribe` events wake earlier.
const FOLLOW_RESYNC: Duration = Duration::from_secs(30);
/// Delay before retrying a failed reconciliation pass.
const FOLLOW_RETRY: Duration = Duration::from_secs(5);
/// Consecutive failed passes before `follow` gives up and exits non-zero.
///
/// Retrying forever keeps the unit `active` while nothing is routed, which is
/// indistinguishable from a healthy router until someone runs `doctor`. A
/// budget long enough to ride out a PipeWire restart (12 * 5 s) followed by a
/// hard exit lets systemd surface the failure instead.
const FOLLOW_FAILURE_BUDGET: u32 = 12;

/// Consecutive follow passes that failed, reset by any successful pass.
#[derive(Debug, Default)]
struct FollowFailureBudget {
    consecutive: u32,
}

impl FollowFailureBudget {
    /// Record a failed pass; true when `follow` must give up.
    fn record_failure(&mut self, observe_only: bool) -> bool {
        self.consecutive = self.consecutive.saturating_add(1);
        !observe_only && self.consecutive >= FOLLOW_FAILURE_BUDGET
    }

    fn record_success(&mut self) {
        self.consecutive = 0;
    }
}

/// Whether a `pactl subscribe` line can change routing: device, default or
/// card changes. Stream (sink-input/source-output) and client churn cannot.
fn graph_event_relevant(line: &str) -> bool {
    [" on sink #", " on source #", " on card #", " on server"]
        .iter()
        .any(|needle| line.contains(needle))
}

fn spawn_graph_events()
-> Option<tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>> {
    use tokio::io::AsyncBufReadExt;

    let mut child = tokio::process::Command::new("pactl")
        .arg("subscribe")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| tracing::warn!(error = %error, "cannot watch PipeWire events; polling every tick"))
        .ok()?;
    let stdout = child.stdout.take()?;
    // The reader keeps the pipe; the detached child exits on EOF of its server.
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    Some(tokio::io::BufReader::new(stdout).lines())
}

async fn follow(config: &Config, observe_only: bool) -> Result<()> {
    let observe_only = observe_only || config.observe_only;
    let mut shutdown = Box::pin(watch_shutdown_signal());
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut goxlr_cache = None;
    let mut processing: Option<ProcessingTask> = None;
    let mut last_targets_present = None;
    let mut last_diagnostics = Vec::new();
    // Telemetry is optional diagnostics: it never blocks follow from starting,
    // and its probes (up to ~9 s on timeout) run in their own task so they
    // cannot delay routing.
    // Detached: the task ends with the follow runtime.
    let _telemetry = match TelemetryCollector::start(config.telemetry.enable) {
        Ok(collector) => collector.map(|mut collector| {
            let config = config.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(1));
                loop {
                    tick.tick().await;
                    telemetry_sample(&config, &mut collector).await;
                }
            })
        }),
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "goxlr telemetry disabled");
            None
        }
    };
    let mut events = spawn_graph_events();
    let mut last_watch_attempt = Instant::now();
    let mut dirty = true;
    let mut last_sync = Instant::now();
    let mut retry_at: Option<Instant> = None;
    let mut failures = FollowFailureBudget::default();
    let mut last_processing_health = None;

    if !observe_only && let Err(error) = restore_raw_microphone(config) {
        tracing::warn!(error = %error, "cannot restore raw microphone before startup");
    }

    loop {
        tokio::select! {
            result = &mut shutdown => {
                result?;
                if !observe_only {
                    if let Err(error) = restore_raw_microphone(config) {
                        tracing::warn!(error = %error, "cannot restore raw microphone during shutdown");
                    }
                    if let Some(task) = processing.take() {
                        task.stop()?;
                    }
                }
                return Ok(());
            }
            line = async { events.as_mut().expect("guarded by select precondition").next_line().await }, if events.is_some() => {
                match line {
                    Ok(Some(line)) => dirty |= graph_event_relevant(&line),
                    Ok(None) | Err(_) => {
                        tracing::warn!("PipeWire event watcher ended; respawning on next resync");
                        events = None;
                        dirty = true;
                    }
                }
            }
            _ = tick.tick() => {
                // Processor health flips without a PipeWire event; re-route
                // promptly so a failed DSP falls back to the raw mic.
                if processing.is_some() {
                    let health = tokio::task::spawn_blocking(|| {
                        default_control_socket()
                            .ok()
                            .and_then(|path| ControlClient::new(path).status().ok())
                            .map(|status| (status.healthy, status.active))
                    })
                    .await
                    .ok()
                    .flatten();
                    if health != last_processing_health {
                        last_processing_health = health;
                        dirty = true;
                    }
                }
                if !observe_only && let Some(task) = processing.as_mut() {
                    match task.poll() {
                        Ok(Some(result)) => {
                            processing.take();
                            if let Err(error) = restore_raw_microphone(config) {
                                tracing::warn!(error = %error, "cannot restore raw microphone after processing failure");
                            }
                            return match result {
                                Ok(()) => Err(anyhow!("embedded Sonix processing exited unexpectedly")),
                                Err(error) => Err(anyhow::Error::new(error)),
                            };
                        }
                        Ok(None) => {}
                        Err(error) => {
                            processing.take();
                            if let Err(restore_error) = restore_raw_microphone(config) {
                                tracing::warn!(error = %restore_error, "cannot restore raw microphone after processing failure");
                            }
                            return Err(error);
                        }
                    }
                }

                // A dead watcher degrades to per-tick polling; retry it on its
                // own clock because polling keeps resetting `last_sync`.
                if events.is_none() && last_watch_attempt.elapsed() >= FOLLOW_RESYNC {
                    last_watch_attempt = Instant::now();
                    events = spawn_graph_events();
                }
                let resync = last_sync.elapsed() >= FOLLOW_RESYNC
                    || retry_at.is_some_and(|at| Instant::now() >= at);
                if !(dirty || resync || events.is_none()) {
                    continue;
                }
                if resync {
                    goxlr_cache = None;
                }
                dirty = false;
                retry_at = None;
                last_sync = Instant::now();

                let (targets_present, diagnostics, result) =
                    reconcile_for_follow_async(config, observe_only, &mut goxlr_cache).await;
                if diagnostics != last_diagnostics {
                    for diagnostic in &diagnostics {
                        tracing::warn!(diagnostic = %diagnostic, "audio reconciliation diagnostic");
                    }
                    last_diagnostics = diagnostics;
                }
                if let Err(error) = result {
                    tracing::warn!(error = %error, "GoXLR Nexus sync failed during periodic reconciliation");
                    if failures.record_failure(observe_only) {
                        return Err(anyhow!(
                            "GoXLR Nexus gave up after {} consecutive failed reconciliation passes: {error:#}",
                            failures.consecutive
                        ));
                    }
                    // Retry soon instead of waiting for the next full resync.
                    retry_at = Some(Instant::now() + FOLLOW_RETRY);
                } else {
                    failures.record_success();
                }

                if !observe_only && let Some(targets_present) = targets_present {
                    if last_targets_present != Some(targets_present) {
                        goxlr_cache = None;
                        last_targets_present = Some(targets_present);
                        // The processed source appears after startup; route it promptly.
                        dirty = true;
                    }
                    if targets_present && processing.is_none() {
                        match ProcessingTask::start(config) {
                            Ok(task) => processing = Some(task),
                            Err(error) => tracing::warn!(error = %error, "cannot start embedded Sonix processing"),
                        }
                    } else if !targets_present
                        && let Some(task) = processing.take()
                    {
                        if let Err(error) = restore_raw_microphone(config) {
                            tracing::warn!(error = %error, "cannot restore raw microphone after endpoint loss");
                        }
                        if let Err(error) = task.stop() {
                            tracing::warn!(error = %error, "embedded Sonix processing did not stop cleanly");
                        }
                    }
                }
            }
        }
    }
}

type GoxlrCache = Option<(Instant, Result<Arc<Value>, String>)>;

async fn reconcile_for_follow_async(
    config: &Config,
    observe_only: bool,
    goxlr_cache: &mut GoxlrCache,
) -> (Option<bool>, Vec<String>, Result<()>) {
    let config = config.clone();
    let cached_status = goxlr_cache.take();
    match tokio::task::spawn_blocking(move || {
        let mut goxlr_cache = cached_status;
        let mut targets_present = None;
        let mut diagnostics = Vec::new();
        let result = reconcile_for_follow(
            &config,
            observe_only,
            &mut goxlr_cache,
            &mut targets_present,
            &mut diagnostics,
        );
        (goxlr_cache, targets_present, diagnostics, result)
    })
    .await
    {
        Ok((cached_status, targets_present, diagnostics, result)) => {
            *goxlr_cache = cached_status;
            (targets_present, diagnostics, result)
        }
        Err(error) => (
            None,
            Vec::new(),
            Err(anyhow::Error::new(error).context("follow reconciliation task failed")),
        ),
    }
}

async fn watch_shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let mut terminate =
            signal(SignalKind::terminate()).context("failed to install SIGTERM handler")?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => {
                result.context("failed to install or receive Ctrl-C handler")
            }
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c()
            .await
            .context("failed to install or receive Ctrl-C handler")
    }
}

fn reconcile_for_follow(
    config: &Config,
    observe_only: bool,
    goxlr_cache: &mut GoxlrCache,
    targets_present: &mut Option<bool>,
    diagnostics_out: &mut Vec<String>,
) -> Result<()> {
    let now = Instant::now();
    if goxlr_cache
        .as_ref()
        .is_none_or(|(updated, _)| now.duration_since(*updated) >= FOLLOW_RESYNC)
    {
        *goxlr_cache = Some((
            now,
            goxlr_status()
                .map(Arc::new)
                .map_err(|error| format!("{error:#}")),
        ));
    }
    let snapshot = snapshot_with_goxlr_status(goxlr_cache.as_ref().map(|(_, status)| status))?;
    let configured_endpoints_present = follow_targets_present(config, &snapshot);
    *targets_present = Some(configured_endpoints_present);
    let daemon_failure = follow_daemon_failure(
        config,
        &snapshot,
        configured_endpoints_present,
        observe_only,
    );
    let (current_sink, current_source) = current_defaults()?;
    let (operations, status, diagnostics) =
        reconcile_operations(config, &snapshot, &current_sink, &current_source)?;
    if let Err(error) = write_runtime_status(
        if observe_only {
            "observe-only"
        } else {
            "active"
        },
        &status,
        operations.len(),
        &diagnostics,
    ) {
        tracing::warn!(error = %error, "failed to write GoXLR Nexus runtime status");
    }
    *diagnostics_out = diagnostics;
    if observe_only {
        if !operations.is_empty() {
            tracing::warn!(
                %status,
                operations = operations.len(),
                "observe-only routing drift detected"
            );
        }
        return Ok(());
    }
    execute_audio_operations(&operations, false)?;
    match daemon_failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Whether the configured default source and sink are both present.
fn follow_targets_present(config: &Config, snapshot: &Snapshot) -> bool {
    let has_node = |name: &str| snapshot.nodes.iter().any(|node| node.name == name);
    has_node(&config.profile.default_source) && has_node(&config.profile.default_sink)
}

/// A wedged daemon is only a fallback while the GoXLR endpoints are absent.
///
/// `reconcile_operations` deliberately succeeds with a fallback so `apply`
/// and `plan` fail open. In `follow` that same fallback with the endpoints
/// still present would hide the wedged daemon until an operator runs
/// `doctor`, so it must count toward the failure budget instead.
fn follow_daemon_failure(
    config: &Config,
    snapshot: &Snapshot,
    targets_present: bool,
    observe_only: bool,
) -> Option<anyhow::Error> {
    if observe_only || !targets_present {
        return None;
    }
    // Without a configured serial there is nothing to validate. Treat it as a
    // deliberate raw fallback, matching the watchdog's no-op for a null serial.
    if config
        .goxlr_serial
        .as_deref()
        .is_none_or(|serial| serial.trim().is_empty())
    {
        return None;
    }
    usable_goxlr_status(config, snapshot).err().map(|error| {
        error.context(
            "configured GoXLR endpoints are present but the GoXLR daemon status is unusable",
        )
    })
}

async fn telemetry_sample(config: &Config, collector: &mut TelemetryCollector) {
    let tick = collector.next_tick();
    let probe_config = config.clone();
    let probe = tokio::task::spawn_blocking(move || telemetry_probe_blocking(&probe_config, tick))
        .await
        .unwrap_or_else(|error| telemetry::TelemetryProbe::failed(format!("{error:#}")));
    let serial = config.goxlr_serial.as_deref();
    let fx = probe
        .goxlr
        .as_ref()
        .and_then(|status| telemetry::summarize_goxlr(status, serial));
    let (fx_enabled, fx_button, fx_detail) = match &fx {
        Some(state) => (
            state.fx_enabled,
            state.fx_button,
            serde_json::to_value(state).unwrap_or(Value::Null),
        ),
        None => (None, None, Value::Null),
    };
    let fx_baseline = collector.fx_baseline();
    let changed = collector.fx_changed(fx_enabled, fx_button);
    let (processing_summary, retry_delta, dropped_delta) = match &probe.processing {
        Some(status) => {
            let (retry_delta, dropped_delta) =
                collector.counter_deltas(Some(status.retries), Some(status.dropped_frames));
            (
                Some(telemetry::summarize_processing(status)),
                retry_delta,
                dropped_delta,
            )
        }
        None => {
            let _ = collector.counter_deltas(None, None);
            (None, None, None)
        }
    };
    let diagnostics: Vec<String> = [
        ("goxlr", &probe.goxlr_error),
        ("defaults", &probe.defaults_error),
        ("pipewire", &probe.pipewire_error),
    ]
    .into_iter()
    .filter_map(|(probe, error)| {
        error
            .as_ref()
            .map(|error| format!("{probe} probe: {error}"))
    })
    .collect();
    let detail = json!({
        "fx": fx_detail,
        "fxChanged": changed,
        "processing": processing_summary,
        "retryDelta": retry_delta,
        "droppedDelta": dropped_delta,
        "gap": probe.goxlr.is_none(),
        "diagnostics": diagnostics,
    });
    if collector.sample_due(&detail)
        && let Err(error) = collector.record("sample", detail.clone())
    {
        tracing::warn!(error = %format!("{error:#}"), "goxlr telemetry write failed");
        collector.write_failed(fx_baseline);
        return;
    }
    if changed
        && fx.is_some()
        && let Err(error) = collector.record("fxTransition", detail)
    {
        tracing::warn!(error = %format!("{error:#}"), "goxlr telemetry transition write failed");
        collector.write_failed(fx_baseline);
    }
    // Defaults and topology are probed every 5th tick; keep them out of
    // `sample` so unchanged samples deduplicate, and log them on change.
    if probe.defaults.is_some() || probe.pipewire.is_some() {
        let topology = json!({"defaults": probe.defaults, "pipewire": probe.pipewire});
        if collector.topology_changed(&topology)
            && let Err(error) = collector.record("topology", topology)
        {
            tracing::warn!(error = %format!("{error:#}"), "goxlr telemetry topology write failed");
            collector.topology_write_failed();
        }
    }
}

/// FX state needs a fresh `goxlr-client` status every tick to catch button
/// presses; the control socket is in-process. Defaults and topology change
/// rarely, so `pactl` and `pw-dump` run only every 5th tick.
fn telemetry_probe_blocking(config: &Config, tick: u64) -> telemetry::TelemetryProbe {
    let (goxlr, goxlr_error) = match goxlr_status() {
        Ok(status) => (Some(status), None),
        Err(error) => (None, Some(format!("{error:#}"))),
    };
    let processing = default_control_socket()
        .ok()
        .and_then(|path| ControlClient::new(path).status().ok());
    let mut probe = telemetry::TelemetryProbe {
        goxlr,
        goxlr_error,
        processing,
        ..Default::default()
    };
    if !tick.is_multiple_of(5) {
        return probe;
    }
    match current_defaults() {
        Ok((sink, source)) => {
            probe.defaults = Some(json!({"defaultSink": sink, "defaultSource": source}));
        }
        Err(error) => probe.defaults_error = Some(format!("{error:#}")),
    }
    match pipewire_graph(false) {
        Ok(graph) => {
            let present = |name: &str| graph.nodes.iter().any(|node| node.name == name);
            probe.pipewire = Some(json!({
                "nodeCount": graph.nodes.len(),
                "linkCount": graph.links.len(),
                "present": {
                    "defaultSource": present(&config.profile.default_source),
                    "defaultSink": present(&config.profile.default_sink),
                    "monitorSource": present(&config.profile.monitor_source),
                    "processedSource": present(&config.processing.source_name),
                },
            }));
        }
        Err(error) => probe.pipewire_error = Some(format!("{error:#}")),
    }
    probe
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeStatus {
    schema: &'static str,
    mode: &'static str,
    profile: String,
    proposed_operations: usize,
    diagnostics: Vec<String>,
    updated_at: u64,
}

fn write_runtime_status(
    mode: &'static str,
    profile: &str,
    proposed_operations: usize,
    diagnostics: &[String],
) -> Result<()> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("XDG_RUNTIME_DIR is required for runtime status"))?;
    let directory = runtime_dir.join("goxlr-nexus");
    fs::create_dir_all(&directory)
        .with_context(|| format!("create runtime status directory {}", directory.display()))?;
    let status = RuntimeStatus {
        schema: "sonix.goxlr.runtime/v1",
        mode,
        profile: profile.to_string(),
        proposed_operations,
        diagnostics: diagnostics.to_vec(),
        updated_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or_default(),
    };
    let temporary = directory.join("status.json.tmp");
    fs::write(&temporary, serde_json::to_vec_pretty(&status)?)
        .with_context(|| format!("write runtime status {}", temporary.display()))?;
    fs::rename(&temporary, directory.join("status.json"))
        .context("atomically publish GoXLR Nexus runtime status")?;
    Ok(())
}

fn usable_goxlr_status(config: &Config, snapshot: &Snapshot) -> Result<()> {
    let status = snapshot
        .goxlr_status
        .as_ref()
        .map_err(|err| anyhow!("{err}"))?;
    validate_goxlr_status(config, status)
}

fn selected_output_sink<'a>(outputs: &'a OutputNodes, selected_name: &str) -> Option<&'a Node> {
    outputs
        .output_sinks
        .iter()
        .find(|node| node.name == selected_name)
}

fn apply_profile(config: &Config, profile: Profile, dry_run: bool) -> Result<()> {
    match profile {
        Profile::Stream => apply(config, dry_run),
        Profile::Desktop => {
            let snapshot = snapshot()?;
            let jds_name = config
                .jds_sink
                .as_deref()
                .ok_or_else(|| anyhow!("no JDS sink is configured"))?;
            let jds = find_node(&snapshot, jds_name)?;
            run_or_print(dry_run, "pactl", &["set-default-sink", &jds.name])?;
            let source = effective_microphone_node(config, &snapshot)?;
            run_or_print(dry_run, "pactl", &["set-default-source", &source.name])?;
            Ok(())
        }
        Profile::Off => {
            let snapshot = snapshot()?;
            let jds_name = config
                .jds_sink
                .as_deref()
                .ok_or_else(|| anyhow!("no JDS sink is configured"))?;
            let jds = find_node(&snapshot, jds_name)?;
            run_or_print(dry_run, "pactl", &["set-default-sink", &jds.name])
        }
    }
}

fn obs_sync(config: &Config, dry_run: bool) -> Result<()> {
    if !config.obs.enable {
        bail!("OBS integration is disabled; set programs.sonix.goxlr.obs.enable = true");
    }
    let sources = obs_source_plan(config);

    if dry_run {
        println!(
            "would sync {} OBS sources via {}:{}",
            sources.len(),
            config.obs.host,
            config.obs.port
        );
        for source in sources {
            println!("  {}: {}", source.name, source.device_id);
        }
        for name in retired_obs_sources(config) {
            println!("  remove retired {name} if present");
        }
        return Ok(());
    }

    let mut client = ObsClient::connect(config)?;
    let scene = client.target_scene()?;
    let existing_inputs = client.input_names()?;
    let scene_items = client.scene_source_names(&scene)?;
    for source in sources {
        if !existing_inputs.iter().any(|name| name == &source.name) {
            client.create_input(&scene, &source)?;
            println!("created OBS source {} in scene {scene}", source.name);
        } else {
            client.set_input_settings(&source)?;
            if !scene_items.iter().any(|name| name == &source.name) {
                client.create_scene_item(&scene, &source.name)?;
                println!("added existing OBS source {} to scene {scene}", source.name);
            } else {
                println!("updated OBS source {}", source.name);
            }
        }
    }
    for name in retired_obs_sources(config) {
        if existing_inputs.iter().any(|input| input == name) {
            client.remove_input(name)?;
            println!("removed retired OBS source {name}");
        }
    }
    Ok(())
}

fn retired_obs_sources(config: &Config) -> impl Iterator<Item = &'static str> + '_ {
    RETIRED_OBS_SOURCES
        .iter()
        .copied()
        .filter(|name| !config.obs.sources.iter().any(|source| source.name == *name))
}

fn obs_ready(config: &Config) -> Result<()> {
    obs_tcp_connect(config, Duration::from_millis(300)).map(drop)
}

/// Connects to the first reachable resolved OBS address (dual-stack hosts may
/// listen on only one family), bounding each attempt.
fn obs_tcp_connect(config: &Config, timeout: Duration) -> Result<TcpStream> {
    let mut last_error = None;
    for addr in (config.obs.host.as_str(), config.obs.port)
        .to_socket_addrs()
        .context("failed to resolve OBS websocket address")?
    {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(error) => {
                last_error = Some(
                    anyhow!(error).context(format!("OBS websocket is not reachable at {addr}")),
                )
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow!("OBS websocket address did not resolve")))
}

type ObsSocket = WebSocket<MaybeTlsStream<TcpStream>>;

struct ObsClient {
    socket: ObsSocket,
    next_request_id: u64,
}

impl ObsClient {
    fn connect(config: &Config) -> Result<Self> {
        let url = format!("ws://{}:{}", config.obs.host, config.obs.port);
        // Bound every read and write, including the HTTP upgrade, so a stalled
        // OBS cannot hang doctor, status, or sync.
        let stream = obs_tcp_connect(config, OBS_IO_TIMEOUT)
            .with_context(|| format!("failed to connect to OBS websocket at {url}"))?;
        stream.set_read_timeout(Some(OBS_IO_TIMEOUT))?;
        stream.set_write_timeout(Some(OBS_IO_TIMEOUT))?;
        let (mut socket, _) = tungstenite::client(url.as_str(), MaybeTlsStream::Plain(stream))
            .with_context(|| format!("failed to connect to OBS websocket at {url}"))?;
        let hello = read_obs_message(&mut socket, 0).context("OBS did not send a Hello message")?;
        let hello_data: ObsHello = serde_json::from_value(
            hello
                .get("d")
                .cloned()
                .ok_or_else(|| anyhow!("OBS Hello did not include data"))?,
        )
        .context("failed to parse OBS Hello")?;

        let mut identify = json!({"rpcVersion": 1});
        if let Some(auth) = hello_data.authentication {
            let password = read_obs_password(config)?;
            identify["authentication"] =
                Value::String(obs_authentication(&password, &auth.salt, &auth.challenge));
        }
        write_obs_message(&mut socket, 1, identify)?;
        read_obs_message(&mut socket, 2).context("OBS did not accept Identify")?;
        Ok(Self {
            socket,
            next_request_id: 1,
        })
    }

    fn request(&mut self, request_type: &str, request_data: Value) -> Result<Value> {
        let request_id = self.next_request_id.to_string();
        self.next_request_id += 1;
        write_obs_message(
            &mut self.socket,
            6,
            json!({
                "requestType": request_type,
                "requestId": request_id,
                "requestData": request_data,
            }),
        )?;

        loop {
            let response = read_obs_message(&mut self.socket, 7)?;
            let data = response
                .get("d")
                .and_then(Value::as_object)
                .ok_or_else(|| anyhow!("OBS RequestResponse did not include an object payload"))?;
            if data.get("requestId").and_then(Value::as_str) != Some(request_id.as_str()) {
                continue;
            }
            let status: ObsRequestStatus = serde_json::from_value(
                data.get("requestStatus")
                    .cloned()
                    .ok_or_else(|| anyhow!("OBS response missing requestStatus"))?,
            )
            .context("failed to parse OBS requestStatus")?;
            if !status.result {
                bail!(
                    "OBS request {request_type} failed: code={:?} comment={}",
                    status.code,
                    status.comment.unwrap_or_else(|| "none".to_string())
                );
            }
            return Ok(data.get("responseData").cloned().unwrap_or(Value::Null));
        }
    }

    fn target_scene(&mut self) -> Result<String> {
        let response = self.request("GetSceneList", json!({}))?;
        if let Some(scene) = response
            .get("currentProgramSceneName")
            .and_then(Value::as_str)
        {
            return Ok(scene.to_string());
        }
        response
            .get("scenes")
            .and_then(Value::as_array)
            .and_then(|scenes| scenes.first())
            .and_then(|scene| scene.get("sceneName"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .ok_or_else(|| anyhow!("OBS returned no scenes to sync into"))
    }

    fn input_names(&mut self) -> Result<Vec<String>> {
        self.input_names_filtered(json!({}))
    }

    fn input_names_of_kind(&mut self, kind: &str) -> Result<Vec<String>> {
        self.input_names_filtered(json!({"inputKind": kind}))
    }

    fn input_names_filtered(&mut self, filter: Value) -> Result<Vec<String>> {
        let response = self.request("GetInputList", filter)?;
        Ok(response
            .get("inputs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|input| input.get("inputName").and_then(Value::as_str))
            .map(ToOwned::to_owned)
            .collect())
    }

    fn scene_source_names(&mut self, scene: &str) -> Result<Vec<String>> {
        let response = self.request("GetSceneItemList", json!({"sceneName": scene}))?;
        Ok(response
            .get("sceneItems")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| item.get("sourceName").and_then(Value::as_str))
            .map(ToOwned::to_owned)
            .collect())
    }

    /// The input's PulseAudio device; OBS omits `device_id` when it is the default.
    fn input_device(&mut self, input: &str) -> Result<String> {
        let response = self.request("GetInputSettings", json!({"inputName": input}))?;
        Ok(response
            .pointer("/inputSettings/device_id")
            .and_then(Value::as_str)
            .unwrap_or(OBS_DEFAULT_DEVICE)
            .to_string())
    }

    fn create_input(&mut self, scene: &str, source: &ObsSourcePlan) -> Result<()> {
        self.request(
            "CreateInput",
            json!({
                "sceneName": scene,
                "inputName": source.name,
                "inputKind": source.input_kind,
                "inputSettings": obs_input_settings(source),
                "sceneItemEnabled": true,
            }),
        )?;
        Ok(())
    }

    fn set_input_settings(&mut self, source: &ObsSourcePlan) -> Result<()> {
        self.request(
            "SetInputSettings",
            json!({
                "inputName": source.name,
                "inputSettings": obs_input_settings(source),
                "overlay": true,
            }),
        )?;
        Ok(())
    }

    fn remove_input(&mut self, input: &str) -> Result<()> {
        self.request("RemoveInput", json!({"inputName": input}))?;
        Ok(())
    }

    fn create_scene_item(&mut self, scene: &str, source_name: &str) -> Result<()> {
        self.request(
            "CreateSceneItem",
            json!({
                "sceneName": scene,
                "sourceName": source_name,
                "sceneItemEnabled": true,
            }),
        )?;
        Ok(())
    }
}

fn read_obs_message(socket: &mut ObsSocket, expected_op: u64) -> Result<Value> {
    loop {
        let message = socket
            .read()
            .context("failed to read OBS websocket message")?;
        let text = match message {
            Message::Text(text) => text,
            Message::Binary(bytes) => String::from_utf8(bytes.to_vec())
                .context("OBS sent non-UTF-8 binary websocket payload")?
                .into(),
            Message::Ping(_) | Message::Pong(_) => continue,
            Message::Close(frame) => {
                bail!("OBS websocket closed before op {expected_op}: {frame:?}")
            }
            Message::Frame(_) => continue,
        };
        let value: Value =
            serde_json::from_str(&text).context("failed to parse OBS websocket JSON")?;
        if value.get("op").and_then(Value::as_u64) == Some(expected_op) {
            return Ok(value);
        }
    }
}

fn write_obs_message(socket: &mut ObsSocket, op: u64, data: Value) -> Result<()> {
    let text = serde_json::to_string(&json!({"op": op, "d": data}))
        .context("failed to encode OBS websocket message")?;
    socket
        .send(Message::Text(text.into()))
        .context("failed to write OBS websocket message")
}

fn read_obs_password(config: &Config) -> Result<Zeroizing<String>> {
    let Some(path) = &config.obs.password_file else {
        bail!("OBS websocket requires authentication, but no password-file is configured");
    };
    let bytes = Zeroizing::new(
        fs::read(path)
            .with_context(|| format!("failed to read OBS password file {}", path.display()))?,
    );
    let text = std::str::from_utf8(&bytes).context("OBS password file is not valid UTF-8")?;
    Ok(Zeroizing::new(text.trim().to_string()))
}

fn obs_authentication(password: &str, salt: &str, challenge: &str) -> String {
    let secret_input = Zeroizing::new(format!("{password}{salt}"));
    let secret = Zeroizing::new(sha256_base64(secret_input.as_bytes()));
    let response_input = Zeroizing::new(format!("{}{challenge}", secret.as_str()));
    sha256_base64(response_input.as_bytes())
}

fn sha256_base64(bytes: &[u8]) -> String {
    BASE64.encode(Sha256::digest(bytes))
}

fn obs_source_plan(config: &Config) -> Vec<ObsSourcePlan> {
    config
        .obs
        .sources
        .iter()
        .filter(|source| !source.name.is_empty() && !source.device_id.is_empty())
        .map(|source| ObsSourcePlan {
            name: source.name.clone(),
            input_kind: OBS_INPUT_KIND.to_string(),
            device_id: source.device_id.clone(),
        })
        .collect()
}

fn obs_input_settings(source: &ObsSourcePlan) -> Value {
    json!({"device_id": source.device_id})
}

fn default_obs_sources() -> Vec<ObsSourceConfig> {
    [
        ("GoXLR Mic", OBS_DEFAULT_DEVICE),
        ("GoXLR Stream Mix", GOXLR_STREAM_MIX),
        ("GoXLR Sampler", GOXLR_SAMPLER),
    ]
    .into_iter()
    .map(|(name, device_id)| ObsSourceConfig {
        name: name.to_string(),
        device_id: device_id.to_string(),
    })
    .collect()
}

fn snapshot() -> Result<Snapshot> {
    snapshot_with_goxlr_status(None)
}

fn snapshot_with_goxlr_status(
    cached_status: Option<&Result<Arc<Value>, String>>,
) -> Result<Snapshot> {
    let graph = pipewire_graph(false)?;
    Ok(Snapshot {
        nodes: graph.nodes,
        ports: graph.ports,
        links: graph.links,
        goxlr_split_pcm: graph.goxlr_split_pcm,
        goxlr_status: cached_status.cloned().unwrap_or_else(|| {
            goxlr_status()
                .map(Arc::new)
                .map_err(|err| format!("{err:#}"))
        }),
    })
}

fn pipewire_nodes() -> Result<Vec<Node>> {
    Ok(pipewire_graph(true)?.nodes)
}

fn pipewire_graph(include_properties: bool) -> Result<PipewireGraph> {
    let output = command_output_with_timeout(audio_command("pw-dump"), Duration::from_secs(2))
        .context("failed to run pw-dump")?;
    if !output.status.success() {
        bail!(
            "pw-dump failed with status {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    parse_pw_graph_with_properties(&output.stdout, include_properties)
}

fn command_output_with_timeout(mut command: Command, timeout: Duration) -> Result<Output> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn command")?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("command stdout was not piped"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("command stderr was not piped"))?;
    let stdout_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).map(|_| bytes)
    });
    let stderr_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).map(|_| bytes)
    });
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().context("failed to poll command")? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            bail!("command timed out after {}s", timeout.as_secs());
        }
        thread::sleep(Duration::from_millis(10));
    };
    let stdout = stdout_reader
        .join()
        .map_err(|_| anyhow!("command stdout reader panicked"))?
        .context("failed to read command stdout")?;
    let stderr = stderr_reader
        .join()
        .map_err(|_| anyhow!("command stderr reader panicked"))?
        .context("failed to read command stderr")?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

#[cfg(test)]
fn parse_pw_graph(bytes: &[u8]) -> Result<PipewireGraph> {
    parse_pw_graph_with_properties(bytes, true)
}

fn parse_pw_graph_with_properties(bytes: &[u8], include_properties: bool) -> Result<PipewireGraph> {
    let value: Value = serde_json::from_slice(bytes).context("failed to parse pw-dump JSON")?;
    let array = value
        .as_array()
        .ok_or_else(|| anyhow!("pw-dump JSON root was not an array"))?;
    let mut graph = PipewireGraph::default();
    for item in array {
        let object_type = item.get("type").and_then(Value::as_str);
        match object_type {
            Some("PipeWire:Interface:Node") => {
                let Some(props) = item.pointer("/info/props").and_then(Value::as_object) else {
                    continue;
                };
                let Some(name) = props.get("node.name").and_then(Value::as_str) else {
                    continue;
                };
                let properties = if include_properties {
                    props
                        .iter()
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect()
                } else {
                    BTreeMap::new()
                };
                graph.nodes.push(Node {
                    id: checked_pipewire_id(item.get("id"), "node id")?,
                    name: name.to_string(),
                    description: props
                        .get("node.description")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    media_class: props
                        .get("media.class")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    properties,
                });
            }
            Some("PipeWire:Interface:Port") => {
                let Some(info) = item.get("info") else {
                    continue;
                };
                let Some(props) = info.get("props").and_then(Value::as_object) else {
                    continue;
                };
                let Some(node_id) = props.get("node.id").and_then(Value::as_u64) else {
                    continue;
                };
                let Some(name) = props
                    .get("port.name")
                    .or_else(|| props.get("port.alias"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                graph.ports.push(Port {
                    id: checked_pipewire_id(item.get("id"), "port id")?,
                    node_id: u32::try_from(node_id)
                        .with_context(|| format!("PipeWire port node id {node_id} exceeds u32"))?,
                    direction: info
                        .get("direction")
                        .and_then(Value::as_str)
                        .or_else(|| props.get("port.direction").and_then(Value::as_str))
                        .unwrap_or_default()
                        .to_string(),
                    name: name.to_string(),
                    channel: props
                        .get("audio.channel")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                });
            }
            Some("PipeWire:Interface:Link") => {
                let Some(info) = item.get("info") else {
                    continue;
                };
                let Some(output_node_id) = info.get("output-node-id").and_then(Value::as_u64)
                else {
                    continue;
                };
                let Some(output_port_id) = info.get("output-port-id").and_then(Value::as_u64)
                else {
                    continue;
                };
                let Some(input_node_id) = info.get("input-node-id").and_then(Value::as_u64) else {
                    continue;
                };
                let Some(input_port_id) = info.get("input-port-id").and_then(Value::as_u64) else {
                    continue;
                };
                graph.links.push(Link {
                    id: checked_pipewire_id(item.get("id"), "link id")?,
                    output_node_id: u32::try_from(output_node_id).with_context(|| {
                        format!("PipeWire link output node id {output_node_id} exceeds u32")
                    })?,
                    output_port_id: u32::try_from(output_port_id).with_context(|| {
                        format!("PipeWire link output port id {output_port_id} exceeds u32")
                    })?,
                    input_node_id: u32::try_from(input_node_id).with_context(|| {
                        format!("PipeWire link input node id {input_node_id} exceeds u32")
                    })?,
                    input_port_id: u32::try_from(input_port_id).with_context(|| {
                        format!("PipeWire link input port id {input_port_id} exceeds u32")
                    })?,
                    state: info
                        .get("state")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                });
            }
            Some("PipeWire:Interface:Device") => {
                let Some(props) = item.pointer("/info/props").and_then(Value::as_object) else {
                    continue;
                };
                if props
                    .get("device.name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| name.starts_with(GOXLR_ALSA_CARD_PREFIX))
                {
                    graph.goxlr_split_pcm =
                        Some(props.get("api.alsa.split-enable") != Some(&Value::Bool(false)));
                }
            }
            _ => {}
        }
    }
    Ok(graph)
}

fn checked_pipewire_id(value: Option<&Value>, field: &str) -> Result<u32> {
    let value = value
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow!("PipeWire object is missing numeric {field}"))?;
    u32::try_from(value)
        .with_context(|| format!("PipeWire {field} {value} exceeds the supported u32 range"))
}

fn goxlr_status_command() -> Command {
    let mut command = audio_command("goxlr-client");
    // goxlr-client's default Tokio runtime starts one worker per CPU (33 tasks
    // on a 32-core host); a telemetry probe overlapping a reconcile probe then
    // exceeds the unit's TasksMax=64 and the forks fail.
    command
        .args(["--status-json"])
        .env("TOKIO_WORKER_THREADS", "1");
    command
}

fn goxlr_status() -> Result<Value> {
    let output = command_output_with_timeout(goxlr_status_command(), Duration::from_secs(5))
        .context("failed to run goxlr-client --status-json")?;
    if !output.status.success() {
        bail!(
            "goxlr-client --status-json failed with status {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    serde_json::from_slice(&output.stdout).context("failed to parse goxlr-client JSON")
}

fn validate_goxlr_status(config: &Config, status: &Value) -> Result<()> {
    let Some(serial) = config.goxlr_serial.as_deref() else {
        bail!("no GoXLR serial is configured");
    };
    let mixers = status
        .get("mixers")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("goxlr-client JSON has no mixers object"))?;
    let mixer = mixers.get(serial).ok_or_else(|| {
        anyhow!(
            "GoXLR serial {} is missing from goxlr-client status; available serials: {}",
            serial,
            mixers.keys().cloned().collect::<Vec<_>>().join(", ")
        )
    })?;
    let device_type = mixer
        .pointer("/hardware/device_type")
        .and_then(Value::as_str);
    if device_type != Some("Full") {
        bail!("configured GoXLR is not a full GoXLR: device_type={device_type:?}");
    }
    Ok(())
}

fn effective_microphone_name(config: &Config) -> String {
    let Some(socket) = default_control_socket().ok() else {
        return config.profile.default_source.clone();
    };
    match ControlClient::new(socket).status() {
        Ok(status) if status.daemon_running && status.healthy && status.active => {
            status.processed_source
        }
        _ => config.profile.default_source.clone(),
    }
}

fn effective_microphone_node(config: &Config, snapshot: &Snapshot) -> Result<Node> {
    let name = effective_microphone_name(config);
    find_node(snapshot, &name).or_else(|error| {
        if name != config.profile.default_source {
            eprintln!("warn: processed microphone is unavailable ({error:#}); using raw GoXLR mic");
        }
        find_node(snapshot, &config.profile.default_source)
    })
}

fn required_nodes(config: &Config, snapshot: &Snapshot) -> Result<RequiredNodes> {
    Ok(RequiredNodes {
        outputs: output_nodes(config, snapshot)?,
        default_source: effective_microphone_node(config, snapshot)?,
        monitor_source: find_node(snapshot, &config.profile.monitor_source)?,
    })
}

fn output_nodes(config: &Config, snapshot: &Snapshot) -> Result<OutputNodes> {
    let fallback_name = config
        .fallback_sink
        .as_deref()
        .or(config.jds_sink.as_deref());
    let configured_fallback = fallback_name.and_then(|name| find_node(snapshot, name).ok());
    let mut output_sinks = Vec::new();
    for name in &config.output_sinks {
        match find_node(snapshot, name) {
            Ok(node) => output_sinks.push(node),
            Err(err) => eprintln!("warn: configured output sink {name} is unavailable: {err:#}"),
        }
    }
    if let Some(fallback_sink) = &configured_fallback
        && !output_sinks
            .iter()
            .any(|node| node.name == fallback_sink.name)
    {
        output_sinks.push(fallback_sink.clone());
    }

    let fallback_sink = configured_fallback
        .or_else(|| output_sinks.first().cloned())
        .ok_or_else(|| anyhow!("none of the configured output sinks is currently present"))?;

    Ok(OutputNodes {
        output_sinks,
        fallback_sink,
    })
}

fn find_node(snapshot: &Snapshot, name: &str) -> Result<Node> {
    snapshot
        .nodes
        .iter()
        .find(|node| node.name == name)
        .cloned()
        .ok_or_else(|| {
            let relevant = snapshot
                .nodes
                .iter()
                .filter(|node| {
                    node.name.contains("GoXLR")
                        || node.name.contains("JDS")
                        || node.name.contains("ThinkPad")
                        || node.name.contains("Lenovo")
                })
                .map(|node| node.name.clone())
                .collect::<Vec<_>>()
                .join(", ");
            anyhow!("required PipeWire node {name} is missing; observed relevant nodes: {relevant}")
        })
}

fn current_defaults() -> Result<(String, String)> {
    let mut command = audio_command("pactl");
    command.args(["--format=json", "info"]);
    let output = command_output_with_timeout(command, Duration::from_secs(2))
        .context("failed to inspect PipeWire default audio nodes")?;
    if !output.status.success() {
        bail!(
            "pactl info failed with status {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let info: Value = serde_json::from_slice(&output.stdout)
        .context("failed to parse pactl default-audio JSON")?;
    let sink = info
        .get("default_sink_name")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("pactl info did not report default_sink_name"))?;
    let source = info
        .get("default_source_name")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("pactl info did not report default_source_name"))?;
    Ok((sink.to_string(), source.to_string()))
}

fn sink_volume_percent(name: &str) -> Result<Option<u32>> {
    let mut command = audio_command("pactl");
    command.args(["get-sink-volume", name]);
    let output = command_output_with_timeout(command, Duration::from_secs(2))
        .context("failed to inspect sink volumes")?;
    if !output.status.success() {
        bail!(
            "pactl get-sink-volume {name} failed with status {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .filter_map(|value| value.strip_suffix('%'))
        .filter_map(|value| value.parse::<u32>().ok())
        .max())
}

fn run_or_print(dry_run: bool, program: &str, args: &[&str]) -> Result<()> {
    if dry_run {
        println!("would run: {} {}", program, args.join(" "));
        return Ok(());
    }
    let mut command = audio_command(program);
    command.args(args);
    let output = command_output_with_timeout(command, Duration::from_secs(2))
        .with_context(|| format!("failed to run {program}"))?;
    if !output.status.success() {
        bail!(
            "{program} {} failed with status {}",
            args.join(" "),
            output.status
        );
    }
    Ok(())
}

fn audio_command(program: &str) -> Command {
    Command::new(program)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_pcm_check_reads_the_goxlr_device() {
        let dump = |props: &str| {
            let json = format!(
                r#"[{{"id":1,"type":"PipeWire:Interface:Device","info":{{"props":{{"device.name":"alsa_card.usb-TC-Helicon_GoXLR-00"{props}}}}}}}]"#
            );
            split_pcm_check(parse_pw_graph(json.as_bytes()).unwrap().goxlr_split_pcm)
        };
        assert!(matches!(
            dump(r#","api.alsa.split-enable":true"#),
            Some(Check::Ok(_))
        ));
        assert!(matches!(dump(""), Some(Check::Ok(_))));
        assert!(matches!(
            dump(r#","api.alsa.split-enable":false"#),
            Some(Check::Warn(_))
        ));
        assert!(split_pcm_check(parse_pw_graph(b"[]").unwrap().goxlr_split_pcm).is_none());
    }

    #[test]
    fn follow_wakes_only_for_routing_events() {
        for line in [
            "Event 'new' on source #91",
            "Event 'remove' on sink #56",
            "Event 'change' on card #58",
            "Event 'change' on server #-1",
        ] {
            assert!(graph_event_relevant(line), "{line}");
        }
        for line in [
            "Event 'change' on sink-input #142",
            "Event 'new' on source-output #7",
            "Event 'remove' on client #113",
        ] {
            assert!(!graph_event_relevant(line), "{line}");
        }
    }

    #[test]
    fn parses_pipewire_nodes() {
        let json = br#"[
          {"id": 1, "type":"PipeWire:Interface:Node","info":{"props":{
            "node.name":"alsa_output.usb-TC-Helicon_GoXLR-00.HiFi__Speaker__sink",
            "node.description":"GoXLR System",
            "media.class":"Audio/Sink"
          }}},
          {"type":"PipeWire:Interface:Client","info":{"props":{"node.name":"ignored"}}}
        ]"#;
        let nodes = parse_pw_graph(json).unwrap().nodes;
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].description.as_deref(), Some("GoXLR System"));
        assert_eq!(
            nodes[0].properties.get("node.name").and_then(Value::as_str),
            Some("alsa_output.usb-TC-Helicon_GoXLR-00.HiFi__Speaker__sink")
        );
    }

    #[test]
    fn parses_pipewire_ports_and_links() {
        let json = br#"[
          {"id": 10, "type":"PipeWire:Interface:Node","info":{"props":{"node.name":"source","media.class":"Audio/Source"}}},
          {"id": 20, "type":"PipeWire:Interface:Node","info":{"props":{"node.name":"sink","media.class":"Audio/Sink"}}},
          {"id": 11, "type":"PipeWire:Interface:Port","info":{"direction":"output","props":{"node.id":10,"port.name":"capture_FL","audio.channel":"FL"}}},
          {"id": 21, "type":"PipeWire:Interface:Port","info":{"direction":"input","props":{"node.id":20,"port.name":"playback_FL","audio.channel":"FL"}}},
          {"id": 30, "type":"PipeWire:Interface:Link","info":{"output-node-id":10,"output-port-id":11,"input-node-id":20,"input-port-id":21,"state":"active"}}
        ]"#;
        let graph = parse_pw_graph(json).unwrap();
        assert_eq!(graph.nodes.len(), 2);
        assert_eq!(graph.ports.len(), 2);
        assert_eq!(graph.ports[0].channel.as_deref(), Some("FL"));
        assert_eq!(graph.links.len(), 1);
        assert_eq!(graph.links[0].output_port_id, 11);
    }

    #[test]
    fn rejects_pipewire_ids_that_do_not_fit_internal_types() {
        let json = br#"[
          {"id": 4294967296, "type":"PipeWire:Interface:Node","info":{"props":{"node.name":"source","media.class":"Audio/Source"}}}
        ]"#;
        let error = parse_pw_graph(json).unwrap_err();
        assert!(error.to_string().contains("node id"));
    }

    #[test]
    fn escapes_nix_interpolation_in_adoption_output() {
        assert_eq!(
            nix_quote("sink${builtins.abort \"x\"}\nnext"),
            "sink\\${builtins.abort \\\"x\\\"}\\nnext"
        );
    }

    #[test]
    fn validates_configured_serial() {
        let status: Value = serde_json::json!({
            "mixers": {
                "S200805412CQK": {
                    "hardware": {
                        "device_type": "Full"
                    }
                }
            }
        });
        let config = Config {
            goxlr_serial: Some("S200805412CQK".to_string()),
            ..Config::default()
        };
        validate_goxlr_status(&config, &status).unwrap();
    }

    #[test]
    fn rejects_missing_serial() {
        let status: Value = serde_json::json!({"mixers": {}});
        let config = Config {
            goxlr_serial: Some("S200805412CQK".to_string()),
            ..Config::default()
        };
        let err = validate_goxlr_status(&config, &status).unwrap_err();
        assert!(err.to_string().contains("S200805412CQK"));
    }

    #[test]
    fn goxlr_status_command_caps_client_runtime_threads() {
        let command = goxlr_status_command();
        assert!(command.get_envs().any(|(key, value)| {
            key == "TOKIO_WORKER_THREADS" && value == Some(std::ffi::OsStr::new("1"))
        }));
    }

    #[test]
    fn goxlr_status_error_is_not_usable() {
        let snapshot = Snapshot {
            nodes: vec![],
            ports: vec![],
            links: vec![],
            goxlr_split_pcm: None,
            goxlr_status: Err("goxlr-client --status-json failed".to_string()),
        };
        let err = usable_goxlr_status(&Config::default(), &snapshot).unwrap_err();
        assert!(err.to_string().contains("goxlr-client"));
    }

    const FOLLOW_SERIAL: &str = "S200805412CQK";
    const FOLLOW_FALLBACK: &str = "alsa_output.example_jds";

    fn follow_config() -> Config {
        Config {
            fallback_sink: Some(FOLLOW_FALLBACK.to_string()),
            output_sinks: vec![FOLLOW_FALLBACK.to_string()],
            goxlr_serial: Some(FOLLOW_SERIAL.to_string()),
            ..Config::default()
        }
    }

    fn full_mixer_status() -> Value {
        serde_json::json!({
            "mixers": {
                FOLLOW_SERIAL: {"hardware": {"device_type": "Full"}}
            }
        })
    }

    fn follow_snapshot(
        goxlr_status: Result<Value, String>,
        with_goxlr_endpoints: bool,
    ) -> Snapshot {
        let mut nodes = vec![test_node_with_id(1, FOLLOW_FALLBACK, "Audio/Sink")];
        if with_goxlr_endpoints {
            nodes.push(test_node_with_id(2, GOXLR_SYSTEM, "Audio/Sink"));
            nodes.push(test_node_with_id(3, GOXLR_CHAT_MIC, "Audio/Source"));
        }
        Snapshot {
            nodes,
            ports: Vec::new(),
            links: Vec::new(),
            goxlr_split_pcm: None,
            goxlr_status: goxlr_status.map(Arc::new),
        }
    }

    #[test]
    fn follow_counts_a_wedged_daemon_while_the_goxlr_endpoints_are_present() {
        let config = follow_config();
        let snapshot = follow_snapshot(
            Err("goxlr-client --status-json failed: command timed out after 5s".to_string()),
            true,
        );
        // `reconcile_operations` intentionally fails open for apply/plan.
        let (operations, status, diagnostics) =
            reconcile_operations(&config, &snapshot, GOXLR_SYSTEM, GOXLR_SYSTEM).unwrap();
        assert_eq!(status, "fallback");
        assert_eq!(
            operations,
            vec![AudioOperation::SetDefaultSink(FOLLOW_FALLBACK.to_string())]
        );
        assert!(
            diagnostics[0].contains("GoXLR profile unavailable"),
            "fallback must stay visible: {diagnostics:?}"
        );

        // Follow must also count it as a failure, or the budget never trips.
        let error = follow_daemon_failure(
            &config,
            &snapshot,
            follow_targets_present(&config, &snapshot),
            false,
        )
        .expect("a wedged daemon with live endpoints is a follow failure");
        assert!(
            format!("{error:#}").contains("configured GoXLR endpoints"),
            "{error:#}"
        );
    }

    #[test]
    fn follow_keeps_the_unplugged_device_fallback_failure_free() {
        let config = follow_config();
        let snapshot = follow_snapshot(Err("goxlr-client --status-json failed".to_string()), false);
        assert!(!follow_targets_present(&config, &snapshot));
        // The raw fallback still routes to the configured desktop sink.
        let (operations, status, _) =
            reconcile_operations(&config, &snapshot, GOXLR_SYSTEM, GOXLR_SYSTEM).unwrap();
        assert_eq!(status, "fallback");
        assert_eq!(
            operations,
            vec![AudioOperation::SetDefaultSink(FOLLOW_FALLBACK.to_string())]
        );
        assert!(
            follow_daemon_failure(&config, &snapshot, false, false).is_none(),
            "an absent device is a deliberate fallback, not a daemon failure"
        );
    }

    #[test]
    fn follow_daemon_failures_never_trip_the_budget_in_observe_only() {
        let config = follow_config();
        let snapshot = follow_snapshot(Err("goxlr-client --status-json hung".to_string()), true);
        let targets_present = follow_targets_present(&config, &snapshot);
        assert!(
            follow_daemon_failure(&config, &snapshot, targets_present, true).is_none(),
            "observe-only must keep reporting drift without failing"
        );
        let mut budget = FollowFailureBudget::default();
        for _ in 0..FOLLOW_FAILURE_BUDGET * 2 {
            assert!(!budget.record_failure(true));
        }
    }

    #[test]
    fn follow_failure_budget_exhausts_after_consecutive_wedged_passes() {
        let config = follow_config();
        let snapshot = follow_snapshot(Err("goxlr-client --status-json hung".to_string()), true);
        let targets_present = follow_targets_present(&config, &snapshot);
        let mut budget = FollowFailureBudget::default();
        for pass in 1..=FOLLOW_FAILURE_BUDGET {
            let (_, status, _) =
                reconcile_operations(&config, &snapshot, GOXLR_SYSTEM, GOXLR_SYSTEM).unwrap();
            assert_eq!(status, "fallback", "pass {pass}");
            assert!(follow_daemon_failure(&config, &snapshot, targets_present, false).is_some());
            assert_eq!(
                budget.record_failure(false),
                pass == FOLLOW_FAILURE_BUDGET,
                "pass {pass}"
            );
        }
    }

    #[test]
    fn follow_failure_budget_resets_after_a_recovered_daemon() {
        let config = follow_config();
        let wedged = follow_snapshot(Err("goxlr-client --status-json hung".to_string()), true);
        let healthy = follow_snapshot(Ok(full_mixer_status()), true);
        let targets_present = follow_targets_present(&config, &healthy);
        assert!(follow_daemon_failure(&config, &healthy, targets_present, false).is_none());

        let mut budget = FollowFailureBudget::default();
        for _ in 0..FOLLOW_FAILURE_BUDGET - 1 {
            assert!(follow_daemon_failure(&config, &wedged, targets_present, false).is_some());
            assert!(!budget.record_failure(false));
        }
        budget.record_success();
        for _ in 0..FOLLOW_FAILURE_BUDGET - 1 {
            assert!(!budget.record_failure(false));
        }
        assert!(
            budget.record_failure(false),
            "a recovered pass must restore the full budget"
        );
    }

    #[cfg(unix)]
    #[test]
    fn reconcile_for_follow_counts_the_daemon_failure_after_running_fallback() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "sonix-follow-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        fs::create_dir_all(root.join("bin")).expect("create shim dir");
        fs::create_dir_all(root.join("runtime")).expect("create runtime dir");
        fs::create_dir_all(root.join("state")).expect("create state dir");
        fs::create_dir_all(root.join("home")).expect("create home dir");

        let shim = |name: &str, body: String| {
            let path = root.join("bin").join(name);
            fs::write(&path, format!("#!/bin/sh\n{body}")).expect("write shim");
            let mut permissions = fs::metadata(&path).expect("shim metadata").permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&path, permissions).expect("chmod shim");
        };

        shim(
            "pw-dump",
            format!("cat '{}'\n", root.join("pw-dump.json").display()),
        );
        shim(
            "goxlr-client",
            format!("cat '{}'\n", root.join("goxlr-status.json").display()),
        );
        shim(
            "pactl",
            format!(
                r#"if [ "$1" = "--format=json" ] && [ "$2" = "info" ]; then
  cat '{}'
  exit 0
fi
printf '%s\n' "$*" >> '{}'
exit 0
"#,
                root.join("pactl.json").display(),
                root.join("audio.log").display(),
            ),
        );
        shim(
            "pw-link",
            format!(
                "printf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
                root.join("audio.log").display()
            ),
        );

        let path = match std::env::var_os("PATH") {
            Some(existing) => std::env::join_paths(
                std::iter::once(root.join("bin")).chain(std::env::split_paths(&existing)),
            )
            .expect("join PATH"),
            None => root.join("bin").into_os_string(),
        };
        let mut command = Command::new(std::env::current_exe().expect("current test executable"));
        command
            .args([
                "--exact",
                "--ignored",
                "--nocapture",
                "tests::reconcile_for_follow_contract_subprocess",
            ])
            .env("PATH", path)
            .env("SONIX_TEST_ROOT", &root)
            .env("HOME", root.join("home"))
            .env("XDG_CONFIG_HOME", root.join("home"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_RUNTIME_DIR", root.join("runtime"));
        let output = command_output_with_timeout(command, Duration::from_secs(10))
            .expect("run reconcile_for_follow subprocess");
        let completed = root.join("completed").exists();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let _ = fs::remove_dir_all(&root);

        assert!(
            output.status.success() && completed,
            "reconcile_for_follow subprocess must run and pass: {text}"
        );
    }

    /// Runs in a child test binary so the shimmed PATH and XDG directories
    /// stay scoped to that process.
    #[cfg(unix)]
    #[test]
    #[ignore = "driven by reconcile_for_follow_counts_the_daemon_failure_after_running_fallback"]
    fn reconcile_for_follow_contract_subprocess() {
        let Some(root) = std::env::var_os("SONIX_TEST_ROOT") else {
            return;
        };
        let root = PathBuf::from(root);
        let config = Config {
            fallback_sink: Some(FOLLOW_FALLBACK.to_string()),
            output_sinks: vec![FOLLOW_FALLBACK.to_string()],
            goxlr_serial: Some(FOLLOW_SERIAL.to_string()),
            ..Config::default()
        };
        let no_serial_config = Config {
            goxlr_serial: None,
            ..config.clone()
        };
        let log_path = root.join("audio.log");
        let status_path = root.join("goxlr-status.json");
        let node = |id: u64, name: &str, media_class: &str| {
            serde_json::json!({
                "id": id,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "state": "idle",
                    "props": {"node.name": name, "media.class": media_class},
                },
            })
        };
        let present = serde_json::json!([
            node(1, FOLLOW_FALLBACK, "Audio/Sink"),
            node(2, GOXLR_SYSTEM, "Audio/Sink"),
            node(3, GOXLR_CHAT_MIC, "Audio/Source"),
        ]);
        let unplugged = serde_json::json!([node(1, FOLLOW_FALLBACK, "Audio/Sink")]);

        fs::write(
            root.join("pactl.json"),
            serde_json::to_vec(&serde_json::json!({
                "default_sink_name": GOXLR_SYSTEM,
                "default_source_name": GOXLR_CHAT_MIC,
            }))
            .expect("serialize pactl info"),
        )
        .expect("write pactl info");
        fs::write(&status_path, "not json").expect("write malformed status");

        // Endpoints present: fall back first, then report the daemon failure.
        fs::write(
            root.join("pw-dump.json"),
            serde_json::to_vec(&present).expect("serialize graph"),
        )
        .expect("write graph");
        fs::write(&log_path, "").expect("clear audio log");
        let mut cache = None;
        let mut targets = None;
        let mut diagnostics = Vec::new();
        let result =
            reconcile_for_follow(&config, false, &mut cache, &mut targets, &mut diagnostics);
        let error = match result {
            Ok(()) => panic!("a wedged daemon with live endpoints must fail the pass"),
            Err(error) => format!("{error:#}"),
        };
        assert!(error.contains("configured GoXLR endpoints"), "{error}");
        assert_eq!(targets, Some(true));
        assert!(!diagnostics.is_empty(), "fallback diagnostics must survive");
        let log = fs::read_to_string(&log_path).expect("read audio log");
        assert!(log.contains("set-default-sink"), "{log}");
        assert!(log.contains(FOLLOW_FALLBACK), "{log}");

        // Unplugged: the raw fallback is deliberate and the pass succeeds.
        fs::write(
            root.join("pw-dump.json"),
            serde_json::to_vec(&unplugged).expect("serialize graph"),
        )
        .expect("write graph");
        fs::write(&log_path, "").expect("clear audio log");
        let mut cache = None;
        let mut targets = None;
        let mut diagnostics = Vec::new();
        let result =
            reconcile_for_follow(&config, false, &mut cache, &mut targets, &mut diagnostics);
        assert!(
            result.is_ok(),
            "an unplugged device must fall back successfully: {result:?}"
        );
        assert_eq!(targets, Some(false));
        let log = fs::read_to_string(&log_path).expect("read audio log");
        assert!(log.contains("set-default-sink"), "{log}");

        // No serial configured: deliberate raw fallback, not a daemon failure.
        fs::write(
            root.join("pw-dump.json"),
            serde_json::to_vec(&present).expect("serialize graph"),
        )
        .expect("write graph");
        fs::write(&log_path, "").expect("clear audio log");
        let mut cache = None;
        let mut targets = None;
        let mut diagnostics = Vec::new();
        let result = reconcile_for_follow(
            &no_serial_config,
            false,
            &mut cache,
            &mut targets,
            &mut diagnostics,
        );
        assert!(
            result.is_ok(),
            "a deliberately unconfigured serial must fall back successfully: {result:?}"
        );
        assert_eq!(targets, Some(true));
        let log = fs::read_to_string(&log_path).expect("read audio log");
        assert!(log.contains("set-default-sink"), "{log}");

        // Observe-only: report the drift, never execute the fallback.
        fs::write(
            root.join("pw-dump.json"),
            serde_json::to_vec(&present).expect("serialize graph"),
        )
        .expect("write graph");
        fs::write(&log_path, "").expect("clear audio log");
        let mut cache = None;
        let mut targets = None;
        let mut diagnostics = Vec::new();
        let result =
            reconcile_for_follow(&config, true, &mut cache, &mut targets, &mut diagnostics);
        assert!(result.is_ok(), "observe-only must not fail: {result:?}");
        assert_eq!(targets, Some(true));
        assert!(
            fs::read_to_string(&log_path)
                .expect("read audio log")
                .is_empty(),
            "observe-only must not mutate audio"
        );

        fs::write(root.join("completed"), "ok").expect("write completion marker");
    }

    #[cfg(unix)]
    #[test]
    fn restore_raw_microphone_only_sets_a_present_source() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "sonix-raw-mic-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        fs::create_dir(&root).expect("create shim dir");
        for (name, body) in [
            (
                "pw-dump",
                "IFS= read -r dump < pw-dump.json || exit 1\nprintf '%s\\n' \"$dump\"",
            ),
            ("pactl", "printf '%s\\n' \"$@\" >> pactl.log"),
        ] {
            let path = root.join(name);
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write shim");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod shim");
        }

        let mut command = Command::new(std::env::current_exe().expect("current test executable"));
        command
            .args([
                "--exact",
                "--ignored",
                "tests::restore_raw_microphone_contract_subprocess",
            ])
            .current_dir(&root)
            .env("SONIX_RAW_MIC_TEST", "1")
            .env("PATH", &root);
        let output = command_output_with_timeout(command, Duration::from_secs(10))
            .expect("run raw mic test subprocess");
        let log = fs::read_to_string(root.join("pactl.log"));
        let _ = fs::remove_dir_all(&root);

        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            log.expect("read pactl log"),
            "set-default-source\nraw_mic\n"
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "driven by restore_raw_microphone_only_sets_a_present_source"]
    fn restore_raw_microphone_contract_subprocess() {
        if std::env::var_os("SONIX_RAW_MIC_TEST").is_none() {
            return;
        }
        let mut config = Config::default();
        config.profile.default_source = "raw_mic".into();
        let node = |id, name, class| {
            serde_json::json!({
                "id": id, "type": "PipeWire:Interface:Node",
                "info": {"props": {"node.name": name, "media.class": class}},
            })
        };
        let write_graph = |nodes| {
            fs::write("pw-dump.json", format!("{nodes}\n")).expect("write PipeWire graph");
        };

        // Losing only the sink must not block restoring the mic.
        write_graph(serde_json::json!([node(1, "raw_mic", "Audio/Source")]));
        restore_raw_microphone(&config).expect("restore surviving mic");
        assert!(
            Path::new("pactl.log").exists(),
            "pactl must run for the surviving mic"
        );

        write_graph(serde_json::json!([
            node(1, "raw_mic", "Audio/Sink"),
            node(2, "other_mic", "Audio/Source"),
        ]));
        restore_raw_microphone(&config).expect("leave default alone without the configured mic");

        fs::remove_file("pw-dump.json").expect("remove PipeWire graph");
        let error = restore_raw_microphone(&config).expect_err("propagate the PipeWire error");
        assert!(error.to_string().contains("pw-dump failed"), "{error:#}");
    }

    #[test]
    fn parses_configured_output_sinks() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "outputSinks": [
                "alsa_output.example_jds",
                "alsa_output.example_thinkpad"
            ]
        }))
        .unwrap();
        assert_eq!(
            config.output_sinks,
            vec!["alsa_output.example_jds", "alsa_output.example_thinkpad"]
        );
    }

    #[test]
    fn accepts_legacy_processing_enable_field() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "processing": {"enable": false}
        }))
        .unwrap();
        config.validate().unwrap();
        assert_eq!(config.processing.enable, Some(false));
    }

    #[test]
    fn embedded_processing_uses_configured_stream_formats() {
        let mut config = Config::default();
        config.profile.capture_sample_rate = 44_100;
        config.profile.capture_channels = 1;
        config.profile.render_sample_rate = 96_000;
        config.profile.render_channels = 2;
        let runtime = processing_runtime_config(&config).unwrap();
        assert_eq!(runtime.format().sample_rate_hz(), 44_100);
        assert_eq!(runtime.format().channels(), 1);
        assert_eq!(runtime.render_format().sample_rate_hz(), 96_000);
        assert_eq!(runtime.render_format().channels(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn pipewire_probe_has_a_hard_timeout() {
        let error = command_output_with_timeout(
            {
                let mut command = Command::new("sh");
                command.args(["-c", "sleep 1"]);
                command
            },
            Duration::from_millis(20),
        )
        .unwrap_err();
        assert!(error.to_string().contains("timed out"));
    }

    #[test]
    fn evaluates_checked_in_pkl_config() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("config.example.pkl");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let config = runtime.block_on(load_config(Some(&path))).unwrap();

        assert_eq!(config.goxlr_serial.as_deref(), Some("S200805412CQK"));
        assert_eq!(config.output_sinks.len(), 2);
        assert_eq!(config.obs.sources.len(), 3);
        assert_eq!(config.profile.capture_sample_rate, 48_000);
        assert_eq!(config.profile.capture_channels, 2);
    }

    #[test]
    fn selected_supported_output_tracks_current_default_sink() {
        let required =
            output_nodes_for_outputs(["alsa_output.example_jds", "alsa_output.example_thinkpad"]);
        let selected = selected_output_sink(&required, "alsa_output.example_thinkpad").unwrap();
        assert_eq!(selected.name, "alsa_output.example_thinkpad");
    }

    #[test]
    fn unsupported_output_is_not_selected() {
        let required =
            output_nodes_for_outputs(["alsa_output.example_jds", "alsa_output.example_thinkpad"]);
        assert!(
            selected_output_sink(
                &required,
                "alsa_output.usb-Generic_USB_Audio-00.HiFi__Speaker__sink"
            )
            .is_none()
        );
    }

    #[test]
    fn settled_monitor_graph_produces_no_link_operations() {
        let source = test_node_with_id(1, GOXLR_STREAM_MIX, "Audio/Source");
        let output = test_node_with_id(2, "alsa_output.example_thinkpad", "Audio/Sink");
        let required = RequiredNodes {
            outputs: OutputNodes {
                output_sinks: vec![output.clone()],
                fallback_sink: output.clone(),
            },
            default_source: test_node_with_id(3, GOXLR_CHAT_MIC, "Audio/Source"),
            monitor_source: source.clone(),
        };
        let snapshot = Snapshot {
            nodes: vec![source.clone(), output.clone()],
            ports: vec![
                test_port(11, 1, "output", "capture_FL", "FL"),
                test_port(12, 1, "output", "capture_FR", "FR"),
                test_port(21, 2, "input", "playback_FL", "FL"),
                test_port(22, 2, "input", "playback_FR", "FR"),
            ],
            links: vec![
                Link {
                    id: 31,
                    output_node_id: 1,
                    output_port_id: 11,
                    input_node_id: 2,
                    input_port_id: 21,
                    state: Some("active".to_string()),
                },
                Link {
                    id: 32,
                    output_node_id: 1,
                    output_port_id: 12,
                    input_node_id: 2,
                    input_port_id: 22,
                    state: Some("active".to_string()),
                },
            ],
            goxlr_split_pcm: None,
            goxlr_status: Ok(Arc::new(Value::Null)),
        };
        let (connect, disconnect) = monitor_link_operations(&snapshot, &required, &output).unwrap();
        assert!(connect.is_empty());
        assert!(disconnect.is_empty());
    }

    #[test]
    fn missing_monitor_channel_connects_only_that_channel() {
        let source = test_node_with_id(1, GOXLR_STREAM_MIX, "Audio/Source");
        let output = test_node_with_id(2, "alsa_output.example_thinkpad", "Audio/Sink");
        let required = RequiredNodes {
            outputs: OutputNodes {
                output_sinks: vec![output.clone()],
                fallback_sink: output.clone(),
            },
            default_source: test_node_with_id(3, GOXLR_CHAT_MIC, "Audio/Source"),
            monitor_source: source.clone(),
        };
        let snapshot = Snapshot {
            nodes: vec![source.clone(), output.clone()],
            ports: vec![
                test_port(11, 1, "output", "capture_FL", "FL"),
                test_port(12, 1, "output", "capture_FR", "FR"),
                test_port(21, 2, "input", "playback_FL", "FL"),
                test_port(22, 2, "input", "playback_FR", "FR"),
            ],
            links: vec![Link {
                id: 31,
                output_node_id: 1,
                output_port_id: 11,
                input_node_id: 2,
                input_port_id: 21,
                state: Some("active".to_string()),
            }],
            goxlr_split_pcm: None,
            goxlr_status: Ok(Arc::new(Value::Null)),
        };
        let (connect, disconnect) = monitor_link_operations(&snapshot, &required, &output).unwrap();
        assert_eq!(connect.len(), 1);
        assert!(matches!(
            &connect[0],
            AudioOperation::Connect { source_port, sink_port, .. }
                if source_port == "capture_FR" && sink_port == "playback_FR"
        ));
        assert!(disconnect.is_empty());
    }

    #[test]
    fn builds_default_obs_source_plan() {
        let mut config = Config::default();
        config.obs.enable = true;
        let plan = obs_source_plan(&config);
        assert_eq!(plan.len(), 3);
        assert_eq!(plan[0].name, "GoXLR Mic");
        assert_eq!(plan[0].input_kind, OBS_INPUT_KIND);
        assert_eq!(plan[0].device_id, OBS_DEFAULT_DEVICE);
        assert_eq!(plan[1].device_id, GOXLR_STREAM_MIX);
        assert!(obs_config_checks(&config, None).is_empty());
        // During raw fallback `default` resolves to the raw mic node.
        let raw_and_default = [
            ("GoXLR Mic", OBS_DEFAULT_DEVICE),
            ("Mic/Aux", GOXLR_CHAT_MIC),
        ];
        assert!(duplicate_device_checks(raw_and_default, None).is_empty());
        assert_eq!(
            duplicate_device_checks(raw_and_default, Some(GOXLR_CHAT_MIC)).len(),
            1
        );
        assert_eq!(
            retired_obs_sources(&config).collect::<Vec<_>>(),
            ["GoXLR Desktop Mix"]
        );
        assert!(default_microphone_check("GoXLR Mic", Some("processed"), "processed").is_none());
        assert!(default_microphone_check("GoXLR Mic", Some("webcam"), "processed").is_some());
        let mix = [(
            "GoXLR Stream Mix".to_string(),
            config.profile.monitor_source.clone(),
        )];
        let desktop = [("Desktop Audio".to_string(), OBS_DEFAULT_DEVICE.to_string())];
        let linked = ["jds".to_string()];
        assert_eq!(
            desktop_doubling_checks(&config, &desktop, &mix, Some("jds"), &linked).len(),
            1
        );
        // A managed but unselected sink does not receive the mix.
        assert!(desktop_doubling_checks(&config, &desktop, &mix, Some("dock"), &linked).is_empty());
        config.obs.sources.push(ObsSourceConfig {
            name: "GoXLR Desktop Mix".to_string(),
            device_id: GOXLR_STREAM_MIX.to_string(),
        });
        assert!(
            matches!(&obs_config_checks(&config, None)[..], [Check::Fail(message)] if message.contains("doubled"))
        );
        assert_eq!(retired_obs_sources(&config).count(), 0);
    }

    #[test]
    fn builds_obs_input_settings() {
        let source = ObsSourcePlan {
            name: "GoXLR Mic".to_string(),
            input_kind: OBS_INPUT_KIND.to_string(),
            device_id: GOXLR_CHAT_MIC.to_string(),
        };
        assert_eq!(
            obs_input_settings(&source),
            serde_json::json!({"device_id": GOXLR_CHAT_MIC})
        );
    }

    #[test]
    fn parses_obs_hello_without_authentication() {
        let hello: ObsHello = serde_json::from_value(serde_json::json!({
            "obsWebSocketVersion": "5.5.4",
            "rpcVersion": 1
        }))
        .unwrap();
        assert!(hello.authentication.is_none());
    }

    #[test]
    fn computes_obs_authentication_response() {
        assert_eq!(
            obs_authentication("password", "salt", "challenge"),
            "zTM5ki6L2vVvBQiTG9ckH1Lh64AbnCf6XZ226UmnkIA="
        );
    }

    fn output_nodes_for_outputs<const N: usize>(outputs: [&str; N]) -> OutputNodes {
        OutputNodes {
            output_sinks: outputs.into_iter().map(test_node).collect(),
            fallback_sink: test_node("alsa_output.example_jds"),
        }
    }

    fn test_node(name: &str) -> Node {
        test_node_with_id(0, name, "Audio/Sink")
    }

    fn test_node_with_id(id: u32, name: &str, media_class: &str) -> Node {
        Node {
            id,
            name: name.to_string(),
            description: None,
            media_class: Some(media_class.to_string()),
            properties: BTreeMap::new(),
        }
    }

    fn test_port(id: u32, node_id: u32, direction: &str, name: &str, channel: &str) -> Port {
        Port {
            id,
            node_id,
            direction: direction.to_string(),
            name: name.to_string(),
            channel: Some(channel.to_string()),
        }
    }
}
