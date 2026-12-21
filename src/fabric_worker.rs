//! KMPLIFY GPU Fabric provider worker.
//!
//! Dials OUT to a fabric gateway (the public fabric, or your own),
//! advertises what the local model server can serve, forwards inference
//! jobs to it, and optionally hosts container sessions on this machine's
//! GPU. Never listens on a port: one outbound WebSocket carries jobs,
//! telemetry and the HTTP relay alike.
//!
//! Runs either as the `kmplify-node` binary or as a background task inside
//! the KMPLIFY desktop app, which is why it is a library task rather than a
//! process of its own: it is pure I/O (one WebSocket, a couple of HTTP
//! calls), not worth a container and a second runtime per install.
//!
//! The trust model is in PROTOCOL.md and summarised in the README. The short
//! version, and the invariant to preserve when editing this file: the
//! gateway schedules, this file decides what the machine actually does.
//! Everything arriving over the socket is input to be validated, clamped or
//! refused, never an instruction to carry out.

use crate::gpu::Backend;
use futures_util::{stream::SplitSink, SinkExt, StreamExt};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{watch, Mutex};
use tokio_tungstenite::{
    connect_async, connect_async_with_config, tungstenite::Message, MaybeTlsStream, WebSocketStream,
};

/// Reconnect backoff bounds (protocol v4). The delay doubles from the floor
/// to the ceiling while connections keep failing, with jitter, and resets
/// once a connection has stayed up for `RECONNECT_HEALTHY_AFTER`.
///
/// This was a flat 10 s. With a few hundred nodes, a gateway restart then
/// produced a synchronised reconnect storm every ten seconds, each wave
/// arriving in the same instant the previous one failed in. The flat delay
/// was also the wrong number at both ends: too slow for the common case (a
/// gateway redeploy is back within two seconds, and hosted sessions are
/// waiting on the grace window) and too fast for the rare one (a gateway
/// that is down for an hour gains nothing from 360 dials per node).
const RECONNECT_FLOOR: Duration = Duration::from_secs(1);
const RECONNECT_CEILING: Duration = Duration::from_secs(60);
/// A connection that lived this long was a real one: the next failure starts
/// the backoff from the floor again instead of inheriting an old penalty.
const RECONNECT_HEALTHY_AFTER: Duration = Duration::from_secs(60);

/// How long to wait before dial number `attempt` (0 = first retry).
///
/// "Equal jitter": half the exponential step is fixed and half is random.
/// Full jitter can draw a delay near zero, which turns a backoff back into
/// a hammer for the unlucky node; no jitter at all is the synchronised
/// storm this exists to prevent. `entropy` is injected so the arithmetic
/// is testable.
fn reconnect_delay(attempt: u32, entropy: u64) -> Duration {
    let floor = RECONNECT_FLOOR.as_millis() as u64;
    let ceiling = RECONNECT_CEILING.as_millis() as u64;
    let step = floor.saturating_mul(1u64 << attempt.min(16)).min(ceiling);
    let half = step / 2;
    Duration::from_millis(half + entropy % (half + 1))
}

fn reconnect_entropy() -> u64 {
    use rand_core::RngCore;
    rand_core::OsRng.next_u64()
}

/// How long hosted containers outlive a LOST gateway link (protocol v4).
///
/// The same number as the gateway's `NODE_RETURN_GRACE_S`: the gateway keeps
/// a session "running" for this long while its node is absent, so a node
/// that kept the container for any other span either throws away a session
/// the gateway was still holding, or burns the owner's GPU for one the
/// gateway already wrote off.
///
/// History, because it explains the shape. Retention was shipped once and
/// reverted within hours (kmplify-desktop #87) as the SUSPECT in a reconnect
/// flap that was never proven to be its fault. The revert's stated principle
/// was sound and is kept: nothing may keep running on an owner's GPU with no
/// link to stop it by. A grace the NODE enforces on its own clock satisfies
/// that without the gateway's help: when the deadline passes with no link,
/// the node removes every container itself. `KMPLIFY_SESSION_GRACE_S=0`
/// restores the old tear-down-at-once behaviour.
const SESSION_GRACE_DEFAULT: Duration = Duration::from_secs(180);
/// An operator may shorten the grace, or lengthen it a little; they may not
/// turn it into "forever".
const SESSION_GRACE_MAX: Duration = Duration::from_secs(900);

fn session_grace() -> Duration {
    parse_session_grace(std::env::var("KMPLIFY_SESSION_GRACE_S").ok().as_deref())
}

fn parse_session_grace(raw: Option<&str>) -> Duration {
    match raw.map(str::trim).filter(|v| !v.is_empty()) {
        None => SESSION_GRACE_DEFAULT,
        Some(v) => match v.parse::<u64>() {
            Ok(secs) => Duration::from_secs(secs).min(SESSION_GRACE_MAX),
            // Unreadable is not "off" and not "forever": it is the default.
            Err(_) => SESSION_GRACE_DEFAULT,
        },
    }
}

/// Whether the containers survive the end of this connection.
///
/// Only a LOST link qualifies. A stop signal, a clean end, and an operator's
/// own reload all tear down at once, as they always have: those are
/// decisions, and a decision to stop sharing must not leave a stranger's
/// container running for three more minutes.
fn keeps_sessions_across(
    ended: &Result<(), String>,
    stopping: bool,
    grace: Duration,
    hosted: usize,
) -> bool {
    match ended {
        Ok(()) => false,
        Err(_) if stopping || grace.is_zero() || hosted == 0 => false,
        Err(e) => e != RECONNECT_REQUESTED,
    }
}

/// The `sessions` list of the hello: what this node still runs, so the
/// gateway keeps those sessions instead of writing them off, and tells this
/// node to stop any it no longer knows.
fn announced_sessions(hosted: &[HostedSession]) -> Value {
    Value::Array(
        hosted
            .iter()
            .map(|h| json!({"session": h.session_id, "state": h.state}))
            .collect(),
    )
}

fn grace_reaper_cell() -> &'static std::sync::Mutex<Option<tokio::task::JoinHandle<()>>> {
    static REAPER: std::sync::OnceLock<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>> =
        std::sync::OnceLock::new();
    REAPER.get_or_init(|| std::sync::Mutex::new(None))
}

/// Start the node-side deadline for a lost link. If no gateway connection is
/// re-established before it passes, every hosted container is removed.
fn arm_grace_reaper(sessions: Sessions, grace: Duration) {
    let handle = tokio::spawn(async move {
        tokio::time::sleep(grace).await;
        log(format!(
            "no gateway link for {}s — removing the sessions kept for its return",
            grace.as_secs()
        ));
        cleanup_sessions(&sessions).await;
    });
    if let Ok(mut cell) = grace_reaper_cell().lock() {
        if let Some(old) = cell.replace(handle) {
            old.abort();
        }
    }
}

/// The link is back (or the worker is stopping and cleans up itself).
fn disarm_grace_reaper() {
    if let Ok(mut cell) = grace_reaper_cell().lock() {
        if let Some(old) = cell.take() {
            old.abort();
        }
    }
}

/// Session error that means "the operator asked for this": reconnect at once
/// and say nothing alarming, rather than logging a lost connection and
/// sitting out the backoff.
const RECONNECT_REQUESTED: &str = "reconnect requested";
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// The gateway pings every 10s, so a healthy link is never silent for long.
/// A link that says nothing for this long is dead — typically a gateway
/// restart behind a proxy edge (Cloudflare) that keeps the client socket
/// open: `read.next()` never errors and never yields, and without this
/// deadline the worker sat "connected" for good while the gateway had long
/// forgotten it. 45s = four missed pings, comfortably past jitter.
const GATEWAY_SILENCE_TIMEOUT: Duration = Duration::from_secs(45);
/// Largest frame this node will send or accept on the gateway socket, and the
/// cap on a relayed response body. One number across all three
/// implementations: uvicorn's `--ws-max-size` on the gateway, `MAX_FRAME_BYTES`
/// in the reference worker, and this. See ../docs/PROTOCOL.md "Frame size".
///
/// Why a relayed body has to be capped HERE and not only at the gateway: a
/// container answering with a 200 MB file becomes one ~267 MB base64 frame,
/// and a frame over the gateway's limit does not fail that one request, it
/// closes the socket. Every other session this node is hosting dies with it.
/// Refusing the single oversized response is the only outcome that keeps the
/// rest of the node's work alive.
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Frame limits for the gateway socket, matching the gateway's own.
fn gateway_ws_config() -> tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
    tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
        max_message_size: Some(MAX_FRAME_BYTES),
        max_frame_size: Some(MAX_FRAME_BYTES),
        ..Default::default()
    }
}

/// Room for base64 (4/3) plus the surrounding JSON, so a body at the cap
/// still produces a frame under it.
const MAX_RELAY_BODY_BYTES: usize = (MAX_FRAME_BYTES / 4) * 3 - 4096;
/// How often a quiet image pull reports "still working" upstream.
const PULL_HEARTBEAT: Duration = Duration::from_secs(20);
/// Docker daemon liveness probe. Short: it runs on the telemetry path, and a
/// daemon that cannot answer in this long is not one that can pull an image.
const DOCKER_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// A host tool asked one question (`nvidia-smi`, `icacls`, `docker exec` of
/// a probe in a container). A wedged driver tool is not rare.
const CONTROL_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
/// A short docker control command: rm, inspect, ps, port, logs, network and
/// volume housekeeping. Each answers in well under a second on a healthy
/// daemon; the limit only exists so that a Docker Desktop that accepts the
/// connection and never answers cannot hold the caller. A time-out is
/// treated exactly like "docker unavailable" at every call site.
const DOCKER_CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
/// `docker run -d` of a session or guard container whose image is already
/// pulled: creating and starting it takes seconds.
const DOCKER_START_TIMEOUT: Duration = Duration::from_secs(120);
/// A one-off command in a throwaway container over a model volume (stat,
/// mkdir, rm, mv, ls).
const VOLUME_EXEC_TIMEOUT: Duration = Duration::from_secs(60);
/// `sha256sum` of a downloaded model file, which can be tens of GB.
const VOLUME_HASH_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// The gateway's close code 4003 means a second process connected with this
/// node's identity (kmplify-gpu-fabric docs/PROTOCOL.md): the two evict each
/// other for as long as both run, so the message names the cure rather than
/// the symptom.
pub const SUPERSEDED_CLOSE_CODE: u16 = 4003;

fn describe_close(frame: Option<&tokio_tungstenite::tungstenite::protocol::CloseFrame>) -> String {
    match frame {
        Some(f) if u16::from(f.code) == SUPERSEDED_CLOSE_CODE => {
            "another process connected with this node's identity and took the link over \
             (gateway close 4003): two kmplify-nodes are running from one node directory, \
             or KMPLIFY Desktop is lending the same fabric_node.json. Stop one of them, or \
             give it its own KMPLIFY_NODE_DIR so it registers an identity of its own"
                .to_string()
        }
        Some(f) => {
            let reason = f.reason.trim();
            if reason.is_empty() {
                format!("gateway closed the connection ({})", u16::from(f.code))
            } else {
                format!(
                    "gateway closed the connection ({}: {reason})",
                    u16::from(f.code)
                )
            }
        }
        None => "connection closed".to_string(),
    }
}
/// Telemetry refreshes between disk/image inventory samples. At a 10s ping
/// that is roughly once a minute — often enough to notice a large download,
/// rare enough that `docker system df` is not scanning a provider's disk
/// every ten seconds.
const SLOW_SAMPLE_EVERY: u8 = 6;
/// Heartbeats in a row on which Docker itself (`docker info`) did not answer
/// before a quiet pull is given up as a dead daemon rather than a slow layer.
const PULL_DAEMON_MISSES: u32 = 4;

/// Longest silence tolerated from `docker pull`.
///
/// Sized from the real catalog rather than intuition: non-TTY docker prints
/// one line per layer TRANSITION, so a big layer is silent for its entire
/// download. ComfyUI's largest single layer is 0.86 GB, which on an ordinary
/// home uplink (~2.5 MB/s) is nearly six minutes without a word. The old
/// 5-minute limit therefore killed healthy pulls mid-layer — observed, and
/// misread at the time as the provider's Docker being wedged.
const PULL_STALL_TIMEOUT: Duration = Duration::from_secs(900);
/// Cap on the pull as a WHOLE, shared across retries rather than applied per
/// attempt. Per-attempt caps multiplied by the retry count, so the node's
/// real budget was three times its stated one and could outlast the
/// gateway's own deadline — the same class of mistake as counting readiness
/// in loop iterations. ComfyUI is 6.4 GB; an hour covers that at ~1.8 MB/s,
/// and the consumer can abort at any point.
const PULL_TOTAL_TIMEOUT: Duration = Duration::from_secs(3600);

type WsSink = SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>;

// ----- what this machine is hosting for other people, and how to end it ----
//
// The provider is not a bystander on their own hardware. If a peer's
// container is holding VRAM they want back — or a session has clearly gone
// wrong — waiting for that consumer to press Stop is not an answer, and
// killing the container behind the worker's back leaves the gateway
// advertising a session that answers 502 forever.
//
// So: a published snapshot of what is running here, and a control channel
// that feeds the SAME handler the gateway's own `workload_stop` takes. The
// container is removed and the consumer is told the session ended.

/// One container this node is running on a peer's behalf.
#[derive(Debug, Clone, serde::Serialize)]
pub struct HostedSession {
    pub session_id: String,
    pub template: String,
    pub container: String,
    /// Unix seconds when this node accepted the session.
    pub since: i64,
    /// pulling | starting | running — as this node last reported it.
    pub state: String,
    /// Cores this session is capped at (`docker run --cpus`), after the
    /// node's clamp. Surfaced so the provider can see what a peer is
    /// actually holding, not just what the gateway asked for.
    pub cpus: f64,
    /// Unix seconds when the container became `running`, which is when this
    /// node's receipts start counting. Distinct from `since`: the minutes a
    /// session spent pulling an image are not compute anybody is paid for.
    pub running_since: Option<i64>,
}

impl HostedSession {
    /// Every container this session may own right now: the session's own
    /// container and, while models are being fetched before it starts, the
    /// prefetch helper. The helper is named after the session, not recorded
    /// in it, so anything deciding "is this container someone's live work?"
    /// has to ask here. Counting only `container` showed a live session's
    /// downloader as an orphan, with a Remove button that killed the fetch.
    pub fn containers(&self) -> [String; 2] {
        [
            self.container.clone(),
            prefetch_container_name(&self.session_id),
        ]
    }
}

static HOSTED: std::sync::OnceLock<Arc<Mutex<Vec<HostedSession>>>> = std::sync::OnceLock::new();
static CONTROL: std::sync::OnceLock<tokio::sync::broadcast::Sender<Value>> =
    std::sync::OnceLock::new();

fn hosted_cell() -> &'static Arc<Mutex<Vec<HostedSession>>> {
    HOSTED.get_or_init(|| Arc::new(Mutex::new(Vec::new())))
}

/// Mirror the EFFECTIVE configuration into the status snapshot.
///
/// What the dashboard shows must be what this worker was actually handed,
/// baseline plus the operator's overrides — not what the reader's own
/// environment resolves to. The two differ the moment a service unit and an
/// operator's shell disagree, which is most of the time.
fn publish_config(cfg: &WorkerConfig) {
    let cfg = cfg.clone();
    crate::status::update(move |s| {
        s.gateway = cfg.gateway_url.clone();
        s.accelerator = cfg.accel().as_str().to_string();
        s.share_inference = cfg.share_inference;
        s.share_cpu = cfg.share_cpu;
        s.marketplace = cfg.marketplace;
        s.approval_mode = cfg.approval_mode.clone();
        s.country = cfg.country.clone();
        s.workloads = cfg.workload_templates.clone();
        s.max_cpus = cfg.max_shared_cpus;
        s.max_vram_mb = cfg.max_shared_vram_mb;
        s.max_ram_mb = cfg.max_shared_ram_mb;
        s.max_disk_gb = cfg.max_shared_disk_gb;
        s.colibri = cfg.colibri_base.clone();
        s.functions_enabled = cfg.functions.enabled;
        s.functions_pubkey = cfg.functions.trusted_pubkey.clone();
        s.vectors_enabled = cfg.vectors.enabled;
        s.vectors_max_mb = cfg.vectors.max_mb;
        if let Some(v) = &cfg.client_version {
            s.version = v.clone();
        }
    });
}

/// Is this node advertising models right now?
///
/// Two switches, one answer: `share_inference` is the durable choice (config,
/// or the desktop's sharing settings) and the pause is the live one the
/// dashboard flips. Read through this everywhere, or the two disagree and the
/// node advertises models a paused operator thinks it withdrew.
fn serving(cfg: &WorkerConfig) -> bool {
    cfg.share_inference && !crate::status::paused()
}

fn control() -> &'static tokio::sync::broadcast::Sender<Value> {
    CONTROL.get_or_init(|| tokio::sync::broadcast::channel(16).0)
}

/// Hand an operator command to the worker running in this process.
///
/// The frames are the ones the session loop already understands (see
/// [`crate::control::Command`]); this is the door they come in through,
/// whether from the dashboard in this process or from a command file another
/// process dropped.
pub fn send_control(frame: Value) -> Result<(), String> {
    control()
        .send(frame)
        .map(|_| ())
        .map_err(|_| "the node is not running, so there is nothing to command".to_string())
}

/// Watch the same command stream the worker acts on.
///
/// For the one command the worker cannot carry out itself: shutting the
/// process down is the caller's business (it owns the stop signal and the
/// exit code), so `main` listens here.
pub fn subscribe_control() -> tokio::sync::broadcast::Receiver<Value> {
    control().subscribe()
}

/// The sink of the connection currently talking to the gateway.
///
/// Session tasks are spawned detached and legitimately outlive the socket
/// they were born on: a 28 GB image pull spans minutes, and the gateway link
/// can drop and re-establish underneath it. Each task captures its birth
/// connection's sink, so everything it reported after a reconnect — progress,
/// `running`, the final error — went into a dead socket and was silently
/// dropped, leaving the gateway showing whatever state it last heard.
/// send_frame() falls back to this cell when the captured sink is gone.
fn current_sink_cell() -> &'static tokio::sync::RwLock<Option<Arc<Mutex<WsSink>>>> {
    static CURRENT: std::sync::OnceLock<tokio::sync::RwLock<Option<Arc<Mutex<WsSink>>>>> =
        std::sync::OnceLock::new();
    CURRENT.get_or_init(|| tokio::sync::RwLock::new(None))
}

/// The gateway link as it is, for an embedding application's own screen.
///
/// A worker task that exists is not a worker that serves: one that dials
/// nowhere looks identical to one serving peers, and every provider of the
/// public fabric was once missing from it for nine days while each owner's
/// screen said "sharing on". This is the same state `kmplify-node status`
/// reads ([`crate::status::snapshot`]), in the shape an app's provider
/// status needs.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct LinkState {
    /// The hello was answered with a welcome and the socket is still up.
    pub connected: bool,
    /// The gateway the worker dials, "" before the first attempt.
    pub gateway: String,
    /// Unix seconds of the current connection's welcome.
    pub since: Option<u64>,
    /// Why the last attempt ended, kept across retries until a welcome.
    pub last_error: Option<String>,
    /// Connections that were up and then lost since the worker started.
    pub reconnects: u64,
    /// Models this node currently advertises. A connected node lending
    /// nothing is the next invisible failure after "not running".
    pub models: usize,
}

/// A snapshot of the gateway link.
pub fn link_state() -> LinkState {
    let s = crate::status::snapshot();
    let connected = s.link == crate::status::Link::Online;
    LinkState {
        connected,
        gateway: s.gateway,
        since: (connected && s.connected_at_ms > 0).then_some(s.connected_at_ms / 1000),
        last_error: Some(s.last_error).filter(|e| !e.is_empty()),
        reconnects: s.reconnects,
        models: s.models.len(),
    }
}

/// Sessions this PROCESS hosts, shared across gateway connections.
///
/// These were built per-connection, which quietly partitioned the state: a
/// session started before a reconnect was invisible to every handler on the
/// new connection. Relays answered "unknown session" for a container that
/// was up and serving, and `workload_stop` took its "nothing registered yet"
/// branch — a tombstone for a pull that had long finished — so the container
/// was never removed and kept holding the owner's GPU with nothing behind it.
fn sessions_cell() -> &'static Sessions {
    static SESSIONS_CELL: std::sync::OnceLock<Sessions> = std::sync::OnceLock::new();
    SESSIONS_CELL.get_or_init(|| Arc::new(Mutex::new(std::collections::HashMap::new())))
}

/// Stop tombstones, global for the same reason as sessions_cell(): a stop
/// that raced a pull must still be honored when the pull finishes on the
/// far side of a reconnect.
fn stopped_cell() -> &'static Stopped {
    static STOPPED_CELL: std::sync::OnceLock<Stopped> = std::sync::OnceLock::new();
    STOPPED_CELL.get_or_init(|| Arc::new(Mutex::new(std::collections::HashSet::new())))
}

/// The vector replica store, one per process (protocol v3.0). Built from
/// the first config that asks for it; the node dir and ceiling do not
/// change at runtime.
fn vectors_store(cfg: &WorkerConfig) -> crate::vectors::SharedStore {
    static STORE: std::sync::OnceLock<crate::vectors::SharedStore> = std::sync::OnceLock::new();
    STORE
        .get_or_init(|| {
            let dir = cfg
                .creds_path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            Arc::new(crate::vectors::Store::new(&dir, cfg.vectors.clone()))
        })
        .clone()
}

/// What peers are running on this machine right now.
pub async fn hosted_sessions() -> Vec<HostedSession> {
    hosted_cell().lock().await.clone()
}

/// End a session this node is hosting, on the owner's say-so.
///
/// `Err` means no worker is connected, which is itself the answer the caller
/// needs: a `kmplify-fabric-*` container still running with no worker behind
/// it is an orphan, and removing it directly is then the correct repair.
pub fn request_stop(session_id: &str) -> Result<(), String> {
    send_control(json!({"type": "workload_stop", "session": session_id})).map_err(|_| {
        "GPU sharing is not running, so there is no session to ask it to stop".to_string()
    })
}

/// Resident models as the desktop UI should see them — same call, same
/// pinned-vs-expiring rule the worker publishes to the fabric, so the
/// provider's own screen can never disagree with what consumers are told.
pub async fn local_resident_models(ollama_base: &str) -> Vec<Value> {
    // A local engine that accepts and never answers must not hold the
    // caller: the same 5 s the worker's own probes allow.
    let client = crate::tls::http_client()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap_or_default();
    loaded_models(&client, ollama_base).await
}

async fn hosted_add(session: &str, template: &str, container: &str, state: &str, cpus: f64) {
    let mut list = hosted_cell().lock().await;
    list.retain(|h| h.session_id != session);
    list.push(HostedSession {
        session_id: session.to_string(),
        template: template.to_string(),
        container: container.to_string(),
        since: chrono_now_secs(),
        state: state.to_string(),
        cpus,
        running_since: (state == "running").then(chrono_now_secs),
    });
}

/// Cores currently promised to peer sessions on this machine.
///
/// Only live states count: a session still pulling has already had its cap
/// decided and will hold it the moment the container starts, so counting it
/// is honest; a stopped one holds nothing.
pub async fn reserved_cpus() -> f64 {
    hosted_cell()
        .lock()
        .await
        .iter()
        .filter(|h| matches!(h.state.as_str(), "pulling" | "starting" | "running"))
        .map(|h| h.cpus)
        .sum()
}

/// Logical cores this machine has, as the node sees them.
/// How much of the unified memory the GPU may actually address on Apple
/// Silicon, in MB. macOS caps GPU wired memory below the full pool: the
/// operator-tunable `iogpu.wired_limit_mb` when set, otherwise roughly 75%
/// of RAM (Metal's recommendedMaxWorkingSetSize heuristic — the same figure
/// Ollama plans against). A 64 GB M2 Max is therefore a ~48 GB GPU, and
/// advertising 64 would win it model placements it cannot hold.
pub fn gpu_addressable_mb() -> u64 {
    #[cfg(target_os = "macos")]
    {
        // Asked of the kernel directly, never by starting `sysctl`: by bare
        // name that was one dead process per PATH directory in front of
        // /usr/sbin, every time this was asked. See proc.rs, NOWHERE.
        if let Some(mb) = crate::proc::sysctl_u64(c"iogpu.wired_limit_mb").filter(|mb| *mb > 0) {
            return mb;
        }
    }
    host_ram_mb() * 3 / 4
}

/// Total system RAM in MB — on Apple Silicon this is the unified memory
/// pool, of which the GPU may address gpu_addressable_mb().
///
/// Reads through the sysinfo sampler (one OS call per platform) rather than
/// shelling out. The previous per-platform probes spawned `sysctl`,
/// `/proc/meminfo` and `wmic` — and `wmic` is REMOVED from Windows 11 24H2
/// and Server 2025, so every Windows provider on a current build advertised
/// `cpu_share.ram_mb: 0` and showed "0 GB" in the peer grid. Going through
/// sysinfo also drops a subprocess spawn from every hello, which on Windows
/// meant a console window flashing per probe (see proc.rs).
pub fn host_ram_mb() -> u64 {
    let sampled = crate::hostcpu::snapshot().ram_total_mb;
    if sampled > 0 {
        return sampled;
    }
    // Before the sampler's first timed refresh — the window the hello is
    // usually sent in.
    crate::hostcpu::read_ram_total_mb_now()
}

pub fn host_cpus() -> f64 {
    std::thread::available_parallelism()
        .map(|n| n.get() as f64)
        .unwrap_or(4.0)
}

async fn hosted_set_state(session: &str, state: &str) {
    if let Some(h) = hosted_cell()
        .lock()
        .await
        .iter_mut()
        .find(|h| h.session_id == session)
    {
        h.state = state.to_string();
        if state == "running" && h.running_since.is_none() {
            h.running_since = Some(chrono_now_secs());
        }
    }
}

/// Signed receipts for every session running here right now (protocol v4.1),
/// or nothing when this node has no identity key to sign with.
fn work_receipts(
    key: Option<&crate::identity::NodeKey>,
    node_id: &str,
    hosted: &[HostedSession],
    now: i64,
) -> Vec<Value> {
    let Some(key) = key else { return Vec::new() };
    hosted
        .iter()
        .filter(|h| h.state == "running")
        .filter_map(|h| {
            let since = h.running_since?;
            let running_s = u64::try_from(now - since).ok()?;
            Some(key.receipt(node_id, &h.session_id, running_s, now.max(0) as u64))
        })
        .collect()
}

async fn hosted_remove(session: &str) {
    let mut list = hosted_cell().lock().await;
    if let Some(h) = list.iter().find(|h| h.session_id == session) {
        // How long this peer actually held the machine. Counted for the
        // operator's own view (and for an optional rewards companion); the
        // fabric's signed receipts remain the only thing that settles
        // anything. See status::Delivered.
        let held = (chrono_now_secs() - h.since).max(0) as u64;
        crate::status::count_session(held);
    }
    list.retain(|h| h.session_id != session);
}

/// Sink for user-facing worker events (a peer starting a session on this
/// machine, a session ending). The launcher turns these into OS
/// notifications; `None` keeps the worker usable headlessly, e.g. from
/// examples/fabric_smoke.rs.
///
/// A plain callback rather than a Tauri handle so this module stays
/// independent of the app shell and testable on its own.
pub type EventSink = Arc<dyn Fn(WorkerEvent) + Send + Sync>;

/// Something worth telling the user about. Sharing your GPU means other
/// people's work runs on your hardware — that must never be invisible.
#[derive(Debug, Clone)]
pub struct WorkerEvent {
    pub title: String,
    pub body: String,
}

/// Every field defaulted, so `..Default::default()` keeps compiling when a
/// new one is added.
///
/// Three separate commits added a field here (max_shared_cpus,
/// max_shared_vram_mb, max_shared_disk_gb) and each one broke a struct
/// literal that had to name them all. That used to be an in-crate annoyance;
/// since the KMPLIFY desktop app became an embedder it is a break in a
/// DIFFERENT repository, discovered by a human at build time because nothing
/// compiles the pair. So every construction site, here and in embedders,
/// ends in `..Default::default()`; see the note on the struct itself.
///
/// Written out rather than derived so the defaults are usable rather than
/// merely present: a derived String gateway_url would be "", which dials
/// nowhere and fails deep in a connect rather than at construction.
impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            gateway_url: crate::PUBLIC_FABRIC_URL.to_string(),
            ollama_base: "http://127.0.0.1:11434".to_string(),
            builtin_base: None,
            // Empty = no colibri upstream; the node behaves exactly as it
            // did before colibri existed.
            colibri_base: String::new(),
            colibri_api_key: String::new(),
            vllm_model: String::new(),
            vllm_max_model_len: crate::vllm_managed::DEFAULT_MAX_MODEL_LEN,
            vllm_tuning: crate::vllm_managed::Tuning::default(),
            creds_path: PathBuf::new(),
            country: String::new(),
            // Empty = container sessions off. The safe default: running other
            // people's containers is opt-in everywhere else too.
            workload_templates: Vec::new(),
            max_shared_cpus: None,
            max_shared_vram_mb: None,
            max_inference_jobs: None,
            max_shared_ram_mb: None,
            max_shared_disk_gb: None,
            share_inference: true,
            share_cpu: false,
            marketplace: false,
            // None = report this crate's version, which is correct for
            // everything except an embedder with its own release cycle.
            client_version: None,
            approval_mode: "auto".to_string(),
            cuda: false,
            accelerator: crate::gpu::Backend::Cpu,
            events: None,
            functions: Default::default(),
            vectors: Default::default(),
        }
    }
}

/// Embedders live in OTHER repositories, so construct this with
/// `WorkerConfig { ..., ..Default::default() }` and never an exhaustive
/// literal: functional-update syntax is what makes a field added here a
/// non-event for them rather than a build break they discover by hand.
///
/// `#[non_exhaustive]` would enforce that rather than merely ask for it, at
/// the price of banning the literal form outright (even inside this package's
/// own binary and examples), turning every construction site into a run of
/// field assignments. Left off for readability; revisit if the convention
/// slips.
impl WorkerConfig {
    /// The accelerator this node actually offers.
    ///
    /// Resolves the legacy `cuda` flag against the newer `accelerator`
    /// field so both spellings agree: an embedder that only knows about
    /// `cuda` keeps meaning CUDA, and one that sets `accelerator` wins.
    pub fn accel(&self) -> crate::gpu::Backend {
        match self.accelerator {
            crate::gpu::Backend::Cpu if self.cuda => crate::gpu::Backend::Cuda,
            other => other,
        }
    }
}

#[derive(Clone)]
pub struct WorkerConfig {
    pub gateway_url: String,
    pub ollama_base: String,
    /// An embedder's built-in engine (an OpenAI-compatible server it runs
    /// itself, like the desktop app's llama.cpp), lent INSTEAD of
    /// `ollama_base` when that one lists no models. None for the binary.
    pub builtin_base: Option<String>,
    /// Optional second local upstream: a colibri `coli serve` gateway
    /// (protocol v2.5). Colibri streams frontier MoE models (284B-2.8T)
    /// from NVMe through RAM/VRAM, so what this node can lend is no longer
    /// bounded by its GPU. Empty = off; the models colibri serves are then
    /// advertised alongside Ollama's and routed there per model.
    pub colibri_base: String,
    /// Bearer for the colibri gateway, matching its COLI_API_KEY. Empty =
    /// no auth (the localhost default).
    pub colibri_api_key: String,
    /// Hugging Face model the node runs in its own vLLM; empty = none
    /// (vllm_managed.rs). Started by `run` before joining the fabric.
    pub vllm_model: String,
    pub vllm_max_model_len: u32,
    /// KV cache settings for that vLLM (fp8, GPU share, CPU offload).
    pub vllm_tuning: crate::vllm_managed::Tuning,
    pub creds_path: PathBuf,
    /// ISO-3166-1 alpha-2 declared on the hello frame, or "" to declare
    /// nothing (the gateway then records "XX"). See PROTOCOL.md — it is
    /// self-reported and unverifiable, a residency preference for consumers
    /// rather than an attestation.
    pub country: String,
    /// Template ids this node agrees to run as container sessions
    /// (vllm-openai, comfyui, ollama, …). Empty = sessions disabled; jobs
    /// (plain chat/embeddings against host Ollama) are unaffected. Only
    /// ever non-empty after the user opted in via the sharing settings —
    /// running other people's containers is a bigger grant than answering
    /// chat requests, so it is a separate switch.
    pub workload_templates: Vec<String>,
    /// Provider's own ceiling on the total logical CPUs peer sessions may
    /// hold, from the sharing settings. None = no explicit choice, so the
    /// node's half-the-host default applies.
    pub max_shared_cpus: Option<f64>,
    /// Provider's ceiling on VRAM lent to peers, in MB. Applied to the
    /// ADVERTISED vram_mb, which is what the gateway's fit checks and free
    /// VRAM accounting use — so lending less genuinely means peers can place
    /// less here, rather than being asked politely not to.
    pub max_shared_vram_mb: Option<u64>,
    /// Inference jobs this node takes at once from the pool (protocol
    /// v3.8, `PROVIDER_MAX_INFERENCE_JOBS`). None = the default of 4 per
    /// accelerator (what Ollama runs in parallel before it queues), 2 on a
    /// CPU-only host. A consumer the gateway already bound to this node is
    /// not held to it; it stops NEW consumers landing on a saturated node.
    pub max_inference_jobs: Option<u32>,
    /// Ceiling on system RAM advertised in the cpu_share block, from the
    /// sharing settings. None = advertise the machine's total.
    pub max_shared_ram_mb: Option<u64>,
    /// Disk in GB peers may fill with images and downloaded models, or None
    /// when the owner has not agreed to lend any. Unlike VRAM, this is not
    /// handed back when a session ends — a checkpoint downloaded into the
    /// model volume stays until someone deletes it.
    pub max_shared_disk_gb: Option<u64>,
    /// The "Share GPU inference" switch: advertise this node's Ollama
    /// models so the scheduler sends it chat/embedding jobs. Independent of
    /// share_cpu — with only CPU/RAM lending on, the worker connects but
    /// advertises no models and therefore receives no inference work.
    pub share_inference: bool,
    /// Lend spare CPU threads + system RAM to peers (unified memory on
    /// Apple Silicon). Advertised as the hello's `cpu_share` block so the
    /// grid can show general CPU/RAM capacity next to the GPU.
    pub share_cpu: bool,
    /// The operator switched on being listed in the KMPLIFY marketplace's
    /// Compute category. Sent in the hello; the gateway lists a node only on
    /// a literal true. Off by default.
    pub marketplace: bool,
    /// Peer-consumer admission: "auto" (anyone connects) or "manual" (the
    /// gateway parks unknown consumers until this provider approves them).
    /// Declared on the hello frame; invitations always bypass the gate.
    pub approval_mode: String,
    /// A working NVIDIA stack was detected on this host (nvidia-smi).
    ///
    /// Kept because embedders already set it and the gateway already reads
    /// it; `accelerator` is the field that actually decides behaviour now.
    /// Leaving this true with `accelerator` unset still means CUDA, so no
    /// existing caller changed meaning.
    pub cuda: bool,
    /// Which accelerator this node offers, across vendors.
    ///
    /// `Cpu` (the default) combined with `cuda: true` reads as CUDA, which
    /// is what keeps pre-multi-vendor embedders working unchanged. Set it
    /// explicitly for anything else: an AMD or Intel host that only sets
    /// `cuda` would advertise the wrong flags and win sessions it cannot run.
    pub accelerator: crate::gpu::Backend,
    /// What to report as this build's version on the hello frame.
    ///
    /// `None` reports this crate's version, which is what the standalone
    /// node wants. An embedder with its own release cycle (the KMPLIFY
    /// desktop app, whose provider mode is this same worker) sets its own
    /// version here: the question the field answers on the gateway is
    /// "which build is that peer running", and the only useful answer names
    /// the thing that was actually installed.
    pub client_version: Option<String>,
    /// Optional sink for user-facing events (see EventSink).
    pub events: Option<EventSink>,
    /// Signed Wasm function hosting (protocol v3.0, src/functions.rs).
    /// Off by default; needs a trusted catalog key to do anything.
    pub functions: crate::functions::FunctionsConfig,
    /// Vector collection hosting (protocol v3.0, src/vectors.rs). Off by
    /// default; the ceiling is the owner's disk grant for indexes.
    pub vectors: crate::vectors::VectorsConfig,
}

impl WorkerConfig {
    fn emit(&self, title: impl Into<String>, body: impl Into<String>) {
        if let Some(sink) = &self.events {
            sink(WorkerEvent {
                title: title.into(),
                body: body.into(),
            });
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub struct Credentials {
    pub node_id: String,
    pub token: String,
    /// The node's identity key seed, hex (protocol v3.7, see identity.rs).
    /// Absent in files written by older builds; `ensure_identity` adds one
    /// on the next start and the gateway binds it at the next signed hello.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_hex: Option<String>,
}

impl Credentials {
    /// The identity key, when the credential carries a usable seed.
    pub fn key(&self) -> Option<crate::identity::NodeKey> {
        self.seed_hex
            .as_deref()
            .and_then(|s| crate::identity::NodeKey::from_seed_hex(s).ok())
    }
}

/// What a node with no language models says at connect, in plain words.
pub fn no_models_line(cfg: &WorkerConfig) -> String {
    let other = !cfg.workload_templates.is_empty()
        || cfg.share_cpu
        || cfg.functions.enabled
        || cfg.vectors.enabled;
    if other {
        format!(
            "info: no language models shared for chat (none found at {}); serverless apps \
             and the other lanes are still offered",
            cfg.ollama_base
        )
    } else {
        format!(
            "info: no language models shared for chat (none found at {}); this node is \
             connected but has nothing to serve until the engine lists a model",
            cfg.ollama_base
        )
    }
}

fn log(msg: impl std::fmt::Display) {
    let msg = msg.to_string();
    #[cfg(test)]
    log_capture::push(msg.clone());
    // Every line also lands in the status ring, which is what the dashboard's
    // log pane and an attached `kmplify-node tui` read. Kept here rather than
    // at the call sites so a line can never exist in one surface and not the
    // other.
    crate::status::push_log(msg.clone());
    // An embedding application's own log (host.rs).
    crate::host::with(|h| h.log_line(&msg));
    // A full-screen dashboard owns the terminal; printing under it would draw
    // over the frame it just painted. The line is not lost, it is in the ring.
    if !crate::status::quiet() {
        println!("[fabric-worker] {msg}");
    }
}

/// Every worker log line, kept in tests only, so a test can prove that no
/// request or reply content reaches the log (provider terms, "what a
/// provider machine keeps").
#[cfg(test)]
pub(crate) mod log_capture {
    static LINES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    pub fn push(line: String) {
        LINES.lock().unwrap_or_else(|e| e.into_inner()).push(line);
    }
    pub fn all() -> Vec<String> {
        LINES.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// The error frame for a document job this node may not run, or None
/// (protocol v5.3): a job marked `content: "document"` needs a current
/// acceptance of the provider terms and an engine that does not log prompts.
/// The refusal names a code only, never anything from the request.
fn document_job_refusal(frame: &Value, terms_dir: Option<&Path>) -> Option<Value> {
    if !crate::provider_terms::is_document_job(frame) {
        return None;
    }
    let code = crate::provider_terms::refusal_for(terms_dir)?;
    let job_id = frame["id"].as_str().unwrap_or_default();
    log(format!(
        "job {} refused: document content needs {code}",
        &job_id[..job_id.len().min(8)]
    ));
    Some(json!({"type": "error", "id": job_id, "code": code, "message": code}))
}

/// Write a file only its owner may read.
///
/// The credential file holds the node's gateway token, and the invitation
/// mirror lists contracts consumers hold against this node. `tokio::fs::write`
/// creates files with the process umask, which on a typical Linux host is
/// 0644: every local account could read the token and impersonate the node.
/// A headless box is exactly where other accounts exist. Mode is set at
/// creation, not afterwards, so there is no window with a readable file.
///
/// On Windows the same holds by a different route: the content goes into a
/// fresh temporary file that is restricted while still EMPTY, and that file
/// is then renamed over `path` (a renamed file keeps its own permissions).
/// So the content never sits in a file with the folder's permissions, and a
/// reader never sees half a file.
pub(crate) async fn write_private(path: &Path, bytes: Vec<u8>) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::io::AsyncWriteExt;
        let mut f = tokio::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .await?;
        // An existing file keeps its old mode on open; re-assert it so a
        // credential written by an older build is tightened on first use.
        let _ = tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).await;
        f.write_all(&bytes).await?;
        f.flush().await
    }
    #[cfg(not(unix))]
    {
        write_restricted_atomic(path, bytes, true).await
    }
}

/// Write state that is this machine's business but holds no secret (the
/// router's `router.json`): owner-only, and atomic through a temporary file
/// of this write's own (see [`crate::node_dir::unique_tmp`]), so a reader
/// never sees half a file and two writers never take each other's temporary
/// file away.
///
/// On Windows `icacls` is skipped when the file lies in the user's own
/// profile (`%USERPROFILE%`, the default node directory), whose permissions
/// already grant only that user, SYSTEM and the administrators. It is a
/// process start per write, and this file is written every few seconds.
/// Outside the profile (a service install under `C:\ProgramData`, say) the
/// file is restricted like a credential.
// Only the router writes such state today.
#[cfg_attr(not(feature = "router"), allow(dead_code))]
pub(crate) async fn write_private_state(path: &Path, bytes: Vec<u8>) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let tmp = crate::node_dir::unique_tmp(path);
        let r = match write_private(&tmp, bytes).await {
            Ok(()) => tokio::fs::rename(&tmp, path).await,
            Err(e) => Err(e),
        };
        if r.is_err() {
            let _ = tokio::fs::remove_file(&tmp).await;
        }
        r
    }
    #[cfg(not(unix))]
    {
        let in_profile = std::env::var_os("USERPROFILE")
            .filter(|p| !p.is_empty())
            .is_some_and(|p| crate::node_dir::is_within(path, Path::new(&p)));
        write_restricted_atomic(path, bytes, !in_profile).await
    }
}

/// The Windows writer behind [`write_private`] and [`write_private_state`]:
/// an empty temporary file, restricted (when asked), then filled, then
/// renamed over `path`.
#[cfg(not(unix))]
async fn write_restricted_atomic(
    path: &Path,
    bytes: Vec<u8>,
    restrict: bool,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let tmp = crate::node_dir::unique_tmp(path);
    let result = async {
        drop(tokio::fs::File::create(&tmp).await?);
        if restrict {
            restrict_to_current_user(&tmp, path).await;
        }
        // Opened as it is (not created again), so the permissions just set
        // stay exactly as they are.
        let mut f = tokio::fs::OpenOptions::new().write(true).open(&tmp).await?;
        f.write_all(&bytes).await?;
        f.flush().await?;
        drop(f);
        rename_over(&tmp, path).await
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    result
}

/// Rename `from` over `to`, retrying briefly: on Windows a reader that holds
/// `to` open for a moment (an antivirus scan, a companion reading it) makes
/// the rename fail with "access denied" until it lets go.
#[cfg(not(unix))]
async fn rename_over(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match tokio::fs::rename(from, to).await {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && tries < 5 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            r => return r,
        }
    }
}

/// Whether a failure to restrict `target` is the first one this process has
/// seen for that file. Later ones are not logged again: the cause (no
/// USERNAME, an icacls that refuses) does not change between two writes, and
/// a file written every few seconds would otherwise fill the log with the
/// same line.
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
fn first_restrict_failure(target: &Path) -> bool {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    static SEEN: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    let mut seen = match SEEN.get_or_init(|| Mutex::new(HashSet::new())).lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    seen.insert(target.to_path_buf())
}

/// Windows equivalent of the 0600 above: this file, this user, nobody else.
///
/// The Unix branch has always been careful and this one was a bare write, so
/// the node's token inherited whatever the containing directory granted. Under
/// the default `%USERPROFILE%` that is already per-user and the exposure is
/// small — but `KMPLIFY_NODE_DIR` is configurable, and pointing a service
/// install at somewhere like `C:\ProgramData` inherits an ACL that grants
/// Users read. The token authenticates this machine to the fabric, so "small
/// under the default" is not the same as restricted. See F10 in
/// docs/security/AUDIT-2026-08-24.md.
///
/// `icacls` rather than a Windows-API crate: this is one call on a path the
/// process just wrote, the repo already shells out for docker, and a new
/// dependency (plus unsafe FFI) to set one DACL is a poor trade for an
/// Apache-2.0 crate other people vendor.
///
/// Best effort, like the MySQL session mode in the RAG service: a machine
/// where icacls is missing or refuses should lose the hardening, not the
/// node. The warning says which happened, once per file (`target`, the file
/// the temporary `path` becomes) for the life of the process.
#[cfg(windows)]
async fn restrict_to_current_user(path: &Path, target: &Path) {
    let warn = |why: String| {
        if first_restrict_failure(target) {
            log(format!(
                "could not restrict {}: {why}; the file keeps the folder's permissions \
                 (said once, for every later write of this file too)",
                target.display()
            ));
        }
    };
    // /inheritance:r drops the inherited ACEs — without it the grant below is
    // added to whatever the parent directory already allowed, which is the
    // thing being removed. Both grants are then required: with inheritance
    // gone, an ACL naming nobody locks the owner out too.
    let user = match std::env::var("USERNAME") {
        Ok(u) if !u.trim().is_empty() => u,
        _ => {
            warn("USERNAME is not set, so there is no account to grant it to".into());
            return;
        }
    };
    let mut cmd = crate::proc::command("icacls");
    cmd.arg(path)
        .arg("/inheritance:r")
        .arg("/grant:r")
        .arg(format!("{user}:F"))
        .arg("/grant:r")
        .arg("SYSTEM:F")
        .kill_on_drop(true);
    // On the start path (the credential is written before the dashboard):
    // an icacls that never returns must not hold the node.
    let out = match tokio::time::timeout(CONTROL_PROBE_TIMEOUT, cmd.output()).await {
        Ok(r) => r,
        Err(_) => {
            warn(format!(
                "icacls did not finish within {} s",
                CONTROL_PROBE_TIMEOUT.as_secs()
            ));
            return;
        }
    };
    match out {
        Ok(o) if o.status.success() => {}
        Ok(o) => warn(format!(
            "icacls said {}",
            String::from_utf8_lossy(&o.stderr).trim()
        )),
        Err(e) => warn(format!("icacls did not run ({e})")),
    }
}

/// Nothing to do off Windows: the Unix branch above already created the file
/// with mode 0600.
#[cfg(all(not(unix), not(windows)))]
async fn restrict_to_current_user(_path: &Path, _target: &Path) {}

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// Register-or-load this install's ONE fabric identity — shared between
/// provider mode (sharing this GPU) and consumer mode (inference_source
///=peer): a node is its own customer and its own vendor as far as the
/// gateway's accounting is concerned, so there is exactly one
/// node_id/token pair per install,
/// per gateway, regardless of which role(s) it's currently playing.
/// Idempotent: safe to call on every boot.
pub async fn ensure_identity(gateway_url: &str, creds_path: &Path) -> Result<Credentials, String> {
    // Audit F7: every path that could hand the token over goes through here,
    // so a plaintext public gateway is refused before anything is sent.
    check_gateway_url(gateway_url)?;
    if let Ok(bytes) = tokio::fs::read(creds_path).await {
        if let Ok(mut c) = serde_json::from_slice::<Credentials>(&bytes) {
            if c.key().is_none() {
                // A credential from before identity keys (v3.7): give it one.
                // The id and token stay; the gateway binds this key the first
                // time it sees a signed hello under the still-valid token.
                c.seed_hex = Some(crate::identity::NodeKey::generate().seed_hex());
                if let Err(e) = write_private(creds_path, serde_json::to_vec(&c).unwrap()).await {
                    log(format!(
                        "could not persist the node's new identity key at {}: {e}",
                        creds_path.display()
                    ));
                }
            }
            return Ok(c);
        }
    }
    let client = crate::tls::http_client()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    // The key exists before the node does: registration is signed with it,
    // so the gateway never has to take "this key is mine" on faith later.
    let key = crate::identity::NodeKey::generate();
    let resp = client
        .post(format!("{gateway_url}/fabric/register"))
        .json(&key.register_fields(gateway_url, crate::identity::now_s()))
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?;
    let mut creds: Credentials = resp.json().await.map_err(|e| e.to_string())?;
    creds.seed_hex = Some(key.seed_hex());
    if let Some(parent) = creds_path.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    if let Err(e) = write_private(creds_path, serde_json::to_vec(&creds).unwrap()).await {
        log(format!(
            "could not persist the node credential at {}: {e} (the node will re-register on next start)",
            creds_path.display()
        ));
    }
    log(format!(
        "registered as anonymous node {}…",
        &creds.node_id[..16.min(creds.node_id.len())]
    ));
    Ok(creds)
}

/// Re-register with `gateway_url`, replacing whatever is stored at
/// `creds_path`.
///
/// For when a gateway rejects the stored credential. The stored pair is
/// still PRESENTED to `/fabric/register` (protocol v2.3): a gateway that
/// simply lost its registry re-adopts the old node_id under a fresh token,
/// which is what keeps invitations consumers hold against this node — they
/// are bound to the node_id — reconnectable instead of orphaned forever.
/// Only when the gateway refuses continuity (the id is live under someone
/// else's token) does this fall through to a brand-new identity.
/// `ensure_identity` deliberately does NOT do this: it must not churn a
/// working identity just because the gateway had a bad minute.
pub async fn register_identity(
    gateway_url: &str,
    creds_path: &Path,
) -> Result<Credentials, String> {
    let client = crate::tls::http_client()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    let previous: Option<Credentials> = match tokio::fs::read(creds_path).await {
        Ok(bytes) => serde_json::from_slice(&bytes).ok(),
        Err(_) => None,
    };
    // The identity key survives a re-registration: a key the gateway already
    // knows is what lets it hand the SAME node id back even when the token
    // was lost (v3.7 continuity), and a key nobody knows yet is still this
    // machine's, so there is no reason to mint another.
    let key = previous
        .as_ref()
        .and_then(Credentials::key)
        .unwrap_or_else(crate::identity::NodeKey::generate);
    let mut body = key.register_fields(gateway_url, crate::identity::now_s());
    if let Some(c) = &previous {
        body["previous_node_id"] = serde_json::json!(c.node_id);
        body["previous_token"] = serde_json::json!(c.token);
    }
    let mut creds: Credentials = client
        .post(format!("{gateway_url}/fabric/register"))
        .json(&body)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    creds.seed_hex = Some(key.seed_hex());
    if let Some(parent) = creds_path.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    if let Err(e) = write_private(creds_path, serde_json::to_vec(&creds).unwrap()).await {
        log(format!(
            "could not persist the re-registered credential at {}: {e}",
            creds_path.display()
        ));
    }
    let kept = previous
        .as_ref()
        .is_some_and(|c| c.node_id == creds.node_id);
    log(format!(
        "re-registered as anonymous node {}… ({})",
        &creds.node_id[..16.min(creds.node_id.len())],
        if kept {
            "gateway re-adopted the previous identity — existing invitations stay valid"
        } else {
            "previous identity was rejected"
        }
    ));
    Ok(creds)
}

/// Local mirror of this node's minted invitations, next to the credential
/// file. The gateway is the source of truth while it remembers this node;
/// the mirror exists for the day it does not.
fn invitations_mirror_path(creds_path: &Path) -> PathBuf {
    creds_path.with_file_name("fabric_invitations.json")
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct MirroredInvitation {
    invitation_id: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    paused: bool,
}

/// Reconcile the gateway's invitation list with the local mirror, once per
/// connect (protocol v2.3).
///
/// Normal case: the gateway lists this node's invitations (revoked ones
/// included) — refresh the mirror with the live ones and stop. A gateway
/// that reports NO invitations at all while the mirror has some has lost
/// its registry for this node: re-assert each mirrored invitation via the
/// idempotent PUT, so consumers' stored invitation UUIDs keep working
/// instead of dying with the gateway's database.
async fn sync_invitations(
    client: &reqwest::Client,
    gateway_url: &str,
    creds_path: &Path,
    creds: &Credentials,
) -> Result<(), String> {
    let mirror_path = invitations_mirror_path(creds_path);
    let listed: Vec<Value> = client
        .get(format!(
            "{gateway_url}/fabric/invitations?include_revoked=true"
        ))
        .bearer_auth(&creds.token)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;

    if listed.is_empty() {
        let mirrored: Vec<MirroredInvitation> = match tokio::fs::read(&mirror_path).await {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        if mirrored.is_empty() {
            return Ok(());
        }
        let mut restored = 0usize;
        for inv in &mirrored {
            let resp = client
                .put(format!(
                    "{gateway_url}/fabric/invitations/{}",
                    inv.invitation_id
                ))
                .bearer_auth(&creds.token)
                .json(&serde_json::json!({ "label": inv.label, "paused": inv.paused }))
                .send()
                .await
                .map_err(|e| e.to_string())?;
            if resp.status().is_success() {
                restored += 1;
            } else {
                log(format!(
                    "invitation {}… not restored (gateway said {})",
                    &inv.invitation_id[..8.min(inv.invitation_id.len())],
                    resp.status()
                ));
            }
        }
        if restored > 0 {
            log(format!(
                "gateway had no invitations for this node — re-asserted {restored} from the local mirror"
            ));
        }
        return Ok(());
    }

    // Gateway remembers: it is the truth. Mirror the live (non-revoked)
    // contracts for the day it does not.
    let live: Vec<MirroredInvitation> = listed
        .iter()
        .filter(|v| !v["revoked"].as_bool().unwrap_or(false))
        .map(|v| MirroredInvitation {
            invitation_id: v["invitation_id"].as_str().unwrap_or_default().to_string(),
            label: v["label"].as_str().unwrap_or_default().to_string(),
            paused: v["paused"].as_bool().unwrap_or(false),
        })
        .filter(|m| !m.invitation_id.is_empty())
        .collect();
    if let Some(parent) = mirror_path.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    write_private(&mirror_path, serde_json::to_vec_pretty(&live).unwrap())
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Internal marker: the gateway closed the handshake with 4001 (unknown
/// node id / token). Distinct from every other connect failure because it is
/// the one that never resolves on its own.
const AUTH_REJECTED: &str = "auth-rejected";

async fn credentials(client: &reqwest::Client, cfg: &WorkerConfig) -> Result<Credentials, String> {
    let _ = client; // kept for signature stability at call sites below
    ensure_identity(&cfg.gateway_url, &cfg.creds_path).await
}

/// Model names out of Ollama's native `/api/tags` body.
///
/// A 200 without a `models` key yields an empty list rather than None: that is
/// Ollama answering "nothing pulled here", which is an ANSWER and not a reason
/// to go looking elsewhere. Kept behaviourally identical to the Python
/// reference worker's `local_models` — two implementations of one protocol
/// that disagree about discovery is the drift HEADLESS-NODE.md warns about.
fn models_from_native(body: &Value) -> Vec<String> {
    body.get("models")
        .and_then(|m| m.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("name")?.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Model ids out of an OpenAI `/v1/models` body (`{"data":[{"id":…}]}`).
///
/// `id` is taken verbatim: it is the string a consumer puts in a job's `model`
/// field and the string the gateway matches a node on, so rewriting it here —
/// stripping an org prefix, say — would advertise a name nothing can be routed
/// to.
fn models_from_openai(body: &Value) -> Vec<String> {
    body.get("data")
        .and_then(|d| d.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("id")?.as_str())
                .filter(|id| !id.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// Everything this node can serve, in the names the scheduler matches on.
///
/// Two shapes, because `ollama_base` has quietly meant "any OpenAI-compatible
/// upstream" for a while and only this listing had not caught up: jobs already
/// execute against `/v1/chat/completions` and `/v1/embeddings` (see `run_job`),
/// which vLLM, LiteLLM and TGI all speak. Discovery was still Ollama-native,
/// and none of them serve `/api/tags` — so a node backed by any of them
/// connected happily, advertised nothing, and had every job it was offered
/// refused by the scheduler. Nothing logs that: online_nodes goes up,
/// inference_nodes does not, and the consumer just sees the peer-offline
/// dialog.
///
/// That is not hypothetical here. Dedicated fabric hosts run shared
/// vLLM+LMCache, and this binary is what runs on them.
///
/// Ollama keeps winning when it answers. It serves `/v1/models` too, so
/// preferring the native endpoint is not about capability — it is about
/// leaving every deployed desktop install on byte-for-byte the path it used
/// before this fallback existed.
pub async fn local_models(client: &reqwest::Client, ollama_base: &str) -> Vec<String> {
    local_models_kind(client, ollama_base).await.0
}

/// The models at `ollama_base`, and whether Ollama's own API answered
/// (`true`) or only the OpenAI-compatible listing did (`false`). Jobs for a
/// server that is not Ollama (vLLM, llama.cpp server, LM Studio, …) must
/// never be sent Ollama's `/api/chat` or its `keep_alive` field.
pub async fn local_models_kind(client: &reqwest::Client, ollama_base: &str) -> (Vec<String>, bool) {
    let native = client.get(format!("{ollama_base}/api/tags")).send().await;
    let native_err = match native {
        // Status is checked explicitly: vLLM answers /api/tags with a JSON
        // 404 body, which PARSES fine and then has no `models` key — so
        // without this the fallback below was unreachable and the node
        // silently advertised nothing.
        Ok(resp) if resp.status().is_success() => match resp.json::<Value>().await {
            // Only a body that actually CARRIES a model list is an Ollama
            // answering. LM Studio (and anything else that 200s unknown
            // routes) answers /api/tags with 200 and a JSON error body; the
            // old early-return took that as "an Ollama with no models" and
            // the /v1/models fallback below became unreachable — a node
            // pointed at LM Studio advertised nothing, silently.
            Ok(body) if body.get("models").is_some() => {
                return (models_from_native(&body), true);
            }
            Ok(_) => "200 without a model list (not an Ollama)".to_string(),
            Err(e) => format!("unreadable body: {e}"),
        },
        Ok(resp) => format!("http {}", resp.status()),
        Err(e) => e.to_string(),
    };

    match client.get(format!("{ollama_base}/v1/models")).send().await {
        Ok(resp) if resp.status().is_success() => match resp.json::<Value>().await {
            Ok(body) => (models_from_openai(&body), false),
            Err(e) => {
                log(format!(
                    "cannot list models at {ollama_base} — /api/tags: {native_err}; \
                     /v1/models: unreadable body: {e}"
                ));
                (Vec::new(), false)
            }
        },
        other => {
            // Both spellings named, because "which one did you mean to be
            // running?" is the actual question when a node advertises nothing.
            let compat_err = match other {
                Ok(resp) => format!("http {}", resp.status()),
                Err(e) => e.to_string(),
            };
            log(format!(
                "cannot list models at {ollama_base} — /api/tags: {native_err}; \
                 /v1/models: {compat_err}"
            ));
            (Vec::new(), false)
        }
    }
}

/// Models the local colibri gateway serves, `[]` when unset/unreachable.
///
/// Colibri speaks OpenAI's `/v1/models` only (it is not an Ollama), and an
/// unreachable colibri must not take the node down: the Ollama-served
/// models are still perfectly lendable, so this degrades to "advertise
/// what answers" exactly like `local_models` does.
pub async fn colibri_models(
    client: &reqwest::Client,
    colibri_base: &str,
    api_key: &str,
) -> Vec<String> {
    if colibri_base.is_empty() {
        return Vec::new();
    }
    let mut req = client.get(format!("{colibri_base}/v1/models"));
    if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }
    match req.send().await {
        Ok(resp) if resp.status().is_success() => match resp.json::<Value>().await {
            Ok(body) => models_from_openai(&body),
            Err(e) => {
                log(format!(
                    "cannot list colibri models at {colibri_base} — unreadable body: {e}"
                ));
                Vec::new()
            }
        },
        Ok(resp) => {
            log(format!(
                "cannot list colibri models at {colibri_base} — http {}",
                resp.status()
            ));
            Vec::new()
        }
        Err(e) => {
            log(format!(
                "cannot list colibri models at {colibri_base} — {e}"
            ));
            Vec::new()
        }
    }
}

/// (all models this node serves, {model: "colibri"} routing overrides).
///
/// The engines map carries ONLY the non-default entries: everything absent
/// routes to the primary upstream as it always has, which is also what
/// keeps the hello frame identical for nodes without a colibri. A model id
/// served by BOTH upstreams stays on the primary — same id, same weights,
/// and the primary path is the one every existing consumer exercised.
pub async fn discover(
    client: &reqwest::Client,
    cfg: &WorkerConfig,
) -> (Vec<String>, std::collections::HashMap<String, String>) {
    let (models, engines, _) = discover_kind(client, cfg).await;
    (models, engines)
}

/// `discover` plus whether the primary upstream speaks only the OpenAI
/// shape (`true` when `/api/tags` did not answer and `/v1/models` did).
pub async fn discover_kind(
    client: &reqwest::Client,
    cfg: &WorkerConfig,
) -> (Vec<String>, std::collections::HashMap<String, String>, bool) {
    let d = discover_upstreams(client, cfg).await;
    (d.models, d.engines, d.primary_openai_only)
}

/// What a connection lends and where: the chosen primary upstream, whether
/// it speaks only the OpenAI shape, and the model list with its per-model
/// overrides (colibri).
#[derive(Clone, Debug)]
pub struct Discovery {
    pub models: Vec<String>,
    pub engines: std::collections::HashMap<String, String>,
    /// The upstream jobs go to: `ollama_base`, the same address on the other
    /// loopback family, or `builtin_base`.
    pub primary_base: String,
    pub primary_openai_only: bool,
}

/// The same URL on the other loopback family (127.0.0.1 or localhost to
/// [::1], and back), or None when the base is not a loopback address.
fn other_loopback(base: &str) -> Option<String> {
    for (from, to) in [
        ("//127.0.0.1", "//[::1]"),
        ("//localhost", "//[::1]"),
        ("//[::1]", "//127.0.0.1"),
    ] {
        if let Some(i) = base.find(from) {
            let rest = &base[i + from.len()..];
            if rest.is_empty() || rest.starts_with(':') || rest.starts_with('/') {
                return Some(format!("{}{to}{rest}", &base[..i]));
            }
        }
    }
    None
}

/// `ollama_base` first. When it lists nothing, the same address on the other
/// loopback family (two servers can share the port: on Windows a native
/// ollama.exe binds 127.0.0.1:11434 while Docker's Ollama publishes
/// [::]:11434, so the IPv4 address reaches an empty store and the models sit
/// behind ::1), and then an embedder's built-in engine (`builtin_base`).
/// Colibri rides along in every case.
pub async fn discover_upstreams(client: &reqwest::Client, cfg: &WorkerConfig) -> Discovery {
    let (mut primary, is_ollama) = local_models_kind(client, &cfg.ollama_base).await;
    let mut primary_base = cfg.ollama_base.clone();
    let mut primary_openai_only = !is_ollama;
    if primary.is_empty() {
        if let Some(alt) = other_loopback(&cfg.ollama_base) {
            let (models, alt_is_ollama) = local_models_kind(client, &alt).await;
            if !models.is_empty() {
                log(format!(
                    "no models at {} — lending {alt} instead ({} model(s)); two servers share this port",
                    cfg.ollama_base,
                    models.len()
                ));
                primary = models;
                primary_base = alt;
                primary_openai_only = !alt_is_ollama;
            }
        }
    }
    if primary.is_empty() {
        if let Some(builtin) = cfg.builtin_base.as_deref().filter(|b| !b.is_empty()) {
            let (models, builtin_is_ollama) = local_models_kind(client, builtin).await;
            if !models.is_empty() {
                log(format!(
                    "no models at {} — lending the built-in engine at {builtin} ({} model(s))",
                    cfg.ollama_base,
                    models.len()
                ));
                primary = models;
                primary_base = builtin.to_string();
                primary_openai_only = !builtin_is_ollama;
            }
        }
    }
    let colibri = colibri_models(client, &cfg.colibri_base, &cfg.colibri_api_key).await;
    let mut engines = std::collections::HashMap::new();
    let mut models = primary.clone();
    for m in colibri {
        if !primary.contains(&m) {
            engines.insert(m.clone(), "colibri".to_string());
            models.push(m);
        }
    }
    Discovery {
        models,
        engines,
        primary_base,
        primary_openai_only,
    }
}

/// Total VRAM of GPU 0 in MB via nvidia-smi, or None. The one number the
/// fabric needs for VRAM-fit filtering — without it this node advertised
/// `vram_mb: 0` and could never satisfy any consumer's fit check.
/// Total VRAM of the first NVIDIA GPU in MB, or `None` without a working
/// nvidia-smi.
///
/// Public because it is useful to anything sizing work to the local card,
/// not only to the worker: the KMPLIFY desktop app picks a coding-model
/// profile with it.
pub async fn nvidia_vram_mb() -> Option<u64> {
    // A wedged nvidia-smi is "no working nvidia-smi": None, like a missing one.
    let out = bounded_output(
        "nvidia-smi",
        &["--query-gpu=memory.total", "--format=csv,noheader,nounits"],
        CONTROL_PROBE_TIMEOUT,
    )
    .await
    .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()?
        .trim()
        .parse::<f64>()
        .ok()
        .map(|v| v as u64)
}

/// Models currently RESIDENT in VRAM on the host Ollama (`/api/ps`), as
/// `[{name, size_vram_mb, expires_in_s}]`.
///
/// Reported with every pong so a 24 GB card showing 8 GB consumed stops
/// being a mystery: without this, neither the provider's own UI nor a
/// consumer could tell "a 7B model is parked with 25 minutes left on its
/// keep_alive" from "some other app ate the card". Names only — the same
/// model list this node already advertises, so it leaks nothing new.
async fn loaded_models(client: &reqwest::Client, ollama_base: &str) -> Vec<Value> {
    let Ok(resp) = client.get(format!("{ollama_base}/api/ps")).send().await else {
        return Vec::new();
    };
    let Ok(body) = resp.json::<Value>().await else {
        return Vec::new();
    };
    let now = chrono_now_secs();
    body.get("models")
        .and_then(|m| m.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let name = m.get("name")?.as_str()?.to_string();
                    let vram = m.get("size_vram").and_then(Value::as_u64).unwrap_or(0) / 1_048_576;
                    // expires_at is RFC3339; a plain seconds-remaining value
                    // saves every consumer from parsing timestamps.
                    // Ollama expresses "pinned, never unload" (keep_alive: -1)
                    // as a sentinel far-future timestamp — observed live as
                    // 2318-11-06. Reporting the raw difference produced a
                    // 292-year countdown ("frees in 153722812 min"), so
                    // anything beyond a year means "no expiry" and is sent as
                    // null, which every consumer already renders as no
                    // countdown at all.
                    const PINNED_AFTER_S: i64 = 365 * 24 * 3600;
                    let expires_in = m
                        .get("expires_at")
                        .and_then(Value::as_str)
                        .and_then(rfc3339_secs)
                        .map(|t| (t - now).max(0))
                        .filter(|secs| *secs < PINNED_AFTER_S);
                    Some(json!({
                        "name": name,
                        "size_vram_mb": vram,
                        "expires_in_s": expires_in,
                    }))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Seconds since the Unix epoch, without pulling in a date crate.
fn chrono_now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Minimal RFC3339 -> epoch seconds. Ollama emits e.g.
/// "2026-07-27T11:04:12.123456789+02:00"; only the fields below matter and
/// a malformed value simply yields None (the UI then omits the countdown).
fn rfc3339_secs(t: &str) -> Option<i64> {
    let b = t.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |a: usize, z: usize| -> Option<i64> { t.get(a..z)?.parse::<i64>().ok() };
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (h, mi, sec) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    // Days since epoch via the civil-from-days algorithm (Howard Hinnant).
    let yy = if mo <= 2 { y - 1 } else { y };
    let era = if yy >= 0 { yy } else { yy - 399 } / 400;
    let yoe = yy - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let mut epoch = days * 86_400 + h * 3600 + mi * 60 + sec;
    // Trailing offset (+02:00 / -05:00 / Z) — ignoring it would make every
    // countdown wrong by the provider's timezone.
    if let Some(idx) = t.rfind(['+', '-']) {
        if idx > 18 {
            if let (Some(oh), Some(om)) = (
                t.get(idx + 1..idx + 3).and_then(|v| v.parse::<i64>().ok()),
                t.get(idx + 4..idx + 6).and_then(|v| v.parse::<i64>().ok()),
            ) {
                let off = oh * 3600 + om * 60;
                epoch += if t.as_bytes()[idx] == b'+' { -off } else { off };
            }
        }
    }
    Some(epoch)
}

/// Real GPU capability probe. The MODEL name ("NVIDIA GeForce RTX 4090",
/// "Apple M3 Max") is shared so consumers can pick capacity by hardware in
/// the peer GPU grid. Node identity stays anonymous — a mass-produced card
/// model plus a country code identifies nobody.
async fn gpu_info(backend: crate::gpu::Backend, max_shared_vram_mb: Option<u64>) -> Value {
    use crate::gpu::Backend;
    if backend != Backend::Cpu {
        if let Some(g) = crate::gpu::probe(backend).await {
            // Advertise only what the operator agreed to lend, and never
            // MORE than the card holds whatever the setting says:
            // over-advertising wins the node sessions it cannot then run.
            let cap = |mb: u64| match max_shared_vram_mb {
                Some(cap) if cap > 0 => mb.min(cap),
                _ => mb,
            };
            // Every device (v3.8), the operator's ceiling applied per card:
            // the ceiling is "how much of a card peers may use", and a rig
            // owner who lends 20 GB of each 24 GB card means it eight times.
            let gpus: Vec<Value> = g
                .devices
                .iter()
                .map(|d| {
                    json!({
                        "index": d.index,
                        "name": d.name,
                        "vram_mb": cap(d.total_mb),
                        "backend": g.backend.as_str(),
                    })
                })
                .collect();
            return json!({
                "backend": g.backend.as_str(),
                "name": g.name,
                "vram_mb": cap(g.total_mb),
                "gpus": gpus,
                "gpu_count": g.devices.len().max(1),
            });
        }
        // Configured for an accelerator the probe cannot see. Report CPU
        // rather than a card with 0 MB: the scheduler treats vram_mb as
        // capacity, and a phantom GPU attracts work this host cannot do.
    }
    // CPU-only host. The name used to be the literal string "CPU", which is
    // why the peer grid showed a card titled "CPU" with no hardware behind
    // it while every GPU peer showed a real model. A CPU model is the same
    // category of information the fabric already publishes for GPUs
    // ("hardware model and country, never who the provider is"), so there is
    // nothing new disclosed here — only the vagueness removed.
    let model = crate::hostcpu::snapshot().model;
    let name = if model.trim().is_empty() {
        "CPU".to_string()
    } else {
        model
    };
    json!({ "backend": "cpu", "name": name, "vram_mb": 0 })
}

/// How many inference jobs this node accepts at once from the pool
/// (protocol v3.8). The operator's number when set; else 4 per accelerator
/// (Ollama's parallel default before requests queue) and 2 on a CPU-only
/// host, where a third parallel generation only makes all of them slower.
pub(crate) fn inference_slots(cfg: &WorkerConfig, gpu_count: usize) -> u32 {
    if let Some(n) = cfg.max_inference_jobs {
        return n.max(1);
    }
    if cfg.accel() == crate::gpu::Backend::Cpu {
        2
    } else {
        4 * gpu_count.max(1) as u32
    }
}

/// Static CPU/RAM facts for the hello frame.
///
/// Sent by EVERY node, not just those lending CPU: a consumer comparing
/// peers wants to know what the machine is, and `cpu_share` only says what
/// was volunteered. Cores do not change at runtime, so this rides the hello
/// rather than the pong; live load/usage go with the pong instead.
fn cpu_info() -> Value {
    let c = crate::hostcpu::snapshot();
    // The sampler publishes model/cores immediately but only fills RAM after
    // its first timed refresh a second later — and hello goes out before
    // that, which advertised `ram_total_mb: 0` and rendered as "0 GB RAM"
    // for the whole session. These synchronous helpers are the same ones
    // cpu_share already uses, so they are known-good at this instant; the
    // sampler's values win once they exist.
    let threads = if c.logical_cores > 0 {
        c.logical_cores as f64
    } else {
        host_cpus()
    };
    let ram_total_mb = if c.ram_total_mb > 0 {
        c.ram_total_mb
    } else {
        host_ram_mb()
    };
    if threads <= 0.0 && ram_total_mb == 0 && c.model.trim().is_empty() {
        // Nothing readable at all — say nothing rather than publishing a row
        // of zeros that would render as "0 cores · 0 GB".
        return Value::Null;
    }
    // Core counts go out as INTEGERS. host_cpus() is an f64 (docker's --cpus
    // takes fractions), and passing it through unrounded published "12.0",
    // which is a count no machine has.
    json!({
        "model": c.model,
        // physical_cores falls back to logical inside the sampler, so it is
        // never 0 once sampled; guard anyway for the pre-sample instant.
        "cores": if c.physical_cores > 0 { c.physical_cores as u64 } else { threads.round() as u64 },
        "threads": threads.round() as u64,
        "ram_total_mb": ram_total_mb,
    })
}

/// The `workloads` capability block of the hello frame — mirrors
/// The `workloads` block of the hello frame (PROTOCOL.md).
/// Is the Docker daemon actually usable right now?
///
/// `docker version` talks to the SERVER, not just the CLI — the failure this
/// catches is Docker Desktop being installed but not running, which reports
/// exactly the error a consumer saw: "failed to connect to the docker API at
/// npipe:////./pipe/dockerDesktopLinux". Bounded: a wedged socket costs
/// seconds, not forever.
pub async fn docker_ok() -> bool {
    matches!(
        bounded_output("docker", &["version", "--format", "{{.Server.Version}}"], DOCKER_PROBE_TIMEOUT).await,
        Ok(o) if o.status.success()
    )
}

/// [`docker_ok`] with the reason when it is not: the CLI's own first line
/// ("failed to connect to the docker API at npipe:…" when Docker Desktop is
/// installed but not started), or that it did not answer in time.
pub async fn docker_daemon() -> Result<(), String> {
    match bounded_output(
        "docker",
        &["version", "--format", "{{.Server.Version}}"],
        DOCKER_PROBE_TIMEOUT,
    )
    .await
    {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(String::from_utf8_lossy(&o.stderr)
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("the docker CLI reported an error")
            .chars()
            .take(200)
            .collect()),
        Err(e) => Err(e),
    }
}

/// Container runtimes this Docker daemon can run a session under (protocol
/// v3.5). "container" is plain docker and always present; "gvisor" is
/// advertised only when `runsc` is registered as a runtime, because the
/// gateway will only ever schedule a template that REQUIRES that level here
/// if we say so, and saying so falsely would run it in a plain container.
async fn docker_runtimes() -> Vec<String> {
    // Through docker_bounded so the CLI is also killed at the limit: the
    // bare timeout used to return while the child lived on.
    match docker_bounded(
        &["info", "--format", "{{json .Runtimes}}"],
        DOCKER_PROBE_TIMEOUT,
    )
    .await
    {
        Ok(o) if o.status.success() => runtimes_from_info(&String::from_utf8_lossy(&o.stdout)),
        _ => vec!["container".to_string()],
    }
}

/// Pure parser behind `docker_runtimes`: the `.Runtimes` JSON object's keys.
pub fn runtimes_from_info(json_text: &str) -> Vec<String> {
    let mut out = vec!["container".to_string()];
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(json_text.trim()) {
        if map.contains_key("runsc") {
            out.push("gvisor".to_string());
        }
        if microvm_runtime(&map).is_some() {
            out.push("microvm".to_string());
        }
    }
    out
}

/// Docker runtime names that put a session behind a real VM boundary, in the
/// order this node prefers them.
///
/// These are the names Kata Containers registers. `kata-clh` (Cloud
/// Hypervisor) and `kata-qemu` can pass a GPU through with VFIO; `kata-fc`
/// (Firecracker) cannot, by design: no PCIe. That is why Firecracker is not
/// simply "the microvm runtime" and why the order puts it last: on a GPU box
/// the generic name or the VFIO-capable ones are what an operator installed
/// for a reason. An unknown name is never mapped: a runtime this list does
/// not know may be anything, and "microvm" is a promise to a consumer.
const MICROVM_RUNTIMES: &[&str] = &["kata", "kata-clh", "kata-qemu", "kata-fc"];

pub fn microvm_runtime(runtimes: &serde_json::Map<String, Value>) -> Option<&'static str> {
    MICROVM_RUNTIMES
        .iter()
        .copied()
        .find(|name| runtimes.contains_key(*name))
}

/// The Kata runtime installed on this host, if any.
async fn docker_microvm_runtime() -> Option<&'static str> {
    match docker_bounded(
        &["info", "--format", "{{json .Runtimes}}"],
        DOCKER_PROBE_TIMEOUT,
    )
    .await
    {
        Ok(o) if o.status.success() => {
            match serde_json::from_str::<Value>(String::from_utf8_lossy(&o.stdout).trim()) {
                Ok(Value::Object(map)) => microvm_runtime(&map),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Sandbox level a `workload_start` asks for (protocol v3.5). Absent means
/// plain container, exactly the pre-v3.5 meaning; unknown names fail closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Isolation {
    Container,
    Gvisor,
    Microvm,
}

impl Isolation {
    pub fn from_frame(v: Option<&str>) -> Option<Self> {
        match v.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            None | Some("") | Some("container") => Some(Self::Container),
            Some("gvisor") => Some(Self::Gvisor),
            Some("microvm") => Some(Self::Microvm),
            Some(_) => None,
        }
    }
}

/// Docker label every session container carries, so an orphan sweep can
/// tell THIS node's containers from a sibling worker's on the same machine
/// (the desktop app and a headless node coexist by design).
const NODE_LABEL: &str = "kmplify.fabric.node";

/// No-egress sessions and how their port still gets published.
///
/// Docker publishes no host port for a container on `--network none` and
/// none for one on an `--internal` network either: `-p` is silently
/// ignored in both cases (docker 29, Linux and Docker Desktop, measured).
/// So every no-egress template used to die on this node with "could not
/// resolve the container's host port" while the reference worker, which
/// never isolated the network, served it. The portable answer is a guard:
/// the workload lives on an internal network of its own, with no route
/// out, and a socat sidecar on the default bridge publishes the port and
/// forwards it across. The workload can reach the guard, but the guard
/// forwards one listening port back to the workload and nothing else, so
/// there is still no path to the internet or to the provider's LAN.
///
/// One network PER SESSION, not one shared network: two consumers' no-egress
/// containers on the same machine must not be able to see each other, and
/// on a shared internal network they could.
pub fn noegress_network_name(container: &str) -> String {
    format!("{container}-net")
}
/// The guard image, pinned by DIGEST. It used to be a tag, and a tag is a
/// name somebody else can move: this container runs on every node that hosts
/// a no-egress session and sits in the data path of all of them.
///
/// The digest is the multi-platform INDEX of `alpine/socat:1.8.0.0` (amd64,
/// arm64, arm/v6, arm/v7, ppc64le, s390x), not one platform's manifest.
/// Pinning a single platform's digest here would make every node of any
/// other architecture fail its guard pull, and with it every no-egress
/// session. The tag stays in the reference for the reader; Docker resolves
/// the digest and ignores it.
pub const GUARD_IMAGE: &str =
    "alpine/socat:1.8.0.0@sha256:a6be4c0262b339c53ddad723cdd178a1a13271e1137c65e27f90a08c16de02b8";

/// Open files per session container. Docker's default inherits the daemon's,
/// which on many hosts is about a million: one container can then exhaust the
/// host's file table for everyone else on the machine, the owner included.
/// 65536 is far above what any template in the catalog opens.
const SESSION_NOFILE: &str = "nofile=65536:65536";

/// A `user` from a workload_start frame, if it is something this node will
/// pass to `docker run --user`.
///
/// NUMERIC only, `uid` or `uid:gid`, and never root. A name would be resolved
/// inside an image this node does not control, `0` would be a request to run
/// as root spelled as hardening, and the value arrives over a socket, so
/// anything else (whitespace, a flag, a path) is refused rather than quoted.
pub fn session_user(v: Option<&str>) -> Option<String> {
    let v = v?.trim();
    let mut parts = v.split(':');
    let uid = parts.next()?;
    let gid = parts.next();
    if parts.next().is_some() {
        return None;
    }
    let numeric = |p: &str| !p.is_empty() && p.len() <= 10 && p.bytes().all(|b| b.is_ascii_digit());
    if !numeric(uid) || gid.is_some_and(|g| !numeric(g)) {
        return None;
    }
    if uid.parse::<u64>().ok()? == 0 {
        return None;
    }
    Some(v.to_string())
}

/// The guard container that publishes a no-egress session's port.
pub fn guard_name(container: &str) -> String {
    format!("{container}-guard")
}

/// `docker run` arguments for a guard: hardened like a session (no caps,
/// no privilege escalation, read-only, small ceilings), on the default
/// bridge so its `-p` is honoured, owned by the same label so the orphan
/// sweep reaps it with the session. Pure, so the shape is testable.
pub fn guard_run_args(container: &str, port: u64, ip: &str, label: &str) -> Vec<String> {
    vec![
        "run".into(),
        "-d".into(),
        "--name".into(),
        guard_name(container),
        "--cap-drop".into(),
        "ALL".into(),
        "--security-opt".into(),
        "no-new-privileges".into(),
        "--read-only".into(),
        "--memory".into(),
        "64m".into(),
        "--cpus".into(),
        "0.25".into(),
        "--pids-limit".into(),
        "64".into(),
        "--network".into(),
        "bridge".into(),
        "-p".into(),
        format!("127.0.0.1:0:{port}"),
        "--label".into(),
        format!("{NODE_LABEL}={label}"),
        GUARD_IMAGE.into(),
        format!("TCP-LISTEN:{port},fork,reuseaddr"),
        format!("TCP:{ip}:{port}"),
    ]
}

async fn ensure_noegress_network(container: &str) -> Result<(), String> {
    let net = noegress_network_name(container);
    let inspect = docker_bounded(&["network", "inspect", &net], DOCKER_CONTROL_TIMEOUT).await?;
    if inspect.status.success() {
        return Ok(());
    }
    let out = docker_bounded(
        &["network", "create", "--internal", &net],
        DOCKER_CONTROL_TIMEOUT,
    )
    .await?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if err.contains("already exists") {
        return Ok(());
    }
    Err(format!("could not create the no-egress network: {err}"))
}

/// Start the guard for a running no-egress session container and return
/// its name. The caller resolves the published host port from the guard.
async fn start_guard(container: &str, port: u64) -> Result<String, String> {
    let net = noegress_network_name(container);
    let ip = docker_bounded(
        &[
            "inspect",
            "-f",
            &format!("{{{{(index .NetworkSettings.Networks \"{net}\").IPAddress}}}}"),
            container,
        ],
        DOCKER_CONTROL_TIMEOUT,
    )
    .await?;
    let ip = String::from_utf8_lossy(&ip.stdout).trim().to_string();
    if ip.is_empty() || ip.contains("no value") {
        return Err("the session container has no address on the no-egress network".into());
    }
    // Unknown (docker did not answer) is "not present": the pull below then
    // asks again, under its own limit.
    let present = docker_bounded(&["image", "inspect", GUARD_IMAGE], DOCKER_CONTROL_TIMEOUT)
        .await
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !present {
        // A small image; three minutes is generous, and the CLI is killed
        // at the limit instead of being left behind.
        let pull = docker_bounded(&["pull", GUARD_IMAGE], Duration::from_secs(180))
            .await
            .map_err(|e| format!("could not pull the guard image: {e}"))?;
        if !pull.status.success() {
            return Err(format!(
                "could not pull the guard image: {}",
                String::from_utf8_lossy(&pull.stderr).trim()
            ));
        }
    }
    let guard = guard_name(container);
    let _ = remove_container(&guard).await;
    let args = guard_run_args(container, port, &ip, &node_label().await);
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = match docker_bounded(&argv, DOCKER_START_TIMEOUT).await {
        Ok(o) => o,
        Err(e) => {
            // It may have been created before the CLI gave up.
            let _ = remove_container(&guard).await;
            return Err(format!("could not start the guard: {e}"));
        }
    };
    if !out.status.success() {
        return Err(format!(
            "could not start the guard: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let out = match docker_bounded(
        &["network", "connect", &net, &guard],
        DOCKER_CONTROL_TIMEOUT,
    )
    .await
    {
        Ok(o) => o,
        Err(e) => {
            let _ = remove_container(&guard).await;
            return Err(e);
        }
    };
    if !out.status.success() {
        let _ = remove_container(&guard).await;
        return Err(format!(
            "could not attach the guard to the no-egress network: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(guard)
}

static NODE_LABEL_VALUE: std::sync::OnceLock<Mutex<String>> = std::sync::OnceLock::new();

async fn set_node_label(node_id: &str) {
    let cell = NODE_LABEL_VALUE.get_or_init(|| Mutex::new(String::new()));
    *cell.lock().await = node_id[..8.min(node_id.len())].to_string();
}

async fn node_label() -> String {
    match NODE_LABEL_VALUE.get() {
        Some(cell) => cell.lock().await.clone(),
        None => String::new(),
    }
}

/// Which of the containers docker lists under our label are orphans: named
/// like a session container, not a prefetch helper, and not a session this
/// process knows. Pure, so it is testable without docker.
pub fn orphan_names(listed: &[String], live: &[String]) -> Vec<String> {
    listed
        .iter()
        .filter(|n| n.starts_with("kmplify-fabric-"))
        .filter(|n| !n.starts_with("kmplify-fabric-prefetch-"))
        .filter(|n| {
            !live
                .iter()
                .any(|l| l == *n || guard_name(l).as_str() == n.as_str())
        })
        .cloned()
        .collect()
}

/// Remove session containers a previous incarnation of THIS node left
/// behind. `cleanup_sessions` runs on every exit path of the connection
/// loop, but a SIGKILLed worker never reaches it, and the container then
/// holds the provider's GPU with nobody coming back for it. Scoped by label
/// so a sibling worker on the same machine is never reaped; containers from
/// builds predating the label are left alone (documented manual repair).
async fn sweep_orphans(sessions: &Sessions) {
    let label = node_label().await;
    if label.is_empty() {
        return;
    }
    let filter = format!("label={NODE_LABEL}={label}");
    let out = docker_bounded(
        &["ps", "-a", "--filter", &filter, "--format", "{{.Names}}"],
        DOCKER_CONTROL_TIMEOUT,
    )
    .await;
    // No answer: nothing is swept this round (the next sweep asks again).
    let Ok(out) = out else { return };
    if !out.status.success() {
        return;
    }
    let listed: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    let live: Vec<String> = sessions
        .lock()
        .await
        .values()
        .map(|(n, _)| n.clone())
        .collect();
    for name in orphan_names(&listed, &live) {
        match remove_container(&name).await {
            Ok(()) => log(format!("removed orphaned session container {name}")),
            Err(e) => log(format!("could not remove orphaned container {name}: {e}")),
        }
    }
}

/// What this node offers as container sessions.
///
/// Gated on a live Docker daemon. Advertising templates while Docker is down
/// is worse than advertising nothing: the gateway's scheduler prefers the
/// nearest capable peer, so it routes sessions PREFERENTIALLY to a node where
/// every one of them fails at the first pull — and the consumer reads that as
/// the fabric being broken. Plain inference jobs need only Ollama, so they are
/// deliberately unaffected: the machine stays useful for chat while saying
/// honestly that it cannot host containers right now.
fn workload_capability(
    cfg: &WorkerConfig,
    docker_ok: bool,
    disk_used_mb: Option<u64>,
    images: &[String],
    inventory_error: Option<&str>,
    runtimes: &[String],
) -> Value {
    let usable = docker_ok && !cfg.workload_templates.is_empty();
    let accel = cfg.accel();
    let mut caps = json!({
        // Protocol v3.5: sandbox levels this daemon can run a session under.
        // Plain "container" always; "gvisor" only when runsc is installed.
        "runtimes": if usable { runtimes.to_vec() } else { vec!["container".to_string()] },
        "enabled": usable,
        // Legacy shape: gateways predating multi-vendor read only this, and
        // for them "GPU" has always meant CUDA. Keep it exactly that narrow
        // -- claiming true for an AMD card would have such a gateway
        // schedule CUDA images onto it.
        "cuda": accel == crate::gpu::Backend::Cuda,
        // Protocol v2.8: what this node can actually passthrough. A gateway
        // that understands it can schedule rocm/oneapi templates here.
        "accelerator": accel.as_str(),
        "templates": if usable { cfg.workload_templates.clone() } else { Vec::new() },
    });
    // Protocol v5.2: this node removes a consumer's state volumes when the
    // gateway relays their erasure request (drop_volumes below).
    caps["volume_drop"] = json!(true);
    // The disk the owner agreed to lend, and what is already spent of it.
    // Absent when they have not agreed to any — the gateway then treats this
    // node as unbounded, which is the pre-existing behaviour, rather than as
    // having zero.
    if let Some(cap_gb) = cfg.max_shared_disk_gb {
        caps["disk_cap_mb"] = json!(cap_gb * 1024);
    }
    if let Some(used) = disk_used_mb {
        caps["disk_used_mb"] = json!(used);
    }
    // Which template images are already here. The scheduler prefers a
    // provider that needs no pull: that is the difference between a session
    // starting in seconds and the consumer waiting out 6.4 GB while the
    // provider pays for the bandwidth.
    if !images.is_empty() {
        caps["images"] = json!(images);
    }
    // Say WHY the numbers above are missing. Absent-because-unset and
    // absent-because-we-could-not-look are different facts, and a provider
    // deserves to see the second one rather than wonder why their cap does
    // nothing. Flows straight through to GET /fabric/nodes, which carries
    // this object verbatim.
    if let Some(err) = inventory_error {
        caps["inventory_error"] = json!(err);
    }
    caps
}

// ----- container sessions (workload_* / http frames) -----------------------
//
// Container sessions + the HTTP relay: the gateway asks this node to
// run a whole container (vLLM / ComfyUI / Ollama) on its GPU, then tunnels
// consumer HTTP requests to it over this same WebSocket — the node never
// opens an inbound port.

/// Live sessions on this node: session id -> (container name, host port).
type Sessions = Arc<Mutex<std::collections::HashMap<String, (String, u16)>>>;

/// Last sampled host telemetry, refreshed off the critical path so the
/// ping/pong round trip stays a measure of the NETWORK (see the ping
/// handler). One sample old at worst.
#[derive(Default)]
struct Telemetry {
    gpu_used_mb: Option<u64>,
    /// Used MB per accelerator, index order (v3.8). Empty on CPU-only hosts
    /// and when the vendor tool did not answer.
    gpus_used_mb: Vec<u64>,
    loaded_models: Vec<Value>,
    /// Model names to advertise. Cached here for the same reason as the rest:
    /// the read loop must never wait on Ollama.
    models: Vec<String>,
    /// Whether the Docker daemon answered on the last sample. Cached like
    /// everything else here: the read loop must never wait on a subprocess.
    docker_ok: bool,
    /// Disk the fabric's volumes occupy, MB. None until first sampled.
    disk_used_mb: Option<u64>,
    /// Images already on this machine, so the gateway can prefer a provider
    /// that needs no pull.
    images: Vec<String>,
    /// Ticks since the last heavy sample (disk + images). Both are far more
    /// expensive than the per-ping telemetry and change slowly.
    slow_tick: u8,
    /// Why the last inventory sample failed, if it did. Advertised so the
    /// difference between "shares everything" and "cannot tell you" is
    /// visible to the consumer and to the owner, instead of both arriving
    /// as an absent number.
    inventory_error: Option<String>,
}

/// Sessions stopped BEFORE their container registered in `Sessions` — i.e.
/// a `workload_stop` that lands mid-image-pull. Without this tombstone the
/// stop was a silent no-op (nothing in the map yet to remove), the pull ran
/// to completion and `docker run` started a container nobody tracked until
/// the next disconnect — a leaked GPU container on the provider.
type Stopped = Arc<Mutex<std::collections::HashSet<String>>>;

/// Standard base64 (RFC 4648, with padding) — matches Python's b64encode /
/// b64decode for the gateway relay. Hand-rolled to keep
/// this codebase dependency-light (same reasoning as ecosystem.rs's
/// b64url_decode).
const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = u32::from_be_bytes([0, b[0], b[1], b[2]]);
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn b64_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    let mut acc: u32 = 0;
    let mut bits = 0;
    for c in input.bytes() {
        if c == b'=' || c == b'\n' || c == b'\r' {
            continue;
        }
        let v = B64.iter().position(|&b| b == c)? as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// Is this a mount this node is willing to make?
///
/// A fabric-namespaced NAMED volume onto an absolute path — never a host
/// path. The gateway is trusted to schedule, not to reach into the
/// provider's filesystem, and `-v /:/host` is one careless template away.
fn is_fabric_volume(name: &str, target: &str) -> bool {
    name.starts_with("kmplify-fabric-")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && target.starts_with('/')
        && !target.contains(':')
}

/// One file a template asks this node to place into a fabric volume before
/// its container starts (protocol v3.4). Parsed from the `models` field of a
/// `workload_start` frame, and distrusted accordingly: see `parse_models`.
#[derive(Debug, Clone, PartialEq)]
struct ModelSpec {
    volume: String,
    path: String,
    url: String,
    sha256: String,
    bytes: u64,
}

const MAX_MANIFEST_ENTRIES: usize = 16;
const MAX_MODEL_BYTES: u64 = 64 << 30;
const MAX_MANIFEST_BYTES: u64 = 96 << 30;

/// Where model downloads may come from. huggingface.co unless the operator
/// widens it with KMPLIFY_FABRIC_MODEL_HOSTS="host1,host2". An allow-list,
/// not a deny-list, because the URL arrives over the wire and this process
/// runs with a view of the provider's LAN: "any https host" would still
/// reach the router's admin page.
fn model_hosts() -> Vec<String> {
    let mut hosts = vec!["huggingface.co".to_string()];
    if let Ok(extra) = std::env::var("KMPLIFY_FABRIC_MODEL_HOSTS") {
        hosts.extend(
            extra
                .split(',')
                .map(|h| h.trim().to_ascii_lowercase())
                .filter(|h| !h.is_empty()),
        );
    }
    hosts
}

/// A path this node will create inside a fabric volume: relative, boring
/// charset, no traversal. Rejected rather than normalised — a manifest that
/// needs normalising is a manifest to distrust.
fn model_path_ok(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 256
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
        && !path.starts_with('/')
        && path
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// https, printable, and the authority is exactly one allow-listed host — no
/// userinfo, no port. Redirects are followed by the fetcher (Hugging Face
/// resolves to its CDN); the allow-list vouches for the first hop, which is
/// the party that controls where the redirect goes.
fn manifest_url_ok(url: &str, hosts: &[String]) -> bool {
    if !url.bytes().all(|b| b.is_ascii_graphic()) || url.contains('\'') || url.contains('"') {
        return false;
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    !authority.is_empty()
        && !authority.contains('@')
        && !authority.contains(':')
        && rest.len() > authority.len()
        && hosts.iter().any(|h| h == &authority.to_ascii_lowercase())
}

/// Parse and validate the `models` field of a `workload_start` frame.
///
/// `mounted` is the set of fabric volumes this very session mounts: a
/// manifest may only fill storage the workload reaches anyway, so the frame
/// cannot use the prefetcher to write into some other template's volume. The
/// whole manifest is refused on the first bad entry — a gateway that gets
/// one field wrong is not a gateway to meet halfway on the rest.
fn parse_models(
    frame: &Value,
    mounted: &std::collections::HashSet<String>,
) -> Result<Vec<ModelSpec>, String> {
    let Some(list) = frame.as_array() else {
        return if frame.is_null() {
            Ok(Vec::new())
        } else {
            Err("models is not a list".into())
        };
    };
    if list.len() > MAX_MANIFEST_ENTRIES {
        return Err(format!(
            "manifest lists {} files (max {MAX_MANIFEST_ENTRIES})",
            list.len()
        ));
    }
    let hosts = model_hosts();
    let mut specs = Vec::new();
    let mut total: u64 = 0;
    for m in list {
        let volume = m["volume"].as_str().unwrap_or_default().to_string();
        let path = m["path"].as_str().unwrap_or_default().to_string();
        let url = m["url"].as_str().unwrap_or_default().to_string();
        let sha256 = m["sha256"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let bytes = m["bytes"].as_u64().unwrap_or(0);
        if !volume.starts_with("kmplify-fabric-") || !mounted.contains(&volume) {
            return Err(format!(
                "model volume {volume:?} is not mounted by this session"
            ));
        }
        if !model_path_ok(&path) {
            return Err(format!("refusing model path {path:?}"));
        }
        if !manifest_url_ok(&url, &hosts) {
            return Err(format!(
                "refusing model URL {url:?} (https on an allow-listed host only)"
            ));
        }
        if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("model {path:?} has no usable sha256"));
        }
        if bytes == 0 || bytes > MAX_MODEL_BYTES {
            return Err(format!("model {path:?} declares an unusable size"));
        }
        total += bytes;
        specs.push(ModelSpec {
            volume,
            path,
            url,
            sha256,
            bytes,
        });
    }
    if total > MAX_MANIFEST_BYTES {
        return Err(format!(
            "manifest totals {} GB (max {} GB)",
            total >> 30,
            MAX_MANIFEST_BYTES >> 30
        ));
    }
    Ok(specs)
}

/// The image REPOSITORY each template may run, decided here rather than by
/// whoever is on the other end of the socket.
///
/// The template id was already re-validated against the operator's opt-in
/// list, but the id and the image travelled in the same frame: enabling
/// `ollama` meant accepting whatever image the gateway attached to that name.
/// `--gpus all` on a stranger's hardware is exactly the wrong place to take
/// something on trust, and cap-drop plus no-new-privileges do not inconvenience
/// a miner in the slightest.
///
/// A repository, not a full reference, because tags legitimately move: the
/// ComfyUI template was repinned cu124 to cu126 in flight, and a node pinned
/// to the exact string would have refused every session until it was rebuilt.
/// The tag and digest are free, the publisher is not.
/// What this build knows about a workload template: the image publisher it
/// is allowed to run, and the accelerator that image needs.
///
/// One table rather than two keyed by the same ids, because the second table
/// is where the drift starts. An embedder deciding which templates to offer
/// and the node deciding which image may run are asking about the same row.
pub struct TemplatePin {
    pub template: &'static str,
    /// The image REPOSITORY, never a full reference: see IMAGE_PINS.
    pub repository: &'static str,
    /// The GPU stack the image needs. `Cpu` runs anywhere Docker does.
    pub accelerator: Backend,
    /// The MOST network this template may ever be given on this node.
    ///
    /// A ceiling, not an instruction. The gateway sends what the catalog
    /// asked for and this caps it, so a hostile or compromised gateway can
    /// only ever ask for less than the build already allows. Same reasoning
    /// as `repository`: the far end of a socket does not get to widen what
    /// runs on someone else's machine.
    pub network: Network,
}

/// The uid:gid a template's container runs as, when the image cannot be left
/// to pick its own.
///
/// Sessions run with every capability dropped and `no-new-privileges`, so an
/// entrypoint that starts as root and then switches to its service user
/// (`chroot --userspec`, gosu, su-exec: all need CAP_SETUID/SETGID) dies at
/// the switch instead of serving. floci is exactly that image: its
/// entrypoint re-executes itself as uid 1001 and exits 1 under our flags
/// ("failed switching to floci", seen live on EX44). Starting the container
/// AS that user skips the switch: the entrypoint sees a non-root uid and
/// falls straight through to the server. Strictly less privilege than the
/// image asked for, never more. The state volume is mounted where the image
/// already owns a directory for uid 1001 (`/app/data`), so a fresh named
/// volume inherits writable ownership from the image on first mount.
pub(crate) fn run_as_user(template: &str) -> Option<&'static str> {
    match template {
        "floci" | "floci-azure" | "floci-gcp" | "floci-oci" => Some("1001:0"),
        _ => None,
    }
}

/// What a workload container may reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Network {
    /// `--network none`: no interface but loopback. Cannot reach the
    /// provider's LAN, cannot phone home, cannot exfiltrate.
    None,
    /// Docker's default bridge: outbound internet. Needed by every image that
    /// downloads model weights on first use, which is most of the catalog.
    Egress,
}

impl Network {
    /// Parse a `network` field from a workload_start frame.
    ///
    /// Anything unrecognised, including absent, is `None`. A typo in a
    /// catalog must not read as permission.
    pub fn from_frame(v: Option<&str>) -> Network {
        match v {
            Some("egress") => Network::Egress,
            _ => Network::None,
        }
    }
}

/// Public so an embedder can ASSERT against it rather than hand-copying it.
/// The KMPLIFY desktop app advertises its own default template list, and
/// nothing could check the two agreed: a template it offered but this table
/// did not pin would be scheduled and then refused at the pull, failing the
/// session after placement instead of never being placed.
///
/// The value is a REPOSITORY, not a full reference: the gateway may bump a
/// tag (cu124 -> cu126 happened once already) or pin a digest without every
/// deployed node refusing the session, but it can never substitute a
/// different publisher. The tag and digest are free, the publisher is not.
pub const IMAGE_PINS: &[TemplatePin] = &[
    TemplatePin {
        template: "vllm-openai",
        repository: "vllm/vllm-openai",
        accelerator: Backend::Cuda,
        network: Network::Egress,
    },
    TemplatePin {
        template: "vllm-openai-lmcache",
        repository: "lmcache/vllm-openai",
        accelerator: Backend::Cuda,
        network: Network::Egress,
    },
    TemplatePin {
        template: "comfyui",
        repository: "yanwk/comfyui-boot",
        accelerator: Backend::Cuda,
        network: Network::Egress,
    },
    // Same engine as `comfyui`, separate CONSENT lane: a provider may host
    // headless API sessions for automation without inviting interactive
    // users, or the reverse. Sharing the repository is the point -- one
    // publisher guarantee, one image cache, one models volume on the host.
    TemplatePin {
        template: "comfyui-api",
        repository: "yanwk/comfyui-boot",
        accelerator: Backend::Cuda,
        network: Network::Egress,
    },
    TemplatePin {
        template: "ollama",
        repository: "ollama/ollama",
        accelerator: Backend::Cuda,
        network: Network::Egress,
    },
    TemplatePin {
        template: "ollama-cpu",
        repository: "ollama/ollama",
        accelerator: Backend::Cpu,
        network: Network::Egress,
    },
    TemplatePin {
        template: "echo-test",
        repository: "traefik/whoami",
        accelerator: Backend::Cpu,
        network: Network::None,
    },
    // Managed-only app templates (gateway v3.6). The gateway never schedules
    // them on a peer; the pin keeps a mis-tagged node from running them
    // under a different image.
    TemplatePin {
        template: "n8n",
        repository: "n8nio/n8n",
        accelerator: Backend::Cpu,
        network: Network::Egress,
    },
    TemplatePin {
        template: "jupyter",
        repository: "quay.io/jupyter/scipy-notebook",
        accelerator: Backend::Cpu,
        network: Network::Egress,
    },
    // AWS-compatible services in one container (floci). In-process only,
    // sealed: no egress, the guard publishes 4566, state in a per-consumer
    // volume. Runs no consumer code, so peers may host it.
    TemplatePin {
        template: "floci",
        repository: "floci/floci",
        accelerator: Backend::Cpu,
        network: Network::None,
    },
    // The same emulator family for the other three clouds: Azure, Google
    // Cloud and Oracle. Identical contract (uid 1001, /app/data, sealed).
    TemplatePin {
        template: "floci-azure",
        repository: "floci/floci-az",
        accelerator: Backend::Cpu,
        network: Network::None,
    },
    TemplatePin {
        template: "floci-gcp",
        repository: "floci/floci-gcp",
        accelerator: Backend::Cpu,
        network: Network::None,
    },
    TemplatePin {
        template: "floci-oci",
        repository: "floci/floci-oci",
        accelerator: Backend::Cpu,
        network: Network::None,
    },
    // Speech: one OpenAI-compatible server for BOTH directions, speech to
    // text (/v1/audio/transcriptions, faster-whisper) and text to speech
    // (/v1/audio/speech, Kokoro). Two template ids for the same publisher,
    // one per accelerator, so a CPU peer can lend transcription without ever
    // being offered the CUDA image.
    TemplatePin {
        template: "speaches",
        repository: "ghcr.io/speaches-ai/speaches",
        accelerator: Backend::Cuda,
        network: Network::Egress,
    },
    TemplatePin {
        template: "speaches-cpu",
        repository: "ghcr.io/speaches-ai/speaches",
        accelerator: Backend::Cpu,
        network: Network::Egress,
    },
    // Vendor variants. Pinned here ahead of a host ever running one: a pin
    // for a template nobody schedules is inert, whereas a MISSING pin is a
    // refusal at the pull, so the safe order is pin first, catalogue second.
    TemplatePin {
        template: "vllm-rocm",
        repository: "rocm/vllm",
        accelerator: Backend::Rocm,
        network: Network::Egress,
    },
    TemplatePin {
        template: "ollama-rocm",
        repository: "ollama/ollama",
        accelerator: Backend::Rocm,
        network: Network::Egress,
    },
    TemplatePin {
        template: "vllm-oneapi",
        repository: "intel/llm-scaler-vllm",
        accelerator: Backend::OneApi,
        network: Network::Egress,
    },
];

/// The accelerator a known template needs, or `None` for one this build has
/// never heard of (including operator-supplied extra pins, which carry no
/// accelerator).
pub fn template_accelerator(template: &str) -> Option<Backend> {
    IMAGE_PINS
        .iter()
        .find(|p| p.template == template)
        .map(|p| p.accelerator)
}

/// Templates a host with this accelerator could actually host.
///
/// CPU templates are included for every backend: they need no passthrough,
/// so they run anywhere Docker does, including on a Mac where the GPU cannot
/// be reached from a container at all.
pub fn hostable_templates(backend: Backend) -> Vec<&'static str> {
    IMAGE_PINS
        .iter()
        .filter(|p| p.accelerator == Backend::Cpu || p.accelerator == backend)
        .map(|p| p.template)
        .collect()
}

/// Operator-supplied pins, `template=repository` separated by commas.
///
/// Anyone running their own gateway has their own catalog, and the built-in
/// table would otherwise make this node refuse every one of their templates.
/// Deliberately an explicit, greppable opt-in: setting it says "I trust that
/// gateway's catalog", which is a sentence a provider should have to write
/// down rather than inherit by default.
fn extra_image_pins() -> &'static [(String, String)] {
    static EXTRA: std::sync::OnceLock<Vec<(String, String)>> = std::sync::OnceLock::new();
    EXTRA
        .get_or_init(|| {
            std::env::var("KMPLIFY_FABRIC_EXTRA_IMAGE_PINS")
                .unwrap_or_default()
                .split(',')
                .filter_map(|entry| entry.split_once('='))
                .map(|(t, repo)| (t.trim().to_string(), repo.trim().to_string()))
                .filter(|(t, repo)| !t.is_empty() && !repo.is_empty())
                .collect()
        })
        .as_slice()
}

/// An image reference reduced to its repository: no registry host, no tag,
/// no digest.
///
/// Docker Hub is spelled four ways for the same thing (`ollama/ollama`,
/// `docker.io/ollama/ollama`, `index.docker.io/...`, and `library/` for
/// official images), so all of them have to land on one string before any
/// comparison is worth making.
fn image_repository(image: &str) -> String {
    let base = image.split_once('@').map_or(image, |(b, _)| b);
    // A leading segment is a registry only if it looks like a host. Without
    // this, `vllm/vllm-openai` would lose `vllm` as if it were one.
    let (host, rest) = match base.split_once('/') {
        Some((h, r)) if h.contains('.') || h.contains(':') || h == "localhost" => (Some(h), r),
        _ => (None, base),
    };
    // The host is already split off, so any remaining colon starts the tag.
    let repo = rest.rsplit_once(':').map_or(rest, |(r, _)| r);
    match host {
        Some("docker.io") | Some("index.docker.io") | None => {
            repo.strip_prefix("library/").unwrap_or(repo).to_string()
        }
        Some(h) => format!("{h}/{repo}"),
    }
}

/// May this node pull and run `image` for `template`?
///
/// Fails closed: a template with no pin at all is refused rather than waved
/// through, so a gateway cannot introduce a new template id to an old node
/// and have it run whatever comes attached.
pub fn image_allowed_for(template: &str, image: &str) -> bool {
    image_allowed_with(crate::catalog::current().as_ref(), template, image)
}

/// `image_allowed_for` over an explicit catalog, so the rule can be tested
/// without touching the process-wide one.
pub fn image_allowed_with(
    catalog: Option<&crate::catalog::Catalog>,
    template: &str,
    image: &str,
) -> bool {
    // A verified catalog may REVOKE a template, compiled-in ones included:
    // that is how a withdrawn image stops running without a node release.
    if catalog.is_some_and(|c| c.revoked.contains(template)) {
        return false;
    }
    let repo = image_repository(image);
    IMAGE_PINS
        .iter()
        .any(|p| p.template == template && repo == p.repository)
        || extra_image_pins()
            .iter()
            .any(|(t, pinned)| t == template && &repo == pinned)
        // And it may ADD one this build predates. A catalog entry that
        // contradicts a compiled-in pin never gets this far: it is refused
        // when the catalog is verified (src/catalog.rs).
        || catalog
            .and_then(|c| c.entries.get(template))
            .is_some_and(|e| e.repository == repo)
}

/// The compiled-in repository for a template, for the catalog's conflict
/// check. Operator extra pins count: they are this owner's own floor.
pub fn pinned_repository(template: &str) -> Option<String> {
    IMAGE_PINS
        .iter()
        .find(|p| p.template == template)
        .map(|p| p.repository.to_string())
        .or_else(|| {
            extra_image_pins()
                .iter()
                .find(|(t, _)| t == template)
                .map(|(_, r)| r.clone())
        })
}

/// The reference this node actually pulls. When the verified catalog pins a
/// digest for the template, that digest replaces whatever tag (or digest) the
/// gateway sent: which bytes run here is the publisher's statement, and the
/// far end of the socket does not get to choose others.
pub fn image_to_pull(template: &str, image: &str) -> String {
    image_to_pull_with(crate::catalog::current().as_ref(), template, image)
}

pub fn image_to_pull_with(
    catalog: Option<&crate::catalog::Catalog>,
    template: &str,
    image: &str,
) -> String {
    match catalog
        .and_then(|c| c.entries.get(template))
        .and_then(|e| e.digest.as_deref())
    {
        Some(digest) => crate::catalog::with_digest(image, digest),
        None => image.to_string(),
    }
}

/// Is this a tmpfs path we will mount under a read-only rootfs?
///
/// The value arrives over the socket, so it is checked rather than trusted.
/// Absolute, not the root itself, no traversal, no separators that would let
/// one entry become several docker arguments. `/` is refused specifically:
/// mounting a tmpfs there hides the image and turns --read-only into theatre.
pub fn tmpfs_path_ok(path: &str) -> bool {
    !path.is_empty()
        && path.starts_with('/')
        && path != "/"
        && !path.contains("..")
        && !path.contains(':')
        && !path.contains(',')
        && !path.contains(char::is_whitespace)
        && !path.contains('\0')
}

/// The network this node will actually give `template`, given what the
/// gateway asked for.
///
/// The lesser of the two, always. The compiled-in ceiling is what this build
/// believes the template needs; the frame is what the gateway asked for. A
/// gateway may ask for less than the ceiling and get it, which is how a
/// catalog tightens a template without waiting for a node release. It may not
/// ask for more.
///
/// An unpinned template (an operator's extra pin, or one this build predates)
/// has no ceiling to consult and gets `None`: the safe end, since nothing here
/// vouches for what it would reach.
pub fn network_for(template: &str, requested: Network) -> Network {
    network_with(crate::catalog::current().as_ref(), template, requested)
}

pub fn network_with(
    catalog: Option<&crate::catalog::Catalog>,
    template: &str,
    requested: Network,
) -> Network {
    let ceiling = IMAGE_PINS
        .iter()
        .find(|p| p.template == template)
        .map(|p| p.network)
        // A template this build predates gets the ceiling its publisher
        // signed. For a compiled-in template the build's own ceiling stands:
        // a catalog may add, never widen.
        .or_else(|| {
            catalog
                .and_then(|c| c.entries.get(template))
                .map(|e| e.network)
        })
        .unwrap_or(Network::None);
    ceiling.min(requested)
}

/// Remove a session container and everything it owns, and CHECK that it went.
///
/// `-v` takes the anonymous volumes with it — an image that declares
/// VOLUME (ComfyUI declares /root) gets a fresh one per launch, and without
/// this they accumulate on the provider's disk forever. Named volumes are
/// deliberately untouched: those are the install and model stores that exist
/// precisely to outlive a session.
///
/// The result used to be discarded. A failed removal then still reported
/// "stopped" upstream, so the consumer and the provider both believed the
/// GPU had been released while the container was still holding it. Ending a
/// session has to be true, not optimistic.
/// `Some(exit_code)` once the container is no longer running; `None` while it
/// is alive (or still being created). A container docker no longer knows at
/// all reports code -1 — dead is dead, even when the code is unknowable.
async fn container_exit(name: &str) -> Option<i64> {
    // No answer from docker is "not known to be dead" (None), never a
    // made-up exit: the same as docker being unavailable.
    let out = docker_bounded(
        &[
            "inspect",
            "--format",
            "{{.State.Status}} {{.State.ExitCode}}",
            name,
        ],
        DOCKER_CONTROL_TIMEOUT,
    )
    .await
    .ok()?;
    parse_container_state(out.status.success(), &String::from_utf8_lossy(&out.stdout))
}

/// How often a running session's container is sampled for `workload_usage`.
const USAGE_SAMPLE_EVERY: Duration = Duration::from_secs(15);

/// What the given containers use right now: name -> (CPU in percent of one
/// core, memory in MB). One `docker stats` call for all of them; a container
/// that is gone is simply absent from the answer.
async fn containers_usage(names: &[String]) -> std::collections::HashMap<String, (f64, f64)> {
    let mut out = std::collections::HashMap::new();
    if names.is_empty() {
        return out;
    }
    let mut argv: Vec<&str> = vec![
        "stats",
        "--no-stream",
        "--format",
        "{{.Name}}\t{{.CPUPerc}}\t{{.MemUsage}}",
    ];
    argv.extend(names.iter().map(String::as_str));
    // `docker stats` waits for one sample per container; a wedged daemon
    // must not hold the sampler forever (and the CLI is killed at the limit).
    let Ok(res) = docker_bounded(&argv, Duration::from_secs(12)).await else {
        return out;
    };
    for line in String::from_utf8_lossy(&res.stdout).lines() {
        if let Some((name, cpu, mem)) = parse_stats_line(line) {
            out.insert(name, (cpu, mem));
        }
    }
    out
}

/// One line of `docker stats --format "{{.Name}}\t{{.CPUPerc}}\t{{.MemUsage}}"`,
/// e.g. `kmplify-s-ab12\t42.50%\t310.2MiB / 7.654GiB`.
fn parse_stats_line(line: &str) -> Option<(String, f64, f64)> {
    let mut parts = line.split('\t');
    let name = parts.next()?.trim();
    let cpu = parts
        .next()?
        .trim()
        .trim_end_matches('%')
        .parse::<f64>()
        .ok()?;
    let used = parts.next()?.split('/').next()?.trim();
    let mem = parse_mem_mb(used)?;
    if name.is_empty() || !cpu.is_finite() || cpu < 0.0 {
        return None;
    }
    Some((name.to_string(), cpu, mem))
}

/// Docker's memory figure in MB: `310.2MiB`, `1.5GiB`, `512kB`, `0B`.
fn parse_mem_mb(raw: &str) -> Option<f64> {
    let split = raw.find(|c: char| c.is_ascii_alphabetic())?;
    let value = raw[..split].trim().parse::<f64>().ok()?;
    let mb = match raw[split..].trim() {
        "B" => value / 1_048_576.0,
        "kB" | "KB" => value / 1_000.0 / 1.048_576,
        "KiB" => value / 1_024.0,
        "MB" => value / 1.048_576,
        "MiB" => value,
        "GB" => value * 1_000.0 / 1.048_576,
        "GiB" => value * 1_024.0,
        "TB" => value * 1_000_000.0 / 1.048_576,
        "TiB" => value * 1_048_576.0,
        _ => return None,
    };
    (mb.is_finite() && mb >= 0.0).then_some(mb)
}

/// Ends a spawned task when its owner goes out of scope, on every way out.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// While this connection lives: every `USAGE_SAMPLE_EVERY`, tell the gateway
/// what each running session's container uses (protocol v5.1). The person who
/// started the session sizes it from that instead of guessing. Counts only.
async fn usage_sampler(sink: Arc<Mutex<WsSink>>, sessions: Sessions) {
    loop {
        tokio::time::sleep(USAGE_SAMPLE_EVERY).await;
        let running: Vec<(String, String)> = sessions
            .lock()
            .await
            .iter()
            .map(|(session, (name, _))| (session.clone(), name.clone()))
            .collect();
        if running.is_empty() {
            continue;
        }
        let names: Vec<String> = running.iter().map(|(_, n)| n.clone()).collect();
        let usage = containers_usage(&names).await;
        for (session, name) in running {
            if let Some((cpu, mem)) = usage.get(&name) {
                send_frame(
                    &sink,
                    json!({"type": "workload_usage", "session": session,
                           "cpu_percent": (cpu * 10.0).round() / 10.0,
                           "memory_mb": (mem * 10.0).round() / 10.0}),
                )
                .await;
            }
        }
    }
}

/// Pure half of `container_exit`, split out for tests.
fn parse_container_state(inspect_ok: bool, stdout: &str) -> Option<i64> {
    if !inspect_ok {
        return Some(-1);
    }
    let mut parts = stdout.split_whitespace();
    let status = parts.next().unwrap_or("");
    let code = parts
        .next()
        .and_then(|c| c.parse::<i64>().ok())
        .unwrap_or(-1);
    match status {
        // "created" is pre-start, "restarting" is docker still trying —
        // neither is a verdict yet.
        "running" | "created" | "restarting" => None,
        _ => Some(code),
    }
}

/// The last log lines of a container, for the error a consumer sees when a
/// session dies before becoming ready. Captured BEFORE the container is
/// removed — afterwards there is nothing to ask.
async fn container_log_tail(name: &str, lines: u32) -> String {
    let window = lines.max(400).to_string();
    let out = docker_bounded(&["logs", "--tail", &window, name], Duration::from_secs(20)).await;
    let combined = match out {
        Ok(o) => {
            // vLLM and friends log almost everything to stderr; take both.
            let mut txt = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let err = String::from_utf8_lossy(&o.stderr);
            if !err.trim().is_empty() {
                if !txt.is_empty() {
                    txt.push('\n');
                }
                txt.push_str(err.trim());
            }
            txt
        }
        Err(_) => String::new(),
    };
    explain_log(&combined, lines as usize)
}

/// Keep the END of the log — the crash is at the bottom, and a gateway
/// status message is not the place for 28 MB of startup banner.
fn trim_log_tail(txt: &str, max_chars: usize) -> String {
    let t = txt.trim();
    if t.is_empty() {
        return "(no output captured)".into();
    }
    if t.chars().count() <= max_chars {
        return t.to_string();
    }
    let tail: String = t
        .chars()
        .rev()
        .take(max_chars)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("…{tail}")
}

/// Cause first (when the tail doesn't already show it), then the last lines.
fn explain_log(log: &str, tail_lines: usize) -> String {
    let all: Vec<&str> = log.lines().collect();
    let tail = all[all.len().saturating_sub(tail_lines)..].join("\n");
    let tail = trim_log_tail(&tail, 900);
    match first_error_line(log) {
        Some(cause) if !tail.contains(cause) => {
            let cause: String = cause.chars().take(300).collect();
            format!("cause: {cause}\n{tail}")
        }
        _ => tail,
    }
}

/// The first line that names an exception ("ModuleNotFoundError: …",
/// "PermissionError: …"), skipping traceback frames.
fn first_error_line(log: &str) -> Option<&str> {
    log.lines().map(str::trim).find(|l| {
        let Some((head, rest)) = l.split_once(": ") else {
            return false;
        };
        !rest.is_empty()
            && head.chars().next().is_some_and(|c| c.is_ascii_uppercase())
            && head
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
            && (head.ends_with("Error") || head.ends_with("Exception"))
    })
}

async fn remove_container(name: &str) -> Result<(), String> {
    // A session container may have a guard (no-egress sessions); it goes
    // with it. Guards end in "-guard" themselves, so this never recurses.
    if name.starts_with("kmplify-fabric-") && !name.ends_with("-guard") {
        let _ = docker_rm(&guard_name(name)).await;
        let res = docker_rm(name).await;
        // The session's private network goes last, once nothing is on it.
        // A network that never existed (egress session) is not an error.
        let _ = docker_bounded(
            &["network", "rm", &noegress_network_name(name)],
            DOCKER_CONTROL_TIMEOUT,
        )
        .await;
        return res;
    }
    docker_rm(name).await
}

async fn docker_rm(name: &str) -> Result<(), String> {
    // A time-out is an Err like "docker unavailable", never Ok: a removal
    // nobody confirmed must not be reported as done (the GPU would be
    // reported released while the container still holds it).
    let out = docker_bounded(&["rm", "-f", "-v", name], DOCKER_CONTROL_TIMEOUT).await?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    // Already gone is success, not failure: --rm may have beaten us to it.
    if err.contains("No such container") {
        return Ok(());
    }
    Err(err)
}

/// Sample both inventories, keeping the first failure's reason.
/// Longest the two inventory commands may take, each. `docker system df`
/// scans every volume and can take a while on a full disk, so this is far
/// more generous than the liveness probe; it exists so that a daemon that
/// never answers cannot hold the worker.
const DOCKER_INVENTORY_TIMEOUT: Duration = Duration::from_secs(25);

/// How long the model discovery before the dial may take.
const UPSTREAM_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(20);

/// A docker command's output, or why there is none, within `limit`.
///
/// The inventory runs BEFORE the worker dials the gateway and again on the
/// slow telemetry path. Without a limit, a Docker Desktop that accepts the
/// connection and then never answers held the worker at "connecting" for
/// good: no hello, no error, nothing in any log (owner report 2026-11-10: a
/// Windows machine with sharing on that the gateway had not seen for three
/// days and that never once tried to connect). The child is killed when the
/// limit passes, so a hung CLI does not pile up either.
pub async fn docker_bounded(
    args: &[&str],
    limit: Duration,
) -> Result<std::process::Output, String> {
    bounded_output("docker", args, limit).await
}

pub(crate) async fn bounded_output(
    program: &str,
    args: &[&str],
    limit: Duration,
) -> Result<std::process::Output, String> {
    let mut cmd = crate::proc::command(program);
    cmd.args(args).kill_on_drop(true);
    match tokio::time::timeout(limit, cmd.output()).await {
        Ok(Ok(out)) => Ok(out),
        Ok(Err(e)) => Err(format!("{program} unavailable: {e}")),
        Err(_) => Err(format!(
            "{program} did not answer `{program} {}` within {} s",
            args.join(" "),
            limit.as_secs_f32().ceil() as u64
        )),
    }
}

#[cfg(all(test, unix))]
mod bounded_tests {
    use super::*;

    /// A command that never answers must not hold the worker: the call
    /// returns at the limit with a sentence, and the child is gone.
    #[tokio::test]
    async fn a_command_that_hangs_is_given_up_at_the_limit() {
        let started = std::time::Instant::now();
        let err = bounded_output("sleep", &["30"], Duration::from_millis(300))
            .await
            .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "returned only after {:?}",
            started.elapsed()
        );
        assert!(err.contains("did not answer `sleep 30`"), "{err}");
    }

    #[tokio::test]
    async fn a_command_that_answers_in_time_is_passed_through() {
        let out = bounded_output("echo", &["ok"], Duration::from_secs(5))
            .await
            .unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");
        let err = bounded_output("kmplify-no-such-program", &[], Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(err.contains("unavailable"), "{err}");
    }
}

async fn sample_inventory() -> (Option<u64>, Vec<String>, Option<String>) {
    // A daemon that does not answer the 5-second liveness probe is not asked
    // two slower questions: say so and move on.
    if !docker_ok().await {
        return (
            None,
            Vec::new(),
            Some("docker is not running or does not answer".to_string()),
        );
    }
    let (disk, disk_err) = match measure_fabric_disk().await {
        Ok(mb) => (Some(mb), None),
        Err(e) => (None, Some(e)),
    };
    let (imgs, img_err) = match cached_images().await {
        Ok(v) => (v, None),
        Err(e) => (Vec::new(), Some(e)),
    };
    (disk, imgs, disk_err.or(img_err))
}

/// Template images already pulled on this machine.
///
/// The cheapest possible scheduling signal and by far the most valuable: a
/// provider that already has ComfyUI's 6.4 GB image starts a session in
/// seconds, while a cold one makes the consumer wait out the pull and costs
/// the provider the bandwidth and the disk. `docker images` is a metadata
/// read — no container spawn, no filesystem walk.
async fn cached_images() -> Result<Vec<String>, String> {
    let out = docker_bounded(
        &["images", "--format", "{{.Repository}}:{{.Tag}}"],
        DOCKER_INVENTORY_TIMEOUT,
    )
    .await?;
    if !out.status.success() {
        return Err(format!(
            "docker images failed: {}",
            String::from_utf8_lossy(&out.stderr)
                .trim()
                .chars()
                .take(160)
                .collect::<String>()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty() && l != "<none>:<none>")
        .collect())
}

/// May this node remove the volume on a gateway's say-so?
///
/// Only a consumer's own state volume: fabric-namespaced, and ending in the
/// 16-hex consumer digest the gateway derives (protocol v3.6). A shared
/// store (an install, a model cache: `kmplify-fabric-comfyui-models`) has no
/// such ending and is never removed this way, whatever the frame says: it is
/// not one person's data, and losing it costs the provider hours of
/// downloads.
fn is_consumer_state_volume(name: &str) -> bool {
    if name.len() > 96 || !is_fabric_volume(name, "/x") {
        return false;
    }
    match name.rsplit_once('-') {
        Some((head, tag)) => {
            head.len() > "kmplify-fabric".len()
                && tag.len() == 16
                && tag.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        }
        None => false,
    }
}

/// What became of one volume the gateway asked to have removed.
#[derive(Debug, PartialEq)]
enum VolumeDrop {
    Removed,
    Absent,
    InUse,
    Failed(String),
}

async fn drop_one_volume(name: &str) -> VolumeDrop {
    if !is_consumer_state_volume(name) {
        return VolumeDrop::Failed("refused: not a consumer state volume".into());
    }
    let exists = docker_bounded(&["volume", "inspect", name], DOCKER_CONTROL_TIMEOUT).await;
    match exists {
        Err(e) => return VolumeDrop::Failed(e),
        Ok(o) if !o.status.success() => return VolumeDrop::Absent,
        Ok(_) => {}
    }
    // Any container, running or not, that mounts it: docker would refuse the
    // removal anyway, and "in use" is the answer the gateway can act on.
    let users = docker_bounded(
        &["ps", "-a", "-q", "--filter", &format!("volume={name}")],
        DOCKER_CONTROL_TIMEOUT,
    )
    .await;
    if let Ok(o) = &users {
        if o.status.success() && !String::from_utf8_lossy(&o.stdout).trim().is_empty() {
            return VolumeDrop::InUse;
        }
    }
    match docker_bounded(&["volume", "rm", name], DOCKER_CONTROL_TIMEOUT).await {
        Ok(o) if o.status.success() => VolumeDrop::Removed,
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr)
                .trim()
                .chars()
                .take(160)
                .collect::<String>();
            if err.contains("in use") {
                VolumeDrop::InUse
            } else {
                VolumeDrop::Failed(err)
            }
        }
        Err(e) => VolumeDrop::Failed(e),
    }
}

/// Protocol v5.2 `volume_drop`: a person asked for their data to be erased,
/// and part of it is state their sessions left on this machine. Remove the
/// named volumes and say what happened to each.
async fn drop_volumes(sink: Arc<Mutex<WsSink>>, frame: Value) {
    let request = frame["request"].as_str().unwrap_or_default().to_string();
    let names: Vec<String> = frame["volumes"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .take(64)
                .collect()
        })
        .unwrap_or_default();
    let (mut removed, mut absent, mut in_use, mut failed) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for name in names {
        match drop_one_volume(&name).await {
            VolumeDrop::Removed => {
                eprintln!("[fabric-worker] erased state volume {name} on the consumer's request");
                removed.push(name)
            }
            VolumeDrop::Absent => absent.push(name),
            VolumeDrop::InUse => in_use.push(name),
            VolumeDrop::Failed(message) => failed.push(json!({"volume": name, "message": message})),
        }
    }
    send_frame(
        &sink,
        json!({"type": "volume_drop_result", "request": request,
               "removed": removed, "absent": absent, "in_use": in_use, "failed": failed}),
    )
    .await;
}

/// Free space this node always keeps on the disk Docker writes to. Below it
/// the node stops offering container sessions: a first vLLM image pull once
/// filled a provider's system drive, containerd crashed and Docker hung.
const DOCKER_DISK_RESERVE_MB: u64 = 15 * 1024;

/// A pull in progress is stopped when free space falls under this.
const PULL_ABORT_FREE_MB: u64 = 5 * 1024;

/// What an image of unknown size is assumed to need before it is pulled.
/// CUDA serving images (vLLM, ComfyUI) are 10-20 GB unpacked.
const UNKNOWN_IMAGE_MB_CUDA: u64 = 20 * 1024;
const UNKNOWN_IMAGE_MB_CPU: u64 = 4 * 1024;

/// Where Docker's data lands on THIS machine's own disk. On Docker Desktop
/// that is the VM's disk image (it grows until the host drive is full, while
/// the VM itself still reports a near-empty 1 TB disk), so the host drive is
/// the number that matters.
#[cfg(target_os = "windows")]
async fn docker_data_host_path() -> Option<std::path::PathBuf> {
    {
        let settings = std::env::var_os("APPDATA").map(|a| {
            std::path::PathBuf::from(a)
                .join("Docker")
                .join("settings-store.json")
        });
        if let Some(raw) = settings.and_then(|p| std::fs::read_to_string(p).ok()) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                for key in ["CustomWslDistroDir", "DataFolder"] {
                    if let Some(dir) = v[key].as_str().filter(|d| !d.is_empty()) {
                        if std::path::Path::new(dir).exists() {
                            return Some(dir.into());
                        }
                    }
                }
            }
        }
        // Only the default location when the disk image is really there: a
        // disk moved to D: by a setting this code doesn't know must not be
        // judged by C:'s free space, which would refuse every session.
        std::env::var_os("LOCALAPPDATA")
            .map(|l| std::path::PathBuf::from(l).join("Docker").join("wsl"))
            .filter(|dir| dir.join("disk").join("docker_data.vhdx").exists())
    }
}

/// See the Windows variant above.
#[cfg(target_os = "macos")]
async fn docker_data_host_path() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME")
        .map(|h| std::path::PathBuf::from(h).join("Library/Containers/com.docker.docker"))
}

/// See the Windows variant above.
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
async fn docker_data_host_path() -> Option<std::path::PathBuf> {
    {
        let root = docker_bounded(
            &["info", "--format", "{{.DockerRootDir}}"],
            DOCKER_PROBE_TIMEOUT,
        )
        .await
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|r| !r.is_empty());
        Some(root.unwrap_or_else(|| "/var/lib/docker".into()).into())
    }
}

/// Unused space inside Docker Desktop's disk image: its size on the host
/// minus what `docker system df` says images, containers, volumes and build
/// cache take. Shared layers are counted per image there, so this errs low.
async fn docker_disk_slack_mb(data_dir: &std::path::Path) -> Option<u64> {
    let vhdx = std::fs::metadata(data_dir.join("disk").join("docker_data.vhdx"))
        .ok()?
        .len()
        / 1_048_576;
    let out = docker_bounded(
        &["system", "df", "--format", "{{.Size}}"],
        DOCKER_INVENTORY_TIMEOUT,
    )
    .await
    .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(disk_slack_mb(vhdx, &String::from_utf8_lossy(&out.stdout)))
}

/// `docker system df` prints decimal sizes ("15.2GB"); the image is in MiB.
fn disk_slack_mb(image_mib: u64, df_sizes: &str) -> u64 {
    let used_mb: u64 = df_sizes.lines().map(parse_docker_size_mb).sum();
    let used_mib = used_mb * 1_000_000 / 1_048_576;
    image_mib.saturating_sub(used_mib)
}

/// Room Docker has to write into, in MB, or None when unknown: free space on
/// the host drive that holds its data, plus (Docker Desktop on Windows) the
/// part of its disk image it already owns but no longer uses. Docker reuses
/// that before growing the file, so leaving it out would refuse sessions
/// that fit, e.g. after unused images were deleted.
async fn docker_host_free_mb() -> Option<u64> {
    let path = docker_data_host_path().await?;
    let host = free_disk_bytes(&path)? / 1_048_576;
    Some(host + docker_disk_slack_mb(&path).await.unwrap_or(0))
}

/// Disk an image takes while and after it is pulled, from its download
/// size: the compressed layers are kept (containerd's image store keeps the
/// blobs) AND unpacked, which typically runs 2–2.5× the download. 3.5× the
/// compressed size covers both without refusing images that would fit.
fn image_disk_need_mb(compressed_mb: u64) -> u64 {
    compressed_mb * 7 / 2
}

fn docker_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        _ => "amd64",
    }
}

/// Sum of layer sizes in a `docker manifest inspect -v` body: one object
/// for a single-platform image, a list (one per platform) for a multi-arch
/// one, from which only linux/<arch> counts.
fn manifest_compressed_bytes(v: &Value, arch: &str) -> Option<u64> {
    let layers_of = |m: &Value| -> Option<u64> {
        let manifest = ["SchemaV2Manifest", "OCIManifest"]
            .iter()
            .find_map(|k| m.get(*k))?;
        let layers = manifest["layers"].as_array()?;
        Some(layers.iter().filter_map(|l| l["size"].as_u64()).sum())
    };
    match v {
        Value::Array(list) => list
            .iter()
            .find(|m| {
                let p = &m["Descriptor"]["platform"];
                p["os"] == "linux" && p["architecture"] == arch
            })
            .and_then(layers_of),
        _ => layers_of(v),
    }
}

/// The image's download size in MB, as the registry states it for this
/// machine's platform (`docker manifest inspect -v`: per-layer compressed
/// sizes). None when the registry can't be asked; the caller then assumes.
async fn registry_image_mb(image: &str) -> Option<u64> {
    let out = docker_bounded(
        &["manifest", "inspect", "-v", image],
        Duration::from_secs(30),
    )
    .await
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let v: Value = serde_json::from_slice(&out.stdout).ok()?;
    manifest_compressed_bytes(&v, docker_arch()).map(|b| b.div_ceil(1_048_576))
}

/// Is this image already in the local store (so pulling it costs ~nothing)?
async fn image_present(image: &str) -> bool {
    matches!(
        docker_bounded(&["image", "inspect", "--format", "{{.Id}}", image], DOCKER_PROBE_TIMEOUT).await,
        Ok(o) if o.status.success()
    )
}

/// Why `need_mb` more cannot be written to Docker's disk, or None. Unknown
/// free space is not a refusal (no worse than before this check existed).
fn host_disk_refusal(free_mb: Option<u64>, need_mb: u64, what: &str) -> Option<String> {
    let free_mb = free_mb?;
    (need_mb + DOCKER_DISK_RESERVE_MB > free_mb).then(|| {
        format!(
            "{what} needs about {:.1} GB, but the provider's Docker disk has only {:.1} GB free \
             ({:.0} GB is kept in reserve)",
            need_mb as f64 / 1024.0,
            free_mb as f64 / 1024.0,
            DOCKER_DISK_RESERVE_MB as f64 / 1024.0,
        )
    })
}

/// Docker answers AND its disk has room: only then are sessions offered.
async fn docker_can_host() -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !docker_ok().await {
        return false;
    }
    let low = matches!(docker_host_free_mb().await, Some(free) if free < DOCKER_DISK_RESERVE_MB);
    if low != WARNED.swap(low, Ordering::Relaxed) {
        log(if low {
            "Docker's disk is nearly full — not offering container sessions until space is freed"
                .to_string()
        } else {
            "Docker's disk has room again".to_string()
        });
    }
    !low
}

/// Free bytes on the volume whose mount point is the longest prefix of
/// `path`, or `None` when no mounted volume contains it.
pub fn free_disk_bytes(path: &std::path::Path) -> Option<u64> {
    use sysinfo::Disks;
    let disks = Disks::new_with_refreshed_list();
    let mut best: Option<(usize, u64)> = None;
    for d in disks.list() {
        let mp = d.mount_point();
        if path.starts_with(mp) {
            let len = mp.as_os_str().len();
            if best.map(|(l, _)| len > l).unwrap_or(true) {
                best = Some((len, d.available_space()));
            }
        }
    }
    best.map(|(_, bytes)| bytes)
}

/// How much disk the fabric's own volumes are using, in MB.
///
/// Measured from `docker system df`, which reports per-volume sizes without
/// walking the filesystem ourselves. Only `kmplify-fabric-*` volumes count:
/// the provider's own stack data is theirs and is none of a peer's business.
///
/// Sampled on the slow telemetry path rather than per ping — `system df`
/// scans, and doing that every ten seconds on a provider's machine would be
/// its own kind of rudeness.
pub async fn fabric_disk_used_mb() -> Option<u64> {
    measure_fabric_disk().await.ok()
}

/// The same measurement, with the reason it failed.
///
/// Every failure used to collapse to None, which the gateway and the UI read
/// as "this provider set no limit" — identical to the healthy unset case. So
/// a provider whose docker CLI could not answer looked exactly like one who
/// had chosen to share everything, and there was nothing anywhere to say
/// otherwise. Silence is the one thing a capacity signal must never be.
async fn measure_fabric_disk() -> Result<u64, String> {
    let df_err = match measure_fabric_disk_via_df().await {
        Ok(mb) => return Ok(mb),
        Err(e) => e,
    };
    // `docker system df -v` sizes EVERY container and image on the daemon
    // before it reaches the volumes, and one container whose snapshot the
    // daemon cannot measure fails the whole report. Seen on Docker Desktop
    // (containerd snapshotter) as "snapshotter.Usage failed for <id>: ls"
    // while a stack container was mid-boot: the fabric volumes were fine,
    // the report just never got to them, and the hello went out with no
    // disk figure and an inventory_error instead. So measure the volumes
    // directly: one throwaway container with ONLY the fabric volumes
    // mounted, read-only, asking `du`. That costs a container spawn, which
    // is why it is the fallback rather than the default.
    match measure_fabric_disk_via_du().await {
        Ok(mb) => Ok(mb),
        Err(du_err) => Err(format!("{df_err}; direct measure failed too: {du_err}")),
    }
}

/// The cheap path: Docker's own per-volume sizes, no filesystem walk of ours.
async fn measure_fabric_disk_via_df() -> Result<u64, String> {
    let out = docker_bounded(
        &["system", "df", "-v", "--format", "{{json .Volumes}}"],
        DOCKER_INVENTORY_TIMEOUT,
    )
    .await?;
    if !out.status.success() {
        return Err(format!(
            "docker system df failed: {}",
            String::from_utf8_lossy(&out.stderr)
                .trim()
                .chars()
                .take(160)
                .collect::<String>()
        ));
    }
    let vols: Vec<Value> = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("could not read docker's volume report: {e}"))?;
    let mut total = 0u64;
    for v in vols {
        let name = v.get("Name").and_then(|n| n.as_str()).unwrap_or("");
        if !name.starts_with("kmplify-fabric-") {
            continue;
        }
        if let Some(size) = v.get("Size").and_then(|s| s.as_str()) {
            total += parse_docker_size_mb(size);
        }
    }
    Ok(total)
}

/// Docker prints human sizes ("48.15MB", "294.9kB", "1.2GB"). SI units, and
/// anything unrecognised counts as zero rather than as a wild number — a
/// misread here would either hide a full disk or refuse a healthy provider.
fn parse_docker_size_mb(s: &str) -> u64 {
    let s = s.trim();
    let split = s.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let Ok(n) = num.trim().parse::<f64>() else {
        return 0;
    };
    let mb = match unit.trim() {
        "B" => n / 1_000_000.0,
        "kB" | "KB" => n / 1_000.0,
        "MB" => n,
        "GB" => n * 1_000.0,
        "TB" => n * 1_000_000.0,
        _ => return 0,
    };
    mb.round().max(0.0) as u64
}

/// Longest a direct `du` over the fabric volumes may take. Generous: the
/// model stores hold few, large files and walk in seconds, but an install
/// volume with a hundred thousand small files on a busy disk takes longer,
/// and a measure that gives up too early is a measure that lies.
const DU_MEASURE_TIMEOUT: Duration = Duration::from_secs(120);

/// The fabric's volumes, as Docker lists them. Name-filtered by Docker and
/// then AGAIN by `is_fabric_volume`: `--filter name=` is a substring match,
/// and only names that pass the mount rule are ever handed to `-v`.
async fn fabric_volume_names() -> Result<Vec<String>, String> {
    let out = docker_bounded(
        &[
            "volume",
            "ls",
            "--filter",
            "name=kmplify-fabric-",
            "--format",
            "{{.Name}}",
        ],
        DOCKER_CONTROL_TIMEOUT,
    )
    .await?;
    if !out.status.success() {
        return Err(format!(
            "docker volume ls failed: {}",
            stderr_excerpt(&out.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| is_fabric_volume(l, "/v"))
        .collect())
}

/// Arguments for the measuring container: every fabric volume read-only
/// under /v, nothing else mounted, no network, no capabilities, and
/// `--pull never` so a missing alpine is an error here rather than a
/// surprise download on the telemetry path. Pure, so the mount list is
/// testable.
fn du_measure_args(volumes: &[String]) -> Vec<String> {
    let mut args: Vec<String> = [
        "run",
        "--rm",
        "--network",
        "none",
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--memory",
        "128m",
        "--pids-limit",
        "32",
        "--pull",
        "never",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    for v in volumes {
        args.push("-v".into());
        args.push(format!("{v}:/v/{v}:ro"));
    }
    args.push("alpine:3.20".into());
    args.push("sh".into());
    args.push("-c".into());
    // One figure, in KiB: du's per-volume lines summed. stderr is dropped
    // because a file vanishing mid-walk is a warning, not a failed measure.
    args.push("du -sk /v/* 2>/dev/null | awk '{s+=$1} END {print s+0}'".into());
    args
}

/// The direct measurement `measure_fabric_disk` falls back to.
async fn measure_fabric_disk_via_du() -> Result<u64, String> {
    let volumes = fabric_volume_names().await?;
    if volumes.is_empty() {
        return Ok(0);
    }
    let args = du_measure_args(&volumes);
    let run = crate::proc::command("docker")
        .args(&args)
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(DU_MEASURE_TIMEOUT, run)
        .await
        .map_err(|_| {
            format!(
                "du over {} fabric volume(s) took longer than {}s",
                volumes.len(),
                DU_MEASURE_TIMEOUT.as_secs()
            )
        })?
        .map_err(|e| format!("docker unavailable: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "docker run (du) failed: {}",
            stderr_excerpt(&out.stderr)
        ));
    }
    parse_du_total_mb(&String::from_utf8_lossy(&out.stdout))
}

/// du's KiB total as SI megabytes, the unit `docker system df` reports in,
/// so the two paths agree on what "used" means.
fn parse_du_total_mb(stdout: &str) -> Result<u64, String> {
    let kib: u64 = stdout.trim().parse().map_err(|_| {
        format!(
            "unexpected du output: {:?}",
            stdout.trim().chars().take(80).collect::<String>()
        )
    })?;
    Ok(((kib as f64 * 1024.0) / 1_000_000.0).round() as u64)
}

/// The start of a subprocess's stderr, for an error message.
fn stderr_excerpt(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .trim()
        .chars()
        .take(160)
        .collect()
}

/// Fetch a model the consumer asked for into this machine's model store.
///
/// Runs in a throwaway alpine container with ONLY the model volume mounted,
/// not in the session's container: the app image may have no downloader, and
/// a fetch should not be able to touch anything but the store it is aimed at.
///
/// Everything about the request was vetted by the gateway (allowlisted host,
/// allowlisted folder, a filename that cannot climb out of it) and vetted
/// AGAIN here — this machine does not take the gateway's word for what to
/// write to its own disk.
async fn fetch_model(
    sink: Arc<Mutex<WsSink>>,
    client: reqwest::Client,
    cfg: WorkerConfig,
    frame: Value,
) {
    let fetch = frame["fetch"].as_str().unwrap_or_default().to_string();
    let url = frame["url"].as_str().unwrap_or_default().to_string();
    let volume = frame["volume"].as_str().unwrap_or_default().to_string();
    let path = frame["path"].as_str().unwrap_or_default().to_string();

    let report = |state: &str, msg: String| {
        let sink = sink.clone();
        let fetch = fetch.clone();
        let state = state.to_string();
        async move {
            send_frame(
                &sink,
                json!({
                    "type": "model_fetch_status", "fetch": fetch,
                    "state": state, "message": msg,
                }),
            )
            .await;
        }
    };

    // Our own checks, independent of the gateway's.
    let target_ok = !path.is_empty()
        && !path.starts_with('/')
        && !path.contains("..")
        && path.matches('/').count() == 1
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b));
    if !is_fabric_volume(&volume, "/models") || !target_ok {
        report(
            "error",
            format!("refused: {volume:?}/{path:?} is not a fabric model path"),
        )
        .await;
        return;
    }
    if let Err(why) = model_url_ok(&url) {
        report("error", format!("refused: {why}")).await;
        return;
    }

    // The owner's disk budget, checked BEFORE anything is written. The
    // gateway refuses a fetch onto a node with no headroom, but the
    // authoritative numbers live here: this machine knows what its volumes
    // actually hold and what its owner agreed to lend.
    if let Some(cap_gb) = cfg.max_shared_disk_gb {
        let cap_mb = cap_gb * 1024;
        let used_mb = fabric_disk_used_mb().await.unwrap_or(0);
        let free_mb = cap_mb.saturating_sub(used_mb);
        // Ask the source how big it is. A HEAD is cheap and turns "the disk
        // filled up halfway through a 12 GB download" into a refusal that
        // costs nothing and explains itself.
        let size_mb = match client.head(&url).send().await {
            Ok(resp) => resp
                .headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok())
                .map(|bytes| bytes / 1_048_576),
            Err(_) => None,
        };
        match size_mb {
            Some(need) if need > free_mb => {
                report(
                    "error",
                    format!(
                        "refused: {path} needs {} GB but this provider has {} GB left \
                     of the {} GB they agreed to share",
                        need / 1024,
                        free_mb / 1024,
                        cap_gb,
                    ),
                )
                .await;
                return;
            }
            // Unknown size and almost nothing left: refuse rather than start
            // a download that can only end by breaking the promise.
            None if free_mb < 1024 => {
                report(
                    "error",
                    format!(
                        "refused: {} GB left of the {} GB shared, and the source did \
                     not say how large {path} is",
                        free_mb / 1024,
                        cap_gb,
                    ),
                )
                .await;
                return;
            }
            _ => {}
        }
    }

    report("fetching", format!("downloading {path}")).await;
    let mut args: Vec<String> = vec![
        "run".into(),
        "--rm".into(),
        "--cap-drop".into(),
        "ALL".into(),
        "--security-opt".into(),
        "no-new-privileges".into(),
        "--memory".into(),
        "512m".into(),
        "--pids-limit".into(),
        "64".into(),
        "-v".into(),
        format!("{volume}:/m"),
        FETCH_IMAGE.into(),
    ];
    args.extend(fetch_script_args(&path, &url));
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    // A download, so the generous model-fetch ceiling rather than a control
    // limit; still a ceiling, so a hung CLI cannot keep this task forever.
    let out = docker_bounded(&argv, MODEL_FETCH_TOTAL_TIMEOUT).await;
    match out {
        Ok(o) if o.status.success() => {
            log(format!("fetched model {path} for a peer"));
            report("done", format!("{path} is ready")).await;
        }
        Ok(o) => {
            // .part is left behind on failure by design: a half-file with the
            // real name would look like a working model to ComfyUI.
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            report(
                "error",
                format!(
                    "download failed: {}",
                    err.chars().take(300).collect::<String>()
                ),
            )
            .await;
        }
        Err(e) => report("error", e).await,
    }
}

/// The throwaway downloader image for model fetches. Pinned by tag, not
/// digest, for the same reason the template pins are repositories: the
/// publisher is the trust decision, the exact build is free to move.
const FETCH_IMAGE: &str = "alpine:3.20";

/// Where a model may be fetched FROM, decided on this side.
///
/// Mirrors the gateway's own allowlist (gateway/app/workloads.py
/// MODEL_HOSTS) on purpose: the download runs inside this provider's
/// network, so an open URL is a blind SSRF against the LAN, and the node
/// must not depend on the gateway having checked. Kept identical rather
/// than broader so a fetch the gateway accepts is never refused here for a
/// reason neither side names.
pub const MODEL_FETCH_HOSTS: &[&str] = &[
    "huggingface.co",
    "cdn-lfs.huggingface.co",
    "cdn-lfs-us-1.huggingface.co",
    "civitai.com",
    "github.com",
    "objects.githubusercontent.com",
    "raw.githubusercontent.com",
];

/// Is this a URL the node is willing to hand to a downloader?
///
/// https only, an allowlisted host, no userinfo (`https://host@evil/` puts
/// the real destination after the `@`), and nothing a shell or a header
/// could misread: quotes, whitespace, control characters. The URL is
/// passed as an argument rather than interpolated into a script, so the
/// character rules are belt and braces rather than the only line.
pub fn model_url_ok(url: &str) -> Result<(), String> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| "model URLs must be https".to_string())?;
    if url
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '\'' | '"' | '`' | '\\'))
    {
        return Err("model URL contains characters that are never part of a download link".into());
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return Err("model URL must not carry credentials".into());
    }
    let host = authority.rsplit_once(':').map_or(authority, |(h, _)| h);
    let host = host.to_ascii_lowercase();
    if host.is_empty() {
        return Err("model URL has no host".into());
    }
    if !MODEL_FETCH_HOSTS.contains(&host.as_str()) {
        return Err(format!(
            "'{host}' is not an allowed model host on this node (allowed: {})",
            MODEL_FETCH_HOSTS.join(", ")
        ));
    }
    Ok(())
}

/// The container command for a model fetch: `sh -c SCRIPT sh PATH URL`.
///
/// The script reads its inputs as `$1` and `$2`, so neither the path nor
/// the URL is ever part of the shell text. The previous version formatted
/// both into the script string, which made a single quote in a URL the end
/// of the quoted argument and the start of a command running on the
/// provider's machine. The `.part` rename stays: a half file with the real
/// name would look like a working model to ComfyUI.
fn fetch_script_args(path: &str, url: &str) -> Vec<String> {
    const SCRIPT: &str = "set -e; \
        mkdir -p \"$(dirname \"/m/$1\")\"; \
        wget --no-verbose -O \"/m/$1.part\" \"$2\"; \
        mv \"/m/$1.part\" \"/m/$1\"";
    vec![
        "sh".into(),
        "-c".into(),
        SCRIPT.into(),
        "sh".into(),
        path.to_string(),
        url.to_string(),
    ]
}

/// Image the model prefetch helpers run. Tiny, official, and pulled like any
/// other image the first time a manifest runs on this machine.
const MODEL_FETCH_IMAGE: &str = "alpine:3.20";
/// One budget for the whole manifest, matching the image pull's philosophy:
/// patience is for the consumer to grant, not for retries to multiply.
const MODEL_FETCH_TOTAL_TIMEOUT: Duration = Duration::from_secs(3600);

/// Marks a session as being started by a task; released when that task ends.
struct StartGuard(String);

fn starting_cell() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static STARTING: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    STARTING.get_or_init(Default::default)
}

impl StartGuard {
    fn claim(session: &str) -> Option<Self> {
        starting_cell()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session.to_string())
            .then(|| StartGuard(session.to_string()))
    }
}

impl Drop for StartGuard {
    fn drop(&mut self) {
        starting_cell()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

/// One lock per model file (volume + path), shared by every session on this
/// machine.
///
/// Two sessions of the same template need the same files. Without this they
/// both ran a downloader into the SAME `.part`, interleaving writes, and the
/// first one to stop or fail deleted the file the other was still filling,
/// so one session's end broke the other. Now the first session downloads and
/// any other waits for it, then finds the finished file and skips it. A stop
/// only ever ends the stopping session's own downloader.
fn file_lock(volume: &str, path: &str) -> Arc<Mutex<()>> {
    static LOCKS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, Arc<Mutex<()>>>>,
    > = std::sync::OnceLock::new();
    LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(format!("{volume}/{path}"))
        .or_default()
        .clone()
}

/// Remove prefetch helpers no live session owns.
///
/// A helper from a run that crashed (or one the startup sweep missed because
/// Docker came up late) keeps appending to the `.part` a new session is about
/// to resume, which would corrupt it. Called with the file's lock held, so
/// the only helpers left that matter are ours or nobody's.
async fn reap_stale_prefetch_helpers() {
    let Ok(out) = docker_bounded(
        &[
            "ps",
            "-a",
            "--filter",
            "name=kmplify-fabric-prefetch-",
            "--format",
            "{{.Names}}",
        ],
        Duration::from_secs(30),
    )
    .await
    else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let owned: std::collections::HashSet<String> = hosted_sessions()
        .await
        .iter()
        .map(|h| prefetch_container_name(&h.session_id))
        .collect();
    for name in String::from_utf8_lossy(&out.stdout).lines().map(str::trim) {
        if name.starts_with("kmplify-fabric-prefetch-") && !owned.contains(name) {
            log(format!("removing stale model downloader {name}"));
            let _ = remove_container(name).await;
        }
    }
}

/// What to do with a `.part` left by an earlier attempt, given its size.
#[derive(Debug, PartialEq)]
enum PartState {
    /// Nothing there: download from the start.
    Absent,
    /// Some bytes already there: continue from them (`wget -c`).
    Resume(u64),
    /// Already the full size: skip the download, the digest decides.
    Complete,
    /// Larger than the manifest says the file is: not this file, start over.
    Oversized,
}

fn part_state(size: Option<u64>, expected: u64) -> PartState {
    match size {
        None | Some(0) => PartState::Absent,
        Some(n) if expected > 0 && n == expected => PartState::Complete,
        Some(n) if expected > 0 && n > expected => PartState::Oversized,
        Some(n) => PartState::Resume(n),
    }
}

fn prefetch_container_name(session: &str) -> String {
    format!(
        "kmplify-fabric-prefetch-{}",
        &session[..12.min(session.len())]
    )
}

/// Run one argv in a throwaway container that mounts a single fabric volume
/// at /models — offline, unprivileged, and with no shell anywhere: every
/// manifest-derived string stays an argument, never part of a command line.
/// The worker cannot touch volume contents any other way (on Docker Desktop
/// and WSL2 the volume lives inside the VM), which makes this the honest
/// primitive rather than a convenience.
async fn volume_exec(volume: &str, rw: bool, argv: &[&str]) -> Result<String, String> {
    volume_exec_within(VOLUME_EXEC_TIMEOUT, volume, rw, argv).await
}

/// `volume_exec` with its own limit, for the one slow command (hashing a
/// model file of many GB).
async fn volume_exec_within(
    limit: Duration,
    volume: &str,
    rw: bool,
    argv: &[&str],
) -> Result<String, String> {
    let mount = if rw {
        format!("{volume}:/models")
    } else {
        format!("{volume}:/models:ro")
    };
    let mut args: Vec<String> = [
        "run",
        "--rm",
        "--network",
        "none",
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "-v",
        &mount,
        MODEL_FETCH_IMAGE,
    ]
    .iter()
    .map(|a| a.to_string())
    .collect();
    args.extend(argv.iter().map(|a| a.to_string()));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match docker_bounded(&args, limit).await {
        Ok(o) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).trim().to_string()),
        Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) => Err(e),
    }
}

/// Size of a file in the volume, or None when it does not exist.
async fn volume_file_size(volume: &str, path: &str) -> Option<u64> {
    volume_exec(
        volume,
        false,
        &["stat", "-c", "%s", &format!("/models/{path}")],
    )
    .await
    .ok()
    .and_then(|out| out.parse().ok())
}

/// Bytes of the manifest not yet in their volumes.
async fn missing_model_bytes(specs: &[ModelSpec]) -> u64 {
    let mut missing = 0;
    for spec in specs {
        if volume_file_size(&spec.volume, &spec.path).await.is_none() {
            missing += spec.bytes;
        }
    }
    missing
}

/// Why the owner's disk budget does not allow these downloads, or None.
///
/// Models stay in the volume after the session, so they count against the
/// disk the owner agreed to lend, like a model a consumer fetches by hand.
fn disk_refusal(cap_gb: Option<u64>, used_mb: u64, missing_bytes: u64) -> Option<String> {
    let cap_gb = cap_gb?;
    let need_mb = missing_bytes.div_ceil(1_048_576);
    let free_mb = (cap_gb * 1024).saturating_sub(used_mb);
    (need_mb > free_mb).then(|| {
        format!(
            "this app needs {:.1} GB of model files, but the provider has {:.1} GB left of the {cap_gb} GB they agreed to share",
            need_mb as f64 / 1024.0,
            free_mb as f64 / 1024.0,
        )
    })
}

/// Fetch every missing manifest file into its volume, digest-verified.
///
/// Ok(true): all present. Ok(false): the session was stopped mid-fetch and
/// the caller should unwind quietly. Err: a failure worth showing the
/// consumer. Progress rides the existing `pulling` state so the one bar the
/// consumer is already watching moves through image and models alike.
///
/// Every file lands under a `.part` name and is renamed only after its
/// sha256 matches, so a presence check can never mistake a torso for a
/// model, and a file already present costs nothing — the manifest is paid
/// for once per provider, not once per session.
async fn prefetch_models(
    sink: &Arc<Mutex<WsSink>>,
    session: &str,
    stopped: &Stopped,
    specs: &[ModelSpec],
) -> Result<bool, String> {
    let total: u64 = specs.iter().map(|s| s.bytes).sum();
    let mut done: u64 = 0;
    let deadline = std::time::Instant::now() + MODEL_FETCH_TOTAL_TIMEOUT;
    let helper = prefetch_container_name(session);
    for (i, spec) in specs.iter().enumerate() {
        if volume_file_size(&spec.volume, &spec.path).await.is_some() {
            done += spec.bytes;
            continue;
        }
        // Wait for any other session fetching this same file, honoring a
        // stop meanwhile, then look again: it is usually there by now.
        let lock = file_lock(&spec.volume, &spec.path);
        let mut waited: u32 = 0;
        let _guard = loop {
            if let Ok(g) = lock.clone().try_lock_owned() {
                break g;
            }
            if stopped.lock().await.remove(session) {
                return Ok(false);
            }
            // Show the shared download's progress, not this session's own:
            // a waiting session downloads nothing itself, so its bar sat at
            // 0% for the whole fetch while the file was filling fine. Sized
            // every ~12 s (it costs a helper container), the lock every 3 s.
            if waited.is_multiple_of(4) {
                let name = spec.path.rsplit('/').next().unwrap_or(&spec.path);
                let shared = volume_file_size(&spec.volume, &format!("{}.part", spec.path))
                    .await
                    .unwrap_or(0)
                    .min(spec.bytes);
                workload_progress(
                    sink,
                    session,
                    pct(done + shared, total),
                    &format!(
                        "another session is downloading {name}: {:.1} / {:.1} GB",
                        shared as f64 / (1 << 30) as f64,
                        spec.bytes as f64 / (1 << 30) as f64
                    ),
                )
                .await;
            }
            waited = waited.wrapping_add(1);
            tokio::time::sleep(Duration::from_secs(3)).await;
        };
        if volume_file_size(&spec.volume, &spec.path).await.is_some() {
            done += spec.bytes;
            continue;
        }
        reap_stale_prefetch_helpers().await;
        let label = format!(
            "fetching model {}/{}: {} ({:.1} GB)",
            i + 1,
            specs.len(),
            spec.path.rsplit('/').next().unwrap_or(&spec.path),
            spec.bytes as f64 / (1 << 30) as f64
        );
        log(format!("session {session}: {label}"));
        workload_progress(sink, session, pct(done, total), &label).await;
        let part = format!("{}.part", spec.path);
        // Interrupted downloads are kept and continued, not restarted: a
        // ComfyUI manifest is many GB, and a dropped link, a stop or an app
        // restart used to throw away everything fetched so far.
        let state = part_state(volume_file_size(&spec.volume, &part).await, spec.bytes);
        if state == PartState::Oversized {
            let _ = volume_exec(
                &spec.volume,
                true,
                &["rm", "-f", &format!("/models/{part}")],
            )
            .await;
        }
        if let PartState::Resume(have) = state {
            log(format!(
                "session {session}: resuming {} at {:.1} GB",
                spec.path,
                have as f64 / (1 << 30) as f64
            ));
        }
        if state != PartState::Complete {
            if let Some((dir, _)) = spec.path.rsplit_once('/') {
                volume_exec(
                    &spec.volume,
                    true,
                    &["mkdir", "-p", &format!("/models/{dir}")],
                )
                .await
                .map_err(|e| format!("could not create {dir:?} in {}: {e}", spec.volume))?;
            }
            // Downloader: detached so the loop below can watch bytes arrive,
            // report progress, and honor a stop. Network is the default bridge —
            // this is the one helper that must reach the model host.
            let _ = remove_container(&helper).await;
            let mount = format!("{}:/models", spec.volume);
            let target = format!("/models/{part}");
            let run = docker_bounded(
                &[
                    "run",
                    "-d",
                    "--name",
                    &helper,
                    "--cap-drop",
                    "ALL",
                    "--security-opt",
                    "no-new-privileges",
                    "--memory",
                    "256m",
                    "--pids-limit",
                    "64",
                    "-v",
                    &mount,
                    MODEL_FETCH_IMAGE,
                    "wget",
                    "-q",
                    "-c",
                    "-O",
                    &target,
                    &spec.url,
                ],
                DOCKER_START_TIMEOUT,
            )
            .await;
            match run {
                Ok(o) if o.status.success() => {}
                Ok(o) => {
                    return Err(format!(
                        "could not start the downloader: {}",
                        String::from_utf8_lossy(&o.stderr).trim()
                    ))
                }
                Err(e) => {
                    // It may have been created before the CLI gave up.
                    let _ = remove_container(&helper).await;
                    return Err(e);
                }
            }
            let failure = loop {
                tokio::time::sleep(Duration::from_secs(10)).await;
                if stopped.lock().await.remove(session) {
                    // The .part stays: the next session continues from it.
                    let _ = remove_container(&helper).await;
                    return Ok(false);
                }
                if std::time::Instant::now() >= deadline {
                    break Some(format!(
                        "model fetch exceeded {} min — the provider's line may be too slow for this template",
                        MODEL_FETCH_TOTAL_TIMEOUT.as_secs() / 60
                    ));
                }
                // No answer within the limit counts as no answer at all,
                // which is the branch below ("disappeared"): the same as a
                // docker that is gone.
                let running = docker_bounded(
                    &[
                        "inspect",
                        "-f",
                        "{{.State.Running}} {{.State.ExitCode}}",
                        &helper,
                    ],
                    DOCKER_CONTROL_TIMEOUT,
                )
                .await;
                let (running, exit_code) = match running {
                    Ok(o) if o.status.success() => {
                        let out = String::from_utf8_lossy(&o.stdout);
                        let mut it = out.split_whitespace();
                        (
                            it.next() == Some("true"),
                            it.next().and_then(|c| c.parse::<i64>().ok()).unwrap_or(-1),
                        )
                    }
                    // The container vanished under us (daemon restart, manual rm,
                    // or a stop that removed it between our checks).
                    _ => {
                        if stopped.lock().await.remove(session) {
                            return Ok(false);
                        }
                        break Some("the downloader disappeared mid-fetch".to_string());
                    }
                };
                if !running {
                    if exit_code == 0 {
                        break None;
                    }
                    let logs =
                        docker_bounded(&["logs", "--tail", "3", &helper], DOCKER_CONTROL_TIMEOUT)
                            .await
                            .map(|o| {
                                format!(
                                    "{}{}",
                                    String::from_utf8_lossy(&o.stdout).trim(),
                                    String::from_utf8_lossy(&o.stderr).trim()
                                )
                            })
                            .unwrap_or_default();
                    break Some(format!("download failed (exit {exit_code}): {logs}"));
                }
                let sofar = volume_file_size(&spec.volume, &part).await.unwrap_or(0);
                workload_progress(
                    sink,
                    session,
                    pct(done + sofar.min(spec.bytes), total),
                    &format!(
                        "{label} — {:.1} / {:.1} GB",
                        (done + sofar) as f64 / (1 << 30) as f64,
                        total as f64 / (1 << 30) as f64
                    ),
                )
                .await;
            };
            let _ = remove_container(&helper).await;
            if let Some(why) = failure {
                // Kept for the next attempt to continue; a bad one is caught by
                // the digest below and only then thrown away.
                return Err(why);
            }
        }
        // The digest decides, not the exit code: only a file that hashes to
        // the manifest's sha256 may take the final name.
        let digest = volume_exec_within(
            VOLUME_HASH_TIMEOUT,
            &spec.volume,
            false,
            &["sha256sum", &format!("/models/{part}")],
        )
        .await
        .map_err(|e| format!("could not hash the download: {e}"))?;
        let digest = digest
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if digest != spec.sha256 {
            let _ = volume_exec(
                &spec.volume,
                true,
                &["rm", "-f", &format!("/models/{part}")],
            )
            .await;
            return Err(format!(
                "{} hashed to {}… instead of the manifest's {}… — refusing the file",
                spec.path,
                &digest[..12.min(digest.len())],
                &spec.sha256[..12]
            ));
        }
        volume_exec(
            &spec.volume,
            true,
            &[
                "mv",
                &format!("/models/{part}"),
                &format!("/models/{}", spec.path),
            ],
        )
        .await
        .map_err(|e| format!("could not move {} into place: {e}", spec.path))?;
        done += spec.bytes;
        workload_progress(
            sink,
            session,
            pct(done, total),
            &format!("model {} ready", i + 1),
        )
        .await;
    }
    Ok(true)
}

fn pct(done: u64, total: u64) -> f64 {
    if total == 0 {
        return 100.0;
    }
    (done as f64 / total as f64 * 100.0).clamp(0.0, 100.0)
}

/// The ComfyUI models volume both ComfyUI templates mount.
const COMFYUI_MODELS_VOLUME: &str = "kmplify-fabric-comfyui-models";

/// Is this file a TAESD preview decoder/encoder rather than a full VAE?
fn is_preview_decoder(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.starts_with("taesd")
        || n.starts_with("taef1")
        || n.starts_with("taesdxl")
        || n.starts_with("taesd3")
}

/// Move TAESD preview decoders out of `vae/` into `vae_approx/`, where ComfyUI
/// looks for them.
///
/// A TAESD file in `vae/` is offered by Load VAE as if it were a full VAE, and
/// picking it fails with "VAE is invalid: None" (seen 2026-11-14: a
/// `taesd_decoder.pth` from an older setup sat beside `ae.safetensors`, and a
/// restored canvas had it selected). In `vae_approx/` it still does its real
/// job, live previews, and can no longer be chosen by mistake. Best effort:
/// a failure here never blocks the session.
async fn tidy_preview_decoders(volume: &str) {
    let Ok(listing) = volume_exec(volume, false, &["ls", "-1", "/models/vae"]).await else {
        return;
    };
    let strays: Vec<&str> = listing
        .lines()
        .map(str::trim)
        .filter(|n| is_preview_decoder(n) && !n.contains('/'))
        .collect();
    if strays.is_empty() {
        return;
    }
    if volume_exec(volume, true, &["mkdir", "-p", "/models/vae_approx"])
        .await
        .is_err()
    {
        return;
    }
    for name in strays {
        let from = format!("/models/vae/{name}");
        let to = format!("/models/vae_approx/{name}");
        // -n: never overwrite a decoder already in vae_approx.
        match volume_exec(volume, true, &["mv", "-n", &from, &to]).await {
            Ok(_) => log(format!(
                "moved preview decoder {name} from vae/ to vae_approx/"
            )),
            Err(e) => log(format!("could not move preview decoder {name}: {e}")),
        }
    }
}

/// The model files a template needs when the gateway's frame names none.
///
/// The gateway in production predates manifests and sends no `models`, so a
/// cold peer greeted every consumer with a default canvas whose nodes were
/// red. ComfyUI's default canvas in the image we run (yanwk/comfyui-boot
/// cu126-slim) is the Z-Image Turbo text-to-image workflow; these are exactly
/// the three files it loads, from Comfy-Org's own Hugging Face repository
/// (Apache-2.0), with the sha256 of each file's LFS object. About 21 GB, once
/// per provider: a file already in the volume costs nothing. A frame that
/// DOES carry a manifest always wins over this list.
fn builtin_models(template: &str) -> Value {
    match template {
        "comfyui" | "comfyui-api" => json!([
            {
                "volume": COMFYUI_MODELS_VOLUME,
                "path": "diffusion_models/z_image_turbo_bf16.safetensors",
                "url": "https://huggingface.co/Comfy-Org/z_image_turbo/resolve/main/split_files/diffusion_models/z_image_turbo_bf16.safetensors",
                "sha256": "2407613050b809ffdff18a4ac99af83ea6b95443ecebdf80e064a79c825574a6",
                "bytes": 12309866400u64,
            },
            {
                "volume": COMFYUI_MODELS_VOLUME,
                "path": "text_encoders/qwen_3_4b.safetensors",
                "url": "https://huggingface.co/Comfy-Org/z_image_turbo/resolve/main/split_files/text_encoders/qwen_3_4b.safetensors",
                "sha256": "6c671498573ac2f7a5501502ccce8d2b08ea6ca2f661c458e708f36b36edfc5a",
                "bytes": 8044982048u64,
            },
            {
                "volume": COMFYUI_MODELS_VOLUME,
                "path": "vae/ae.safetensors",
                "url": "https://huggingface.co/Comfy-Org/z_image_turbo/resolve/main/split_files/vae/ae.safetensors",
                "sha256": "afc8e28272cd15db3919bacdb6918ce9c1ed22e96cb12c4d5ed0fba823529e38",
                "bytes": 335304388u64,
            },
        ]),
        _ => Value::Null,
    }
}

/// The manifest to fetch for this session: the frame's own, else the
/// built-in one for the template.
fn session_manifest(frame: &Value, template: &str) -> Value {
    if frame["models"].is_null() {
        builtin_models(template)
    } else {
        frame["models"].clone()
    }
}

fn container_name(session: &str) -> String {
    format!("kmplify-fabric-{}", &session[..12.min(session.len())])
}

/// The loopback URL a relayed request or socket is sent to.
///
/// `path` and `query` arrive from the gateway. The gateway prefixes every
/// path with `/`, but this node does not take that on trust: without a
/// leading slash, `http://127.0.0.1:PORT` followed by `@other-host/` names
/// a different machine entirely, and the node is the process with a view
/// of the provider's LAN. Control characters and whitespace are refused
/// rather than encoded because nothing legitimate sends them.
fn container_url(scheme: &str, host_port: u16, path: &str, query: &str) -> Option<String> {
    let clean = |s: &str| !s.chars().any(|c| c.is_control() || c.is_whitespace());
    if !clean(path) || !clean(query) {
        return None;
    }
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    Some(if query.is_empty() {
        format!("{scheme}://127.0.0.1:{host_port}{path}")
    } else {
        format!("{scheme}://127.0.0.1:{host_port}{path}?{query}")
    })
}

/// Container memory for a session, in GB.
///
/// The gateway's `mem_gb` is a request; what the container gets is decided
/// here, the way `session_cpus` decides cores. Until now the only clamp was
/// a flat 1..64, so a 64 GB request on a 16 GB host passed straight to
/// `docker run --memory 64g`, which Docker accepts: no cap at all, and the
/// README's promise that a gateway cannot hand a container the whole box
/// was not true for RAM. The operator's ceiling wins when set; otherwise
/// the owner keeps a quarter of the machine, at least 4 GB, so an LLM
/// server that spills past its cgroup thrashes inside its share instead of
/// swapping the host.
fn session_mem_gb(
    requested: Option<u64>,
    host_ram_mb: u64,
    operator_max_ram_mb: Option<u64>,
) -> u64 {
    let host_gb = (host_ram_mb / 1024).max(1);
    let ceiling = match operator_max_ram_mb {
        Some(m) if m > 0 => (m / 1024).clamp(1, host_gb),
        _ => {
            let reserve = (host_gb / 4).max(4);
            host_gb.saturating_sub(reserve).max(1)
        }
    };
    requested.unwrap_or(8).clamp(1, 64).min(ceiling)
}

/// May this environment variable name be passed to `docker run -e`?
///
/// Names are restricted to the POSIX identifier shape. Docker itself takes
/// anything, and a name carrying `=` or a newline would let one entry set
/// two variables, or none, in ways a template author never wrote down.
fn env_key_ok(key: &str) -> bool {
    let mut chars = key.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && key.len() <= 128
}

async fn send_frame(sink: &Arc<Mutex<WsSink>>, msg: Value) {
    send_message(sink, Message::Text(msg.to_string())).await;
}

/// A bulk payload frame (protocol v4): binary when the gateway said it reads
/// binary and the id fits the header, the JSON form otherwise. `json` is only
/// built on the fallback path, which is the point: no base64 on the fast one.
async fn send_payload(
    sink: &Arc<Mutex<WsSink>>,
    kind: u8,
    flags: u8,
    stream_id: &str,
    payload: &[u8],
    json: impl FnOnce() -> Value,
) {
    if crate::wire::peer_reads_binary() {
        if let Some(frame) = crate::wire::pack(kind, flags, stream_id, payload) {
            send_message(sink, Message::Binary(frame)).await;
            return;
        }
    }
    send_frame(sink, json()).await;
}

async fn send_message(sink: &Arc<Mutex<WsSink>>, msg: Message) {
    if sink.lock().await.send(msg.clone()).await.is_ok() {
        return;
    }
    // The captured sink belongs to a connection that no longer exists — a
    // detached session task can outlive the socket it was born on. Deliver
    // over the CURRENT connection instead of silently dropping the frame:
    // the frames that land here are exactly the ones the gateway must not
    // miss (`running`, the final error), because losing them is how a
    // session got stuck showing `starting` until the deadline.
    let current = current_sink_cell().read().await.clone();
    if let Some(current) = current {
        if !Arc::ptr_eq(&current, sink) {
            let _ = current.lock().await.send(msg).await;
        }
    }
}

async fn workload_status(sink: &Arc<Mutex<WsSink>>, session: &str, state: &str, message: &str) {
    send_frame(
        sink,
        json!({"type": "workload_status", "session": session, "state": state, "message": message}),
    )
    .await;
}

/// A `workload_status` frame carrying pull progress (0–100). Progress rides
/// on the existing frame type instead of a new one so an old gateway — which
/// reads only `state`/`message` — keeps working untouched.
async fn workload_progress(sink: &Arc<Mutex<WsSink>>, session: &str, pct: f64, message: &str) {
    send_frame(
        sink,
        json!({"type": "workload_status", "session": session, "state": "pulling",
               "message": message, "progress": pct}),
    )
    .await;
}

/// What a quiet pull says while it waits on a big layer. Progress is
/// counted in layers, so a 6 GB CUDA layer holds the bar still for many
/// minutes (vLLM sat at 25.6% for 10 min on its first pull). Naming the
/// layer count and the minutes makes "slow" and "stuck" tell apart.
fn pull_heartbeat_message(done: usize, seen: usize, waited: Duration) -> String {
    let secs = waited.as_secs();
    let elapsed = if secs >= 120 {
        format!("{} min", secs / 60)
    } else {
        format!("{secs}s")
    };
    if seen == 0 {
        format!("still downloading the image, {elapsed} so far")
    } else {
        format!(
            "still downloading the image ({done} of {seen} layers done, a large layer takes a while), {elapsed} so far"
        )
    }
}

/// Pull the template image explicitly, streaming layer-completion progress to
/// the gateway. `docker run` alone also pulls, but silently: the consumer
/// stared at a bare "pulling" badge for minutes (CUDA images are multi-GB)
/// with no way to tell a working pull from a hung one.
///
/// Non-TTY `docker pull` prints one status line per layer transition, so a
/// percentage is derived from layers completed vs layers announced. Coarser
/// than byte-accurate, but it needs no Docker API socket privileges.
async fn pull_image(
    sink: &Arc<Mutex<WsSink>>,
    session: &str,
    image: &str,
    deadline: std::time::Instant,
) -> Result<(), String> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    // kill_on_drop: whatever way this returns early, the CLI goes with it.
    let mut child = crate::proc::command("docker")
        .args(["pull", image])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("docker unavailable: {e}"))?;

    let stdout = child.stdout.take().ok_or("no stdout from docker pull")?;
    let mut lines = BufReader::new(stdout).lines();
    let mut seen: std::collections::HashSet<String> = Default::default();
    let mut done: std::collections::HashSet<String> = Default::default();
    let mut last_pct = -1.0_f64;
    let mut last_sent = std::time::Instant::now() - Duration::from_secs(10);
    let started = std::time::Instant::now();
    let mut silence = Duration::ZERO;
    let mut daemon_misses = 0u32;
    let mut disk_checked = std::time::Instant::now();
    loop {
        // The size estimate before the pull can be wrong, and other things
        // write to the same disk meanwhile. Docker crashes when its disk
        // fills (containerd died that way on a provider), so stop the pull first.
        if disk_checked.elapsed() >= PULL_HEARTBEAT {
            disk_checked = std::time::Instant::now();
            if let Some(free) = docker_host_free_mb().await {
                if free < PULL_ABORT_FREE_MB {
                    let _ = child.kill().await;
                    return Err(format!(
                        "stopped the image download: the provider's Docker disk is down to {:.1} GB free",
                        free as f64 / 1024.0
                    ));
                }
            }
        }
        // Read with a heartbeat tick rather than an open-ended await. Two
        // things depend on it: the consumer needs to see that a quiet pull
        // is still alive, and a pull that has genuinely wedged has to end.
        // `docker pull` never times out by itself — a stalled registry
        // connection or a thrashing Docker Desktop VM just sits there,
        // producing no output and no error, which is precisely how a
        // session used to stay "pulling" until the user gave up.
        let line = match tokio::time::timeout(PULL_HEARTBEAT, lines.next_line()).await {
            Ok(Ok(Some(line))) => {
                silence = Duration::ZERO;
                line
            }
            Ok(Ok(None)) => break, // docker finished; exit status checked below
            Ok(Err(e)) => return Err(format!("reading docker pull output: {e}")),
            Err(_) => {
                silence += PULL_HEARTBEAT;
                let waited = started.elapsed();
                if silence >= PULL_STALL_TIMEOUT {
                    let _ = child.kill().await;
                    return Err(format!(
                        "no output from docker pull for {} min — the pull is wedged",
                        PULL_STALL_TIMEOUT.as_secs() / 60
                    ));
                }
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill().await;
                    return Err(format!(
                        "image still not pulled after {} min",
                        PULL_TOTAL_TIMEOUT.as_secs() / 60
                    ));
                }
                // A silent pull is normal; a silent DAEMON is not. When the
                // provider's disk filled up, containerd crashed and the pull
                // sat at "still downloading" until the 65-min deadline. Ask
                // Docker itself; several missed answers in a row end it.
                if docker_bounded(&["info", "--format", "{{.ID}}"], Duration::from_secs(15))
                    .await
                    .map(|o| o.status.success())
                    .unwrap_or(false)
                {
                    daemon_misses = 0;
                } else {
                    daemon_misses += 1;
                    if daemon_misses >= PULL_DAEMON_MISSES {
                        let _ = child.kill().await;
                        return Err(
                            "Docker on the provider stopped responding during the image download \
                             (is its disk full?)"
                                .into(),
                        );
                    }
                }
                // A big single layer is silent for minutes at a time, so an
                // unchanged percentage here is normal — the elapsed count is
                // what tells the consumer the difference between slow and dead.
                workload_progress(
                    sink,
                    session,
                    last_pct.max(0.0),
                    &pull_heartbeat_message(done.len(), seen.len(), waited),
                )
                .await;
                continue;
            }
        };
        let Some((id, status)) = line.split_once(':') else {
            continue;
        };
        let (id, status) = (id.trim(), status.trim());
        // Layer ids are 12-char short hashes; "Digest:"/"Status:" lines are not layers.
        if id.len() != 12 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        seen.insert(id.to_string());
        if status.starts_with("Pull complete") || status.starts_with("Already exists") {
            done.insert(id.to_string());
        }
        let pct = done.len() as f64 / seen.len().max(1) as f64 * 100.0;
        // Throttled: a big image announces dozens of layer transitions per
        // second mid-pull, and every frame here crosses the gateway.
        if (pct - last_pct).abs() >= 1.0 && last_sent.elapsed() >= Duration::from_millis(750) {
            last_pct = pct;
            last_sent = std::time::Instant::now();
            workload_progress(
                sink,
                session,
                pct,
                &format!("{}/{} layers", done.len(), seen.len()),
            )
            .await;
        }
    }
    // stdout is closed, so docker is finishing; a CLI that then never exits
    // is killed (kill_on_drop) when this gives up.
    let out = tokio::time::timeout(DOCKER_CONTROL_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| {
            format!(
                "docker pull did not exit within {} s after its last line",
                DOCKER_CONTROL_TIMEOUT.as_secs()
            )
        })?
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    workload_progress(sink, session, 100.0, "image ready").await;
    Ok(())
}

/// Env vars that pick GPUs inside a container. A CPU session's template
/// may not set them: `NVIDIA_VISIBLE_DEVICES=all` from a catalog entry would
/// undo the `void` this node pins for CPU sessions.
fn is_gpu_selector_env(key: &str) -> bool {
    matches!(
        key.to_ascii_uppercase().as_str(),
        "NVIDIA_VISIBLE_DEVICES" | "CUDA_VISIBLE_DEVICES" | "NVIDIA_DRIVER_CAPABILITIES"
    )
}

/// Handle a `workload_start` frame: launch the template's container with
/// with the hardening described in the README, discover the ephemeral host port,
/// wait for the app to answer, report `running`.
async fn start_workload(
    sink: Arc<Mutex<WsSink>>,
    sessions: Sessions,
    stopped: Stopped,
    cfg: WorkerConfig,
    frame: Value,
) {
    let session = frame["session"].as_str().unwrap_or_default().to_string();
    let template = frame["template"].as_str().unwrap_or_default().to_string();
    let image = frame["image"].as_str().unwrap_or_default().to_string();
    let port = frame["port"].as_u64().unwrap_or(0);
    // What the template needs. `accelerator` (v2.8) is authoritative when
    // present; `cuda: true` is the older spelling of "needs an NVIDIA GPU".
    // An accelerator name this build does not know fails closed below rather
    // than degrading to "no requirement".
    let cuda = frame["cuda"].as_bool().unwrap_or(false);
    let required: Option<crate::gpu::Backend> = match frame["accelerator"].as_str() {
        Some(s) => {
            match crate::gpu::Backend::parse(s) {
                Some(crate::gpu::Backend::Cpu) => None,
                Some(b) => Some(b),
                None => {
                    workload_status(
                    &sink,
                    &session,
                    "error",
                    &format!("template requires accelerator {s:?}, which this node does not understand"),
                )
                .await;
                    return;
                }
            }
        }
        None => cuda.then_some(crate::gpu::Backend::Cuda),
    };
    // How long this template may take to answer. Sent per-template because
    // the flat 120s was fatal for self-bootstrapping images (ComfyUI copies
    // its whole tree into /root on first start): the container was killed
    // mid-setup every time, so it could never finish, and the next attempt
    // began again from nothing. Clamped so a rogue gateway cannot pin a
    // container on this machine indefinitely.
    let ready_timeout_s = frame["ready_timeout_s"]
        .as_u64()
        .unwrap_or(120)
        .clamp(30, 1800);
    if session.is_empty() || image.is_empty() || port == 0 {
        workload_status(&sink, &session, "error", "malformed workload_start").await;
        return;
    }
    // Re-validate against OUR opt-in list — the gateway is honest today,
    // but which images run on this machine is this machine's decision.
    if !cfg.workload_templates.iter().any(|t| t == &template) {
        workload_status(
            &sink,
            &session,
            "error",
            "template not enabled on this node",
        )
        .await;
        return;
    }
    // Opting into a template is not opting into an arbitrary image under its
    // name. Refused before the pull, so a rejected image is never even
    // fetched onto the provider's disk.
    if !image_allowed_for(&template, &image) {
        log(format!(
            "refusing image {image:?} for template {template:?}: not the pinned repository \
             (expected {:?})",
            IMAGE_PINS
                .iter()
                .find(|p| p.template == template)
                .map(|p| p.repository)
                .unwrap_or("no pin for this template"),
        ));
        workload_status(
            &sink,
            &session,
            "error",
            "image is not the one this node pins for that template",
        )
        .await;
        return;
    }
    // From here on `image` is what this node pulls and runs. With a digest
    // pinned by the verified catalog that is `repository@sha256:...`, and the
    // gateway's tag is no longer consulted.
    let image = {
        let pinned = image_to_pull(&template, &image);
        if pinned != image {
            log(format!(
                "session {session}: catalog pins {template} to {pinned}"
            ));
        }
        pinned
    };
    let accel = cfg.accel();
    if let Some(need) = required {
        if need != accel {
            workload_status(
                &sink,
                &session,
                "error",
                &format!(
                    "template needs {} but this node offers {}",
                    need.as_str(),
                    accel.as_str()
                ),
            )
            .await;
            return;
        }
        if !accel.hosts_container_sessions() {
            // Apple Silicon is the case: real GPU, serves inference well,
            // but macOS has no passthrough into the Docker VM, so a session
            // scheduled here would silently run on CPU.
            workload_status(
                &sink,
                &session,
                "error",
                &format!(
                    "{} cannot expose a GPU to a container on this platform",
                    accel.as_str()
                ),
            )
            .await;
            return;
        }
    }

    // Protocol v3.5: the sandbox level the template needs. Refused, never
    // downgraded: a gateway asking for gVisor on a node without runsc gets
    // an error, not a plain container wearing the wrong label.
    let isolation = match Isolation::from_frame(frame["isolation"].as_str()) {
        Some(i) => i,
        None => {
            workload_status(
                &sink,
                &session,
                "error",
                &format!(
                    "template requires isolation {:?}, which this node does not understand",
                    frame["isolation"].as_str().unwrap_or("")
                ),
            )
            .await;
            return;
        }
    };
    match isolation {
        Isolation::Container => {}
        Isolation::Gvisor => {
            if !docker_runtimes().await.iter().any(|r| r == "gvisor") {
                workload_status(
                    &sink,
                    &session,
                    "error",
                    "template requires gvisor isolation but runsc is not a runtime on this node",
                )
                .await;
                return;
            }
        }
        Isolation::Microvm => {
            // Real since protocol v4.1: a host with Kata Containers installed
            // runs the session in a VM. Still refused everywhere else, so a
            // template that asks for a VM boundary never quietly gets less.
            if docker_microvm_runtime().await.is_none() {
                workload_status(
                    &sink,
                    &session,
                    "error",
                    "template requires microvm isolation but no Kata runtime is installed on this node",
                )
                .await;
                return;
            }
        }
    }

    // One start task per session. A second workload_start for a session this
    // node is already starting (a gateway retry, a frame replayed across a
    // reconnect) used to run a second task beside the first: it removed the
    // first one's model downloader to start its own, the first then saw its
    // downloader vanish and failed the session.
    let Some(_starting) = StartGuard::claim(&session) else {
        log(format!(
            "session {session}: already starting here, ignoring a duplicate start"
        ));
        return;
    };
    if sessions.lock().await.contains_key(&session) {
        log(format!(
            "session {session}: already running here, ignoring a duplicate start"
        ));
        return;
    }
    let name = container_name(&session);
    // Settled here rather than at `docker run` because the session is
    // announced below and the owner is shown what it holds from that moment:
    // the pull is exactly when they most want to see it.
    let cpus = session_cpus(frame["cpus"].as_f64(), host_cpus(), cfg.max_shared_cpus);
    // Published from the first moment this machine commits to the session,
    // not once it is running: a pull is exactly when the owner most wants to
    // see (and be able to cancel) what their machine took on.
    hosted_add(&session, &template, &name, "pulling", cpus).await;
    crate::host::with(|h| h.workload_started(&session, &template));
    workload_status(&sink, &session, "pulling", "").await;
    // Retried: the CUDA images are multi-GB and a single transient hiccup —
    // registry reset, Docker Desktop restarting its VM — surfaced as
    // "image pull failed: unexpected EOF" and killed the whole session even
    // though Docker keeps completed layers, making a retry nearly free.
    let mut pull_err = String::new();
    // One budget for the whole pull, not one per attempt: retries used to
    // multiply the node's real patience by three, past the point where the
    // gateway had already given up on the session.
    let pull_deadline = std::time::Instant::now() + PULL_TOTAL_TIMEOUT;
    // An image not on this machine yet must fit on Docker's disk first: a
    // pull that fills it crashes Docker for everything else the owner runs.
    // The gateway's size wins, then the registry's manifest, then a guess
    // by kind.
    if !image_present(&image).await {
        let need_mb = match frame["image_size_mb"].as_u64() {
            Some(mb) => mb,
            None => match registry_image_mb(&image).await {
                Some(compressed) => image_disk_need_mb(compressed),
                None if required.is_some() => UNKNOWN_IMAGE_MB_CUDA,
                None => UNKNOWN_IMAGE_MB_CPU,
            },
        };
        if let Some(why) =
            host_disk_refusal(docker_host_free_mb().await, need_mb, "the app's image")
        {
            hosted_remove(&session).await;
            workload_status(&sink, &session, "error", &why).await;
            return;
        }
    }
    for attempt in 1..=3u8 {
        if std::time::Instant::now() >= pull_deadline {
            break;
        }
        match pull_image(&sink, &session, &image, pull_deadline).await {
            Ok(()) => {
                pull_err.clear();
                break;
            }
            Err(e) => {
                pull_err = e;
                if attempt < 3 {
                    log(format!(
                        "session {session}: pull attempt {attempt} failed ({pull_err}); retrying"
                    ));
                    workload_progress(
                        &sink,
                        &session,
                        0.0,
                        &format!(
                            "pull attempt {attempt} failed — retrying ({}/3)",
                            attempt + 1
                        ),
                    )
                    .await;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
        }
    }
    if !pull_err.is_empty() {
        hosted_remove(&session).await;
        workload_status(
            &sink, &session, "error",
            &format!("image pull failed after 3 attempts: {pull_err} — check the provider's Docker daemon (a crashed Docker Desktop/WSL shows up exactly like this) and free disk space"),
        )
        .await;
        return;
    }
    // A workload_stop that arrived during the pull left nothing to remove
    // from `sessions` yet — honor it here instead of starting a container
    // the consumer already gave up on.
    if stopped.lock().await.remove(&session) {
        hosted_remove(&session).await;
        log(format!(
            "session {session} stopped during image pull — not starting"
        ));
        return;
    }

    // Optional named-volume mounts from the template (e.g. Ollama's model
    // store, ComfyUI's install and its models), so a re-launched session
    // doesn't re-download gigabytes of weights every time. ONLY
    // fabric-namespaced NAMED volumes are accepted, never a host path: a
    // hostile or buggy gateway must not be able to mount the provider's
    // filesystem into a consumer-driven container.
    //
    // `volumes` (list) supersedes `volume` (single) — a gateway sends both so
    // that a node predating the list still gets the primary mount rather than
    // none at all. Extracted before `docker run` is even composed because the
    // model prefetch below may only fill volumes this session mounts.
    let mounts: Vec<String> = match frame["volumes"].as_array() {
        Some(list) => list
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        None => frame["volume"]
            .as_str()
            .map(str::to_owned)
            .into_iter()
            .collect(),
    };
    let mounted_fabric: std::collections::HashSet<String> = mounts
        .iter()
        .filter_map(|v| v.split_once(':'))
        .filter(|(vname, target)| is_fabric_volume(vname, target))
        .map(|(vname, _)| vname.to_string())
        .collect();

    // Protocol v3.4: model files the template wants in a fabric volume
    // before its app starts, so a cold peer's first consumer meets a
    // workflow that runs instead of a missing-models dialog. Everything in
    // the frame is re-validated here; a refused manifest fails the session
    // loudly rather than starting an app the catalog says is incomplete.
    // A gateway that sends no manifest (production predates v3.4 on the
    // live host) gets the built-in list for the template.
    match parse_models(&session_manifest(&frame, &template), &mounted_fabric) {
        Err(why) => {
            hosted_remove(&session).await;
            workload_status(
                &sink,
                &session,
                "error",
                &format!("model manifest refused: {why}"),
            )
            .await;
            return;
        }
        Ok(specs) if !specs.is_empty() => {
            // Models stay in their volume after the session, so they count
            // against the disk the owner agreed to lend, and they must fit on
            // Docker's disk at all.
            let missing = missing_model_bytes(&specs).await;
            if missing > 0 {
                let used_mb = fabric_disk_used_mb().await.unwrap_or(0);
                let host_free = docker_host_free_mb().await;
                let why = disk_refusal(cfg.max_shared_disk_gb, used_mb, missing).or_else(|| {
                    host_disk_refusal(
                        host_free,
                        missing.div_ceil(1_048_576),
                        "this app's model files",
                    )
                });
                if let Some(why) = why {
                    hosted_remove(&session).await;
                    workload_status(&sink, &session, "error", &why).await;
                    return;
                }
            }
            match prefetch_models(&sink, &session, &stopped, &specs).await {
                Ok(true) => {}
                Ok(false) => {
                    hosted_remove(&session).await;
                    log(format!(
                        "session {session} stopped during model fetch — not starting"
                    ));
                    return;
                }
                Err(why) => {
                    hosted_remove(&session).await;
                    workload_status(
                        &sink,
                        &session,
                        "error",
                        &format!("model fetch failed: {why}"),
                    )
                    .await;
                    return;
                }
            }
        }
        Ok(_) => {}
    }
    if mounted_fabric.contains(COMFYUI_MODELS_VOLUME) {
        tidy_preview_decoders(COMFYUI_MODELS_VOLUME).await;
    }

    // Hardening (README, "Trust model"): no capabilities, no privilege escalation,
    // memory/pid caps, loopback-only ephemeral port.
    //
    // Deliberately NOT --rm. Auto-remove destroyed the only evidence of a
    // crash: the container vanished the moment its process exited, taking
    // its logs with it, and the readiness loop below — which probed only
    // HTTP — read a dead container as "not ready yet" until the full
    // timeout. The consumer saw `starting` for 16 minutes and then a
    // timeout, for a crash that happened in the first 20 seconds (observed
    // with vLLM's WSL2 UVA failure; only racing `docker logs -f` against
    // the removal ever showed why). Every exit path here removes the
    // container explicitly, and the startup sweep (`docker ps -a` on
    // kmplify-fabric-*) catches the case where the worker itself dies
    // between a crash and its cleanup.
    //
    // The memory cap is template-driven (clamped) instead of a flat 8g: an
    // LLM server that spills weights or KV cache past a too-small cgroup cap
    // doesn't fail cleanly, it thrashes — which consumers experienced as a
    // "running" session that took minutes per answer.
    let mem_gb = session_mem_gb(
        frame["mem_gb"].as_u64(),
        host_ram_mb(),
        cfg.max_shared_ram_mb,
    );
    if frame["mem_gb"].as_u64().is_some_and(|asked| asked > mem_gb) {
        log(format!(
            "session {session}: memory request {} GB clamped to {mem_gb} GB (host {} GB, operator cap {:?} MB)",
            frame["mem_gb"].as_u64().unwrap_or(0),
            host_ram_mb() / 1024,
            cfg.max_shared_ram_mb
        ));
    }

    // CPU cap, for the same reason memory has one — and it was missing.
    //
    // A provider donates GPU time. Without this the consumer's container also
    // got every core on the machine: docker's default is unlimited, so a
    // ComfyUI session could saturate all 32 threads of the host while its
    // owner tried to use their own PC. ComfyUI is not GPU-only work — the
    // first-launch bootstrap copies thousands of files, checkpoint and
    // safetensors loading are CPU-bound, PNG encoding of every output is CPU,
    // and plenty of custom nodes never touch the GPU at all. Torch will take
    // whatever cores it can see.
    //
    // Never more than half the host's cores, whatever the gateway asks for:
    // the machine has to stay usable for the person lending it. Falls back to
    // that half-share when the template says nothing, so an older gateway
    // still gets a bounded container instead of an unbounded one.

    let mut args: Vec<String> = vec![
        "run".into(),
        "-d".into(),
        "--name".into(),
        name.clone(),
        "--cap-drop".into(),
        "ALL".into(),
        "--security-opt".into(),
        "no-new-privileges".into(),
        "--memory".into(),
        format!("{mem_gb}g"),
        "--cpus".into(),
        format!("{cpus:.2}"),
        "--pids-limit".into(),
        "512".into(),
        "--ulimit".into(),
        SESSION_NOFILE.into(),
        // Protocol v3.5: owned-by label for the startup orphan sweep.
        "--label".into(),
        format!("{NODE_LABEL}={}", node_label().await),
    ];
    // Protocol v4.1: a template whose image is known to run unprivileged says
    // so, and the container then has no root inside it at all. Opt-in per
    // template because it cannot be the default: much of the catalog (CUDA
    // images that write under /root, anything that chowns at start) breaks
    // without root, and a broken session is not a hardened one. A value this
    // node does not like is REFUSED, not ignored: the catalog meant the
    // session to run unprivileged, and running it as root instead would be
    // the opposite of what was asked.
    if let Some(raw) = frame["user"].as_str() {
        match session_user(Some(raw)) {
            Some(user) => {
                args.push("--user".into());
                args.push(user);
            }
            None => {
                workload_status(
                    &sink,
                    &session,
                    "error",
                    "template asks for a container user this node will not set (numeric non-root uid[:gid] only)",
                )
                .await;
                hosted_remove(&session).await;
                return;
            }
        }
    } else if let Some(user) = run_as_user(&template) {
        // The emulator family's entrypoint needs its service user (uid 1001):
        // with --cap-drop ALL it cannot switch from root itself. Pinned here so
        // it holds even when the gateway's frame carries no `user`.
        args.push("--user".into());
        args.push(user.into());
    }
    if isolation == Isolation::Gvisor {
        args.push("--runtime".into());
        args.push("runsc".into());
    }
    if isolation == Isolation::Microvm {
        // Checked a moment ago in the isolation match; asked again rather
        // than threaded through, and failing CLOSED if it vanished meanwhile:
        // a bogus runtime name makes `docker run` fail, which is the right
        // outcome for a session that was promised a VM.
        args.push("--runtime".into());
        args.push(
            docker_microvm_runtime()
                .await
                .unwrap_or("kata-runtime-missing")
                .into(),
        );
    }
    // Protocol v3.2. `--network none` leaves the container loopback only: it
    // cannot reach the provider's LAN, cannot call home, cannot exfiltrate
    // what it was given. Most of the catalog cannot run this way because it
    // downloads model weights on first use, so the catalog says which do, and
    // this node's own pin caps that. The published port is a host-side
    // mapping and keeps working either way.
    // Docker honours `-p` on the default bridge only; a no-egress session
    // gets its port published by a guard sidecar instead (NOEGRESS_NETWORK).
    let net = network_for(&template, Network::from_frame(frame["network"].as_str()));
    if net == Network::None {
        if let Err(e) = ensure_noegress_network(&name).await {
            hosted_remove(&session).await;
            workload_status(&sink, &session, "error", &e).await;
            return;
        }
        args.push("--network".into());
        args.push(noegress_network_name(&name));
    } else {
        args.push("-p".into());
        args.push(format!("127.0.0.1:0:{port}"));
    }
    // Protocol v3.3. A read-only rootfs means a workload cannot rewrite its
    // own image at run time, so whatever it pulls in cannot persist into the
    // next session on this machine. Named volumes are mounted rw OVER this and
    // keep working, which is why a model cache is unaffected.
    //
    // Only honoured, never invented: a gateway that does not ask for it gets
    // today's behaviour. This is a restriction, so a gateway declining to
    // apply it gains nothing it does not already have, and there is no ceiling
    // to enforce the way there is for the network.
    if frame["read_only"].as_bool().unwrap_or(false) {
        args.push("--read-only".into());
        // Writable paths, in memory only: nothing here touches the provider's
        // disk. Capped so a hostile catalog cannot mount a thousand of them.
        let wanted = frame["tmpfs"].as_array().cloned().unwrap_or_default();
        for path in wanted.iter().filter_map(|v| v.as_str()).take(8) {
            if tmpfs_path_ok(path) {
                args.push("--tmpfs".into());
                args.push(path.to_string());
            } else {
                log(format!(
                    "refusing tmpfs path {path:?} for session {session}"
                ));
            }
        }
    }
    if let Some(need) = required {
        // Per vendor: --gpus all for CUDA, the kfd/dri devices for ROCm,
        // the render node for Intel. None of them widen the sandbox.
        // The gateway placed this session on ONE card of a multi-GPU box
        // (`gpu_index`, v3.8): hand the container that card only.
        let device = frame["gpu_index"].as_u64().map(|v| v as u32);
        args.extend(need.docker_args_for(device));
    }
    // The named-volume mounts hoisted above, filtered by the same rule that
    // fed the prefetcher: fabric-namespaced named volumes only.
    for vol in &mounts {
        if let Some((vname, target)) = vol.split_once(':') {
            if is_fabric_volume(vname, target) {
                args.push("-v".into());
                args.push(format!("{vname}:{target}"));
            } else {
                log(format!(
                    "refusing volume mount {vol:?} — not a fabric-namespaced named volume"
                ));
            }
        }
    }
    if let Some(env) = frame["env"].as_object() {
        for (k, v) in env {
            let Some(v) = v.as_str() else { continue };
            // Container-scoped either way (cap-drop, no mounts), but a name
            // that is not a name is a template bug worth refusing loudly.
            if !env_key_ok(k) || v.contains('\0') {
                log(format!(
                    "refusing env entry {k:?} for session {session}: not a variable name"
                ));
                continue;
            }
            if required.is_none() && is_gpu_selector_env(k) {
                continue;
            }
            args.push("-e".into());
            args.push(format!("{k}={v}"));
        }
    }
    if required.is_none() {
        // A CPU session must not get the GPU. Where Docker's default runtime
        // is nvidia (common on Linux GPU hosts), CUDA images expose every
        // card unless told otherwise, so an "ollama-cpu" session ran fully
        // on the provider's GPU without reserving any VRAM. `void` makes the
        // nvidia runtime mount no device; on runc it is inert.
        args.push("-e".into());
        args.push("NVIDIA_VISIBLE_DEVICES=void".into());
    }
    args.push(image.clone());
    // Protocol v2.2: template CMD args, appended AFTER the image so they are
    // arguments to the container's entrypoint (e.g. the vLLM+LMCache
    // template's --kv-transfer-config) and can never become docker-run flags
    // on the host side.
    if let Some(extra) = frame["args"].as_array() {
        for a in extra.iter().filter_map(|v| v.as_str()) {
            args.push(a.to_string());
        }
    }

    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    // The image is pulled above, so `docker run -d` only creates and starts.
    let out = docker_bounded(&argv, DOCKER_START_TIMEOUT).await;
    match out {
        Ok(o) if o.status.success() => {}
        Ok(o) => {
            let msg = String::from_utf8_lossy(&o.stderr).trim().to_string();
            hosted_remove(&session).await;
            workload_status(&sink, &session, "error", &msg).await;
            return;
        }
        Err(e) => {
            // docker may have created the container before the CLI gave
            // up: nothing of a failed start may stay on the owner's GPU.
            let _ = remove_container(&name).await;
            hosted_remove(&session).await;
            workload_status(&sink, &session, "error", &e).await;
            return;
        }
    }

    // No-egress: the guard publishes the port, so the port lookup asks it.
    let port_owner = if net == Network::None {
        match start_guard(&name, port).await {
            Ok(guard) => guard,
            Err(e) => {
                let _ = remove_container(&name).await;
                hosted_remove(&session).await;
                workload_status(&sink, &session, "error", &e).await;
                return;
            }
        }
    } else {
        name.clone()
    };

    // The ephemeral port docker actually bound (127.0.0.1:0 above).
    let host_port = match docker_bounded(
        &["port", &port_owner, &format!("{port}/tcp")],
        DOCKER_CONTROL_TIMEOUT,
    )
    .await
    {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .next()
            .and_then(|l| l.rsplit(':').next())
            .and_then(|p| p.trim().parse::<u16>().ok()),
        _ => None,
    };
    let Some(host_port) = host_port else {
        // No published port usually means the container is already dead: say
        // why, with its own last lines, instead of a message about ports.
        let reason = match container_exit(&name).await {
            Some(code) => format!(
                "container exited (code {code}) right after starting — last log lines:\n{}",
                container_log_tail(&name, 15).await
            ),
            None => "could not resolve the container's host port".to_string(),
        };
        let _ = remove_container(&name).await;
        hosted_remove(&session).await;
        workload_status(&sink, &session, "error", &reason).await;
        return;
    };

    // Narrow race: the stop can also land between the tombstone check above
    // and the container starting. Registering first and re-checking makes
    // that window converge on the same outcome — container removed.
    sessions
        .lock()
        .await
        .insert(session.clone(), (name.clone(), host_port));
    if stopped.lock().await.remove(&session) {
        sessions.lock().await.remove(&session);
        hosted_remove(&session).await;
        let _ = remove_container(&name).await;
        log(format!(
            "session {session} stopped while starting — container removed"
        ));
        return;
    }
    hosted_set_state(&session, "starting").await;
    workload_status(&sink, &session, "starting", "").await;

    // A CUDA template that silently lands on CPU is worse than a refusal:
    // the consumer rents "GPU" time and gets minutes-per-answer inference
    // that reads as a hung session (`--gpus all` succeeds on some setups —
    // notably WSL2 with a half-installed toolkit — while the driver is
    // still invisible INSIDE the container). Verify with nvidia-smi in the
    // container and fail loudly when the GPU is not actually there.
    if let Some(probe_cmd) = required.and_then(|b| b.container_probe()) {
        let mut gpu_ok = false;
        for _ in 0..5 {
            let mut argv: Vec<&str> = vec!["exec", &name];
            argv.extend_from_slice(probe_cmd);
            let probe = docker_bounded(&argv, CONTROL_PROBE_TIMEOUT).await;
            if matches!(&probe, Ok(o) if o.status.success()) {
                gpu_ok = true;
                break;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        if !gpu_ok {
            // A container that died instantly also fails every exec probe —
            // blaming the GPU toolkit for an entrypoint crash sent the
            // provider debugging the wrong thing. Tell the two apart.
            let msg = if let Some(code) = container_exit(&name).await {
                let tail = container_log_tail(&name, 15).await;
                format!("container exited (code {code}) before becoming ready — last log lines:\n{tail}")
            } else {
                "NVIDIA GPU not visible inside the container — install/enable the \
                 NVIDIA Container Toolkit on this node. Refusing to run a CUDA \
                 session on CPU."
                    .to_string()
            };
            sessions.lock().await.remove(&session);
            hosted_remove(&session).await;
            let _ = remove_container(&name).await;
            workload_status(&sink, &session, "error", &msg).await;
            return;
        }
    }

    // Readiness: ANY http response counts (vLLM answers 404 on / while
    // being perfectly ready). reqwest::get errors only when nothing is
    // listening yet.
    //
    // Timed against the WALL CLOCK, not a loop counter. Counting iterations
    // meant each one cost a 1s sleep PLUS up to a 2s probe timeout, so a
    // "600s" budget really ran up to 1800s — the error message lied about
    // how long it had waited, and the gateway (whose deadline is derived
    // from this number) gave up first and aborted the session while this
    // node was still calmly waiting. That is why a bootstrapping container
    // showed as `Up` on the provider while the consumer was told the peer
    // never finished.
    let probe = crate::tls::http_client()
        .timeout(Duration::from_secs(2))
        .build()
        .expect("probe client");
    let deadline = std::time::Instant::now() + Duration::from_secs(ready_timeout_s);
    let mut ticks: u32 = 0;
    while std::time::Instant::now() < deadline {
        if !sessions.lock().await.contains_key(&session) {
            hosted_remove(&session).await;
            return; // stopped while starting
        }
        if probe
            .get(format!("http://127.0.0.1:{host_port}/"))
            .send()
            .await
            .is_ok()
        {
            hosted_set_state(&session, "running").await;
            workload_status(&sink, &session, "running", "").await;
            log(format!(
                "session {session} running: {template} on 127.0.0.1:{host_port}"
            ));
            cfg.emit(
                "A peer is using your GPU",
                format!("{template} started on this machine and is now serving a KMPLIFY user."),
            );
            return;
        }
        // Liveness, not just readiness. A crashed container answers no
        // probe, so it used to read as "not ready yet" for the whole
        // timeout — the consumer watched `starting` for 16 minutes to learn
        // about a crash from second 20. Every third tick keeps the docker
        // exec chatter down while still reporting a death within ~3s.
        ticks += 1;
        if ticks.is_multiple_of(3) {
            if let Some(code) = container_exit(&name).await {
                let tail = container_log_tail(&name, 15).await;
                sessions.lock().await.remove(&session);
                hosted_remove(&session).await;
                let _ = remove_container(&name).await;
                workload_status(
                    &sink, &session, "error",
                    &format!("container exited (code {code}) before becoming ready — last log lines:\n{tail}"),
                )
                .await;
                log(format!(
                    "session {session}: container died during startup (exit {code})"
                ));
                cfg.emit(
                    "A peer session failed to start",
                    format!("{template} crashed while starting on this machine (exit code {code}). The session was reported to the consumer and cleaned up."),
                );
                return;
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    sessions.lock().await.remove(&session);
    hosted_remove(&session).await;
    let _ = remove_container(&name).await;
    workload_status(
        &sink,
        &session,
        "error",
        &format!("container did not become ready within {ready_timeout_s}s"),
    )
    .await;
}

async fn stop_workload(
    sink: Arc<Mutex<WsSink>>,
    sessions: Sessions,
    stopped: Stopped,
    session: String,
    cfg: WorkerConfig,
) {
    let removed = sessions.lock().await.remove(&session);
    hosted_remove(&session).await;
    crate::host::with(|h| h.workload_ended(&session, "stopped"));
    if let Some((name, _)) = removed {
        match remove_container(&name).await {
            Ok(()) => {
                log(format!(
                    "session {session} stopped; container {name} removed"
                ));
                cfg.emit(
                    "Peer session ended",
                    "The container a peer was running on your GPU has been removed.",
                );
            }
            Err(e) => {
                // Say so loudly on BOTH surfaces. A container that refuses to
                // die is still holding this machine's GPU, and the owner is
                // the only one who can deal with it.
                log(format!(
                    "session {session}: could not remove container {name}: {e}"
                ));
                cfg.emit(
                    "A peer session did not shut down cleanly",
                    format!("Container {name} could not be removed ({e}). It may still be using your GPU — you can remove it from Running on your GPU."),
                );
            }
        }
    } else {
        // Nothing registered yet: the session is still pulling its image.
        // Tombstone it so start_workload aborts instead of launching a
        // container nobody tracks.
        stopped.lock().await.insert(session.clone());
        // It may be fetching models, though, and the session is already off
        // the hosted list, so its downloader would read as an orphan until
        // the fetch loop next looks at the tombstone. End it now; the loop
        // sees the tombstone and unwinds quietly, and the partial file stays
        // for the next session to continue.
        let _ = remove_container(&prefetch_container_name(&session)).await;
    }
    workload_status(&sink, &session, "stopped", "").await;
}

/// Relay one tunneled consumer HTTP request into the session's container
/// and answer with an `http_resp` frame.
/// How many CPU cores a session container may use.
///
/// The gateway's number is a REQUEST, never a grant: it is clamped to at most
/// half the host's cores so the person lending the machine keeps enough of it
/// to work. An absent or nonsensical value (missing key, zero, negative, NaN
/// from a malformed frame) falls back to that same half-share, so the
/// container is always bounded — docker's own default is unlimited, which is
/// what let a session take every core on the provider's PC.
fn session_cpus(requested: Option<f64>, host_cpus: f64, operator_max: Option<f64>) -> f64 {
    // Half the host is the floor of last resort; the operator may lend less,
    // never more. Their slider wins over the gateway's request AND over the
    // default, because it is their machine.
    let ceiling = match operator_max {
        Some(m) if m.is_finite() && m > 0.0 => m.min(host_cpus).max(1.0),
        _ => (host_cpus / 2.0).max(1.0),
    };
    match requested {
        Some(c) if c.is_finite() && c > 0.0 => c.min(ceiling),
        _ => ceiling,
    }
}

/// Consumer WebSockets currently bridged into session containers, keyed by
/// the gateway's ws_id. The value is the send half of a channel owned by that
/// socket's writer task — keeping the channel here rather than the sink
/// itself means a slow container cannot block the frame-dispatch loop that
/// every other session shares.
type RelaySockets =
    Arc<Mutex<std::collections::HashMap<String, tokio::sync::mpsc::UnboundedSender<Message>>>>;

/// Dial a session container's WebSocket on behalf of a consumer.
///
/// HTTP relaying alone leaves ComfyUI broken: its page loads, then the UI
/// drives everything else over a socket — progress, queue state, binary
/// previews, and the `executed` event carrying the finished image. Without
/// this the consumer sees a page that never moves and blames the GPU.
async fn ws_open(sink: Arc<Mutex<WsSink>>, sessions: Sessions, relays: RelaySockets, frame: Value) {
    let ws_id = frame["ws_id"].as_str().unwrap_or_default().to_string();
    let session = frame["session"].as_str().unwrap_or_default().to_string();
    let Some((_, host_port)) = sessions.lock().await.get(&session).cloned() else {
        send_frame(
            &sink,
            json!({"type": "ws_error", "ws_id": ws_id, "message": "session not running on this node"}),
        )
        .await;
        return;
    };

    let path = frame["path"].as_str().unwrap_or("/");
    let query = frame["query"].as_str().unwrap_or("");
    let Some(url) = container_url("ws", host_port, path, query) else {
        send_frame(
            &sink,
            json!({"type": "ws_error", "ws_id": ws_id, "message": "refused: malformed relay path"}),
        )
        .await;
        return;
    };

    // rustls via tungstenite: the process provider (aws-lc-rs, X25519MLKEM768 first).
    crate::tls::install_default_provider();
    let (stream, _) = match connect_async(&url).await {
        Ok(ok) => ok,
        Err(e) => {
            send_frame(
                &sink,
                json!({"type": "ws_error", "ws_id": ws_id, "message": e.to_string()}),
            )
            .await;
            return;
        }
    };

    let (mut write, mut read) = stream.split();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Message>();
    relays.lock().await.insert(ws_id.clone(), tx);
    send_frame(&sink, json!({"type": "ws_opened", "ws_id": ws_id})).await;

    // Consumer -> container.
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if write.send(msg).await.is_err() {
                break;
            }
        }
        let _ = write.close().await;
    });

    // Container -> consumer. Owns the read half until the socket ends, then
    // tells the gateway so the consumer's socket is closed rather than left
    // hanging on a container that has gone away.
    let sink2 = sink.clone();
    let relays2 = relays.clone();
    let id2 = ws_id.clone();
    tokio::spawn(async move {
        // v4: while this waits for credit it is not reading the container's
        // socket, so a consumer that cannot keep up slows the container down
        // instead of filling the gateway.
        let credit = crate::flow::open(&id2);
        while let Some(Ok(msg)) = read.next().await {
            let (data, binary) = match msg {
                Message::Text(t) => (t.into_bytes(), false),
                Message::Binary(b) => (b, true),
                Message::Close(_) => break,
                // Ping/Pong are answered by tungstenite itself; forwarding
                // them would only duplicate keepalives on the gateway link.
                _ => continue,
            };
            if credit.acquire(data.len()).await.is_err() {
                break;
            }
            send_payload(
                &sink2,
                crate::wire::KIND_WS_RECV,
                if binary { crate::wire::FLAG_BINARY } else { 0 },
                &id2,
                &data,
                || json!({"type": "ws_recv", "ws_id": id2, "data_b64": b64_encode(&data), "binary": binary}),
            )
            .await;
        }
        relays2.lock().await.remove(&id2);
        send_frame(&sink2, json!({"type": "ws_closed", "ws_id": id2})).await;
    });
}

/// Headers that describe the hop, not the request, and must not cross the
/// relay into the container. `host` would address the wrong server,
/// `content-length`/`transfer-encoding` are rewritten by the client that
/// actually sends the bytes, and the rest are connection management.
///
/// Deliberately NOT in this list: `authorization`. A consumer needs no bearer
/// to reach a session (the session id in the relay path is the capability), so
/// a client that attaches its fabric key by habit used to hand that key to
/// whoever operates this machine. That leak is closed at the GATEWAY, which
/// strips the header unless the template declares `forward_authorization`
/// because the header is the template's own app token: Jupyter's
/// `token <JUPYTER_TOKEN>`, n8n's basic auth, and every AWS SDK's
/// `AWS4-HMAC-SHA256` signature for floci.
///
/// Stripping it here as well would be better defence in depth, and cannot be
/// done yet: the node is not told which template policy applies, so an
/// unconditional strip here would silently stop those three templates from
/// authenticating at all. Doing it properly needs the gateway to carry the
/// per-session flag in the start frame, which is a protocol addition and
/// belongs with the transport round, not with this one.
const RELAY_STRIPPED_HEADERS: &[&str] = &[
    "host",
    "connection",
    "content-length",
    "transfer-encoding",
    "keep-alive",
    "upgrade",
    "te",
    "trailers",
    "proxy-authenticate",
    "proxy-authorization",
];

async fn relay_http(
    sink: Arc<Mutex<WsSink>>,
    sessions: Sessions,
    client: reqwest::Client,
    frame: Value,
    upload: Option<tokio::sync::mpsc::UnboundedReceiver<crate::flow::BodyItem>>,
) {
    let req_id = frame["req_id"].as_str().unwrap_or_default().to_string();
    // 503 with Retry-After, answered at once: the consumer's client retries,
    // which is better than queueing here while its own timeout runs.
    let Some(_slot) = RelaySlot::take() else {
        crate::flow::upload_end(&req_id, false);
        send_frame(
            &sink,
            json!({"type": "http_resp", "req_id": req_id, "status": 503,
            "headers": {"retry-after": "1"},
            "body_b64": b64_encode(b"this provider is handling too many requests at once")}),
        )
        .await;
        return;
    };
    let session = frame["session"].as_str().unwrap_or_default().to_string();
    let Some((_, host_port)) = sessions.lock().await.get(&session).cloned() else {
        send_frame(
            &sink,
            json!({"type": "http_resp", "req_id": req_id, "status": 502,
            "headers": {}, "body_b64": b64_encode(b"session not running on this node")}),
        )
        .await;
        return;
    };

    let method = frame["method"].as_str().unwrap_or("GET").to_uppercase();
    let path = frame["path"].as_str().unwrap_or("/");
    let query = frame["query"].as_str().unwrap_or("");
    let Some(url) = container_url("http", host_port, path, query) else {
        send_frame(
            &sink,
            json!({"type": "http_resp", "req_id": req_id, "status": 400,
            "headers": {}, "body_b64": b64_encode(b"refused: malformed relay path")}),
        )
        .await;
        return;
    };

    let mut req = client.request(
        reqwest::Method::from_bytes(method.as_bytes()).unwrap_or(reqwest::Method::GET),
        &url,
    );
    if let Some(headers) = frame["headers"].as_object() {
        for (k, v) in headers {
            // Hop-by-hop / addressing headers must not leak through a relay.
            // Same set the gateway strips, so the two ends agree on what a
            // relayed request looks like by the time it reaches the app.
            if RELAY_STRIPPED_HEADERS.contains(&k.to_ascii_lowercase().as_str()) {
                continue;
            }
            if let Some(v) = v.as_str() {
                req = req.header(k, v);
            }
        }
    }
    if let Some(rx) = upload {
        // v4 streamed upload. The body is pulled by the HTTP client as the
        // CONTAINER reads it; each pull reports the bytes back as credit, so
        // the consumer uploads exactly as fast as the container consumes.
        if let Some(n) = frame["body_length"].as_u64() {
            // A declared length keeps this a plain Content-Length upload;
            // without it the client falls back to chunked encoding, which
            // some upload handlers refuse.
            req = req.header(reqwest::header::CONTENT_LENGTH, n);
        }
        let credit_sink = sink.clone();
        let credit_id = req_id.clone();
        let body = futures_util::stream::unfold(rx, move |mut rx| {
            let sink = credit_sink.clone();
            let id = credit_id.clone();
            async move {
                let item = rx.recv().await?;
                if let Ok(bytes) = &item {
                    if let Some(grant) = crate::flow::upload_consumed(&id, bytes.len()) {
                        send_frame(
                            &sink,
                            json!({"type": "credit", "stream": id, "bytes": grant}),
                        )
                        .await;
                    }
                }
                Some((item, rx))
            }
        });
        req = req.body(reqwest::Body::wrap_stream(body));
    } else if let Some(body) = frame["body_b64"].as_str() {
        if !body.is_empty() {
            if let Some(bytes) = b64_decode(body) {
                req = req.body(bytes);
            }
        }
    }

    let sent = req.send().await;
    // Whatever happened, the upload is over from this side: late chunks for
    // it are dropped instead of queued for a request that already ended.
    crate::flow::upload_end(&req_id, false);
    match sent {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let mut headers = serde_json::Map::new();
            for (k, v) in resp.headers() {
                if let Ok(v) = v.to_str() {
                    headers.insert(k.to_string(), Value::String(v.to_string()));
                }
            }
            // SSE (OpenAI-compatible /v1/*) and NDJSON (Ollama's native
            // /api/*) responses are forwarded chunk-by-chunk as they arrive.
            // Buffering them — the previous behaviour — meant a streamed
            // chat produced NOTHING until the entire generation finished,
            // then dumped every token at once; on a slow model that reads
            // as a hung session and trips the gateway's relay timeout.
            let ct = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();
            let streaming = relay_streams(&ct, resp.content_length());
            if streaming {
                send_frame(
                    &sink,
                    json!({"type": "http_resp_start", "req_id": req_id,
                    "status": status, "headers": headers}),
                )
                .await;
                let credit = crate::flow::open(&req_id);
                let mut stream = resp.bytes_stream();
                'body: while let Some(chunk) = stream.next().await {
                    let Ok(chunk) = chunk else { break };
                    // Re-cut to CHUNK_BYTES: the HTTP client hands over
                    // whatever the socket had, and one frame must neither
                    // exceed a stream's window nor hog the shared socket.
                    for piece in chunk.chunks(crate::flow::CHUNK_BYTES) {
                        if credit.acquire(piece.len()).await.is_err() {
                            // No reader, or the link went. Dropping `stream`
                            // closes the container's connection.
                            break 'body;
                        }
                        send_payload(
                            &sink,
                            crate::wire::KIND_HTTP_RESP_CHUNK,
                            0,
                            &req_id,
                            piece,
                            || {
                                json!({"type": "http_resp_chunk", "req_id": req_id,
                                "body_b64": b64_encode(piece)})
                            },
                        )
                        .await;
                    }
                }
                send_frame(&sink, json!({"type": "http_resp_end", "req_id": req_id})).await;
            } else {
                let body = resp.bytes().await.unwrap_or_default();
                if body.len() > MAX_RELAY_BODY_BYTES {
                    // 502, not a truncated 200: a half-delivered file that
                    // claims success is worse than an error, and the consumer
                    // can act on this message.
                    log(format!(
                        "relay: refused a {} byte response from the container \
                         (cap {MAX_RELAY_BODY_BYTES}); sending it would have \
                         closed the gateway connection and every session on it",
                        body.len()
                    ));
                    send_frame(
                        &sink,
                        json!({"type": "http_resp", "req_id": req_id, "status": 502,
                        "headers": {}, "body_b64": b64_encode(
                            format!(
                                "the workload answered with {} bytes, over the \
                                 {MAX_RELAY_BODY_BYTES} byte relay limit for a \
                                 single response. Stream it (text/event-stream \
                                 or application/x-ndjson) or fetch it in ranges.",
                                body.len()
                            )
                            .as_bytes(),
                        )}),
                    )
                    .await;
                    return;
                }
                send_frame(
                    &sink,
                    json!({"type": "http_resp", "req_id": req_id, "status": status,
                    "headers": headers, "body_b64": b64_encode(&body)}),
                )
                .await;
            }
        }
        Err(e) => {
            send_frame(
                &sink,
                json!({"type": "http_resp", "req_id": req_id, "status": 502,
                "headers": {}, "body_b64": b64_encode(e.to_string().as_bytes())}),
            )
            .await;
        }
    }
}

/// Set once a gateway answered `welcome` on the current connection.
static WELCOMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the connection that just ended had been accepted by the gateway,
/// clearing the mark for the next one.
fn session_was_welcomed() -> bool {
    WELCOMED.swap(false, std::sync::atomic::Ordering::AcqRel)
}

/// Whether a rejected identity should be re-registered right now.
///
/// Once per REJECTION STREAK, not once per process: `healed` is cleared by
/// any connection the gateway welcomed. Without a cap at all a gateway that
/// rejects even a fresh identity would spin register/reject with no delay.
fn should_reregister(error: &str, healed_since_welcome: bool) -> bool {
    error == AUTH_REJECTED && !healed_since_welcome
}

/// The envelope keys beside the node's credentials, created on first use.
/// Deleting the file rotates both: the next connection makes new ones and
/// attests them, and requests sealed to the old ones get
/// `envelope_key_changed`.
///
/// One file, two seeds: `seed` (suite 1, X25519) and `seed_pq` (suite 2,
/// X-Wing, protocol v5.1). A file from before suite 2 gains `seed_pq` on the
/// next start and keeps its `seed`, so the suite 1 key and every consumer's
/// cached copy of it stay valid; an older node reading the newer file reads
/// `seed` and ignores the rest.
async fn load_or_create_envelope_key(
    creds_path: &Path,
) -> Option<(
    crate::envelope::EnvelopeKey,
    Option<crate::envelope::HybridKey>,
)> {
    let path = creds_path.parent()?.join("envelope_key.json");
    let mut stored: Option<Value> = None;
    if let Ok(text) = tokio::fs::read_to_string(&path).await {
        match serde_json::from_str::<Value>(&text).ok().filter(|v| {
            v["seed"]
                .as_str()
                .and_then(crate::envelope::EnvelopeKey::from_seed_hex)
                .is_some()
        }) {
            Some(v) => stored = Some(v),
            None => log("envelope key file is unreadable; making a new key"),
        }
    }
    if let Some(v) = &stored {
        let key = crate::envelope::EnvelopeKey::from_seed_hex(v["seed"].as_str()?)?;
        if let Some(hybrid) = v["seed_pq"]
            .as_str()
            .and_then(crate::envelope::HybridKey::from_seed_hex)
        {
            return Some((key, Some(hybrid)));
        }
        // A file from before suite 2: add the X-Wing seed, keep the rest.
        let hybrid = crate::envelope::HybridKey::generate();
        let mut body = v.clone();
        body["seed_pq"] = json!(hybrid.seed_hex());
        body["created_pq"] = json!(crate::identity::now_s());
        return match write_private(&path, body.to_string().into_bytes()).await {
            Ok(()) => Some((key, Some(hybrid))),
            Err(e) => {
                // Same rule as below, for the second key only: suite 1 keeps
                // working, suite 2 is not offered rather than offered with a
                // key that changes on every connection.
                log(format!(
                    "could not store the post-quantum envelope key ({e}); offering suite 1 only"
                ));
                Some((key, None))
            }
        };
    }
    let key = crate::envelope::EnvelopeKey::generate();
    let hybrid = crate::envelope::HybridKey::generate();
    let now = crate::identity::now_s();
    let body = json!({
        "seed": key.seed_hex(), "created": now,
        "seed_pq": hybrid.seed_hex(), "created_pq": now,
    })
    .to_string();
    match write_private(&path, body.into_bytes()).await {
        Ok(()) => Some((key, Some(hybrid))),
        Err(e) => {
            // No key on disk means a new one every connection, and every
            // consumer's cached key going stale each time. Better to offer no
            // envelope at all than one that cannot stay put.
            log(format!(
                "could not store the envelope key ({e}); not offering sealed requests"
            ));
            None
        }
    }
}

/// Publisher keys this node's owner trusts for the workload catalog.
fn trusted_publishers() -> Vec<String> {
    crate::catalog::parse_trusted(&std::env::var("KMPLIFY_TRUSTED_PUBLISHERS").unwrap_or_default())
}

/// Verify an envelope against this node's trust and floor, and adopt it.
fn adopt_catalog(
    envelope: &Value,
    node_dir: &std::path::Path,
    trusted: &[String],
) -> Result<String, String> {
    let held = crate::catalog::load_held_version(node_dir).max(crate::catalog::version());
    let (catalog, notes) =
        crate::catalog::verify(envelope, trusted, held, &pinned_repository, &|image| {
            image_repository(image)
        })
        .map_err(|e| e.to_string())?;
    for note in notes {
        log(note);
    }
    let summary = format!(
        "signed catalog v{} from publisher '{}' adopted: {} entr{}, {} revoked",
        catalog.version,
        catalog.publisher,
        catalog.entries.len(),
        if catalog.entries.len() == 1 {
            "y"
        } else {
            "ies"
        },
        catalog.revoked.len(),
    );
    // Version first: if the write fails the catalog is still adopted for this
    // run, and the worst case is that a rollback is not caught after a
    // restart that also lost the cached document, which then refetches.
    if let Err(e) = crate::catalog::save_held_version(node_dir, catalog.version) {
        log(format!(
            "could not persist the catalog version ({e}); rollback protection is per-run only"
        ));
    }
    let _ = std::fs::write(node_dir.join("catalog.json"), envelope.to_string());
    crate::catalog::install(catalog);
    Ok(summary)
}

async fn fetch_catalog(
    client: &reqwest::Client,
    gateway_url: &str,
    node_dir: &std::path::Path,
    trusted: &[String],
) -> Result<String, String> {
    let resp = client
        .get(format!("{gateway_url}/v1/catalog"))
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("gateway answered {}", resp.status()));
    }
    let envelope: Value = resp.json().await.map_err(|e| e.to_string())?;
    adopt_catalog(&envelope, node_dir, trusted)
}

/// The catalog this install verified last time, so a restart (or a gateway
/// that is down) does not lose templates the owner already runs.
fn restore_catalog(node_dir: &std::path::Path) {
    let trusted = trusted_publishers();
    if trusted.is_empty() {
        return;
    }
    let Ok(text) = std::fs::read_to_string(node_dir.join("catalog.json")) else {
        return;
    };
    let Ok(envelope) = serde_json::from_str::<Value>(&text) else {
        return;
    };
    // Verified again, not believed because it is on our disk: the trust list
    // may have changed since it was written.
    match adopt_catalog(&envelope, node_dir, &trusted) {
        Ok(msg) => log(format!("{msg} (restored from disk)")),
        Err(e) => log(format!("cached catalog not restored: {e}")),
    }
}

/// Relayed requests this node will work on at once. Every `http` frame used to
/// become a task with nothing counting them, so the only limit on how many
/// connections, buffers and container sockets a gateway could make this
/// process hold was the gateway's good behaviour. Generous on purpose: a page
/// load is a burst of a hundred small requests.
const MAX_RELAYS_IN_FLIGHT: usize = 256;

static RELAYS_IN_FLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A slot among `MAX_RELAYS_IN_FLIGHT`, given back when dropped.
struct RelaySlot;

impl RelaySlot {
    // `fetch_update` is deprecated (renamed `try_update`) on current stable,
    // and CI builds with -D warnings; `try_update` is newer than this crate's
    // rust-version, so the old name stays until that floor moves.
    #[allow(deprecated)]
    fn take() -> Option<RelaySlot> {
        use std::sync::atomic::Ordering;
        RELAYS_IN_FLIGHT
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_RELAYS_IN_FLIGHT).then_some(n + 1)
            })
            .ok()
            .map(|_| RelaySlot)
    }
}

impl Drop for RelaySlot {
    fn drop(&mut self) {
        RELAYS_IN_FLIGHT.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Bodies known to be at most this large still travel as one `http_resp`
/// frame: a page load is dozens of small assets, and three frames each would
/// be pure overhead.
const RELAY_SINGLE_FRAME_MAX: u64 = 256 * 1024;

/// Whether a relayed response is forwarded chunk by chunk.
///
/// Before v4 only SSE and NDJSON were, and everything else was read whole
/// into memory and base64-encoded into one frame: a rendered video or a model
/// file was held twice over, here and on the gateway, and past the frame cap
/// it could not be delivered at all. Now everything streams unless it is
/// KNOWN to be small. An unknown length streams, because "unknown" is exactly
/// what a large generated download looks like.
fn relay_streams(content_type: &str, content_length: Option<u64>) -> bool {
    if content_type.starts_with("text/event-stream")
        || content_type.starts_with("application/x-ndjson")
    {
        // Live streams, however short: buffering them defeats their purpose.
        return true;
    }
    !matches!(content_length, Some(n) if n <= RELAY_SINGLE_FRAME_MAX)
}

/// Remove every container this node started for the fabric — run on
/// disconnect and on stop, so nothing keeps burning the user's GPU after
/// sharing ends. The gateway independently marks the sessions failed.
async fn cleanup_sessions(sessions: &Sessions) {
    let drained: Vec<(String, (String, u16))> = sessions.lock().await.drain().collect();
    for (session, (name, _)) in drained {
        let _ = remove_container(&name).await;
        hosted_remove(&session).await;
        log(format!("cleaned up session {session}"));
    }
    // Anything still listed here was mid-pull when the connection died —
    // start_workload's own removal never ran, and leaving it published would
    // show the owner a session on their GPU that no longer exists.
    //
    // Tombstone each one first. The pull is a detached task and outlives
    // this call; without the tombstone it finishes minutes later and launches
    // a container for a session everyone has already written off, registered
    // in the live map so not even the orphan sweep reaps it. Same mechanism a
    // `workload_stop` that lands mid-pull has always used.
    let pulling: Vec<String> = hosted_cell()
        .lock()
        .await
        .drain(..)
        .map(|h| h.session_id)
        .collect();
    //
    // The model downloader of such a session is ended here too: it would
    // otherwise stay up with no session behind it (shown as an orphan). Its
    // partial file is kept for the next session to continue.
    if !pulling.is_empty() {
        let mut stopped = stopped_cell().lock().await;
        for session in &pulling {
            stopped.insert(session.clone());
        }
    }
    for session in pulling {
        let _ = remove_container(&prefetch_container_name(&session)).await;
        log(format!("abandoned session {session} mid-pull"));
    }
}

/// Translate an OpenAI-shaped chat request into Ollama's NATIVE /api/chat
/// body, preserving `think`.
///
/// Ollama's OpenAI-compatible endpoint accepts `think` in the body and then
/// IGNORES it: a reasoning model still fills the hidden channel, returns
/// `content: ""` with the whole budget spent, and reports
/// `finish_reason: "length"` — verified against qwen3:14b on a live peer.
/// Only the native endpoint honors the flag, which is why it is injected
/// there and nowhere else.
fn openai_to_native_chat(payload: &Value, think: bool) -> Value {
    let mut options = serde_json::Map::new();
    // Native /api/chat takes generation limits under `options`, not at the
    // top level; dropping them would silently ignore the caller's budget.
    if let Some(v) = payload.get("max_tokens").and_then(Value::as_i64) {
        options.insert("num_predict".into(), json!(v));
    }
    for (openai_key, native_key) in [
        ("temperature", "temperature"),
        ("top_p", "top_p"),
        ("seed", "seed"),
        ("stop", "stop"),
    ] {
        if let Some(v) = payload.get(openai_key) {
            if !v.is_null() {
                options.insert(native_key.into(), v.clone());
            }
        }
    }
    let mut body = json!({
        "model": payload.get("model").cloned().unwrap_or(Value::Null),
        "messages": payload.get("messages").cloned().unwrap_or(json!([])),
        "stream": payload.get("stream").and_then(Value::as_bool).unwrap_or(false),
        "think": think,
    });
    if !options.is_empty() {
        body["options"] = Value::Object(options);
    }
    body
}

/// One native /api/chat NDJSON line -> an OpenAI-shaped streaming chunk, so
/// the gateway and every consumer keep seeing exactly the wire format they
/// already parse.
///
/// Native `message.thinking` maps to `delta.reasoning`, mirroring what
/// Ollama's own OpenAI-compatible endpoint emits. It must NOT be folded into
/// `content` (a caller suppressing reasoning would get it back as the
/// answer) and must NOT be dropped either — with `think: true` the whole
/// reply can live in that field, so discarding it returns an empty response.
fn native_line_to_openai_chunk(v: &Value, model: &str) -> Value {
    let msg = v.get("message");
    let content = msg
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let thinking = msg
        .and_then(|m| m.get("thinking"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let done = v.get("done").and_then(Value::as_bool).unwrap_or(false);
    let mut delta = serde_json::Map::new();
    if !content.is_empty() {
        delta.insert("content".into(), json!(content));
    }
    if !thinking.is_empty() {
        delta.insert("reasoning".into(), json!(thinking));
    }
    json!({
        "id": "chatcmpl-fabric",
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{
            "index": 0,
            "delta": Value::Object(delta),
            "finish_reason": if done { json!("stop") } else { Value::Null },
        }],
    })
}

/// How long a peer-served model stays resident after answering.
///
/// Ollama's default is 5 minutes, and nothing in the relay overrode it — so
/// a model went cold between conversational turns and the next consumer paid
/// a full load. Measured on this fleet: gemma4 costs ~9.6s to load on a 4090
/// and >20s on a CPU node, against ~0.5s and ~3.5s warm. 30 minutes keeps a
/// chat session responsive across thinking pauses without pinning the card
/// forever — the provider's own pre-warm uses keep_alive:-1 for models THEY
/// chose; a peer's request should not silently claim the same.
const PEER_KEEP_ALIVE: &str = "30m";

/// Make a relayed inference request reuse the model already in VRAM.
///
/// Two separate causes of a cold answer, both fixed here because both are
/// invisible from the consumer's side:
///
/// 1. No `keep_alive` — the model unloads 5 minutes after the last request,
///    so the second question in a conversation reloads it.
/// 2. No `num_ctx` — Ollama keys its resident copy by context size, so a
///    request that omits it does NOT match a model pre-warmed at a larger
///    context and triggers a FULL reload while `ollama ps` still shows the
///    model resident. That is the 9.6s "load" observed on a 4090 with the
///    model supposedly pinned: it was loading a second copy at the default
///    context.
///
/// Deliberately non-destructive: an explicit value from the consumer or the
/// gateway always wins. This only fills in what nobody specified, which is
/// the case that was silently slow.
fn keep_peer_model_warm(mut payload: Value, path: &str) -> Value {
    // Embeddings are short and their models are small; the reload cost that
    // motivates this is a chat-model problem, and touching the embeddings
    // shape risks breaking a request type that is currently fine.
    if !path.contains("chat") {
        return payload;
    }
    let Some(obj) = payload.as_object_mut() else {
        return payload;
    };
    if !obj.contains_key("keep_alive") {
        obj.insert("keep_alive".into(), json!(PEER_KEEP_ALIVE));
    }
    // num_ctx lives under `options` on the native endpoint. The OpenAI-shaped
    // endpoint has no equivalent field, so it is left alone rather than being
    // sent something Ollama would ignore or reject.
    if path == "/api/chat" {
        let opts = obj.entry("options").or_insert_with(|| json!({}));
        if let Some(opts) = opts.as_object_mut() {
            if !opts.contains_key("num_ctx") {
                opts.insert("num_ctx".into(), json!(PEER_NUM_CTX));
            }
        }
    }
    payload
}

/// Context size relayed jobs request when the caller named none.
///
/// Must match what the provider's own pre-warm pins (settings-ollama.yaml's
/// context_window, 16384) — a mismatch is exactly what makes Ollama load a
/// second copy of a model it already holds.
const PEER_NUM_CTX: u32 = 16384;

/// Where a job may be executed: the primary upstream plus the optional
/// colibri gateway, with the per-model routing overrides captured at
/// dispatch time (a mid-refresh change applies to the NEXT job, never to
/// one already running).
#[derive(Clone)]
struct JobUpstreams {
    ollama_base: String,
    colibri_base: String,
    colibri_api_key: String,
    engines: std::collections::HashMap<String, String>,
    /// This node's envelope key and the identity it is bound to (protocol
    /// v5), None when the node has no identity key and so offers no envelope.
    envelope: Option<Arc<NodeEnvelope>>,
    /// The primary is not Ollama (vLLM, llama.cpp server, LM Studio, …):
    /// no `/api/chat`, no `keep_alive`, no `think`.
    primary_openai_only: bool,
}

/// What a job needs to open a sealed request: the X25519 key (suite 1), the
/// X-Wing key (suite 2, post-quantum hybrid) when it could be stored, and the
/// identity public key that every HPKE context is bound to.
pub struct NodeEnvelope {
    pub key: crate::envelope::EnvelopeKey,
    pub hybrid: Option<crate::envelope::HybridKey>,
    pub node_pubkey_hex: String,
}

/// Why a sealed job was refused. The strings are CODES a client acts on, not
/// prose, and none of them says why a ciphertext failed to open.
const SEALED_KEY_CHANGED: &str = "envelope_key_changed";
const SEALED_REFUSED: &str = "envelope_refused";
const SEALED_UNSUPPORTED: &str = "envelope_unsupported";

/// Open the `sealed` block of an inference job into the request it carries.
///
/// The clear `model` and `stream` beside it are what the GATEWAY routed and
/// scheduled by. They are authenticated as aad, and the opened request has to
/// name the same model and the same streaming mode: a relay that tampers with
/// either gets a refusal, never a job run under terms the consumer did not
/// write.
fn open_sealed_job(
    envelope: Option<&NodeEnvelope>,
    kind: &str,
    payload: &Value,
    now: u64,
    replay: &mut crate::envelope::ReplayGuard,
) -> Result<(Value, crate::envelope::ResponseSealer), &'static str> {
    use crate::envelope as env;
    let envelope = envelope.ok_or(SEALED_UNSUPPORTED)?;
    let sealed = &payload["sealed"];
    // Suite 1 (X25519) or suite 2 (X-Wing, post-quantum hybrid): the same
    // envelope around a different KEM, each under its own key and key id.
    let (suite, key_id) = match sealed["suite"].as_u64() {
        Some(env::SUITE) => (env::SUITE, envelope.key.key_id()),
        Some(env::SUITE_HYBRID) => match &envelope.hybrid {
            Some(h) => (env::SUITE_HYBRID, h.key_id()),
            None => return Err(SEALED_UNSUPPORTED),
        },
        _ => return Err(SEALED_UNSUPPORTED),
    };
    if sealed["key_id"].as_str() != Some(key_id.as_str()) {
        // The one failure a client can fix: fetch the new key and seal again.
        return Err(SEALED_KEY_CHANGED);
    }
    let model = payload["model"].as_str().unwrap_or_default();
    let stream = payload["stream"].as_bool().unwrap_or(false);
    let enc = sealed["enc"]
        .as_str()
        .and_then(env::unb64)
        .ok_or(SEALED_REFUSED)?;
    let ct = sealed["ct"]
        .as_str()
        .and_then(env::unb64)
        .ok_or(SEALED_REFUSED)?;
    let ts = sealed["ts"].as_u64().ok_or(SEALED_REFUSED)?;
    let aad = env::inference_aad(kind, model, stream, ts);
    let opened = match (suite, &envelope.hybrid) {
        (env::SUITE_HYBRID, Some(h)) => h.open(
            &envelope.node_pubkey_hex,
            env::LANE_INFERENCE,
            &enc,
            &ct,
            &aad,
        ),
        _ => envelope.key.open(
            &envelope.node_pubkey_hex,
            env::LANE_INFERENCE,
            &enc,
            &ct,
            &aad,
        ),
    };
    let (plaintext, sealer) = opened.map_err(|_| SEALED_REFUSED)?;
    // AFTER it authenticated, so only a genuine request can occupy a slot in
    // the replay memory, and BEFORE anything runs: see ReplayGuard for why a
    // second run of the same request must never produce a second answer.
    if !replay.admit(&enc, ts, now) {
        return Err(SEALED_REFUSED);
    }
    let inner: Value = serde_json::from_slice(&plaintext).map_err(|_| SEALED_REFUSED)?;
    if !inner.is_object()
        || inner["model"].as_str() != Some(model)
        || inner["stream"].as_bool().unwrap_or(false) != stream
    {
        return Err(SEALED_REFUSED);
    }
    Ok((inner, sealer))
}

/// One replay memory per PROCESS, not per connection: a relay must not be able
/// to reset it by dropping the socket.
fn replay_guard() -> &'static std::sync::Mutex<crate::envelope::ReplayGuard> {
    static GUARD: std::sync::OnceLock<std::sync::Mutex<crate::envelope::ReplayGuard>> =
        std::sync::OnceLock::new();
    GUARD.get_or_init(|| {
        std::sync::Mutex::new(crate::envelope::ReplayGuard::new(crate::identity::now_s()))
    })
}

/// Seal what a job is about to send, when the job was sealed.
///
/// Chunks and the final result carry content. So can an error: an upstream
/// engine's message may quote the prompt back. All three are sealed; the
/// clear `message` of a sealed error is a fixed string.
fn seal_job_frame(sealer: &mut crate::envelope::ResponseSealer, mut msg: Value) -> Value {
    match msg["type"].as_str() {
        Some(kind @ ("chunk" | "done")) => {
            let data = serde_json::to_vec(&msg["data"]).unwrap_or_default();
            msg["data"] = json!({ "sealed": sealer.seal(kind, &data) });
        }
        Some("error") => {
            let detail = msg["message"]
                .as_str()
                .unwrap_or_default()
                .as_bytes()
                .to_vec();
            msg["sealed"] = sealer.seal("error", &detail);
            msg["message"] = json!("the provider reported an error (sealed)");
        }
        _ => {}
    }
    msg
}

/// Machine code for an upstream HTTP failure (never its message, which can
/// echo the prompt), for a host's [`crate::host::JobObserver`].
fn upstream_error_code(status: u16) -> &'static str {
    match status {
        429 => "rate_limited",
        400..=499 => "upstream_4xx",
        500..=599 => "upstream_5xx",
        _ => "upstream_error",
    }
}

/// Machine code for a request that never got an HTTP answer.
fn transport_error_code(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "timeout"
    } else {
        "upstream_unreachable"
    }
}

async fn run_job(
    sink: Arc<Mutex<WsSink>>,
    client: reqwest::Client,
    upstreams: JobUpstreams,
    frame: Value,
    job: Arc<crate::host::ObservedJob>,
) {
    let job_id = frame["id"].as_str().unwrap_or_default().to_string();
    let kind = frame["kind"].as_str().unwrap_or_default();
    let mut payload = frame["payload"].clone();
    // Protocol v5: a sealed job. The gateway forwarded a ciphertext it cannot
    // read; from here on `payload` is the request the CONSUMER wrote, and
    // everything this job sends back goes through the sealer.
    let sealer: Arc<std::sync::Mutex<Option<crate::envelope::ResponseSealer>>> =
        Arc::new(std::sync::Mutex::new(None));
    if payload.get("sealed").is_some() {
        let opened = open_sealed_job(
            upstreams.envelope.as_deref(),
            kind,
            &payload,
            crate::identity::now_s(),
            &mut replay_guard().lock().expect("replay guard lock"),
        );
        match opened {
            Ok((inner, s)) => {
                payload = inner;
                *sealer.lock().expect("sealer lock") = Some(s);
            }
            Err(code) => {
                crate::status::count_job_error();
                job.with(|o| o.error(code));
                let _ = sink
                    .lock()
                    .await
                    .send(Message::Text(
                        json!({"type": "error", "id": job_id, "message": code}).to_string(),
                    ))
                    .await;
                return;
            }
        }
    }
    // Per-model routing: models the discovery tagged "colibri" go to the
    // colibri gateway; everything else takes the unchanged primary path.
    let requested_model = payload
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let is_colibri = upstreams.engines.get(&requested_model).map(String::as_str) == Some("colibri");

    let send = move |sink: Arc<Mutex<WsSink>>, msg: Value| {
        let sealer = sealer.clone();
        async move {
            if msg["type"] == "error" {
                crate::status::count_job_error();
            }
            // The one place every frame of this job leaves through, so the
            // one place a sealed job's output is sealed. Nothing below can
            // forget to.
            let msg = match sealer.lock().expect("sealer lock").as_mut() {
                Some(s) => seal_job_frame(s, msg),
                None => msg,
            };
            let _ = sink.lock().await.send(Message::Text(msg.to_string())).await;
        }
    };

    if is_colibri && kind != "chat" {
        // Colibri serves chat/completions only. Failing here with a clear
        // message beats forwarding into a 404 whose text names a path the
        // consumer never called.
        job.with(|o| o.error("unsupported_kind"));
        send(
            sink,
            json!({"type": "error", "id": job_id, "message": format!(
                "model '{requested_model}' is served by colibri, which does not provide embeddings"
            )}),
        )
        .await;
        return;
    }

    // `think` present => this job must go through the native endpoint, which
    // is the only place the flag actually takes effect. Ollama-only: colibri
    // has no native endpoint and no hidden reasoning channel to suppress.
    let think = payload.get("think").and_then(Value::as_bool);
    let openai_only = is_colibri || upstreams.primary_openai_only;
    let native_think = kind == "chat" && think.is_some() && !openai_only;
    let path = if kind != "chat" {
        "/v1/embeddings"
    } else if native_think {
        "/api/chat"
    } else {
        "/v1/chat/completions"
    };
    let payload = if native_think {
        openai_to_native_chat(&payload, think.unwrap_or(false))
    } else {
        payload
    };
    // keep_alive/num_ctx are Ollama residency knobs; colibri manages its own
    // expert cache and must not receive fields it never defined.
    let mut payload = if openai_only {
        payload
    } else {
        keep_peer_model_warm(payload, path)
    };
    if openai_only {
        if let Some(obj) = payload.as_object_mut() {
            obj.remove("think");
        }
    }
    let model = payload
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let streaming = kind == "chat"
        && payload
            .get("stream")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    job.with(|o| o.request(&payload, streaming));

    let base = if is_colibri {
        upstreams.colibri_base.clone()
    } else {
        upstreams.ollama_base.clone()
    };
    let with_auth = |req: reqwest::RequestBuilder| {
        if is_colibri && !upstreams.colibri_api_key.is_empty() {
            req.bearer_auth(&upstreams.colibri_api_key)
        } else {
            req
        }
    };

    if streaming {
        let resp = with_auth(client.post(format!("{base}{path}")).json(&payload))
            .send()
            .await;
        match resp {
            Ok(resp) if resp.status().is_success() => {
                job.with(|o| o.http_status(resp.status().as_u16()));
                let mut stream = resp.bytes_stream();
                let mut buf = String::new();
                while let Some(chunk) = stream.next().await {
                    let Ok(chunk) = chunk else {
                        job.with(|o| o.error("stream_interrupted"));
                        break;
                    };
                    buf.push_str(&String::from_utf8_lossy(&chunk));
                    while let Some(nl) = buf.find('\n') {
                        let line = buf[..nl].trim().to_string();
                        buf.drain(..=nl);
                        if native_think {
                            // Native /api/chat streams bare NDJSON objects,
                            // not SSE — translate each into the OpenAI chunk
                            // shape the gateway and consumers already parse.
                            if line.is_empty() {
                                continue;
                            }
                            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                                job.with(|o| o.native_line(&v));
                                let out = native_line_to_openai_chunk(&v, &model);
                                send(
                                    sink.clone(),
                                    json!({"type": "chunk", "id": job_id, "data": out}),
                                )
                                .await;
                            }
                            continue;
                        }
                        let Some(data) = line.strip_prefix("data: ") else {
                            continue;
                        };
                        if data == "[DONE]" {
                            break;
                        }
                        if let Ok(v) = serde_json::from_str::<Value>(data) {
                            job.with(|o| o.openai_chunk(&v));
                            send(
                                sink.clone(),
                                json!({"type": "chunk", "id": job_id, "data": v}),
                            )
                            .await;
                        }
                    }
                }
                send(
                    sink.clone(),
                    json!({"type": "done", "id": job_id, "data": null}),
                )
                .await;
            }
            Ok(resp) => {
                let code = resp.status().as_u16();
                job.with(|o| {
                    o.http_status(code);
                    o.error(upstream_error_code(code));
                });
                let msg = resp.text().await.unwrap_or_default();
                send(sink, json!({"type": "error", "id": job_id, "message": msg})).await;
            }
            Err(e) => {
                job.with(|o| o.error(transport_error_code(&e)));
                send(
                    sink,
                    json!({"type": "error", "id": job_id, "message": e.to_string()}),
                )
                .await;
            }
        }
    } else {
        match with_auth(client.post(format!("{base}{path}")).json(&payload))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                let code = resp.status().as_u16();
                let data: Value = resp.json().await.unwrap_or(Value::Null);
                // The engine's own reply, before any reshaping: its counts.
                job.with(|o| {
                    o.http_status(code);
                    o.reply(&data);
                });
                // Non-streamed native reply -> OpenAI completion shape, so a
                // think-carrying job is indistinguishable from any other on
                // the wire. `thinking` -> `reasoning`, same mapping as the
                // streaming path above.
                let data = if native_think {
                    let msg = data.get("message");
                    let content = msg
                        .and_then(|m| m.get("content"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let thinking = msg
                        .and_then(|m| m.get("thinking"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let mut out_msg = serde_json::Map::new();
                    out_msg.insert("role".into(), json!("assistant"));
                    out_msg.insert("content".into(), json!(content));
                    if !thinking.is_empty() {
                        out_msg.insert("reasoning".into(), json!(thinking));
                    }
                    json!({
                        "id": "chatcmpl-fabric",
                        "object": "chat.completion",
                        "model": model,
                        "choices": [{
                            "index": 0,
                            "message": Value::Object(out_msg),
                            "finish_reason": "stop",
                        }],
                    })
                } else {
                    data
                };
                send(sink, json!({"type": "done", "id": job_id, "data": data})).await;
            }
            Ok(resp) => {
                let code = resp.status().as_u16();
                job.with(|o| {
                    o.http_status(code);
                    o.error(upstream_error_code(code));
                });
                let msg = resp.text().await.unwrap_or_default();
                send(sink, json!({"type": "error", "id": job_id, "message": msg})).await;
            }
            Err(e) => {
                job.with(|o| o.error(transport_error_code(&e)));
                send(
                    sink,
                    json!({"type": "error", "id": job_id, "message": e.to_string()}),
                )
                .await;
            }
        }
    }
}

async fn session(
    client: &reqwest::Client,
    cfg: &WorkerConfig,
    stop: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    let creds = credentials(client, cfg).await?;
    let store = vectors_store(cfg);
    // No models advertised = no inference jobs scheduled here. That is the
    // OFF state of the "Share GPU inference" switch, not an error — the
    // worker may be connected purely to lend CPU/RAM or run sessions.
    // `serving()` is the switch AND the dashboard's live pause: a paused node
    // stays connected, keeps its hosted sessions and its place in the
    // registry, and advertises nothing.
    let (models, engines, primary_base, primary_openai_only) = if serving(cfg) {
        // Bounded: this runs before the dial, with the 10-minute inference
        // client. A local engine that accepts the connection and then says
        // nothing (still loading, or wedged) must cost a model list, not the
        // connection to the fabric.
        match tokio::time::timeout(UPSTREAM_DISCOVERY_TIMEOUT, discover_upstreams(client, cfg))
            .await
        {
            Ok(d) => (d.models, d.engines, d.primary_base, d.primary_openai_only),
            Err(_) => {
                log(format!(
                    "local engines did not answer within {} s; connecting without models                      (they are read again when the worker next connects)",
                    UPSTREAM_DISCOVERY_TIMEOUT.as_secs()
                ));
                (
                    Vec::new(),
                    std::collections::HashMap::new(),
                    cfg.ollama_base.clone(),
                    false,
                )
            }
        }
    } else {
        (
            Vec::new(),
            std::collections::HashMap::new(),
            cfg.ollama_base.clone(),
            false,
        )
    };
    // For this connection the primary upstream is the one discovery chose
    // (another loopback family, or the built-in engine): jobs, telemetry and
    // the model refresh all go there.
    let effective;
    let cfg = if primary_base != cfg.ollama_base {
        let mut c = cfg.clone();
        c.ollama_base = primary_base;
        effective = c;
        &effective
    } else {
        cfg
    };
    if models.is_empty() && serving(cfg) {
        // Informational, not an error: the owner of a Windows PC read the
        // old wording ("jobs will be refused by scheduler") as the reason
        // the node did not work, while it was serving serverless apps.
        log(no_models_line(cfg));
    }
    // The context window each model is SERVED with, where the engine says
    // (vLLM's max_model_len), so the fabric and its consumers can budget
    // prompts for it. Older gateways ignore the key.
    let contexts = if serving(cfg) && primary_openai_only {
        match client
            .get(format!("{}/v1/models", cfg.ollama_base))
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => r
                .json::<Value>()
                .await
                .map(|b| crate::vllm_managed::contexts_from_models(&b))
                .unwrap_or_default(),
            _ => std::collections::HashMap::new(),
        }
    } else {
        std::collections::HashMap::new()
    };

    // Probed BEFORE the hello so this node never announces container
    // capability it cannot honour. Safe to block here — nothing is connected
    // yet, so there is no read loop to stall.
    let docker_live = docker_can_host().await;
    let runtimes_live = if docker_live {
        docker_runtimes().await
    } else {
        vec!["container".to_string()]
    };
    set_node_label(&creds.node_id).await;
    if docker_live {
        // Containers a killed predecessor of this node left holding the GPU.
        sweep_orphans(&sessions_cell().clone()).await;
    }
    let (disk_live, images_live, inventory_err) = sample_inventory().await;
    if let Some(e) = &inventory_err {
        log(format!("inventory unavailable at connect: {e}"));
    }

    let ws_url = format!(
        "{}/fabric/connect",
        cfg.gateway_url.replacen("http", "ws", 1)
    );
    crate::status::set_link(crate::status::Link::Connecting, ws_url.clone());
    // Explicit frame limits rather than tungstenite's defaults (64 MiB
    // message, 16 MiB frame): the gateway enforces 16 MiB, and a node that
    // would accept more only discovers the mismatch when a large payload
    // closes the socket mid-session.
    // rustls via tungstenite: the process provider (aws-lc-rs, X25519MLKEM768 first).
    crate::tls::install_default_provider();
    let (ws, _) = connect_async_with_config(&ws_url, Some(gateway_ws_config()), false)
        .await
        .map_err(|e| e.to_string())?;
    let (write, mut read) = ws.split();
    let sink = Arc::new(Mutex::new(write));
    // Inference jobs in flight on this connection, by gateway job id, so a
    // `cancel` frame can abort one (v3.8).
    let inflight: Arc<
        std::sync::Mutex<std::collections::HashMap<String, tokio::task::AbortHandle>>,
    > = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    // Register as THE live connection, so frames from session tasks born on
    // an earlier one still reach the gateway (see current_sink_cell).
    *current_sink_cell().write().await = Some(sink.clone());

    // Protocol v3.7: the node's identity key signs the hello, so a gateway
    // can tell this node from a copy of its token. Older gateways ignore the
    // three keys; a v3.7 gateway that has bound this key refuses a hello
    // without them.
    let identity_fields = creds
        .key()
        .map(|k| k.hello_fields(&creds.node_id, crate::identity::now_s()))
        .unwrap_or(Value::Null);
    // Protocol v5: this node's encryption key, attested by its identity key.
    // Only a node WITH an identity key offers the envelope: an encryption key
    // nobody vouches for is one a relay could substitute.
    let node_envelope: Option<Arc<NodeEnvelope>> = match creds.key() {
        Some(identity) => {
            load_or_create_envelope_key(&cfg.creds_path)
                .await
                .map(|(key, hybrid)| {
                    Arc::new(NodeEnvelope {
                        key,
                        hybrid,
                        node_pubkey_hex: identity.public_hex(),
                    })
                })
        }
        None => None,
    };
    let envelope_attestation = match (&node_envelope, creds.key()) {
        (Some(e), Some(identity)) => e.key.attestation(&identity, crate::identity::now_s()),
        _ => Value::Null,
    };
    // Protocol v5.1: the post-quantum hybrid key (suite 2, X-Wing) BESIDE the
    // suite 1 attestation, never instead of it: a gateway or consumer that
    // predates it reads `envelope` as before and ignores this key.
    let envelope_pq_attestation = match (&node_envelope, creds.key()) {
        (Some(e), Some(identity)) => e
            .hybrid
            .as_ref()
            .map(|h| h.attestation(&identity, crate::identity::now_s()))
            .unwrap_or(Value::Null),
        _ => Value::Null,
    };
    let gpu_facts = gpu_info(cfg.accel(), cfg.max_shared_vram_mb).await;
    let gpu_count = gpu_facts
        .get("gpu_count")
        .and_then(Value::as_u64)
        .unwrap_or(if cfg.accel() == crate::gpu::Backend::Cpu {
            0
        } else {
            1
        }) as usize;
    crate::host::with(|h| h.hardware(&gpu_facts, Some(&cpu_info())));
    let hello = json!({
        "type": "hello",
        "node_id": creds.node_id,
        "token": creds.token,
        "pubkey": identity_fields.get("pubkey").cloned().unwrap_or(Value::Null),
        "ts": identity_fields.get("ts").cloned().unwrap_or(Value::Null),
        "sig": identity_fields.get("sig").cloned().unwrap_or(Value::Null),
        "models": models,
        // Per-model upstream overrides ({model: "colibri"}, protocol v2.5).
        // Empty for single-upstream nodes; older gateways ignore the key.
        "engines": engines,
        "contexts": contexts,
        "gpu": gpu_facts,
        // Every accelerator and the parallel-job cap (v3.8). Older gateways
        // ignore the three keys.
        "gpus": gpu_facts.get("gpus").cloned().unwrap_or(Value::Array(Vec::new())),
        "gpu_count": gpu_count,
        "inference_slots": inference_slots(cfg, gpu_count),
        "workloads": workload_capability(
            cfg, docker_live, disk_live, &images_live, inventory_err.as_deref(), &runtimes_live,
        ),
        // Which build is this? Compiled in, so it cannot disagree with what
        // was installed. Costs one field and removes a whole class of
        // guesswork: "does this peer speak protocol v2.2 yet?" was answered
        // for weeks by inferring it from which frames the node failed to
        // answer — an inference that was wrong at least once, because the
        // peer had been rebuilt since the last observation.
        "version": cfg.client_version.as_deref().unwrap_or_else(|| crate::version_string()),
        // Which WORKER is behind that version, which `version` cannot say
        // once an embedder overrides it: the desktop app reports its own
        // release (0.1.10+sha) and is built against whatever kmplify-node
        // checkout its builder had. Two installs reporting an identical
        // `version` can therefore contain different protocol support, which
        // is the exact ambiguity `version` was added to remove. Sent as its
        // own field rather than folded into `version` because the gateway
        // truncates that one to 32 chars; older gateways ignore this key.
        "worker_version": crate::version_string(),
        // Node-link protocol level. 4 = this node paces each relayed stream
        // by the credit the gateway grants (src/flow.rs), streams every large
        // response instead of buffering it, and announces kept sessions. A
        // gateway only sends `credit` frames to a node that says so.
        "protocol": 4,
        // v5: the key consumers may seal requests to, signed by the identity
        // key above. Null when this node has no identity key.
        "envelope": envelope_attestation,
        "envelope_pq": envelope_pq_attestation,
        // Highest signed catalog this node holds, 0 when it trusts no
        // publisher (src/catalog.rs). Lets an operator see which nodes have
        // picked up a new catalog without asking them.
        "catalog_version": crate::catalog::version(),
        // Bulk payload frames may be sent to this node as WebSocket binary
        // messages (src/wire.rs). The JSON forms stay valid.
        "binary_frames": true,
        // Which SYSTEM this build runs on, from the compiler, not probed at
        // runtime: "macos"/"linux"/"windows" and "aarch64"/"x86_64". The
        // gateway keeps these per node for an anonymous install count by
        // platform; they name a hardware class, never a machine. Older
        // gateways ignore the keys.
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "country": cfg.country,
        // Admission mode (v2.4). Absent/unknown reads as "auto" on the
        // gateway, so older gateways and workers stay compatible both ways.
        "approval": cfg.approval_mode,
        // Protocol v3.0 lanes. Null when not offered; pre-v3 gateways ignore
        // the keys, v3 gateways read them as capability blocks.
        "functions": cfg.functions.capability(),
        "vectors": store.capability().await,
        // Collections replicated here, so the gateway can tell this node to
        // drop any it no longer knows (same reconciliation as sessions).
        "collections": store.collection_ids().await,
        // Sessions still running here from before this connection (v4). The
        // gateway keeps the ones it knows and answers `workload_stop` for the
        // rest; without this list it must assume every session died with
        // the link. Older gateways ignore the key.
        "sessions": announced_sessions(&hosted_sessions().await),
        // What this machine actually IS (v2.4): real CPU model, cores and
        // total RAM. Independent of cpu_share, which says only what was
        // volunteered — a GPU peer still has a CPU worth naming.
        "cpu": cpu_info(),
        // Listed in the marketplace's Compute category only when the
        // operator said so (v5.1); older gateways ignore the field.
        "marketplace": cfg.marketplace,
        // Provider terms for document content (protocol v5.3): version and
        // time accepted, or null. Older gateways ignore the key.
        "document_terms": crate::provider_terms::hello_block(cfg.creds_path.parent()),
        // The signed-in operator session an embedder reported (v5.5), or
        // null. Only a public id and its expiry, never a token.
        "operator_session": crate::operator_session::fact(
            creds.key().as_ref(),
            &creds.node_id,
            crate::identity::now_s(),
        )
        .unwrap_or(Value::Null),
        // General CPU/RAM lending (v2.3): threads bounded by the operator's
        // ceiling, RAM the machine's total. Absent entirely when the
        // operator has not opted in — pre-v2.3 gateways ignore the field.
        "cpu_share": if cfg.share_cpu {
            json!({
                "threads": cfg
                    .max_shared_cpus
                    .unwrap_or_else(|| (host_cpus() / 2.0).max(1.0)),
                "ram_mb": match cfg.max_shared_ram_mb {
                    Some(cap) if cap > 0 => host_ram_mb().min(cap),
                    _ => host_ram_mb(),
                },
            })
        } else {
            Value::Null
        },
    });
    // Trusted node baseline (protocol v5.5): this machine's own security
    // check, signed by the identity key. Left OUT, not null, until the first
    // check has finished: `"security": null` withdraws the block the gateway
    // kept, and a reconnect must not do that. The next pong carries it.
    // Older gateways ignore the key.
    let mut hello = hello;
    if let Some(r) = crate::security::latest() {
        hello["security"] = r.fact(creds.key().as_ref(), &creds.node_id);
    }
    sink.lock()
        .await
        .send(Message::Text(hello.to_string()))
        .await
        .map_err(|e| e.to_string())?;

    let welcome = tokio::time::timeout(HELLO_TIMEOUT, read.next())
        .await
        .map_err(|_| "gateway did not respond to hello".to_string())?
        .ok_or("connection closed during handshake")?
        .map_err(|e| e.to_string())?;
    // The gateway closes with 4001 when `check_token` fails, so a rejected
    // identity arrives as a Close frame rather than a message. Flagged
    // distinctly (`AUTH_REJECTED`) so `run` can re-register instead of
    // retrying the same refused credential every 30s forever — the state an
    // install lands in when its gateway changed, or that gateway lost its
    // registry.
    if let Message::Close(frame) = &welcome {
        if frame.as_ref().map(|f| u16::from(f.code)) == Some(4001) {
            return Err(AUTH_REJECTED.to_string());
        }
    }
    let welcome: Value = serde_json::from_str(&welcome.to_string()).map_err(|e| e.to_string())?;
    if welcome["type"] != "welcome" {
        return Err(format!("gateway refused: {welcome}"));
    }
    // The gateway accepted this identity. `run` reads this to know the
    // connection was a real one (see healed_since_connect there).
    WELCOMED.store(true, std::sync::atomic::Ordering::Release);
    // The link is back inside the grace window: the sessions announced in
    // the hello stay, and the deadline that would have removed them is off.
    disarm_grace_reaper();
    // v4 gateways name a per-stream window; older ones do not, and then
    // nothing is paced. Also ends every stream of the previous connection.
    crate::flow::connected(crate::flow::window_from_welcome(&welcome));
    crate::wire::set_peer_reads_binary(welcome["binary_frames"].as_bool().unwrap_or(false));
    // The signed workload catalog (src/catalog.rs). Only a node whose owner
    // named a publisher to trust looks at it at all; then it is fetched when
    // the gateway advertises something newer than what is held. Off the
    // session loop: a slow or absent catalog must not delay serving.
    {
        let offered = welcome["catalog_version"].as_u64().unwrap_or(0);
        let trusted = trusted_publishers();
        if !trusted.is_empty() && offered > crate::catalog::version() {
            let client = client.clone();
            let gateway_url = cfg.gateway_url.clone();
            let node_dir = cfg
                .creds_path
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_default();
            tokio::spawn(async move {
                match fetch_catalog(&client, &gateway_url, &node_dir, &trusted).await {
                    Ok(msg) => log(msg),
                    Err(e) => log(format!("signed catalog not adopted: {e}")),
                }
            });
        }
    }
    crate::status::set_link(crate::status::Link::Online, String::new());
    crate::status::set_models(&models, &engines);
    log(format!(
        "connected to {} — sharing {} model(s), sessions: {}",
        cfg.gateway_url,
        models.len(),
        if cfg.workload_templates.is_empty() {
            "off".to_string()
        } else {
            cfg.workload_templates.join(",")
        },
    ));

    // Off the session loop: reconcile the gateway's invitation list with
    // the local mirror, re-asserting it when the gateway has forgotten this
    // node's invitations (registry loss) — that is what lets a consumer's
    // stored invitation UUID reconnect automatically once this provider is
    // back online.
    {
        let client = client.clone();
        let gateway_url = cfg.gateway_url.clone();
        let creds_path = cfg.creds_path.clone();
        let creds = creds.clone();
        tokio::spawn(async move {
            if let Err(e) = sync_invitations(&client, &gateway_url, &creds_path, &creds).await {
                log(format!("invitation mirror sync failed: {e}"));
            }
        });
    }

    // Process-global on purpose — a fresh map per connection partitioned the
    // session state across reconnects (see sessions_cell for the fallout).
    let sessions: Sessions = sessions_cell().clone();
    let stopped: Stopped = stopped_cell().clone();
    // Per-connection: a dropped gateway link invalidates every relayed
    // socket, so these die with it rather than outliving the connection that
    // owns their ws_ids.
    // Parsed once per connection, not once per pong.
    let receipt_key = creds.key();
    let relays: RelaySockets = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let telemetry: Arc<Mutex<Telemetry>> = Arc::new(Mutex::new(Telemetry {
        docker_ok: docker_live,
        ..Default::default()
    }));
    // What the gateway currently believes about this node's session capability.
    let mut advertised_docker = docker_live;
    // The inventory the gateway last heard about, so a change re-advertises.
    // Capability updates used to fire ONLY on a Docker up/down flip, which
    // froze `images` and `disk_used_mb` at hello time for the whole
    // connection: the scheduler kept waiving the disk clause for an image
    // deleted an hour earlier and sized the disk grant against boot-time
    // usage — observed as a session scheduled onto this node to re-pull a
    // 28.5 GB image the fit check should have refused for disk. Disk churns
    // by small amounts every sample, so it re-advertises on ≥1 GB movement
    // rather than every wiggle; the image list re-advertises on any change.
    let mut advertised_images: Vec<String> = Vec::new();
    let mut advertised_disk_gb: Option<u64> = None;
    // Telemetry gets its OWN client with a short timeout. The shared one is
    // built for long generations (600s), and reusing it here meant a wedged
    // Ollama left a 600-second task outstanding for every 10-second ping.
    let probe_client = crate::tls::http_client()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap_or_else(|_| client.clone());
    // Prime the cache so the first pong already carries real numbers rather
    // than an empty sample.
    {
        let telemetry = telemetry.clone();
        let client = probe_client.clone();
        let base = cfg.ollama_base.clone();
        let accel = cfg.accel();
        tokio::spawn(async move {
            let used = crate::gpu::used_mb(accel).await;
            let used_all = crate::gpu::used_mb_all(accel).await;
            let resident = loaded_models(&client, &base).await;
            let names = local_models(&client, &base).await;
            let (disk, imgs, err) = sample_inventory().await;
            let mut t = telemetry.lock().await;
            t.inventory_error = err;
            t.gpu_used_mb = used;
            t.gpus_used_mb = used_all;
            t.loaded_models = resident;
            t.disk_used_mb = disk;
            t.images = imgs;
            if !names.is_empty() {
                t.models = names;
            }
        });
    }
    let mut current_models = models;
    let mut current_engines = engines;
    // The owner's own stop button. Subscribed here rather than globally so a
    // reconnect gets a fresh receiver and cannot replay stale commands.
    let mut control_rx = control().subscribe();
    // Refreshed by EVERY inbound frame (the gateway's 10s pings included, as
    // pre-parse traffic below). When the deadline fires the link is presumed
    // dead and the session ends, handing control back to run()'s reconnect
    // loop — see GATEWAY_SILENCE_TIMEOUT for why read.next() alone can hang
    // forever on a proxied socket.
    let mut last_rx = tokio::time::Instant::now();
    // Dies with this connection: a sampler that outlived it would report a
    // second time through the next connection (send_frame falls back to the
    // current sink).
    let _usage_task = AbortOnDrop(tokio::spawn(usage_sampler(sink.clone(), sessions.clone())));
    let result = loop {
        tokio::select! {
            ctl = control_rx.recv() => {
                match ctl {
                    Ok(frame) if frame["type"] == "workload_stop" => {
                        let session_id = frame["session"].as_str().unwrap_or_default().to_string();
                        log(format!("session {session_id} stopped by this machine's owner"));
                        tokio::spawn(stop_workload(
                            sink.clone(),
                            sessions.clone(),
                            stopped.clone(),
                            session_id,
                            cfg.clone(),
                        ));
                    }
                    Ok(frame) if frame["type"] == "node_pause" => {
                        crate::status::set_paused(true);
                        log("paused by this machine's owner — withdrawing models");
                        // Withdrawn EXPLICITLY rather than left to the next
                        // refresh: that path only sends a non-empty list (see
                        // the ping branch), so without this the gateway would
                        // keep scheduling against the last list it was told.
                        current_models = Vec::new();
                        current_engines = std::collections::HashMap::new();
                        crate::status::set_models(&[], &current_engines);
                        if let Err(e) = sink.lock().await.send(Message::Text(
                            json!({"type": "models", "models": [], "engines": {}}).to_string()
                        )).await {
                            break Err(e.to_string());
                        }
                    }
                    Ok(frame) if frame["type"] == "node_resume" => {
                        crate::status::set_paused(false);
                        log("resumed by this machine's owner");
                        // Left empty on purpose: the next ping recomputes the
                        // list, sees it differs from "nothing", and sends it.
                    }
                    Ok(frame) if frame["type"] == "node_reload" => {
                        // Almost everything the sharing settings control is
                        // declared in the HELLO frame — ceilings, templates,
                        // country, admission — so the only honest way to
                        // apply a change is to say hello again. run() re-reads
                        // the settings file before every session, so ending
                        // this one IS the reload.
                        log("sharing settings changed — reconnecting to re-advertise");
                        let _ = sink.lock().await.send(Message::Close(None)).await;
                        break Err(RECONNECT_REQUESTED.to_string());
                    }
                    Ok(frame) if frame["type"] == "node_reconnect" => {
                        log("reconnect requested by this machine's owner");
                        let _ = sink.lock().await.send(Message::Close(None)).await;
                        break Err(RECONNECT_REQUESTED.to_string());
                    }
                    // Lagged means the owner clicked faster than this loop
                    // drained; the sessions they wanted gone are still listed
                    // and still stoppable, so dropping the backlog is safe.
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {}
                }
            }
            _ = stop.changed() => {
                if *stop.borrow() {
                    // Send a real WS close frame so the gateway drops this
                    // node from the live registry immediately instead of
                    // waiting out the ping-timeout window.
                    let _ = sink.lock().await.send(Message::Close(None)).await;
                    break Ok(());
                }
            }
            _ = tokio::time::sleep_until(last_rx + GATEWAY_SILENCE_TIMEOUT) => {
                break Err(format!(
                    "gateway silent for {}s — link presumed dead",
                    GATEWAY_SILENCE_TIMEOUT.as_secs()
                ));
            }
            msg = read.next() => {
                last_rx = tokio::time::Instant::now();
                let Some(msg) = msg else { break Err("connection closed".into()) };
                let msg = match msg { Ok(m) => m, Err(e) => break Err(e.to_string()) };
                // v4 bulk frames: payload raw behind a fixed header, no JSON
                // and no base64 (src/wire.rs). Same effect as the JSON arms
                // `http_req_chunk` and `ws_send` further down.
                if let Message::Binary(raw) = &msg {
                    if let Some(f) = crate::wire::unpack(raw) {
                        match f.kind {
                            crate::wire::KIND_HTTP_REQ_CHUNK => {
                                crate::flow::upload_push(&f.stream_id, f.payload.to_vec());
                            }
                            crate::wire::KIND_WS_SEND => {
                                let out = if f.flags & crate::wire::FLAG_BINARY != 0 {
                                    Message::Binary(f.payload.to_vec())
                                } else {
                                    Message::Text(String::from_utf8_lossy(f.payload).into_owned())
                                };
                                let mut map = relays.lock().await;
                                if let Some(tx) = map.get(&f.stream_id) {
                                    if tx.send(out).is_err() {
                                        map.remove(&f.stream_id);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    continue;
                }
                // A close frame says WHY the gateway hung up, and the one
                // reason an operator can act on is 4003: another process
                // presented this node's identity and took the link over.
                // Reported as such rather than as a bare "connection closed"
                // followed by an endless reconnect duel.
                let text = match msg {
                    Message::Text(t) => t,
                    Message::Close(frame) => break Err(describe_close(frame.as_ref())),
                    _ => continue,
                };
                let Ok(frame) = serde_json::from_str::<Value>(&text) else { continue };
                match frame["type"].as_str() {
                    Some("ping") => {
                        // Answer FIRST, measure later. The pong used to be
                        // sent only after spawning nvidia-smi and calling
                        // Ollama's /api/ps, so the gateway's ping->pong
                        // round trip measured this machine's telemetry
                        // collection rather than the network: observed
                        // rtt jumped from ~50ms to ~380ms after the
                        // resident-model probe was added. That number also
                        // drives nearest-peer scheduling, so a provider with
                        // a slow nvidia-smi looked geographically distant.
                        //
                        // The pong now carries the PREVIOUS sample (at most
                        // one ping interval stale, which is well inside the
                        // gateway's own freshness window) and the refresh
                        // runs detached afterwards.
                        let vectors_used = if cfg.vectors.enabled {
                            Some(store.used_mb().await)
                        } else {
                            None
                        };
                        let pong = {
                            let t = telemetry.lock().await;
                            let mut p = json!({"type": "pong"});
                            if let Some(u) = vectors_used {
                                p["vectors_used_mb"] = json!(u);
                            }
                            if let Some(used) = t.gpu_used_mb {
                                p["gpu_used_mb"] = json!(used);
                            }
                            if !t.gpus_used_mb.is_empty() {
                                p["gpus_used_mb"] = json!(t.gpus_used_mb);
                            }
                            // ALWAYS sent, empty included. The empty list is
                            // the news "nothing is resident anymore" — it was
                            // skipped here, so the gateway (which treats an
                            // absent key as "older worker, keep the last
                            // value") kept advertising models long after they
                            // unloaded: consumers saw a frozen "Resident on
                            // peer GPUs" list with entries stuck at
                            // "expiring now" forever.
                            p["loaded_models"] = json!(t.loaded_models);
                            // v4.1: this node's own signed word on how long
                            // each session has run here, so a compute
                            // attestation rests on two signatures and not
                            // only the gateway's. Absent key = older gateway
                            // semantics: a gateway that does not know the
                            // field ignores it.
                            let receipts = work_receipts(
                                receipt_key.as_ref(),
                                &creds.node_id,
                                &hosted_sessions().await,
                                chrono_now_secs(),
                            );
                            if !receipts.is_empty() {
                                p["receipts"] = json!(receipts);
                            }
                            // v5.5: the latest baseline check and operator
                            // session, signed, on every pong, so a gateway
                            // that restarted or a check that finished after
                            // the hello is current within one ping.
                            if let Some(r) = crate::security::latest() {
                                p["security"] = r.fact(receipt_key.as_ref(), &creds.node_id);
                            }
                            if let Some(s) = crate::operator_session::fact(
                                receipt_key.as_ref(),
                                &creds.node_id,
                                crate::identity::now_s(),
                            ) {
                                p["operator_session"] = s;
                            }
                            // Live CPU/RAM, so a CPU peer is as current as a
                            // GPU one (which has had vram_used_mb all along).
                            // Read from the background sampler — a snapshot,
                            // never a blocking probe, so this cannot delay
                            // the pong the way the old telemetry did.
                            let c = crate::hostcpu::snapshot();
                            if c.sampled {
                                p["cpu_percent"] = json!(c.percent);
                            }
                            if c.ram_total_mb > 0 {
                                p["ram_used_mb"] = json!(c.ram_used_mb);
                            }
                            p
                        };
                        if let Err(e) = sink.lock().await.send(Message::Text(pong.to_string())).await {
                            break Err(e.to_string());
                        }
                        // Detached so a slow nvidia-smi or a wedged Ollama
                        // can never stall the read loop that also carries
                        // job and session traffic.
                        {
                            let telemetry = telemetry.clone();
                            let client = probe_client.clone();
                            let base = cfg.ollama_base.clone();
                            let accel = cfg.accel();
                            tokio::spawn(async move {
                                let used = crate::gpu::used_mb(accel).await;
                                let used_all = crate::gpu::used_mb_all(accel).await;
                                let resident = loaded_models(&client, &base).await;
                                let names = local_models(&client, &base).await;
                                let dok = docker_can_host().await;
                                // Disk and image inventory change slowly and
                                // cost far more to read, so they ride a slow
                                // tick instead of every ping.
                                let due = {
                                    let mut t = telemetry.lock().await;
                                    t.slow_tick = t.slow_tick.wrapping_add(1);
                                    t.slow_tick % SLOW_SAMPLE_EVERY == 0
                                };
                                let heavy = if due { Some(sample_inventory().await) } else { None };
                                let mut t = telemetry.lock().await;
                                t.docker_ok = dok;
                                if let Some((disk, imgs, err)) = heavy {
                                    if disk.is_some() { t.disk_used_mb = disk; }
                                    if !imgs.is_empty() { t.images = imgs; }
                                    // Logged only when it CHANGES: a broken
                                    // docker would otherwise write the same
                                    // line into the provider's log forever.
                                    if err != t.inventory_error {
                                        if let Some(e) = &err {
                                            log(format!("inventory unavailable: {e}"));
                                        } else {
                                            log("inventory readable again");
                                        }
                                    }
                                    t.inventory_error = err;
                                }
                                t.gpu_used_mb = used;
                                t.gpus_used_mb = used_all;
                                t.loaded_models = resident;
                                if !names.is_empty() {
                                    t.models = names;
                                }
                            });
                        }
                        // Read from the SAME cache the pong used. This call
                        // used to be `local_models(...).await` right here,
                        // and it is the reason a peer vanished mid-session:
                        // the shared client's timeout is 600s, so when heavy
                        // disk I/O (a container bootstrapping) made Ollama
                        // slow to answer /api/tags, the read loop blocked on
                        // it, no pong went out, and the gateway reaped the
                        // node after 25s. Every live session then died with
                        // "provider node disconnected". Same class of bug as
                        // the RTT one — telemetry moved off this path, this
                        // one was left behind.
                        // Docker can die (or come back) long after the hello.
                        // Re-advertise from the cache so the scheduler stops
                        // sending sessions to a node that can no longer run
                        // them — and starts again when it can.
                        let docker_now = telemetry.lock().await.docker_ok;
                        let snapshot = {
                            let t = telemetry.lock().await;
                            (t.disk_used_mb, t.images.clone(), t.inventory_error.clone())
                        };
                        let disk_gb_now = snapshot.0.map(|mb| mb / 1024);
                        let docker_flipped = docker_now != advertised_docker;
                        let inventory_moved = snapshot.1 != advertised_images
                            || disk_gb_now != advertised_disk_gb;
                        if docker_flipped {
                            log(format!(
                                "docker {} — {} container sessions",
                                if docker_now { "is back" } else { "is unreachable" },
                                if docker_now { "re-advertising" } else { "withdrawing" },
                            ));
                        }
                        if docker_flipped || inventory_moved {
                            advertised_docker = docker_now;
                            advertised_images = snapshot.1.clone();
                            advertised_disk_gb = disk_gb_now;
                            let frame = json!({
                                "type": "workloads",
                                "workloads": workload_capability(
                                    cfg, docker_now, snapshot.0, &snapshot.1,
                                    snapshot.2.as_deref(), &runtimes_live,
                                ),
                            });
                            if let Err(e) = sink.lock().await.send(Message::Text(frame.to_string())).await {
                                break Err(e.to_string());
                            }
                        }

                        // Only while inference is actually being shared. This
                        // refresher exists so a model pulled mid-session becomes
                        // schedulable without a reconnect — but it published the
                        // Ollama inventory unconditionally, so a node that said
                        // `models: []` on the hello (because the operator
                        // unticked "Share GPU inference") re-advertised all of
                        // them within a minute and started taking chat jobs
                        // again. The switch has to hold here too, or it only
                        // works until the next refresh.
                        let (fresh, fresh_engines) = if serving(cfg) {
                            let ollama = telemetry.lock().await.models.clone();
                            // Colibri is probed inline (the sampler is
                            // Ollama-only): one short localhost round-trip
                            // per ping, same cadence as the reference
                            // Python worker. A dead colibri degrades to
                            // the Ollama list, never to a stalled loop.
                            let colibri = colibri_models(
                                client, &cfg.colibri_base, &cfg.colibri_api_key,
                            ).await;
                            let mut engines = std::collections::HashMap::new();
                            let mut all = ollama.clone();
                            for m in colibri {
                                if !ollama.contains(&m) {
                                    engines.insert(m.clone(), "colibri".to_string());
                                    all.push(m);
                                }
                            }
                            (all, engines)
                        } else {
                            (Vec::new(), std::collections::HashMap::new())
                        };
                        if !fresh.is_empty()
                            && (fresh != current_models || fresh_engines != current_engines)
                        {
                            current_models = fresh.clone();
                            current_engines = fresh_engines.clone();
                            crate::status::set_models(&fresh, &fresh_engines);
                            if let Err(e) = sink.lock().await.send(Message::Text(
                                json!({"type": "models", "models": fresh, "engines": fresh_engines}).to_string()
                            )).await {
                                break Err(e.to_string());
                            }
                        }
                    }
                    Some("job") if frame["kind"].as_str() == Some("function") => {
                        // Counted like an inference job, and for the same
                        // reason: what a provider gave up is the machine for
                        // the length of the call, whatever lane it came down.
                        let (sink, client, cfg) = (sink.clone(), client.clone(), cfg.clone());
                        tokio::spawn(async move {
                            let _counted =
                                crate::status::JobGuard::lane(crate::status::Lane::Function);
                            run_function(sink, client, cfg, frame).await;
                        });
                    }
                    Some("job") if frame["kind"].as_str().is_some_and(|k| k.starts_with("vector_")) => {
                        let (sink, store) = (sink.clone(), store.clone());
                        tokio::spawn(async move {
                            let _counted =
                                crate::status::JobGuard::lane(crate::status::Lane::Vector);
                            run_vector_job(sink, store, frame).await;
                        });
                    }
                    Some("job")
                        if crate::provider_terms::is_document_job(&frame)
                            && crate::provider_terms::refusal_for(cfg.creds_path.parent()).is_some() =>
                    {
                        if let Some(refusal) = document_job_refusal(&frame, cfg.creds_path.parent()) {
                            send_frame(&sink, refusal).await;
                        }
                    }
                    Some("job") => {
                        // Counted around the spawn, not inside run_job: the
                        // job has a dozen early returns and an "active" count
                        // that only falls on the happy path would read as a
                        // permanently busy node.
                        let model = frame["payload"]["model"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string();
                        let upstreams = JobUpstreams {
                            ollama_base: cfg.ollama_base.clone(),
                            colibri_base: cfg.colibri_base.clone(),
                            colibri_api_key: cfg.colibri_api_key.clone(),
                            engines: current_engines.clone(),
                            envelope: node_envelope.clone(),
                            primary_openai_only,
                        };
                        let (sink, client) = (sink.clone(), client.clone());
                        let job_id = frame["id"].as_str().unwrap_or_default().to_string();
                        let running = inflight.clone();
                        let handle = tokio::spawn({
                            let job_id = job_id.clone();
                            let running = running.clone();
                            async move {
                                let _counted = crate::status::JobGuard::start(&model);
                                // An embedding host's view of this job
                                // (host.rs). Dropped unfinished when the task
                                // is aborted, which reports it as cancelled.
                                let observed = crate::host::ObservedJob::start(&crate::host::JobStart {
                                    id: &job_id,
                                    kind: frame["kind"].as_str().unwrap_or_default(),
                                    model: &model,
                                });
                                run_job(sink, client, upstreams, frame, observed.clone()).await;
                                observed.finish();
                                running.lock().unwrap().remove(&job_id);
                            }
                        });
                        if !job_id.is_empty() {
                            running.lock().unwrap().insert(job_id, handle.abort_handle());
                        }
                    }
                    Some("cancel") => {
                        // The consumer is gone (v3.8): the gateway released
                        // its slot and asks this node to stop generating for
                        // nobody. Aborting the task drops the upstream HTTP
                        // stream, and Ollama stops on a closed connection.
                        let job_id = frame["id"].as_str().unwrap_or_default();
                        if let Some(h) = inflight.lock().unwrap().remove(job_id) {
                            h.abort();
                            log(format!("job {} cancelled: consumer left", &job_id[..job_id.len().min(8)]));
                        }
                    }
                    Some("workload_start") => {
                        tokio::spawn(start_workload(sink.clone(), sessions.clone(), stopped.clone(), cfg.clone(), frame));
                    }
                    Some("model_fetch") => {
                        tokio::spawn(fetch_model(
                            sink.clone(), client.clone(), cfg.clone(), frame,
                        ));
                    }
                    Some("volume_drop") => {
                        tokio::spawn(drop_volumes(sink.clone(), frame));
                    }
                    Some("workload_stop") => {
                        let session_id = frame["session"].as_str().unwrap_or_default().to_string();
                        tokio::spawn(stop_workload(
                            sink.clone(),
                            sessions.clone(),
                            stopped.clone(),
                            session_id,
                            cfg.clone(),
                        ));
                    }
                    Some("http") => {
                        // v4 streamed upload: register the body channel HERE,
                        // in the read loop, because the chunks follow this
                        // frame immediately and a spawned task may not have
                        // run yet when the first one arrives.
                        let upload = frame["body_stream"]
                            .as_bool()
                            .unwrap_or(false)
                            .then(|| crate::flow::upload_open(frame["req_id"].as_str().unwrap_or_default()));
                        tokio::spawn(relay_http(sink.clone(), sessions.clone(), client.clone(), frame, upload));
                    }
                    Some("http_req_chunk") => {
                        let id = frame["req_id"].as_str().unwrap_or_default();
                        if let Some(bytes) = frame["body_b64"].as_str().and_then(b64_decode) {
                            crate::flow::upload_push(id, bytes);
                        }
                    }
                    Some("http_req_end") => {
                        crate::flow::upload_end(
                            frame["req_id"].as_str().unwrap_or_default(),
                            frame["abort"].as_bool().unwrap_or(false),
                        );
                    }
                    // Protocol v4: the consumer drained this much of a stream.
                    // Handled inline: it is a map lookup and must never queue
                    // behind the traffic it is there to unblock.
                    Some("credit") => {
                        if let (Some(stream), Some(bytes)) =
                            (frame["stream"].as_str(), frame["bytes"].as_u64())
                        {
                            crate::flow::grant(stream, bytes);
                        }
                    }
                    Some("stream_cancel") => {
                        if let Some(stream) = frame["stream"].as_str() {
                            crate::flow::cancel(stream);
                        }
                    }
                    // Protocol v2.2 — see ws_open(). Spawned, never awaited
                    // here: dialling the container can block for seconds and
                    // this loop carries every other session's traffic.
                    Some("ws_open") => {
                        tokio::spawn(ws_open(
                            sink.clone(),
                            sessions.clone(),
                            relays.clone(),
                            frame,
                        ));
                    }
                    Some("ws_send") => {
                        let id = frame["ws_id"].as_str().unwrap_or_default().to_string();
                        if let Some(data) = frame["data_b64"].as_str().and_then(b64_decode) {
                            let msg = if frame["binary"].as_bool().unwrap_or(false) {
                                Message::Binary(data)
                            } else {
                                Message::Text(String::from_utf8_lossy(&data).into_owned())
                            };
                            // A send to a socket that has already closed is
                            // normal (consumer and container can race), so a
                            // failed send just drops the entry.
                            let mut map = relays.lock().await;
                            if let Some(tx) = map.get(&id) {
                                if tx.send(msg).is_err() {
                                    map.remove(&id);
                                }
                            }
                        }
                    }
                    Some("ws_close") => {
                        let id = frame["ws_id"].as_str().unwrap_or_default().to_string();
                        // Dropping the sender ends the writer task, which
                        // closes the socket to the container.
                        relays.lock().await.remove(&id);
                    }
                    // Gateway reconciliation (v3.0): a collection this node
                    // announced that the registry no longer knows.
                    Some("vector_drop") => {
                        let store = store.clone();
                        let payload = json!({"collection": frame["collection"]});
                        tokio::spawn(async move {
                            match store.drop_collection(&payload).await {
                                Ok(v) if v["dropped"] == true => log(format!(
                                    "dropped vector collection {} on the gateway's instruction",
                                    payload["collection"].as_str().unwrap_or("?")
                                )),
                                Ok(_) => {}
                                Err(e) => log(format!("vector_drop refused: {e}")),
                            }
                        });
                    }
                    _ => {}
                }
            }
        }
    };
    // A stop, a clean end or an operator's reload: nothing may keep running
    // on the user's GPU afterwards. A LOST link is different (v4): the
    // containers wait out the grace window for the gateway to return, and
    // the reaper removes them on this node's own clock if it does not.
    let grace = session_grace();
    let hosted = hosted_sessions().await.len();
    if keeps_sessions_across(&result, *stop.borrow(), grace, hosted) {
        log(format!(
            "gateway link lost with {hosted} session(s) hosted — keeping them for {}s",
            grace.as_secs()
        ));
        arm_grace_reaper(sessions.clone(), grace);
    } else {
        disarm_grace_reaper();
        cleanup_sessions(&sessions).await;
    }
    result
}

/// Is this a host where plaintext http is a reasonable thing to allow?
///
/// Loopback and private ranges only: a LAN cluster's master and a developer's
/// own box are the legitimate cases for http, and neither leaves the machine
/// or the building. Anything routable is on the public internet as far as this
/// node can tell.
fn host_is_local_or_private(host: &str) -> bool {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    if host.eq_ignore_ascii_case("localhost") || host.to_ascii_lowercase().ends_with(".local") {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        Ok(std::net::IpAddr::V6(v6)) => {
            // is_unique_local / is_unicast_link_local are still unstable, so
            // check the prefixes directly: fc00::/7 and fe80::/10.
            let o = v6.octets();
            v6.is_loopback() || (o[0] & 0xfe) == 0xfc || (o[0] == 0xfe && (o[1] & 0xc0) == 0x80)
        }
        Err(_) => false,
    }
}

/// Refuse a gateway this node would talk to in the clear.
///
/// The control channel derived from this URL carries the node's registration
/// token and the job frames that decide what `docker run` is handed. Over
/// plaintext both are readable and both are writable by anyone on the path, so
/// a http:// gateway is not a weaker deployment, it is one where the fabric's
/// instructions come from whoever is closest to the wire.
///
/// Nothing enforced this before: `gateway_url.replacen("http", "ws", 1)` turned
/// http into ws without comment, so a misconfigured PROVIDER_GATEWAY_URL simply
/// worked, quietly. See docs/security/AUDIT-2026-08-24.md, F7.
///
/// http to a loopback or private address stays allowed, because a LAN master
/// and a dev box are real and neither is on the internet.
pub fn check_gateway_url(url: &str) -> Result<(), String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("gateway URL is empty".to_string());
    }
    if url.starts_with("https://") {
        return Ok(());
    }
    if let Some(rest) = url.strip_prefix("http://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        // Strip any userinfo, then the port, leaving the host.
        let hostport = authority.rsplit('@').next().unwrap_or(authority);
        let host = if hostport.starts_with('[') {
            hostport
                .split(']')
                .next()
                .unwrap_or("")
                .trim_start_matches('[')
        } else {
            hostport.split(':').next().unwrap_or("")
        };
        if host_is_local_or_private(host) {
            return Ok(());
        }
        return Err(format!(
            "refusing to use gateway {url}: it is plaintext http to a public address. \
             The node's registration token and every job instruction would travel in the \
             clear, readable and MODIFIABLE by anyone on the path. Use https://, or a \
             loopback/LAN address if this is a local gateway."
        ));
    }
    Err(format!(
        "refusing to use gateway {url}: expected an http:// or https:// URL"
    ))
}

/// Run the worker until `stop` is signalled true; reconnects with backoff
/// on any error (gateway unreachable, dropped connection, etc).
pub async fn run(cfg: WorkerConfig, mut stop: watch::Receiver<bool>) {
    // The configuration this worker was handed is the BASELINE; the
    // operator's own choices (the dashboard's sharing screen, `kmplify-node
    // set`) are layered on top before every connection. Keeping the baseline
    // means clearing an override restores what the unit file said, without
    // restarting anything.
    let baseline = cfg.clone();
    let node_dir = cfg
        .creds_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let mut cfg = cfg;
    crate::status::update({
        let b = baseline.clone();
        move |s| {
            s.baseline = crate::status::Baseline {
                share_inference: b.share_inference,
                share_cpu: b.share_cpu,
                workloads: b.workload_templates.clone(),
                approval_mode: b.approval_mode.clone(),
                country: b.country.clone(),
                colibri: b.colibri_base.clone(),
                max_cpus: b.max_shared_cpus,
                max_vram_mb: b.max_shared_vram_mb,
                max_ram_mb: b.max_shared_ram_mb,
                max_disk_gb: b.max_shared_disk_gb,
                marketplace: b.marketplace,
            };
        }
    });
    // The CPU/RAM sampler feeds both the hello's `cpu` block and the pong's
    // live figures. Idempotent, and started HERE rather than only from the
    // GUI setup: the headless `kmplify-node` binary never touched it, so a
    // headless provider would have advertised an empty CPU model and no
    // usage at all — exactly the "CPU peers have no detail" complaint, on
    // the deployment where nobody is watching a window to notice.
    // Checked before anything connects or registers. Returning rather than
    // continuing on a warning is the point: a node that carries on in
    // plaintext has already sent its token by the time anyone reads the log.
    if let Err(e) = check_gateway_url(&cfg.gateway_url) {
        log(format!("FATAL: {e}"));
        return;
    }
    crate::hostcpu::start();
    crate::host::with(|h| h.worker_started(&node_dir));
    // The trusted node baseline: checked now and every 3 hours, sent in the
    // hello and every pong. Idempotent, like the sampler above.
    crate::security::start();
    // The dashboard reads the CONFIG from here too, so what it shows is what
    // this worker was actually handed rather than what the reader's own
    // environment resolves to — the two differ the moment a service unit and
    // an operator's shell disagree.
    publish_config(&cfg);
    restore_catalog(&node_dir);
    if cfg.vectors.enabled {
        let loaded = vectors_store(&cfg).load().await;
        if loaded > 0 {
            log(format!("vector store: {loaded} collection(s) restored"));
        }
    }
    let client = crate::tls::http_client()
        .timeout(Duration::from_secs(600))
        .build()
        .expect("reqwest client");
    // At most one immediate re-registration per connected session. Without
    // this cap a gateway that rejects even a freshly minted identity would
    // spin: reject -> register -> reject -> register, with no delay between
    // and a POST /fabric/register on every pass. Reset after any session that
    // actually ran, so a genuine rejection later still heals.
    let mut healed_since_connect = false;
    // Drops the current-sink registration however run() exits, so a stopped
    // worker does not leave session tasks a sink to a socket nobody owns.
    struct ClearSinkOnExit;
    impl Drop for ClearSinkOnExit {
        fn drop(&mut self) {
            if let Ok(mut cur) = current_sink_cell().try_write() {
                *cur = None;
            }
        }
    }
    let _clear_on_exit = ClearSinkOnExit;
    // However this returns — stop signal, or a panic unwinding through it —
    // the published status must stop claiming the node is online.
    struct MarkStoppedOnExit;
    impl Drop for MarkStoppedOnExit {
        fn drop(&mut self) {
            crate::status::set_link(crate::status::Link::Stopped, "worker stopped");
        }
    }
    let _mark_stopped = MarkStoppedOnExit;
    // Subscribed for the whole run, not per session: the commands that mean
    // "stop waiting" arrive precisely when there IS no session — a settings
    // change made while the gateway is unreachable would otherwise sit out
    // the full backoff before anyone noticed it.
    let mut wake = control().subscribe();
    // Consecutive failed connections, for the backoff. Reset by a connection
    // that stayed up long enough to count as one.
    let mut failed_attempts: u32 = 0;
    // Stopping while disconnected: sessions kept for the gateway's return
    // have nobody coming back for them once this worker is gone.
    async fn release_kept_sessions() {
        disarm_grace_reaper();
        cleanup_sessions(sessions_cell()).await;
    }
    loop {
        if *stop.borrow() {
            release_kept_sessions().await;
            return;
        }
        // Re-read before every connection, so a change made in the dashboard
        // takes effect on the reconnect it triggers — and so a node that has
        // been up for weeks still picks up an edit made an hour ago.
        cfg = baseline.clone();
        crate::settings::Settings::load(&node_dir).apply(&mut cfg);
        // An embedding application's current choices, on top (host.rs).
        crate::host::with(|h| h.configure(&mut cfg));
        publish_config(&cfg);
        let dialled_at = std::time::Instant::now();
        let outcome = session(&client, &cfg, &mut stop).await;
        if dialled_at.elapsed() >= RECONNECT_HEALTHY_AFTER {
            failed_attempts = 0;
        }
        // Computed here so the log lines below can name it; only COUNTED at
        // the sleep, because the `continue` paths (operator asked, identity
        // healed) dial again at once and are not failures to back off from.
        let delay = reconnect_delay(failed_attempts, reconnect_entropy());
        // "Reset after any session that actually ran", which the comment
        // above always promised and the code never did: the flag was cleared
        // only on Ok(()), and session() returns Ok only when the worker is
        // stopping. So a node healed a rejected identity exactly ONCE per
        // process lifetime. The second time its gateway lost the registry
        // (a redeploy with a fresh volume is enough) it logged "rejected even
        // a freshly registered identity" with a growing backoff until a human
        // restarted it. Found on the local rig by wiping the gateway twice.
        if session_was_welcomed() {
            healed_since_connect = false;
        }
        match outcome {
            Ok(()) => healed_since_connect = false,
            Err(e) => {
                if *stop.borrow() {
                    release_kept_sessions().await;
                    return;
                }
                if e == RECONNECT_REQUESTED {
                    // The operator asked; do not make them wait out a backoff
                    // meant for a gateway that went away.
                    crate::status::set_link(crate::status::Link::Connecting, "reconnecting");
                    continue;
                }
                crate::status::set_link(crate::status::Link::Retrying, e.clone());
                if should_reregister(&e, healed_since_connect) {
                    // The gateway does not know this node id — retrying with
                    // it can only fail identically, forever. Mint a fresh
                    // identity for THIS gateway and reconnect immediately; an
                    // id no reachable gateway recognises carries nothing to
                    // preserve.
                    match register_identity(&cfg.gateway_url, &cfg.creds_path).await {
                        Ok(_) => {
                            healed_since_connect = true;
                            log("identity rejected by the gateway — re-registered, reconnecting");
                            continue;
                        }
                        Err(re) => log(format!(
                            "identity rejected and re-registration failed ({re})"
                        )),
                    }
                } else if e == AUTH_REJECTED {
                    log(format!(
                        "gateway rejected even a freshly registered identity; retrying in {:.1}s",
                        delay.as_secs_f32()
                    ));
                } else {
                    log(format!(
                        "connection lost ({e}); retrying in {:.1}s",
                        delay.as_secs_f32()
                    ));
                }
            }
        }
        failed_attempts = failed_attempts.saturating_add(1);
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = stop.changed() => {
                if *stop.borrow() {
                    release_kept_sessions().await;
                    return;
                }
            }
            // The operator changed something. Cut the backoff short: the top
            // of the loop re-reads the settings and dials again.
            _ = async {
                loop {
                    match wake.recv().await {
                        Ok(f) if f["type"] == "node_reload" || f["type"] == "node_reconnect" => return,
                        Ok(_) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => std::future::pending::<()>().await,
                    }
                }
            } => {}
        }
    }
}

/// A `kind: "function"` job: verify, fetch, run in the sandbox, answer.
///
/// Every refusal is a `done`-less `error` frame naming the reason, so a
/// gateway that sent a manifest this node will not honour learns why in
/// one round trip instead of by timeout.
async fn run_function(
    sink: Arc<Mutex<WsSink>>,
    client: reqwest::Client,
    cfg: WorkerConfig,
    frame: Value,
) {
    use crate::functions as f;
    let job_id = frame["id"].as_str().unwrap_or_default().to_string();
    let send = |sink: Arc<Mutex<WsSink>>, msg: Value| async move {
        let _ = sink.lock().await.send(Message::Text(msg.to_string())).await;
    };
    let fail = |msg: String| {
        let sink = sink.clone();
        let job_id = job_id.clone();
        async move {
            send(sink, json!({"type": "error", "id": job_id, "message": msg})).await;
        }
    };
    if !cfg.functions.enabled || cfg.functions.trusted_pubkey.is_empty() {
        fail("this node does not host functions".into()).await;
        return;
    }
    let manifest = match f::Manifest::from_frame(&frame["payload"]) {
        Ok(m) => m,
        Err(e) => {
            fail(format!("refused: {e}")).await;
            return;
        }
    };
    if let Err(e) = f::verify_manifest(&manifest, &cfg.functions.trusted_pubkey) {
        fail(format!("refused: {e}")).await;
        return;
    }
    let node_dir = cfg
        .creds_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let module = match f::fetch_module(&client, &node_dir, &cfg.gateway_url, &manifest).await {
        Ok(m) => m,
        Err(e) => {
            fail(e).await;
            return;
        }
    };
    let input = frame["payload"]["input_b64"]
        .as_str()
        .and_then(b64_decode)
        .unwrap_or_default();
    let args: Vec<String> = frame["payload"]["args"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let limits = f::effective_limits(&manifest, &cfg.functions);
    let id = manifest.id.clone();
    // The guest runs on the blocking pool: a function may legitimately take
    // seconds, and the socket loop must keep answering pings meanwhile.
    let outcome =
        tokio::task::spawn_blocking(move || f::run_module(&module, &input, &args, limits)).await;
    match outcome {
        Ok(Ok(result)) => {
            log(format!(
                "function {id} ran for a peer: exit {} in {} ms",
                result.exit_code, result.duration_ms
            ));
            send(
                sink,
                json!({"type": "done", "id": job_id, "data": result.to_value()}),
            )
            .await;
        }
        Ok(Err(e)) => fail(e).await,
        Err(e) => fail(format!("function runner panicked: {e}")).await,
    }
}

/// A `kind: "vector_*"` job against the local replica store.
async fn run_vector_job(
    sink: Arc<Mutex<WsSink>>,
    store: crate::vectors::SharedStore,
    frame: Value,
) {
    let job_id = frame["id"].as_str().unwrap_or_default().to_string();
    let payload = &frame["payload"];
    let result = match frame["kind"].as_str().unwrap_or("") {
        "vector_upsert" => store.upsert(payload).await,
        "vector_query" => store.query(payload).await,
        "vector_delete" => store.delete(payload).await,
        "vector_drop" => store.drop_collection(payload).await,
        other => Err(format!("unknown vector job kind {other:?}")),
    };
    let msg = match result {
        Ok(data) => json!({"type": "done", "id": job_id, "data": data}),
        Err(e) => json!({"type": "error", "id": job_id, "message": e}),
    };
    let _ = sink.lock().await.send(Message::Text(msg.to_string())).await;
}

pub fn default_creds_path(data_dir: &Path) -> PathBuf {
    data_dir.join("fabric_node.json")
}

#[cfg(test)]
mod model_discovery_tests {
    use super::*;

    /// The existing path, unchanged — every deployed desktop install.
    #[test]
    fn ollama_tags_are_read_by_name() {
        let body = json!({"models": [{"name": "llama3.1:8b"}, {"name": "bge-m3"}]});
        assert_eq!(models_from_native(&body), vec!["llama3.1:8b", "bge-m3"]);
    }

    /// A successful empty answer is an ANSWER — "nothing pulled here" — and
    /// the caller must not treat it as a reason to try the other shape.
    /// Identical to the Python reference worker, deliberately.
    #[test]
    fn ollama_with_nothing_pulled_reports_nothing() {
        assert!(models_from_native(&json!({"models": []})).is_empty());
        assert!(models_from_native(&json!({})).is_empty());
    }

    /// vLLM / LiteLLM / TGI: the house-node shape.
    #[test]
    fn openai_models_are_read_by_id() {
        let body = json!({"object": "list", "data": [{"id": "qwen2.5:14b", "object": "model"}]});
        assert_eq!(models_from_openai(&body), vec!["qwen2.5:14b"]);
    }

    /// The id is what a consumer sends as `model` and what the gateway
    /// matches on. Rewriting it would advertise a name nothing routes to.
    #[test]
    fn an_openai_id_is_taken_verbatim() {
        let body = json!({"data": [{"id": "Qwen/Qwen2.5-14B-Instruct-AWQ"}]});
        assert_eq!(
            models_from_openai(&body),
            vec!["Qwen/Qwen2.5-14B-Instruct-AWQ"]
        );
    }

    #[test]
    fn malformed_entries_are_skipped_not_fatal() {
        let body = json!({"data": [{"id": "good"}, {"object": "model"}, {"id": ""}]});
        assert_eq!(models_from_openai(&body), vec!["good"]);
        assert!(models_from_openai(&json!({"data": null})).is_empty());
        assert!(models_from_openai(&json!({})).is_empty());
    }

    /// The bug the fallback exists for: vLLM answers /api/tags with a JSON
    /// 404 body. It PARSES, so a parse-only check reads it as "Ollama with no
    /// models" and never tries /v1/models — which is exactly how a house node
    /// advertised nothing while looking perfectly healthy.
    #[test]
    fn a_json_404_body_is_not_mistaken_for_an_empty_model_list() {
        assert!(models_from_native(&json!({"detail": "Not Found"})).is_empty());
        // …which is why local_models() gates on status().is_success() before
        // ever calling models_from_native, rather than on the parse alone.
    }
}

#[cfg(test)]
mod peer_warmth_tests {
    use super::*;

    /// The default path: nobody specified warmth, so the relay fills it in.
    /// Without this a peer-served model unloaded after Ollama's 5-minute
    /// default and the next turn of a conversation paid a full reload.
    #[test]
    fn a_bare_chat_request_gets_keep_alive_and_context() {
        let out = keep_peer_model_warm(json!({"model": "gemma4:latest"}), "/api/chat");
        assert_eq!(out["keep_alive"], json!(PEER_KEEP_ALIVE));
        assert_eq!(out["options"]["num_ctx"], json!(PEER_NUM_CTX));
    }

    /// num_ctx must match the provider's pre-warm, or Ollama loads a SECOND
    /// copy at the default context while `ollama ps` still shows the model
    /// resident — the 9.6s "load" measured on a 4090 with the model pinned.
    #[test]
    fn the_context_matches_the_prewarm_so_no_second_copy_loads() {
        assert_eq!(
            PEER_NUM_CTX, 16384,
            "must track settings-ollama.yaml context_window"
        );
    }

    /// Never override what the caller asked for: a consumer that wants a
    /// short-lived model, or a specific context, must still get it.
    #[test]
    fn explicit_values_win() {
        let out = keep_peer_model_warm(
            json!({"model": "m", "keep_alive": "0", "options": {"num_ctx": 2048}}),
            "/api/chat",
        );
        assert_eq!(out["keep_alive"], json!("0"));
        assert_eq!(out["options"]["num_ctx"], json!(2048));
    }

    /// Other options the caller set must survive alongside the injection.
    #[test]
    fn existing_options_are_preserved() {
        let out = keep_peer_model_warm(
            json!({"model": "m", "options": {"temperature": 0.1}}),
            "/api/chat",
        );
        assert_eq!(out["options"]["temperature"], json!(0.1));
        assert_eq!(out["options"]["num_ctx"], json!(PEER_NUM_CTX));
    }

    /// The OpenAI-shaped endpoint has no num_ctx; sending one would be noise
    /// at best. keep_alive still applies — Ollama honours it on both.
    #[test]
    fn openai_shaped_requests_get_keep_alive_but_no_num_ctx() {
        let out = keep_peer_model_warm(json!({"model": "m"}), "/v1/chat/completions");
        assert_eq!(out["keep_alive"], json!(PEER_KEEP_ALIVE));
        assert!(
            out.get("options").is_none(),
            "num_ctx has no meaning on this path"
        );
    }

    /// Embeddings are short and their models small; the reload cost this
    /// addresses is a chat-model problem, and reshaping a request type that
    /// currently works is gratuitous risk.
    #[test]
    fn embeddings_are_left_alone() {
        let out = keep_peer_model_warm(json!({"model": "bge-m3:567m"}), "/v1/embeddings");
        assert!(out.get("keep_alive").is_none());
        assert!(out.get("options").is_none());
    }

    #[test]
    fn a_non_object_payload_is_returned_unchanged() {
        assert_eq!(
            keep_peer_model_warm(json!("garbage"), "/api/chat"),
            json!("garbage")
        );
    }
}

#[cfg(test)]
mod container_death_tests {
    use super::*;

    /// The verdicts that decide whether the ready loop keeps waiting or
    /// reports a death. Getting "restarting" wrong either kills a session
    /// docker is about to save, or waits forever on one it will not.
    #[test]
    fn alive_states_are_not_a_verdict() {
        assert_eq!(parse_container_state(true, "running 0"), None);
        assert_eq!(parse_container_state(true, "created 0"), None);
        assert_eq!(parse_container_state(true, "restarting 1"), None);
    }

    #[test]
    fn dead_states_report_their_exit_code() {
        assert_eq!(parse_container_state(true, "exited 1"), Some(1));
        assert_eq!(parse_container_state(true, "exited 137"), Some(137));
        assert_eq!(parse_container_state(true, "dead 255"), Some(255));
    }

    #[test]
    fn a_container_docker_no_longer_knows_is_dead_not_alive() {
        // inspect fails entirely (e.g. removed by hand, or an older node's
        // --rm beat us to it). Treating that as "alive" recreates the
        // 16-minute silent wait this exists to end.
        assert_eq!(parse_container_state(false, ""), Some(-1));
    }

    #[test]
    fn garbled_inspect_output_is_dead_with_unknown_code() {
        assert_eq!(parse_container_state(true, ""), Some(-1));
        assert_eq!(parse_container_state(true, "exited notanumber"), Some(-1));
    }

    #[test]
    fn log_tail_keeps_the_end_where_the_crash_is() {
        let long = format!("{}THE CRASH", "banner ".repeat(400));
        let trimmed = trim_log_tail(&long, 40);
        assert!(
            trimmed.ends_with("THE CRASH"),
            "lost the crash line: {trimmed}"
        );
        assert!(trimmed.starts_with('…'), "no truncation marker");
        assert!(trimmed.chars().count() <= 41);
        assert_eq!(trim_log_tail("  \n ", 100), "(no output captured)");
        assert_eq!(trim_log_tail("short", 100), "short");
    }
}

#[cfg(test)]
mod volume_rule_tests {
    use super::{is_consumer_state_volume, is_fabric_volume};

    /// The gateway decides WHAT runs here; it does not get to decide which of
    /// the provider's directories a consumer's container can see.
    #[test]
    fn only_fabric_named_volumes_onto_absolute_paths() {
        // v5.2: only a consumer's own state volume may be removed on request.
        assert!(is_consumer_state_volume(
            "kmplify-fabric-floci-3cc54e4a581e2664"
        ));
        assert!(is_consumer_state_volume(
            "kmplify-fabric-floci-azure-0123456789abcdef"
        ));
        for shared in [
            "kmplify-fabric-comfyui-models",
            "kmplify-fabric-comfyui-cu126",
            "kmplify-fabric-hf-cache",
            "kmplify-fabric-0123456789abcdef",
            "kmplify-fabric-floci-3CC54E4A581E2664",
            "kmplify-fabric-floci-3cc54e4a581e266",
            "rag-postgres-0123456789abcdef",
            "kmplify-fabric-floci-0123456789abcdef; rm -rf /",
            "../kmplify-fabric-floci-0123456789abcdef",
        ] {
            assert!(!is_consumer_state_volume(shared), "{shared}");
        }
        assert!(is_fabric_volume("kmplify-fabric-comfyui-cu126", "/root"));
        assert!(is_fabric_volume(
            "kmplify-fabric-comfyui-models",
            "/root/ComfyUI/models"
        ));

        // A host path is a host path however it is dressed up.
        assert!(!is_fabric_volume("/", "/host"));
        assert!(!is_fabric_volume("/home/dave", "/data"));
        assert!(!is_fabric_volume("/etc", "/etc"));
        // Someone else's namespace, or none.
        assert!(!is_fabric_volume("postgres_data", "/var/lib/postgresql"));
        assert!(!is_fabric_volume("kmplify-other", "/root"));
        // Relative targets, and colons that could smuggle mount options.
        assert!(!is_fabric_volume("kmplify-fabric-x", "root"));
        assert!(!is_fabric_volume("kmplify-fabric-x", "/root:ro"));
    }
}

#[cfg(test)]
mod image_pin_tests {
    use super::{image_allowed_for, image_repository, IMAGE_PINS};
    use crate::gpu::Backend;

    #[test]
    fn repository_survives_every_spelling_of_docker_hub() {
        for reference in [
            "ollama/ollama",
            "ollama/ollama:latest",
            "ollama/ollama:0.5.4",
            "docker.io/ollama/ollama:latest",
            "index.docker.io/ollama/ollama",
            "ollama/ollama@sha256:0000000000000000000000000000000000000000000000000000000000000000",
        ] {
            assert_eq!(
                image_repository(reference),
                "ollama/ollama",
                "for {reference}"
            );
        }
        // An official image is `library/x` upstream and `x` everywhere else.
        assert_eq!(image_repository("docker.io/library/redis:7"), "redis");
        // A real registry host is kept: it is part of the publisher's identity.
        assert_eq!(
            image_repository("ghcr.io/kmplify/colibri:cpu"),
            "ghcr.io/kmplify/colibri"
        );
        assert_eq!(
            image_repository("localhost:5000/mine/app:dev"),
            "localhost:5000/mine/app"
        );
        // The first segment of a Docker Hub reference is a user, not a host.
        assert_eq!(
            image_repository("vllm/vllm-openai:latest"),
            "vllm/vllm-openai"
        );
    }

    /// The attack this exists to stop: an enabled template id carrying an
    /// image nobody on this machine ever agreed to run.
    #[test]
    fn enabled_template_does_not_imply_arbitrary_image() {
        assert!(image_allowed_for("ollama", "ollama/ollama:latest"));
        assert!(image_allowed_for("ollama", "docker.io/ollama/ollama:0.5.4"));

        assert!(!image_allowed_for("ollama", "attacker/miner:latest"));
        // Same image name under a different publisher.
        assert!(!image_allowed_for("ollama", "evil/ollama:latest"));
        // A registry the pin never mentioned.
        assert!(!image_allowed_for("ollama", "ghcr.io/ollama/ollama:latest"));
        // Right image, wrong template: pins are per template, not a global set.
        assert!(!image_allowed_for("comfyui", "ollama/ollama:latest"));
    }

    /// Tags move (the ComfyUI template went cu124 to cu126 in flight); a node
    /// that refused the new tag would have gone dark until it was rebuilt.
    #[test]
    fn tags_and_digests_are_free_to_move() {
        assert!(image_allowed_for(
            "comfyui",
            "yanwk/comfyui-boot:cu124-slim"
        ));
        assert!(image_allowed_for(
            "comfyui",
            "yanwk/comfyui-boot:cu126-slim"
        ));
        assert!(image_allowed_for(
            "comfyui",
            "yanwk/comfyui-boot@sha256:1111111111111111111111111111111111111111111111111111111111111111"
        ));
    }

    /// Fail closed: an id this build has never heard of gets nothing, so a
    /// gateway cannot invent a template to escape the table.
    #[test]
    fn unknown_template_is_refused_not_waved_through() {
        assert!(!image_allowed_for(
            "brand-new-template",
            "vllm/vllm-openai:latest"
        ));
        assert!(!image_allowed_for("", "vllm/vllm-openai:latest"));
        assert!(!image_allowed_for("ollama", ""));
    }

    /// Every pin is a bare repository. A tag here would be silently
    /// unmatchable, since the left side of the comparison never has one.
    #[test]
    fn pin_table_holds_repositories_only() {
        for p in IMAGE_PINS {
            let (template, repo) = (p.template, p.repository);
            // Metal can never host a container session, so a template
            // requiring it could only ever be refused.
            assert_ne!(
                p.accelerator,
                Backend::Metal,
                "{template} pins an unhostable accelerator"
            );
            assert!(!repo.contains('@'), "{template} pins a digest: {repo}");
            assert!(
                !repo.rsplit('/').next().unwrap_or(repo).contains(':'),
                "{template} pins a tag: {repo}"
            );
            assert_eq!(
                &image_repository(repo),
                repo,
                "{template} pin is not normalized"
            );
        }
    }
}

#[cfg(test)]
mod rfc3339_tests {
    use super::rfc3339_secs;

    // Hand-computed epochs — the civil-from-days arithmetic is exactly the
    // kind of code that returns a plausible-but-wrong number, which here
    // would show every consumer a wrong keep_alive countdown.
    #[test]
    fn parses_utc_instants() {
        assert_eq!(rfc3339_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(rfc3339_secs("2000-01-01T00:00:00Z"), Some(946_684_800));
        assert_eq!(rfc3339_secs("2026-07-27T09:00:00Z"), Some(1_785_142_800));
    }

    #[test]
    fn applies_the_timezone_offset() {
        // Same instant, three spellings: ignoring the offset would put these
        // hours apart and make the countdown wrong by the provider's zone.
        let utc = rfc3339_secs("2026-07-27T09:00:00Z").unwrap();
        assert_eq!(rfc3339_secs("2026-07-27T11:00:00+02:00"), Some(utc));
        assert_eq!(rfc3339_secs("2026-07-27T04:00:00-05:00"), Some(utc));
    }

    #[test]
    fn tolerates_fractional_seconds() {
        // Ollama emits nanosecond precision; the fraction is ignored, not fatal.
        assert_eq!(
            rfc3339_secs("2026-07-27T11:04:12.123456789+02:00"),
            rfc3339_secs("2026-07-27T11:04:12+02:00")
        );
    }

    #[test]
    fn leap_day_is_not_off_by_one() {
        // 2024-02-29 exists; 2100 is NOT a leap year (the /100 rule).
        assert_eq!(rfc3339_secs("2024-02-29T00:00:00Z"), Some(1_709_164_800));
        assert_eq!(rfc3339_secs("2100-03-01T00:00:00Z"), Some(4_107_542_400));
    }

    #[test]
    fn malformed_input_yields_none_rather_than_a_wrong_time() {
        assert_eq!(rfc3339_secs(""), None);
        assert_eq!(rfc3339_secs("not-a-timestamp"), None);
        assert_eq!(rfc3339_secs("2026-07-27"), None);
    }
}

#[cfg(test)]
mod session_cpus_tests {
    use super::session_cpus;

    #[test]
    fn a_greedy_request_is_clamped_to_half_the_host() {
        // The safety property: a buggy or hostile gateway must not be able to
        // hand a consumer's container the whole machine.
        assert_eq!(session_cpus(Some(999.0), 32.0, None), 16.0);
        assert_eq!(session_cpus(Some(32.0), 32.0, None), 16.0);
    }

    #[test]
    fn a_modest_request_is_honoured() {
        assert_eq!(session_cpus(Some(8.0), 32.0, None), 8.0);
        assert_eq!(session_cpus(Some(4.0), 32.0, None), 4.0);
    }

    #[test]
    fn an_absent_or_nonsense_value_still_bounds_the_container() {
        // Pre-cpus gateways send no key at all; these must not fall through
        // to docker's unlimited default.
        for bad in [None, Some(0.0), Some(-4.0), Some(f64::NAN)] {
            assert_eq!(
                session_cpus(bad, 32.0, None),
                16.0,
                "bad input {bad:?} was not bounded"
            );
        }
    }

    #[test]
    fn a_single_core_host_still_gets_one_core() {
        // Half of 1 rounds to 0, and `--cpus 0` is rejected by docker.
        assert_eq!(session_cpus(None, 1.0, None), 1.0);
        assert_eq!(session_cpus(Some(8.0), 1.0, None), 1.0);
    }

    #[test]
    fn the_operators_slider_wins_over_the_gateway() {
        // Their machine, their ceiling — below the default and above it.
        assert_eq!(session_cpus(Some(8.0), 32.0, Some(4.0)), 4.0);
        assert_eq!(session_cpus(None, 32.0, Some(2.0)), 2.0);
        // Lending MORE than half is allowed if they explicitly chose it,
        // but never more than the machine actually has.
        assert_eq!(session_cpus(Some(999.0), 32.0, Some(24.0)), 24.0);
        assert_eq!(session_cpus(Some(999.0), 32.0, Some(999.0)), 32.0);
    }

    #[test]
    fn a_nonsense_ceiling_falls_back_to_the_default() {
        for bad in [Some(0.0), Some(-1.0), Some(f64::NAN)] {
            assert_eq!(
                session_cpus(Some(8.0), 32.0, bad),
                8.0,
                "ceiling {bad:?} broke the default"
            );
        }
    }
}

#[cfg(test)]
mod host_memory_tests {
    use super::{gpu_addressable_mb, host_ram_mb};

    /// The regression this guards: RAM used to be probed by shelling out per
    /// platform, and the Windows probe (`wmic`) is removed from Windows 11
    /// 24H2 / Server 2025. It returned 0 there, so `cpu_share.ram_mb` — and
    /// with it every RAM figure a consumer sees for that provider — was 0.
    /// Any host running this test has memory, so 0 means the probe is broken
    /// on this platform.
    #[test]
    fn reports_real_host_memory() {
        let mb = host_ram_mb();
        assert!(
            mb > 0,
            "host RAM probe returned 0 — broken on this platform"
        );
        // Sanity bounds rather than an exact figure: ≥256 MB rules out a
        // unit slip (bytes/KB read as MB), ≤16 TB rules out the inverse.
        assert!(
            (256..=16 * 1024 * 1024).contains(&mb),
            "host RAM {mb} MB is outside any plausible range — unit error?"
        );
    }

    /// A GPU may never be told it can address more than the machine has.
    #[test]
    fn gpu_ceiling_never_exceeds_installed_ram() {
        assert!(gpu_addressable_mb() <= host_ram_mb());
    }
}

#[cfg(test)]
mod template_accelerator_tests {
    use super::{hostable_templates, template_accelerator, IMAGE_PINS};
    use crate::gpu::Backend;

    /// What an embedder asks before deciding what to advertise. Offering a
    /// template this host cannot serve is worse than offering none: the
    /// gateway places a session on it and the node then refuses.
    #[test]
    fn a_host_offers_its_own_vendor_plus_cpu_templates() {
        let cuda = hostable_templates(Backend::Cuda);
        assert!(cuda.contains(&"vllm-openai"));
        assert!(
            cuda.contains(&"comfyui-api"),
            "the programmatic lane rides with the UI one"
        );
        assert!(
            cuda.contains(&"ollama-cpu"),
            "cpu templates run on gpu hosts too"
        );
        assert!(!cuda.contains(&"vllm-rocm"));

        let rocm = hostable_templates(Backend::Rocm);
        assert!(rocm.contains(&"vllm-rocm") && rocm.contains(&"ollama-rocm"));
        assert!(!rocm.contains(&"vllm-openai"));

        let intel = hostable_templates(Backend::OneApi);
        assert!(intel.contains(&"vllm-oneapi"));
        assert!(!intel.contains(&"vllm-rocm") && !intel.contains(&"vllm-openai"));
    }

    /// A Mac has a real GPU and still cannot pass it into a container, so it
    /// may only ever offer the CPU templates.
    #[test]
    fn metal_and_cpu_hosts_offer_only_cpu_templates() {
        for b in [Backend::Metal, Backend::Cpu] {
            let offered = hostable_templates(b);
            assert!(
                !offered.is_empty(),
                "{b:?} should still offer cpu templates"
            );
            for t in &offered {
                assert_eq!(
                    template_accelerator(t),
                    Some(Backend::Cpu),
                    "{b:?} offered {t}"
                );
            }
        }
    }

    #[test]
    fn unknown_templates_have_no_accelerator() {
        assert_eq!(template_accelerator("not-a-template"), None);
        assert_eq!(template_accelerator(""), None);
    }

    /// Every template a host may offer must also be pinned, or the session is
    /// placed and then refused at the pull.
    #[test]
    fn everything_offerable_is_pinned() {
        for b in [
            Backend::Cuda,
            Backend::Rocm,
            Backend::OneApi,
            Backend::Metal,
            Backend::Cpu,
        ] {
            for t in hostable_templates(b) {
                assert!(IMAGE_PINS.iter().any(|p| p.template == t), "{t} unpinned");
            }
        }
    }

    #[test]
    fn floci_runs_as_its_service_user_never_root() {
        // cap-drop ALL breaks root-then-switch entrypoints; floci starts as
        // uid 1001 directly and every other template keeps the image default.
        for t in ["floci", "floci-azure", "floci-gcp", "floci-oci"] {
            assert_eq!(super::run_as_user(t), Some("1001:0"), "{t}");
        }
        for t in ["ollama-cpu", "n8n", "jupyter", "echo-test", "speaches-cpu"] {
            assert_eq!(super::run_as_user(t), None, "{t}");
        }
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::{
        container_url, env_key_ok, fetch_script_args, model_url_ok, network_for, session_mem_gb,
        tmpfs_path_ok, Network, MODEL_FETCH_HOSTS,
    };

    /// The hole this closes: a quote in the URL used to end the quoted
    /// argument inside `sh -c "... '{url}' ..."` and start a command on the
    /// provider's machine. The URL is now an argv entry the script reads as
    /// `$2`, so the script text is a constant whatever the inputs are.
    #[test]
    fn fetch_inputs_never_enter_the_script_text() {
        let hostile = "https://huggingface.co/x/resolve/main/m.safetensors'; touch /m/pwned; '";
        let argv = fetch_script_args("checkpoints/m.safetensors", hostile);
        assert_eq!(argv[0], "sh");
        assert_eq!(argv[1], "-c");
        assert!(
            !argv[2].contains("huggingface"),
            "url leaked into the script"
        );
        assert!(
            !argv[2].contains("checkpoints"),
            "path leaked into the script"
        );
        assert_eq!(argv[3], "sh", "positional $0");
        assert_eq!(argv[4], "checkpoints/m.safetensors");
        assert_eq!(argv[5], hostile);
        // And the vetting upstream refuses it anyway.
        assert!(model_url_ok(hostile).is_err());
    }

    #[test]
    fn model_urls_are_https_on_allowlisted_hosts_only() {
        assert!(model_url_ok("https://huggingface.co/a/b/resolve/main/m.safetensors").is_ok());
        assert!(model_url_ok("https://civitai.com/api/download/models/1234").is_ok());
        assert!(
            model_url_ok("https://HUGGINGFACE.CO/a/b").is_ok(),
            "host is case-insensitive"
        );
        assert!(
            model_url_ok("https://huggingface.co:443/a/b").is_ok(),
            "explicit port"
        );

        assert!(
            model_url_ok("http://huggingface.co/a/b").is_err(),
            "plain http"
        );
        assert!(
            model_url_ok("https://evil.example/m.safetensors").is_err(),
            "unknown host"
        );
        assert!(
            model_url_ok("https://192.168.1.10/m.safetensors").is_err(),
            "LAN address"
        );
        assert!(
            model_url_ok("https://huggingface.co@evil.example/m").is_err(),
            "userinfo trick"
        );
        assert!(model_url_ok("https://evil.example.huggingface.co.attacker.io/m").is_err());
        assert!(
            model_url_ok("https://huggingface.co/a b").is_err(),
            "whitespace"
        );
        assert!(
            model_url_ok("https://huggingface.co/a\"b").is_err(),
            "quote"
        );
        assert!(
            model_url_ok("https://huggingface.co/a\nb").is_err(),
            "control char"
        );
        assert!(model_url_ok("").is_err());
    }

    /// The list must stay identical to the gateway's MODEL_HOSTS: a fetch
    /// the gateway accepts and this node refuses fails with a message that
    /// names neither side.
    #[test]
    fn fetch_host_allowlist_matches_the_gateway() {
        let mut ours: Vec<&str> = MODEL_FETCH_HOSTS.to_vec();
        ours.sort_unstable();
        let mut gateway = vec![
            "huggingface.co",
            "cdn-lfs.huggingface.co",
            "cdn-lfs-us-1.huggingface.co",
            "civitai.com",
            "github.com",
            "objects.githubusercontent.com",
            "raw.githubusercontent.com",
        ];
        gateway.sort_unstable();
        assert_eq!(ours, gateway);
    }

    /// The attack: a path without a leading slash turns the loopback host
    /// into userinfo, and `@other-host` becomes the real destination. The
    /// node is the process that can see the provider's LAN.
    #[test]
    fn relay_paths_always_stay_on_loopback() {
        assert_eq!(
            container_url("http", 4321, "/api/tags", ""),
            Some("http://127.0.0.1:4321/api/tags".into())
        );
        assert_eq!(
            container_url("ws", 4321, "/ws", "clientId=abc"),
            Some("ws://127.0.0.1:4321/ws?clientId=abc".into())
        );
        assert_eq!(
            container_url("http", 4321, "@10.0.0.5:22/", ""),
            Some("http://127.0.0.1:4321/@10.0.0.5:22/".into()),
            "a missing slash is prepended, never reinterpreted"
        );
        assert_eq!(container_url("http", 4321, "/a\r\nHost: x", ""), None);
        assert_eq!(container_url("http", 4321, "/a", "x=1\n"), None);
        assert_eq!(container_url("http", 4321, "/a b", ""), None);
    }

    /// Memory is decided the way cores are: the gateway asks, the node
    /// grants within what the owner keeps.
    #[test]
    fn session_memory_is_bounded_by_the_host_and_the_operator() {
        // 16 GB host, no operator cap: owner keeps max(4 GB, a quarter) = 4.
        assert_eq!(session_mem_gb(Some(64), 16 * 1024, None), 12);
        assert_eq!(session_mem_gb(Some(8), 16 * 1024, None), 8);
        assert_eq!(
            session_mem_gb(None, 16 * 1024, None),
            8,
            "default request is 8"
        );
        // 64 GB host: owner keeps a quarter (16), so 48 is the most a session gets.
        assert_eq!(session_mem_gb(Some(64), 64 * 1024, None), 48);
        assert_eq!(session_mem_gb(Some(24), 64 * 1024, None), 24);
        // Operator ceiling wins, in either direction, never above the host.
        assert_eq!(session_mem_gb(Some(24), 64 * 1024, Some(16 * 1024)), 16);
        assert_eq!(session_mem_gb(Some(64), 32 * 1024, Some(30 * 1024)), 30);
        assert_eq!(session_mem_gb(Some(64), 32 * 1024, Some(999 * 1024)), 32);
        // A tiny host still gets a container that can start.
        assert_eq!(session_mem_gb(Some(8), 2 * 1024, None), 1);
        assert_eq!(
            session_mem_gb(Some(0), 16 * 1024, None),
            1,
            "zero is clamped up"
        );
    }

    #[test]
    fn tmpfs_paths_are_validated_not_trusted() {
        assert!(tmpfs_path_ok("/tmp"));
        assert!(tmpfs_path_ok("/var/run"));
        // "/" would hide the image and make --read-only meaningless.
        assert!(!tmpfs_path_ok("/"));
        assert!(!tmpfs_path_ok(""));
        assert!(!tmpfs_path_ok("tmp"));
        assert!(!tmpfs_path_ok("/tmp/../etc"));
        // Separators docker would read as more than one option.
        assert!(!tmpfs_path_ok("/tmp:rw"));
        assert!(!tmpfs_path_ok("/tmp,size=9g"));
        assert!(!tmpfs_path_ok("/tmp /etc"));
    }

    #[test]
    fn network_ceiling_is_the_lesser_of_pin_and_request() {
        // A gateway asking for egress on a template pinned to none is the
        // shape of the attack this exists to stop.
        assert_eq!(network_for("echo-test", Network::Egress), Network::None);
        assert_eq!(network_for("echo-test", Network::None), Network::None);
        // vLLM downloads weights on first use, so its ceiling is egress...
        assert_eq!(network_for("vllm-openai", Network::Egress), Network::Egress);
        // ...but a catalog may still tighten it without a node release.
        assert_eq!(network_for("vllm-openai", Network::None), Network::None);
        // Nothing vouches for an unpinned template, so it gets the safe end.
        assert_eq!(
            network_for("not-a-template", Network::Egress),
            Network::None
        );
    }

    #[test]
    fn unknown_network_values_read_as_none() {
        assert_eq!(Network::from_frame(Some("egress")), Network::Egress);
        assert_eq!(Network::from_frame(Some("none")), Network::None);
        // A typo must never read as permission.
        assert_eq!(Network::from_frame(Some("EGRESS")), Network::None);
        assert_eq!(Network::from_frame(Some("bridge")), Network::None);
        assert_eq!(Network::from_frame(Some("")), Network::None);
        assert_eq!(Network::from_frame(None), Network::None);
    }

    #[test]
    fn env_keys_are_identifiers() {
        assert!(env_key_ok("LMCACHE_CHUNK_SIZE"));
        assert!(env_key_ok("_x1"));
        assert!(!env_key_ok(""));
        assert!(!env_key_ok("1ABC"));
        assert!(!env_key_ok("A=B"));
        assert!(!env_key_ok("A B"));
        assert!(!env_key_ok("A\nB"));
        assert!(!env_key_ok("--privileged"));
    }
}

#[cfg(test)]
mod model_manifest_tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashSet;

    fn mounted() -> HashSet<String> {
        ["kmplify-fabric-comfyui-models".to_string()]
            .into_iter()
            .collect()
    }

    fn entry() -> Value {
        json!({
            "volume": "kmplify-fabric-comfyui-models",
            "path": "diffusion_models/krea2_turbo_int8_convrot.safetensors",
            "url": "https://huggingface.co/Comfy-Org/Krea-2/resolve/main/diffusion_models/krea2_turbo_int8_convrot.safetensors",
            "sha256": "8e4eeda70dd5037ab1ba2bef6b417f9f901e26093117cf397f741fc1fdaaf3f1",
            "bytes": 13492686496u64,
        })
    }

    #[test]
    fn the_comfyui_manifest_parses() {
        let specs = parse_models(&json!([entry()]), &mounted()).unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].bytes, 13492686496);
    }

    #[test]
    fn absent_field_means_no_manifest_not_an_error() {
        assert_eq!(parse_models(&Value::Null, &mounted()).unwrap(), vec![]);
    }

    #[test]
    fn a_volume_this_session_does_not_mount_is_refused() {
        // The frame cannot use the prefetcher to write into some OTHER
        // template's store — even a perfectly fabric-namespaced one.
        let mut m = entry();
        m["volume"] = json!("kmplify-fabric-ollama");
        assert!(parse_models(&json!([m]), &mounted()).is_err());
    }

    #[test]
    fn traversal_and_absolute_paths_are_refused() {
        for bad in [
            "../escape.safetensors",
            "loras/../../escape",
            "/etc/passwd",
            "loras//x",
            "loras/./x",
            "",
            "loras/a b.safetensors",
            "loras/a'b.safetensors",
        ] {
            let mut m = entry();
            m["path"] = json!(bad);
            assert!(parse_models(&json!([m]), &mounted()).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn only_https_on_an_allow_listed_host_passes() {
        let hosts = vec!["huggingface.co".to_string()];
        assert!(manifest_url_ok(
            "https://huggingface.co/Comfy-Org/Krea-2/resolve/main/x.safetensors",
            &hosts
        ));
        for bad in [
            "http://huggingface.co/x",               // not https
            "https://evil.example/x",                // wrong host
            "https://huggingface.co.evil.example/x", // suffix trick
            "https://huggingface.co@evil.example/x", // userinfo trick
            "https://huggingface.co:8443/x",         // port games
            "https://huggingface.co",                // no path at all
            "https://huggingface.co/x'y",            // quote smuggling
            "https://huggingface.co/x y",            // whitespace
        ] {
            assert!(!manifest_url_ok(bad, &hosts), "{bad:?}");
        }
    }

    #[test]
    fn digest_and_size_must_be_usable() {
        let mut m = entry();
        m["sha256"] = json!("deadbeef");
        assert!(parse_models(&json!([m]), &mounted()).is_err());
        let mut m = entry();
        m["bytes"] = json!(0);
        assert!(parse_models(&json!([m]), &mounted()).is_err());
        let mut m = entry();
        m["bytes"] = json!(200u64 << 30);
        assert!(parse_models(&json!([m]), &mounted()).is_err());
    }

    #[test]
    fn progress_is_a_fraction_of_the_whole_manifest() {
        assert_eq!(pct(0, 0), 100.0);
        assert_eq!(pct(5, 10), 50.0);
        assert_eq!(pct(20, 10), 100.0); // a file larger than declared never overflows the bar
    }
}

#[cfg(test)]
mod isolation_and_sweep_tests {
    use super::{guard_run_args, noegress_network_name};
    use super::{orphan_names, runtimes_from_info, Isolation};

    #[test]
    fn runtimes_are_read_from_docker_info_and_container_is_always_first() {
        assert_eq!(runtimes_from_info(""), vec!["container"]);
        assert_eq!(runtimes_from_info("not json"), vec!["container"]);
        let plain = r#"{"io.containerd.runc.v2":{"path":"runc"},"runc":{"path":"runc"}}"#;
        assert_eq!(runtimes_from_info(plain), vec!["container"]);
        let with_runsc = r#"{"runc":{"path":"runc"},"runsc":{"path":"/usr/local/bin/runsc"}}"#;
        assert_eq!(runtimes_from_info(with_runsc), vec!["container", "gvisor"]);
    }

    #[test]
    fn isolation_absent_means_container_and_unknown_fails_closed() {
        assert_eq!(Isolation::from_frame(None), Some(Isolation::Container));
        assert_eq!(Isolation::from_frame(Some("")), Some(Isolation::Container));
        assert_eq!(
            Isolation::from_frame(Some("container")),
            Some(Isolation::Container)
        );
        assert_eq!(
            Isolation::from_frame(Some("GVisor")),
            Some(Isolation::Gvisor)
        );
        assert_eq!(
            Isolation::from_frame(Some("microvm")),
            Some(Isolation::Microvm)
        );
        assert_eq!(Isolation::from_frame(Some("firecracker")), None);
    }

    #[test]
    fn orphan_sweep_only_reaps_session_containers_this_process_does_not_own() {
        let listed = vec![
            "kmplify-fabric-aaaa".to_string(),
            "kmplify-fabric-bbbb".to_string(),
            "kmplify-fabric-prefetch-cccc".to_string(),
            "unrelated".to_string(),
        ];
        let live = vec!["kmplify-fabric-bbbb".to_string()];
        assert_eq!(orphan_names(&listed, &live), vec!["kmplify-fabric-aaaa"]);
        assert!(orphan_names(&[], &live).is_empty());
    }

    #[test]
    fn orphan_sweep_keeps_the_guard_of_a_live_session_and_reaps_a_dead_ones() {
        let listed = vec![
            "kmplify-fabric-bbbb".to_string(),
            "kmplify-fabric-bbbb-guard".to_string(),
            "kmplify-fabric-aaaa-guard".to_string(),
        ];
        let live = vec!["kmplify-fabric-bbbb".to_string()];
        assert_eq!(
            orphan_names(&listed, &live),
            vec!["kmplify-fabric-aaaa-guard"]
        );
    }

    #[test]
    fn guard_publishes_on_the_bridge_and_forwards_to_the_session_address() {
        let args = guard_run_args("kmplify-fabric-abc", 80, "172.30.0.2", "node-x");
        let joined = args.join(" ");
        assert!(joined.contains("--name kmplify-fabric-abc-guard"));
        assert!(joined.contains("--network bridge -p 127.0.0.1:0:80"));
        assert!(joined.contains("--cap-drop ALL"));
        assert!(joined.contains("--label kmplify.fabric.node=node-x"));
        assert!(joined.ends_with("TCP-LISTEN:80,fork,reuseaddr TCP:172.30.0.2:80"));
        assert!(!joined.contains(&noegress_network_name("kmplify-fabric-abc")));
        assert_eq!(
            noegress_network_name("kmplify-fabric-abc"),
            "kmplify-fabric-abc-net"
        );
    }
}

#[cfg(test)]
mod relay_frame_limit_tests {
    use super::*;

    /// One number across three implementations. The gateway passes
    /// `--ws-max-size 16777216`, the reference worker passes the same to
    /// `websockets.connect`, and this is the node's copy. A node that accepts
    /// more than the gateway does discovers the mismatch when a large payload
    /// closes the socket, which takes every session on the node with it.
    #[test]
    fn the_frame_cap_matches_the_gateways() {
        assert_eq!(MAX_FRAME_BYTES, 16 * 1024 * 1024);
        let cfg = gateway_ws_config();
        assert_eq!(cfg.max_message_size, Some(MAX_FRAME_BYTES));
        assert_eq!(cfg.max_frame_size, Some(MAX_FRAME_BYTES));
    }

    /// base64 grows a body by 4/3, so the body cap has to be the SMALLER
    /// number or a response just under the frame limit still produces a frame
    /// over it. This is the arithmetic that mistake hides in.
    #[test]
    fn a_body_at_the_cap_still_fits_in_a_frame() {
        let encoded = MAX_RELAY_BODY_BYTES.div_ceil(3) * 4;
        assert!(
            encoded < MAX_FRAME_BYTES,
            "a {MAX_RELAY_BODY_BYTES} byte body encodes to {encoded}, over the \
             {MAX_FRAME_BYTES} byte frame cap"
        );
        // Still a useful size, not a cap so tight it refuses ordinary work.
        const { assert!(MAX_RELAY_BODY_BYTES < MAX_FRAME_BYTES) };
        const { assert!(MAX_RELAY_BODY_BYTES > 8 * 1024 * 1024) };
    }

    /// Consumers do not authenticate to a workload with a fabric key, so the
    /// gateway strips `authorization` unless the template owns the header.
    /// The node cannot make that call (it is not told the template policy),
    /// and must therefore NOT strip it blindly, or floci stops speaking AWS
    /// and Jupyter stops accepting its own token.
    #[test]
    fn the_node_leaves_authorization_to_the_gateway() {
        assert!(!RELAY_STRIPPED_HEADERS.contains(&"authorization"));
        assert!(RELAY_STRIPPED_HEADERS.contains(&"proxy-authorization"));
        assert!(RELAY_STRIPPED_HEADERS.contains(&"host"));
    }
}

#[cfg(test)]
mod reconnect_backoff_tests {
    use super::*;

    /// The first retry is fast: a gateway redeploy is back within seconds and
    /// hosted sessions are waiting on the grace window.
    #[test]
    fn the_first_retry_is_under_a_second() {
        for e in [0u64, 1, 499, 500, u64::MAX] {
            let d = reconnect_delay(0, e);
            assert!(
                d >= Duration::from_millis(500) && d <= Duration::from_secs(1),
                "{d:?}"
            );
        }
    }

    /// Never near zero (a hammer) and never past the ceiling.
    #[test]
    fn every_delay_stays_between_half_the_step_and_the_step() {
        for attempt in 0..40u32 {
            let step = (1000u64 << attempt.min(16)).min(60_000);
            for e in [0u64, 7, 12_345, u64::MAX] {
                let ms = reconnect_delay(attempt, e).as_millis() as u64;
                assert!(
                    ms >= step / 2 && ms <= step,
                    "attempt {attempt}: {ms}ms vs step {step}"
                );
            }
        }
    }

    #[test]
    fn it_reaches_the_ceiling_and_stays_there() {
        assert!(reconnect_delay(6, u64::MAX - 1) <= RECONNECT_CEILING);
        assert!(reconnect_delay(30, 0) >= Duration::from_secs(30));
        assert!(reconnect_delay(u32::MAX, u64::MAX) <= RECONNECT_CEILING);
    }

    /// Two nodes that fail in the same instant must not dial in the same
    /// instant: that is the whole point of the jitter.
    #[test]
    fn different_entropy_spreads_the_fleet() {
        let a = reconnect_delay(5, 1);
        let b = reconnect_delay(5, 9_999);
        assert_ne!(a, b);
    }
}

#[cfg(test)]
mod session_retention_tests {
    use super::*;

    fn lost() -> Result<(), String> {
        Err("connection closed".to_string())
    }
    const GRACE: Duration = Duration::from_secs(180);

    /// The case the whole feature exists for: a gateway redeploy.
    #[test]
    fn a_lost_link_keeps_hosted_sessions() {
        assert!(keeps_sessions_across(&lost(), false, GRACE, 1));
    }

    /// Decisions tear down at once, exactly as before. An operator who stops
    /// sharing must not leave a stranger's container running for three more
    /// minutes, and a reload may be the operator switching sessions OFF.
    #[test]
    fn a_stop_a_clean_end_and_a_reload_do_not() {
        assert!(!keeps_sessions_across(&lost(), true, GRACE, 1));
        assert!(!keeps_sessions_across(&Ok(()), false, GRACE, 1));
        assert!(!keeps_sessions_across(
            &Err(RECONNECT_REQUESTED.to_string()),
            false,
            GRACE,
            1
        ));
    }

    #[test]
    fn nothing_hosted_or_grace_zero_is_the_old_behaviour() {
        assert!(!keeps_sessions_across(&lost(), false, GRACE, 0));
        assert!(!keeps_sessions_across(&lost(), false, Duration::ZERO, 3));
    }

    /// Tied to the gateway's NODE_RETURN_GRACE_S (180 s). A different number
    /// on either side throws sessions away or burns a GPU for nothing.
    #[test]
    fn the_default_grace_matches_the_gateways() {
        assert_eq!(parse_session_grace(None), Duration::from_secs(180));
        assert_eq!(parse_session_grace(Some("")), Duration::from_secs(180));
    }

    #[test]
    fn an_operator_can_shorten_or_disable_it_but_not_make_it_forever() {
        assert_eq!(parse_session_grace(Some("0")), Duration::ZERO);
        assert_eq!(parse_session_grace(Some(" 30 ")), Duration::from_secs(30));
        assert_eq!(parse_session_grace(Some("999999")), SESSION_GRACE_MAX);
        // Unreadable is the default, never "off" and never "forever".
        assert_eq!(parse_session_grace(Some("soon")), Duration::from_secs(180));
        assert_eq!(parse_session_grace(Some("-5")), Duration::from_secs(180));
    }

    /// The exact shape gateway `reconcile_node_sessions` reads.
    #[test]
    fn the_hello_announces_each_session_with_its_state() {
        let hosted = vec![
            HostedSession {
                session_id: "s-1".into(),
                template: "comfyui".into(),
                container: "kmplify-fabric-s-1".into(),
                since: 0,
                state: "running".into(),
                cpus: 2.0,
                running_since: None,
            },
            HostedSession {
                session_id: "s-2".into(),
                template: "ollama".into(),
                container: "kmplify-fabric-s-2".into(),
                since: 0,
                state: "pulling".into(),
                cpus: 1.0,
                running_since: None,
            },
        ];
        assert_eq!(
            announced_sessions(&hosted),
            json!([
                {"session": "s-1", "state": "running"},
                {"session": "s-2", "state": "pulling"},
            ])
        );
        assert_eq!(announced_sessions(&[]), json!([]));
    }

    /// The reaper really removes what was kept, on the node's own clock, and
    /// a returning link really calls it off.
    #[tokio::test(start_paused = true)]
    async fn the_grace_deadline_fires_unless_the_link_returns() {
        let sessions: Sessions = Arc::new(Mutex::new(std::collections::HashMap::new()));
        hosted_cell().lock().await.push(HostedSession {
            session_id: "grace-test-pull".into(),
            template: "echo-test".into(),
            container: "kmplify-fabric-grace-test-pull".into(),
            since: 0,
            state: "pulling".into(),
            cpus: 1.0,
            running_since: None,
        });

        // Link returns in time: nothing is touched.
        // (A paused clock auto-advances through `sleep` once every task is
        // idle, which also guarantees the reaper was polled and its timer
        // registered before time moves. `advance` alone does not.)
        arm_grace_reaper(sessions.clone(), Duration::from_secs(180));
        tokio::time::sleep(Duration::from_secs(100)).await;
        disarm_grace_reaper();
        tokio::time::sleep(Duration::from_secs(200)).await;
        assert!(hosted_cell()
            .lock()
            .await
            .iter()
            .any(|h| h.session_id == "grace-test-pull"));

        // Link never returns: the mid-pull session is dropped AND tombstoned,
        // so the detached pull cannot launch a container afterwards.
        arm_grace_reaper(sessions.clone(), Duration::from_secs(180));
        tokio::time::sleep(Duration::from_secs(181)).await;
        assert!(!hosted_cell()
            .lock()
            .await
            .iter()
            .any(|h| h.session_id == "grace-test-pull"));
        assert!(stopped_cell().lock().await.remove("grace-test-pull"));
    }
}

#[cfg(test)]
mod relay_streaming_tests {
    use super::*;

    #[test]
    fn live_streams_always_stream() {
        assert!(relay_streams("text/event-stream", Some(10)));
        assert!(relay_streams("application/x-ndjson; charset=utf-8", None));
    }

    /// The page-load case: dozens of small assets, one frame each.
    #[test]
    fn a_body_known_to_be_small_is_one_frame() {
        assert!(!relay_streams("text/html", Some(0)));
        assert!(!relay_streams(
            "application/json",
            Some(RELAY_SINGLE_FRAME_MAX)
        ));
    }

    /// The case this exists for: a 200 MB download must never be buffered,
    /// and neither may a body whose length nobody announced.
    #[test]
    fn large_and_unknown_lengths_stream() {
        assert!(relay_streams("video/mp4", Some(200 * 1024 * 1024)));
        assert!(relay_streams("image/png", Some(RELAY_SINGLE_FRAME_MAX + 1)));
        assert!(relay_streams("application/octet-stream", None));
    }

    /// A chunk frame has to fit the frame cap after base64, with room.
    #[test]
    fn one_chunk_is_far_below_the_frame_cap() {
        const { assert!(crate::flow::CHUNK_BYTES * 2 < MAX_FRAME_BYTES) };
    }
}

#[cfg(test)]
mod streamed_upload_tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A "container": reads exactly Content-Length bytes, slowly enough that
    /// the upload has to be paced, and answers with their SHA-256.
    async fn hashing_http_server() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                sock.read_exact(&mut byte).await.unwrap();
                head.push(byte[0]);
            }
            let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .expect("a declared length keeps the upload un-chunked")
                .trim()
                .parse()
                .unwrap();
            let mut hasher = Sha256::new();
            let mut got = 0usize;
            let mut buf = vec![0u8; 64 * 1024];
            while got < len {
                let n = sock.read(&mut buf).await.unwrap();
                assert!(n > 0, "body ended at {got} of {len}");
                hasher.update(&buf[..n]);
                got += n;
            }
            let body = format!("{got}:{:x}", hasher.finalize());
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });
        port
    }

    /// A "gateway": accepts the node's socket and hands back every frame.
    async fn gateway_socket() -> (
        Arc<Mutex<WsSink>>,
        tokio::sync::mpsc::UnboundedReceiver<Value>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
            while let Some(Ok(Message::Text(t))) = ws.next().await {
                let _ = tx.send(serde_json::from_str::<Value>(&t).unwrap());
            }
        });
        let (ws, _) = connect_async(&url).await.unwrap();
        let (write, _read) = ws.split();
        (Arc::new(Mutex::new(write)), rx)
    }

    /// 24 MiB through a 1 MiB window: byte-exact at the container, credit
    /// reported back for it, and never more than two windows queued here.
    #[tokio::test]
    async fn a_large_upload_reaches_the_container_byte_exact_under_credit() {
        let _serial = crate::flow::TEST_LOCK.lock().await;
        const WINDOW: usize = 1024 * 1024;
        const TOTAL: usize = 24 * 1024 * 1024;
        crate::flow::connected(Some(WINDOW));

        let port = hashing_http_server().await;
        let (sink, mut frames) = gateway_socket().await;
        let sessions: Sessions = Arc::new(Mutex::new(std::collections::HashMap::new()));
        sessions
            .lock()
            .await
            .insert("s-up".into(), ("kmplify-fabric-s-up".into(), port));

        let frame = json!({
            "type": "http", "session": "s-up", "req_id": "r-up", "method": "POST",
            "path": "/upload", "query": "", "headers": {"content-type": "application/octet-stream"},
            "body_stream": true, "body_length": TOTAL,
        });
        let rx = crate::flow::upload_open("r-up");
        let relay = tokio::spawn(relay_http(
            sink,
            sessions,
            crate::tls::new_http_client(),
            frame,
            Some(rx),
        ));

        // The gateway's side of the bargain: send while there is credit,
        // wait for a grant when there is not.
        let mut expect = Sha256::new();
        let mut credit = WINDOW;
        let mut sent = 0usize;
        let mut granted = 0u64;
        let mut response = None;
        while sent < TOTAL {
            let n = crate::flow::CHUNK_BYTES.min(TOTAL - sent);
            while credit < n {
                let f = frames
                    .recv()
                    .await
                    .expect("the node stopped granting credit");
                if f["type"] == "credit" {
                    assert_eq!(f["stream"], "r-up");
                    credit += f["bytes"].as_u64().unwrap() as usize;
                    granted += f["bytes"].as_u64().unwrap();
                }
            }
            let chunk: Vec<u8> = (0..n).map(|i| ((sent + i) % 251) as u8).collect();
            expect.update(&chunk);
            assert!(
                crate::flow::upload_push("r-up", chunk),
                "refused inside its credit"
            );
            credit -= n;
            sent += n;
        }
        crate::flow::upload_end("r-up", false);

        while response.is_none() {
            let f = frames.recv().await.expect("no response frame");
            match f["type"].as_str() {
                Some("credit") => granted += f["bytes"].as_u64().unwrap(),
                Some("http_resp") => response = Some(f),
                _ => {}
            }
        }
        relay.await.unwrap();
        let response = response.unwrap();
        assert_eq!(response["status"], 200);
        let body =
            String::from_utf8(b64_decode(response["body_b64"].as_str().unwrap()).unwrap()).unwrap();
        assert_eq!(body, format!("{TOTAL}:{:x}", expect.finalize()));
        // What is GUARANTEED, and no more: the sender starts with one window,
        // so it cannot have sent everything unless at least TOTAL - WINDOW
        // came back as grants. `>` here was a race, not an invariant: credit
        // frames the node sends after its response arrive after this test
        // has stopped reading, and whether the last batch is counted depends
        // on scheduling. It passed on the Mac it was written on and failed on
        // CI's Linux and Windows runners, with the upload itself byte-exact.
        assert!(
            granted as usize >= TOTAL - WINDOW,
            "granted only {granted} of {TOTAL}"
        );
        assert!(granted as usize <= TOTAL, "granted more than was sent");
        crate::flow::connected(None);
    }

    /// An aborted upload must reach the container as a FAILED request.
    #[tokio::test]
    async fn an_aborted_upload_fails_the_request_instead_of_sending_half_a_body() {
        let _serial = crate::flow::TEST_LOCK.lock().await;
        crate::flow::connected(Some(1024 * 1024));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut sink = Vec::new();
            let _ = sock.read_to_end(&mut sink).await;
        });
        let (sink, mut frames) = gateway_socket().await;
        let sessions: Sessions = Arc::new(Mutex::new(std::collections::HashMap::new()));
        sessions
            .lock()
            .await
            .insert("s-ab".into(), ("kmplify-fabric-s-ab".into(), port));
        let frame = json!({
            "type": "http", "session": "s-ab", "req_id": "r-ab", "method": "POST",
            "path": "/upload", "query": "", "headers": {}, "body_stream": true,
            "body_length": 10 * 1024 * 1024,
        });
        let rx = crate::flow::upload_open("r-ab");
        let relay = tokio::spawn(relay_http(
            sink,
            sessions,
            crate::tls::new_http_client(),
            frame,
            Some(rx),
        ));
        assert!(crate::flow::upload_push("r-ab", vec![7u8; 1024]));
        crate::flow::upload_end("r-ab", true);
        let resp = loop {
            let f = frames.recv().await.expect("no response frame");
            if f["type"] == "http_resp" {
                break f;
            }
        };
        relay.await.unwrap();
        assert_eq!(resp["status"], 502);
        crate::flow::connected(None);
    }
}

#[cfg(test)]
mod relay_slot_tests {
    use super::*;
    use std::sync::atomic::Ordering;

    /// Slots run out at the cap and come back when a relay ends, including
    /// when it ends by being dropped mid-flight.
    #[test]
    fn slots_are_bounded_and_returned() {
        let _serial = crate::flow::TEST_LOCK.blocking_lock();
        let before = RELAYS_IN_FLIGHT.load(Ordering::Acquire);
        let mut held = Vec::new();
        while let Some(slot) = RelaySlot::take() {
            held.push(slot);
            assert!(held.len() <= MAX_RELAYS_IN_FLIGHT);
        }
        assert_eq!(before + held.len(), MAX_RELAYS_IN_FLIGHT);
        assert!(RelaySlot::take().is_none());
        held.pop();
        assert!(RelaySlot::take().is_some());
        drop(held);
        assert_eq!(RELAYS_IN_FLIGHT.load(Ordering::Acquire), before);
    }
}

#[cfg(test)]
mod signed_catalog_enforcement_tests {
    use super::*;
    use crate::catalog::{Catalog, Entry};

    const DIGEST: &str = "sha256:abababababababababababababababababababababababababababababababab";

    fn catalog() -> Catalog {
        let mut c = Catalog {
            version: 7,
            publisher: "kmplify".into(),
            ..Default::default()
        };
        c.entries.insert(
            "brand-new".into(),
            Entry {
                repository: "good/brand-new".into(),
                network: Network::Egress,
                digest: Some(DIGEST.into()),
            },
        );
        c.entries.insert(
            "quiet-new".into(),
            Entry {
                repository: "good/quiet".into(),
                network: Network::None,
                digest: None,
            },
        );
        c.revoked.insert("ollama".into());
        c
    }

    /// The point of the whole lane: a template this build has never heard of
    /// runs, under its publisher's repository and nothing else.
    #[test]
    fn a_signed_entry_admits_a_template_this_build_predates() {
        let c = catalog();
        assert!(!image_allowed_with(None, "brand-new", "good/brand-new:1"));
        assert!(image_allowed_with(
            Some(&c),
            "brand-new",
            "good/brand-new:1"
        ));
        assert!(image_allowed_with(
            Some(&c),
            "brand-new",
            "docker.io/good/brand-new:2"
        ));
        assert!(!image_allowed_with(
            Some(&c),
            "brand-new",
            "evil/brand-new:1"
        ));
        assert!(!image_allowed_with(
            Some(&c),
            "quiet-new",
            "good/brand-new:1"
        ));
    }

    /// Withdrawing an image without a node release.
    #[test]
    fn revocation_beats_even_a_compiled_in_pin() {
        let c = catalog();
        assert!(image_allowed_with(None, "ollama", "ollama/ollama:latest"));
        assert!(!image_allowed_with(
            Some(&c),
            "ollama",
            "ollama/ollama:latest"
        ));
        // Everything else compiled in is untouched by an unrelated catalog.
        assert!(image_allowed_with(
            Some(&c),
            "echo-test",
            "traefik/whoami:latest"
        ));
    }

    /// Which bytes run here is the publisher's statement, not the gateway's.
    #[test]
    fn a_pinned_digest_replaces_whatever_tag_the_gateway_sent() {
        let c = catalog();
        assert_eq!(
            image_to_pull_with(Some(&c), "brand-new", "good/brand-new:latest"),
            format!("good/brand-new@{DIGEST}")
        );
        assert_eq!(
            image_to_pull_with(Some(&c), "quiet-new", "good/quiet:3"),
            "good/quiet:3"
        );
        assert_eq!(
            image_to_pull_with(None, "brand-new", "good/brand-new:latest"),
            "good/brand-new:latest"
        );
    }

    #[test]
    fn a_catalog_sets_the_ceiling_only_for_templates_it_added() {
        let c = catalog();
        assert_eq!(
            network_with(Some(&c), "brand-new", Network::Egress),
            Network::Egress
        );
        assert_eq!(
            network_with(Some(&c), "quiet-new", Network::Egress),
            Network::None
        );
        assert_eq!(
            network_with(None, "brand-new", Network::Egress),
            Network::None
        );
        // echo-test is compiled in with no network; nothing signed widens it.
        let mut wide = catalog();
        wide.entries.insert(
            "echo-test".into(),
            Entry {
                repository: "traefik/whoami".into(),
                network: Network::Egress,
                digest: None,
            },
        );
        assert_eq!(
            network_with(Some(&wide), "echo-test", Network::Egress),
            Network::None
        );
    }

    /// Kata's names mean a VM; nothing else does, and an unknown runtime is
    /// never promoted to a promise made to a consumer.
    #[test]
    fn kata_runtimes_are_the_microvm_rung_and_nothing_else_is() {
        assert_eq!(runtimes_from_info(r#"{"runc":{}}"#), vec!["container"]);
        assert_eq!(
            runtimes_from_info(r#"{"runc":{},"runsc":{},"kata-clh":{}}"#),
            vec!["container", "gvisor", "microvm"]
        );
        assert_eq!(
            runtimes_from_info(r#"{"runc":{},"totally-a-vm":{},"firecracker":{}}"#),
            vec!["container"]
        );
        let both: serde_json::Map<String, Value> =
            serde_json::from_str(r#"{"kata-fc":{},"kata-qemu":{}}"#).unwrap();
        // Firecracker last: it cannot pass a GPU through.
        assert_eq!(microvm_runtime(&both), Some("kata-qemu"));
    }
}

#[cfg(test)]
mod identity_heal_tests {
    use super::*;

    /// The regression: gateway loses its registry, node heals, runs for a
    /// week, gateway loses it again. The second time has to heal too.
    #[test]
    fn a_welcomed_connection_re_arms_the_heal() {
        let mut healed = false;
        // First loss: heal.
        assert!(should_reregister(AUTH_REJECTED, healed));
        healed = true;
        // Rejected again straight away: do NOT spin, back off instead.
        assert!(!should_reregister(AUTH_REJECTED, healed));
        // The gateway then welcomes a connection...
        WELCOMED.store(true, std::sync::atomic::Ordering::Release);
        if session_was_welcomed() {
            healed = false;
        }
        // ...so the next registry loss heals again.
        assert!(should_reregister(AUTH_REJECTED, healed));
        // The mark is consumed: a later failed dial is not "welcomed".
        assert!(!session_was_welcomed());
    }

    #[test]
    fn only_a_rejected_identity_triggers_a_re_registration() {
        assert!(!should_reregister("connection closed", false));
        assert!(!should_reregister(RECONNECT_REQUESTED, false));
    }
}

#[cfg(test)]
mod work_receipt_tests {
    use super::*;

    fn hosted(id: &str, state: &str, running_since: Option<i64>) -> HostedSession {
        HostedSession {
            session_id: id.into(),
            template: "echo-test".into(),
            container: format!("kmplify-fabric-{id}"),
            since: 900,
            state: state.into(),
            cpus: 1.0,
            running_since,
        }
    }

    #[test]
    fn a_running_session_gets_a_receipt_that_verifies_under_the_node_key() {
        let key = crate::identity::NodeKey::generate();
        let r = work_receipts(
            Some(&key),
            "node-1",
            &[hosted("s-1", "running", Some(1000))],
            1090,
        );
        assert_eq!(r.len(), 1);
        assert_eq!(r[0]["session"], "s-1");
        assert_eq!(r[0]["running_s"], 90);
        assert_eq!(r[0]["ts"], 1090);
        let canonical =
            crate::identity::canonical_receipt("node-1", &key.public_hex(), "s-1", 90, 1090);
        assert!(crate::identity::verify(
            &key.public_hex(),
            crate::identity::PURPOSE_NODE_RECEIPT,
            &canonical,
            r[0]["sig"].as_str().unwrap()
        ));
        // Not under another purpose: a receipt can never be replayed as a hello.
        assert!(!crate::identity::verify(
            &key.public_hex(),
            crate::identity::PURPOSE_NODE_HELLO,
            &canonical,
            r[0]["sig"].as_str().unwrap()
        ));
    }

    /// Pull time is not compute, and a node without a key says nothing.
    #[test]
    fn only_running_time_is_attested_and_only_with_a_key() {
        let key = crate::identity::NodeKey::generate();
        let list = [
            hosted("pulling", "pulling", None),
            hosted("odd", "running", None),
            hosted("future", "running", Some(5000)),
        ];
        assert!(work_receipts(Some(&key), "n", &list, 1090).is_empty());
        assert!(work_receipts(None, "n", &[hosted("s", "running", Some(1))], 1090).is_empty());
    }

    /// The literal the gateway's test also pins, so the two canonical forms
    /// cannot drift apart silently.
    #[test]
    fn the_canonical_form_is_the_one_the_gateway_rebuilds() {
        assert_eq!(
            String::from_utf8(crate::identity::canonical_receipt(
                "n-1", "ab", "s-1", 90, 1090
            ))
            .unwrap(),
            r#"{"node_id":"n-1","pubkey":"ab","running_s":90,"session":"s-1","ts":1090}"#
        );
    }
}

#[cfg(test)]
mod container_hardening_tests {
    use super::*;

    #[test]
    fn a_numeric_non_root_user_is_accepted() {
        assert_eq!(session_user(Some("65534")).as_deref(), Some("65534"));
        assert_eq!(session_user(Some("1001:0")).as_deref(), Some("1001:0"));
        assert_eq!(
            session_user(Some(" 1000:1000 ")).as_deref(),
            Some("1000:1000")
        );
    }

    /// The value arrives over a socket and becomes a docker argument.
    #[test]
    fn root_names_and_anything_clever_are_refused() {
        for bad in [
            "0",
            "0:0",
            "00",
            "root",
            "nobody",
            "",
            ":",
            "1000:",
            ":1000",
            "1:2:3",
            "1000 --privileged",
            "-1",
            "1000;id",
            "99999999999",
            "1e3",
        ] {
            assert_eq!(session_user(Some(bad)), None, "{bad:?}");
        }
        assert_eq!(session_user(None), None);
    }

    /// A tag is a name somebody else can move; the guard sits in the data
    /// path of every no-egress session on the node.
    #[test]
    fn the_guard_image_is_pinned_by_digest() {
        let (_, digest) = GUARD_IMAGE
            .split_once("@sha256:")
            .expect("pinned by digest");
        assert_eq!(digest.len(), 64);
        assert!(digest.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(GUARD_IMAGE.starts_with("alpine/socat:"));
    }
}

#[cfg(test)]
mod sealed_job_tests {
    use super::*;
    use base64::Engine;

    const NODE_PUBKEY: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
    /// The timestamp the Python client authenticated in the pinned request.
    const SEALED_AT: u64 = 1_800_000_000;

    fn guard() -> crate::envelope::ReplayGuard {
        crate::envelope::ReplayGuard::new(SEALED_AT - 10)
    }

    /// `open_sealed_job` at the moment the pinned request was fresh.
    fn open_now(
        e: Option<&NodeEnvelope>,
        kind: &str,
        payload: &Value,
    ) -> Result<(Value, crate::envelope::ResponseSealer), &'static str> {
        open_sealed_job(e, kind, payload, SEALED_AT + 1, &mut guard())
    }

    fn envelope() -> NodeEnvelope {
        NodeEnvelope {
            key: crate::envelope::EnvelopeKey::from_seed_hex(
                "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
            )
            .unwrap(),
            // A node offering suite 1 only (before v5.1, or one that could
            // not store the second key).
            hybrid: None,
            node_pubkey_hex: NODE_PUBKEY.into(),
        }
    }

    /// The job payload exactly as the gateway forwards it, sealed by the
    /// Python reference client (the literal src/envelope.rs also pins).
    fn sealed_payload() -> Value {
        let b64 = |hex: &str| {
            base64::engine::general_purpose::STANDARD
                .encode(crate::functions::hex_decode(hex).unwrap())
        };
        json!({
            "model": "llama3.1:8b", "stream": true,
            "sealed": {"suite": 1, "key_id": "01520b9fd72dc69a", "ts": SEALED_AT, "enc": b64("37fda3567bdbd628e88668c3c8d7e97d1d1253b6d4ea6d44c150f741f1bf4431"), "ct": b64("00e4c3a6a39797dfae9350fa0c89888de245e831a4d9e5f127702ae711af08b0588522efb7ba03cdae8e7c530056cc536e308460447fae3349eaa50dc27493b1d2b339036afa5169a35b401e29f43840d592f9b183e0ae978eec0d33616dbf68bebceb74c1563f0811")},
        })
    }

    /// A v5.1 node: suite 1 and the post-quantum hybrid suite 2.
    fn envelope_hybrid() -> NodeEnvelope {
        NodeEnvelope {
            hybrid: crate::envelope::HybridKey::from_seed_hex(
                "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
            ),
            ..envelope()
        }
    }

    /// The suite 2 job payload as the gateway forwards it, sealed by the
    /// Python reference client (src/fixtures/envelope-suite2-python.json).
    fn sealed_payload_hybrid() -> Value {
        let v: Value =
            serde_json::from_str(include_str!("fixtures/envelope-suite2-python.json")).unwrap();
        let b64 = |k: &str| {
            base64::engine::general_purpose::STANDARD
                .encode(crate::functions::hex_decode(v[k].as_str().unwrap()).unwrap())
        };
        json!({
            "model": "llama3.1:8b", "stream": true,
            "sealed": {"suite": 2, "key_id": v["key_id"], "ts": SEALED_AT, "enc": b64("enc"), "ct": b64("ct")},
        })
    }

    #[test]
    fn a_v5_1_node_opens_both_suites_and_old_consumers_keep_working() {
        let e = envelope_hybrid();
        let (inner, _) = open_now(Some(&e), "chat", &sealed_payload_hybrid()).unwrap();
        assert_eq!(inner["messages"][0]["content"], "hello node");
        // The suite 1 request of a consumer that predates v5.1, on the same node.
        let (inner, _) = open_now(Some(&e), "chat", &sealed_payload()).unwrap();
        assert_eq!(inner["messages"][0]["content"], "hello node");
        // A node without the second key: suite 2 is unsupported, not refused,
        // so a client can tell it should fall back.
        assert_eq!(
            open_now(Some(&envelope()), "chat", &sealed_payload_hybrid()).err(),
            Some(SEALED_UNSUPPORTED)
        );
    }

    #[test]
    fn a_hybrid_sealed_job_refuses_what_suite_1_refuses() {
        let e = envelope_hybrid();
        // Sealed to the suite 1 key id but labelled suite 2 (or the other way
        // round): the key id of the named suite decides.
        let mut cross = sealed_payload_hybrid();
        cross["sealed"]["key_id"] = json!(e.key.key_id());
        assert_eq!(
            open_now(Some(&e), "chat", &cross).err(),
            Some(SEALED_KEY_CHANGED)
        );
        let mut cross = sealed_payload();
        cross["sealed"]["suite"] = json!(2);
        assert_eq!(
            open_now(Some(&e), "chat", &cross).err(),
            Some(SEALED_KEY_CHANGED)
        );
        let mut swapped = sealed_payload_hybrid();
        swapped["model"] = json!("gpt-oss:120b");
        assert_eq!(
            open_now(Some(&e), "chat", &swapped).err(),
            Some(SEALED_REFUSED)
        );
        let mut g = guard();
        assert!(open_sealed_job(
            Some(&e),
            "chat",
            &sealed_payload_hybrid(),
            SEALED_AT + 1,
            &mut g
        )
        .is_ok());
        assert_eq!(
            open_sealed_job(
                Some(&e),
                "chat",
                &sealed_payload_hybrid(),
                SEALED_AT + 2,
                &mut g
            )
            .err(),
            Some(SEALED_REFUSED),
            "replay"
        );
    }

    /// A key file from before v5.1 gains the X-Wing seed and keeps its suite
    /// 1 seed, so the suite 1 key every consumer cached stays valid.
    #[tokio::test]
    async fn an_old_key_file_gains_the_hybrid_key_and_keeps_its_suite_1_key() {
        let dir = std::env::temp_dir().join(format!(
            "kmplify-envelope-keys-{}-{}",
            std::process::id(),
            crate::identity::now_s()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let creds = dir.join("credentials.json");
        let seed = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
        std::fs::write(
            dir.join("envelope_key.json"),
            json!({"seed": seed, "created": 1}).to_string(),
        )
        .unwrap();
        let (key, hybrid) = load_or_create_envelope_key(&creds).await.unwrap();
        assert_eq!(key.seed_hex(), seed);
        let hybrid = hybrid.expect("a second key was made and stored");
        let stored: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("envelope_key.json")).unwrap())
                .unwrap();
        assert_eq!(stored["seed"], seed);
        assert_eq!(stored["created"], 1);
        assert_eq!(stored["seed_pq"], hybrid.seed_hex());
        // The next start reads both back unchanged.
        let (again, again_pq) = load_or_create_envelope_key(&creds).await.unwrap();
        assert_eq!(again.key_id(), key.key_id());
        assert_eq!(again_pq.unwrap().key_id(), hybrid.key_id());
        // A fresh node makes both at once.
        std::fs::remove_file(dir.join("envelope_key.json")).unwrap();
        let (fresh, fresh_pq) = load_or_create_envelope_key(&creds).await.unwrap();
        assert_ne!(fresh.key_id(), key.key_id());
        assert!(fresh_pq.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_sealed_job_becomes_the_request_the_consumer_wrote() {
        let (inner, _) = open_now(Some(&envelope()), "chat", &sealed_payload()).unwrap();
        assert_eq!(inner["messages"][0]["content"], "hello node");
        assert_eq!(inner["model"], "llama3.1:8b");
    }

    /// The gateway forwards `model` and `stream` in the clear and schedules by
    /// them. Changing either must not run the job under terms the consumer
    /// did not write.
    #[test]
    fn a_relay_that_changes_the_routing_metadata_gets_a_refusal() {
        let e = envelope();
        let mut swapped = sealed_payload();
        swapped["model"] = json!("gpt-oss:120b");
        assert_eq!(
            open_now(Some(&e), "chat", &swapped).err(),
            Some(SEALED_REFUSED)
        );
        let mut unstreamed = sealed_payload();
        unstreamed["stream"] = json!(false);
        assert_eq!(
            open_now(Some(&e), "chat", &unstreamed).err(),
            Some(SEALED_REFUSED)
        );
        assert_eq!(
            open_now(Some(&e), "embeddings", &sealed_payload()).err(),
            Some(SEALED_REFUSED)
        );
    }

    /// A rotated key is the one failure a client can fix, so it is the one
    /// that says what it is. Everything else is the same refusal.
    #[test]
    fn refusals_are_codes_and_only_a_key_change_is_distinguishable() {
        let e = envelope();
        let mut rotated = sealed_payload();
        rotated["sealed"]["key_id"] = json!("ffffffffffffffff");
        assert_eq!(
            open_now(Some(&e), "chat", &rotated).err(),
            Some(SEALED_KEY_CHANGED)
        );
        let mut suite = sealed_payload();
        suite["sealed"]["suite"] = json!(2);
        assert_eq!(
            open_now(Some(&e), "chat", &suite).err(),
            Some(SEALED_UNSUPPORTED)
        );
        assert_eq!(
            open_now(None, "chat", &sealed_payload()).err(),
            Some(SEALED_UNSUPPORTED)
        );
        let mut junk = sealed_payload();
        junk["sealed"]["ct"] = json!("not base64 !!");
        assert_eq!(
            open_now(Some(&e), "chat", &junk).err(),
            Some(SEALED_REFUSED)
        );
    }

    /// The relay replays a captured request. It must be refused BEFORE a job
    /// runs: a second answer under the same key and nonces breaks AES-GCM.
    #[test]
    fn a_replayed_sealed_job_is_refused_before_anything_runs() {
        let e = envelope();
        let mut g = guard();
        assert!(
            open_sealed_job(Some(&e), "chat", &sealed_payload(), SEALED_AT + 1, &mut g).is_ok()
        );
        assert_eq!(
            open_sealed_job(Some(&e), "chat", &sealed_payload(), SEALED_AT + 2, &mut g).err(),
            Some(SEALED_REFUSED)
        );
        // Stale, or from before this process started: refused as well.
        assert_eq!(
            open_sealed_job(
                Some(&e),
                "chat",
                &sealed_payload(),
                SEALED_AT + 10_000,
                &mut guard()
            )
            .err(),
            Some(SEALED_REFUSED)
        );
        let mut restarted = crate::envelope::ReplayGuard::new(SEALED_AT + 5);
        assert_eq!(
            open_sealed_job(
                Some(&e),
                "chat",
                &sealed_payload(),
                SEALED_AT + 6,
                &mut restarted
            )
            .err(),
            Some(SEALED_REFUSED)
        );
        // The timestamp is authenticated: a relay cannot freshen it.
        let mut freshened = sealed_payload();
        freshened["sealed"]["ts"] = json!(SEALED_AT + 9_000);
        assert_eq!(
            open_sealed_job(
                Some(&e),
                "chat",
                &freshened,
                SEALED_AT + 9_001,
                &mut guard()
            )
            .err(),
            Some(SEALED_REFUSED)
        );
    }

    /// Every frame that can carry content is sealed, in order, and nothing
    /// readable is left beside the ciphertext.
    #[test]
    fn everything_a_sealed_job_sends_back_is_sealed() {
        let (_, mut sealer) = open_now(Some(&envelope()), "chat", &sealed_payload()).unwrap();
        let chunk = seal_job_frame(
            &mut sealer,
            json!({"type": "chunk", "id": "j", "data": {"choices": [{"delta": {"content": "secret answer"}}]}}),
        );
        assert_eq!(chunk["id"], "j");
        assert_eq!(chunk["data"]["sealed"]["n"], 0);
        assert_eq!(chunk["data"]["sealed"]["k"], "chunk");
        assert!(!chunk.to_string().contains("secret answer"));
        let err = seal_job_frame(
            &mut sealer,
            json!({"type": "error", "id": "j", "message": "upstream said: your prompt 'secret' was too long"}),
        );
        assert!(!err.to_string().contains("secret"));
        assert_eq!(err["sealed"]["n"], 1);
        assert_eq!(err["sealed"]["k"], "error");
        let done = seal_job_frame(
            &mut sealer,
            json!({"type": "done", "id": "j", "data": null}),
        );
        assert_eq!(done["data"]["sealed"]["n"], 2);
        // Frames with no content pass through untouched.
        let other = json!({"type": "pong"});
        assert_eq!(seal_job_frame(&mut sealer, other.clone()), other);
    }
}

#[cfg(test)]
mod gateway_tls_tests {
    //! Audit F7: the node would talk to its gateway in the clear.
    //!
    //! `gateway_url.replacen("http", "ws", 1)` turned http into ws with no
    //! comment and no check, so a misconfigured PROVIDER_GATEWAY_URL simply
    //! worked. That channel carries the node's registration token and the job
    //! frames that decide what `docker run` is handed, so in plaintext both
    //! are readable AND writable by anyone on the path.

    use super::*;

    #[test]
    fn https_is_always_fine() {
        assert!(check_gateway_url("https://fabric.kmplify.io").is_ok());
        assert!(check_gateway_url("https://fabric.kmplify.io/").is_ok());
        assert!(check_gateway_url("https://gw.example.com:8443/base").is_ok());
    }

    #[test]
    fn plaintext_to_a_public_address_is_refused() {
        for url in [
            "http://fabric.kmplify.io",
            "http://example.com/fabric",
            "http://8.8.8.8:9000",
        ] {
            let err = check_gateway_url(url).expect_err("{url} should be refused");
            assert!(
                err.contains("plaintext"),
                "unhelpful error for {url}: {err}"
            );
        }
    }

    #[test]
    fn plaintext_to_loopback_and_lan_still_works() {
        // A LAN cluster's master and a developer's own box are real, and
        // neither leaves the building. Refusing these would push people to
        // disable the check rather than fix anything.
        for url in [
            "http://localhost:4321",
            "http://127.0.0.1:4321/fabric",
            "http://[::1]:4321",
            "http://192.168.1.42:18100",
            "http://10.1.2.3:8080",
            "http://172.16.5.4:8080",
            "http://mymachine.local:4321",
        ] {
            assert!(
                check_gateway_url(url).is_ok(),
                "{url} was refused but is local/private"
            );
        }
    }

    #[test]
    fn a_public_host_cannot_hide_behind_userinfo() {
        // http://127.0.0.1@evil.example.com/ connects to evil.example.com.
        // Parsing the host as "everything before the first colon" would read
        // it as loopback and wave it through.
        let err = check_gateway_url("http://127.0.0.1@evil.example.com/fabric")
            .expect_err("userinfo must not disguise the host");
        assert!(err.contains("plaintext"), "{err}");
    }

    #[test]
    fn a_public_host_cannot_hide_behind_a_path() {
        let err = check_gateway_url("http://evil.example.com/127.0.0.1")
            .expect_err("a path must not be read as the host");
        assert!(err.contains("plaintext"), "{err}");
    }

    #[test]
    fn nonsense_is_refused_rather_than_assumed() {
        assert!(check_gateway_url("").is_err());
        assert!(check_gateway_url("   ").is_err());
        assert!(check_gateway_url("fabric.kmplify.io").is_err());
        assert!(check_gateway_url("ws://fabric.kmplify.io").is_err());
        assert!(check_gateway_url("file:///etc/passwd").is_err());
    }

    #[test]
    fn the_shipped_default_passes_its_own_rule() {
        // If the public fabric URL ever changed to http, this is the test that
        // would say so rather than every node silently going plaintext.
        assert!(check_gateway_url(crate::PUBLIC_FABRIC_URL).is_ok());
    }
}

#[cfg(test)]
mod disk_measure_tests {
    use super::*;

    /// The fallback runs unattended on a provider's machine, so it must mount
    /// nothing but fabric volumes, read-only, with no network and no pull.
    #[test]
    fn du_fallback_mounts_only_fabric_volumes_read_only() {
        let vols = vec![
            "kmplify-fabric-comfyui-models".to_string(),
            "kmplify-fabric-ollama".to_string(),
        ];
        let args = du_measure_args(&vols);
        let mounts: Vec<&String> = args.iter().filter(|a| a.contains(":/v/")).collect();
        assert_eq!(mounts.len(), 2);
        for m in mounts {
            assert!(m.starts_with("kmplify-fabric-"), "{m}");
            assert!(m.ends_with(":ro"), "{m}");
        }
        assert!(args.windows(2).any(|w| w[0] == "--pull" && w[1] == "never"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--network" && w[1] == "none"));
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--cap-drop" && w[1] == "ALL"));
        assert!(args.contains(&"alpine:3.20".to_string()));
        assert!(args.last().unwrap().starts_with("du -sk /v/*"));
    }

    /// No fabric volumes means nothing to mount: the caller short-circuits to
    /// zero, and the arg builder must not produce a bare `-v`.
    #[test]
    fn du_fallback_with_no_volumes_mounts_nothing() {
        let args = du_measure_args(&[]);
        assert!(!args.iter().any(|a| a == "-v"));
    }

    /// du reports KiB; docker reports SI megabytes. The two measures feed
    /// the same disk_used_mb, so they have to agree on the unit.
    #[test]
    fn du_total_is_reported_in_docker_units() {
        assert_eq!(parse_du_total_mb("0\n").unwrap(), 0);
        // 1 GiB of KiB blocks is 1074 SI megabytes, which is what
        // `docker system df` prints for the same bytes.
        assert_eq!(parse_du_total_mb("1048576\n").unwrap(), 1074);
        assert!(parse_du_total_mb("du: cannot access").is_err());
        assert!(parse_du_total_mb("").is_err());
    }
}

#[cfg(test)]
mod close_frame_tests {
    use super::*;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;

    /// 4003 is the one close an operator can fix; it must be spelled out.
    #[test]
    fn superseded_close_names_the_duplicate_identity() {
        let f = CloseFrame {
            code: CloseCode::from(SUPERSEDED_CLOSE_CODE),
            reason: "".into(),
        };
        let msg = describe_close(Some(&f));
        assert!(msg.contains("identity"), "{msg}");
        assert!(msg.contains("KMPLIFY_NODE_DIR"), "{msg}");
    }

    /// Every other close carries its code and reason through unchanged.
    #[test]
    fn other_closes_carry_code_and_reason() {
        let f = CloseFrame {
            code: CloseCode::from(4002),
            reason: "no pong".into(),
        };
        assert_eq!(
            describe_close(Some(&f)),
            "gateway closed the connection (4002: no pong)"
        );
        let f = CloseFrame {
            code: CloseCode::from(4002),
            reason: "".into(),
        };
        assert_eq!(
            describe_close(Some(&f)),
            "gateway closed the connection (4002)"
        );
        assert_eq!(describe_close(None), "connection closed");
    }
}

#[cfg(test)]
mod usage_sample_tests {
    use super::*;

    #[test]
    fn a_stats_line_becomes_cpu_percent_and_megabytes() {
        let (name, cpu, mem) =
            parse_stats_line("kmplify-s-ab12\t42.50%\t310.2MiB / 7.654GiB").unwrap();
        assert_eq!(name, "kmplify-s-ab12");
        assert_eq!(cpu, 42.5);
        assert!((mem - 310.2).abs() < 1e-9);
        let (_, cpu, mem) = parse_stats_line("x\t180.04%\t1.5GiB / 16GiB").unwrap();
        assert_eq!(cpu, 180.04);
        assert_eq!(mem, 1536.0);
    }

    #[test]
    fn memory_units_convert_to_megabytes() {
        assert_eq!(parse_mem_mb("0B"), Some(0.0));
        assert_eq!(parse_mem_mb("512KiB"), Some(0.5));
        assert_eq!(parse_mem_mb("2GiB"), Some(2048.0));
        assert!((parse_mem_mb("1GB").unwrap() - 953.674).abs() < 0.001);
        assert!((parse_mem_mb("500kB").unwrap() - 0.4768).abs() < 0.001);
        assert_eq!(parse_mem_mb("12 parsecs"), None);
        assert_eq!(parse_mem_mb(""), None);
    }

    #[test]
    fn broken_lines_are_dropped() {
        for line in [
            "",
            "name only",
            "x\t--\t-- / --",
            "x\tfast%\t1MiB / 2MiB",
            "\t1%\t1MiB / 2MiB",
            "x\t-3%\t1MiB / 2MiB",
        ] {
            assert!(parse_stats_line(line).is_none(), "{line:?}");
        }
    }
}

#[cfg(test)]
mod builtin_model_tests {
    use super::*;

    #[test]
    fn comfyui_without_a_gateway_manifest_gets_its_default_workflow_models() {
        let mounts: std::collections::HashSet<String> =
            ["kmplify-fabric-comfyui-cu126", COMFYUI_MODELS_VOLUME]
                .iter()
                .map(|s| s.to_string())
                .collect();
        let specs = parse_models(&session_manifest(&json!({}), "comfyui"), &mounts).unwrap();
        assert_eq!(specs.len(), 3);
        assert!(specs
            .iter()
            .any(|s| s.path == "diffusion_models/z_image_turbo_bf16.safetensors"));
        // The frame's own manifest wins, and other templates get nothing.
        assert!(parse_models(
            &session_manifest(&json!({"models": []}), "comfyui"),
            &mounts
        )
        .unwrap()
        .is_empty());
        assert!(session_manifest(&json!({}), "ollama").is_null());
    }
}

/// DSGVO (provider terms, "what a provider machine keeps"): document jobs
/// need the terms, and no job's text, image or reply reaches a log line.
#[cfg(test)]
mod document_terms_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const MARK: &str = "DSGVO-CANARY-7f3a91";

    async fn fake_engine(status: &'static str, content_type: &'static str, body: String) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = l.accept().await {
                let body = body.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 65536];
                    let mut got = Vec::new();
                    loop {
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        got.extend_from_slice(&buf[..n]);
                        let text = String::from_utf8_lossy(&got);
                        if let Some(h) = text.find("\r\n\r\n") {
                            let len = text[..h]
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                                })
                                .unwrap_or(0);
                            if got.len() >= h + 4 + len {
                                break;
                            }
                        }
                    }
                    let head = format!("HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(body.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    async fn run(base: &str, frame: Value) -> Vec<Value> {
        run_watched(base, frame, crate::host::ObservedJob::none()).await
    }

    async fn run_watched(
        base: &str,
        frame: Value,
        job: Arc<crate::host::ObservedJob>,
    ) -> Vec<Value> {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let far = tokio::spawn(async move {
            let (sock, _) = l.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
            let mut frames = Vec::new();
            while let Some(Ok(Message::Text(t))) = ws.next().await {
                let v: Value = serde_json::from_str(&t).unwrap();
                let end = matches!(v["type"].as_str(), Some("done") | Some("error"));
                frames.push(v);
                if end {
                    break;
                }
            }
            frames
        });
        let (ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
        let (sink, _read) = ws.split();
        let upstreams = JobUpstreams {
            ollama_base: base.to_string(),
            colibri_base: String::new(),
            colibri_api_key: String::new(),
            engines: Default::default(),
            envelope: None,
            primary_openai_only: false,
        };
        run_job(
            Arc::new(Mutex::new(sink)),
            crate::tls::new_http_client(),
            upstreams,
            frame,
            job,
        )
        .await;
        far.await.unwrap()
    }

    /// What an embedding host's observer is told about each job: the calls
    /// in order, the engine's own bodies, and fixed codes for failures,
    /// never an upstream's message.
    #[tokio::test]
    async fn a_host_observer_sees_each_job_in_order() {
        use crate::host::{JobEnd, JobObserver};
        #[derive(Clone, Default)]
        struct Calls(Arc<std::sync::Mutex<Vec<String>>>);
        impl JobObserver for Calls {
            fn request(&mut self, _p: &Value, streamed: bool) {
                self.0
                    .lock()
                    .unwrap()
                    .push(format!("request streamed={streamed}"));
            }
            fn http_status(&mut self, s: u16) {
                self.0.lock().unwrap().push(format!("status {s}"));
            }
            fn native_line(&mut self, _v: &Value) {
                self.0.lock().unwrap().push("native".into());
            }
            fn openai_chunk(&mut self, _v: &Value) {
                self.0.lock().unwrap().push("chunk".into());
            }
            fn reply(&mut self, b: &Value) {
                self.0
                    .lock()
                    .unwrap()
                    .push(format!("reply {}", b["usage"]["total_tokens"]));
            }
            fn error(&mut self, code: &'static str) {
                self.0.lock().unwrap().push(format!("error {code}"));
            }
            fn end(&mut self, how: JobEnd, _e: Duration) {
                self.0.lock().unwrap().push(format!("end {how:?}"));
            }
        }
        async fn calls(base: &str, frame: Value) -> Vec<String> {
            let c = Calls::default();
            let job = crate::host::ObservedJob::watched(Box::new(c.clone()));
            run_watched(base, frame, job.clone()).await;
            job.finish();
            let out = c.0.lock().unwrap().clone();
            out
        }
        let chat = |stream: bool| {
            json!({"type": "job", "id": "o1", "kind": "chat",
                "payload": {"model": "m", "messages": [{"role": "user", "content": MARK}], "stream": stream}})
        };

        let ok =
            json!({"choices": [{"index": 0, "message": {"role": "assistant", "content": "x"}}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}})
            .to_string();
        let base = fake_engine("200 OK", "application/json", ok).await;
        assert_eq!(
            calls(&base, chat(false)).await,
            [
                "request streamed=false",
                "status 200",
                "reply 5",
                "end Finished"
            ]
        );

        let sse = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({"choices": [{"index": 0, "delta": {"content": "a"}}]}),
            json!({"choices": [], "usage": {"total_tokens": 4}})
        );
        let base = fake_engine("200 OK", "text/event-stream", sse).await;
        assert_eq!(
            calls(&base, chat(true)).await,
            [
                "request streamed=true",
                "status 200",
                "chunk",
                "chunk",
                "end Finished"
            ]
        );

        let base = fake_engine("502 Bad Gateway", "text/plain", format!("said {MARK}")).await;
        let got = calls(&base, chat(false)).await;
        assert_eq!(
            got,
            [
                "request streamed=false",
                "status 502",
                "error upstream_5xx",
                "end Finished"
            ]
        );
        assert!(!got.concat().contains(MARK));

        let got = calls("http://127.0.0.1:9", chat(false)).await;
        assert_eq!(
            got,
            [
                "request streamed=false",
                "error upstream_unreachable",
                "end Finished"
            ]
        );

        let embed = json!({"type": "job", "id": "o2", "kind": "embeddings",
            "payload": {"model": "colibri-only", "input": "a"}});
        let up = JobUpstreams {
            ollama_base: String::new(),
            colibri_base: "http://127.0.0.1:9".into(),
            colibri_api_key: String::new(),
            engines: [("colibri-only".to_string(), "colibri".to_string())].into(),
            envelope: None,
            primary_openai_only: false,
        };
        let c = Calls::default();
        let job = crate::host::ObservedJob::watched(Box::new(c.clone()));
        let (ws_far, sink) = {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = l.local_addr().unwrap();
            let far = tokio::spawn(async move {
                let (sock, _) = l.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(sock).await.unwrap();
                ws.next().await
            });
            let (ws, _) = connect_async(format!("ws://{addr}")).await.unwrap();
            (far, ws.split().0)
        };
        run_job(
            Arc::new(Mutex::new(sink)),
            crate::tls::new_http_client(),
            up,
            embed,
            job.clone(),
        )
        .await;
        let _ = ws_far.await;
        drop(job);
        assert_eq!(
            *c.0.lock().unwrap(),
            ["error unsupported_kind", "end Cancelled"],
            "a job dropped without finish() ends as cancelled"
        );
    }

    #[tokio::test]
    async fn no_payload_reaches_a_log_line() {
        let image = format!("data:image/png;base64,{}", b64_encode(MARK.as_bytes()));
        let messages = json!([{"role": "user", "content": [
            {"type": "text", "text": format!("Seite 1 von {MARK}")},
            {"type": "image_url", "image_url": {"url": image}},
        ]}]);
        let ok = json!({"id": "c", "object": "chat.completion", "model": "vl",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": format!("Antwort {MARK}")}, "finish_reason": "stop"}]}).to_string();
        let sse = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices": [{"index": 0, "delta": {"content": MARK}}]})
        );
        let cases = vec![
            (fake_engine("200 OK", "application/json", ok).await, false),
            (fake_engine("200 OK", "text/event-stream", sse).await, true),
            (
                fake_engine(
                    "400 Bad Request",
                    "text/plain",
                    format!("bad prompt: {MARK}"),
                )
                .await,
                false,
            ),
            (
                fake_engine(
                    "500 Internal Server Error",
                    "text/plain",
                    format!("crash near {MARK}"),
                )
                .await,
                true,
            ),
            ("http://127.0.0.1:9".to_string(), false),
        ];
        for (i, (base, stream)) in cases.into_iter().enumerate() {
            let frame = json!({"type": "job", "id": format!("nostore{i}"), "kind": "chat", "content": "document",
                "payload": {"model": "vl", "messages": messages, "stream": stream}});
            assert!(
                !run(&base, frame).await.is_empty(),
                "the consumer always gets an answer"
            );
        }
        let refused = document_job_refusal(
            &json!({"type": "job", "id": "gate", "content": "document", "payload": {"messages": messages}}),
            None,
        )
        .expect("no terms without a folder");
        assert!(!refused.to_string().contains(MARK));
        let lines = super::log_capture::all();
        assert!(
            lines.iter().any(|l| l.contains("refused")),
            "the capture sees worker lines"
        );
        for l in &lines {
            assert!(
                !l.contains(MARK),
                "a log line holds request or reply content: {l}"
            );
        }
        for l in crate::status::logs() {
            assert!(
                !l.contains(MARK),
                "the status ring holds request or reply content: {l}"
            );
        }
    }

    #[test]
    fn document_jobs_need_the_current_terms() {
        let dir = std::env::temp_dir().join(format!(
            "kmplify-node-docgate-{}-{}",
            std::process::id(),
            now_s_test()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let doc = json!({"type": "job", "id": "d1", "kind": "chat", "content": "document", "payload": {"model": "m"}});
        let chat = json!({"type": "job", "id": "c1", "kind": "chat", "payload": {"model": "m"}});
        assert_eq!(
            document_job_refusal(&chat, None),
            None,
            "ordinary jobs are not affected"
        );
        let r = document_job_refusal(&doc, Some(&dir)).expect("no acceptance on file");
        assert_eq!(r["code"], "peer_document_terms_missing");
        std::fs::write(
            crate::provider_terms::path(&dir),
            r#"{"version":"2025-01","accepted_at":1}"#,
        )
        .unwrap();
        assert!(
            document_job_refusal(&doc, Some(&dir)).is_some(),
            "an older version is not enough"
        );
        crate::provider_terms::accept(&dir, crate::provider_terms::CURRENT_VERSION).unwrap();
        if crate::provider_terms::engine_logs_prompts() {
            assert_eq!(
                document_job_refusal(&doc, Some(&dir)).unwrap()["code"],
                "peer_document_engine_logging"
            );
        } else {
            assert_eq!(document_job_refusal(&doc, Some(&dir)), None);
        }
    }

    fn now_s_test() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    }
}

/// Session start, model prefetch, disk and upstream behaviour that grew in
/// the desktop app's copy of this worker first (kmplify-desktop, 2026-10 and
/// 2026-11) and lives here since the desktop runs this crate.
#[cfg(test)]
mod embedded_parity_tests {
    use super::*;

    #[test]
    fn a_cpu_session_cannot_ask_for_the_gpu() {
        assert!(is_gpu_selector_env("NVIDIA_VISIBLE_DEVICES"));
        assert!(is_gpu_selector_env("cuda_visible_devices"));
        assert!(!is_gpu_selector_env("OLLAMA_HOST"));
    }

    #[test]
    fn a_download_that_would_fill_dockers_disk_is_refused() {
        // A provider with 4.6 GB free on C: and a ~20 GB vLLM image to come.
        let why = host_disk_refusal(Some(4700), 20 * 1024, "the app's image").unwrap();
        assert!(why.contains("4.6 GB free"), "{why}");
        // Plenty of room, or unknown room: no refusal.
        assert!(host_disk_refusal(Some(200 * 1024), 20 * 1024, "x").is_none());
        assert!(host_disk_refusal(None, 20 * 1024, "x").is_none());
        // The reserve counts: 30 GB free cannot take 20 GB plus 15 kept back.
        assert!(host_disk_refusal(Some(30 * 1024), 20 * 1024, "x").is_some());
    }

    #[test]
    fn a_gateway_manifest_wins_and_other_templates_get_nothing() {
        let frame = json!({"models": []});
        assert!(
            parse_models(&session_manifest(&frame, "comfyui"), &comfy_mounts())
                .unwrap()
                .is_empty()
        );
        assert!(session_manifest(&json!({}), "ollama").is_null());
    }

    /// The case from the Resources page: a comfyui session still pulling,
    /// its model downloader `kmplify-fabric-prefetch-<session>` listed as a
    /// leftover. The session must claim that helper as its own.
    #[test]
    fn a_live_session_owns_its_prefetch_helper() {
        let h = HostedSession {
            session_id: "2c7cc804132a9f1e".into(),
            template: "comfyui".into(),
            container: container_name("2c7cc804132a9f1e"),
            since: 0,
            state: "pulling".into(),
            cpus: 2.0,
            running_since: None,
        };
        let owned = h.containers();
        assert!(owned.contains(&"kmplify-fabric-2c7cc804132a".to_string()));
        assert!(owned.contains(&"kmplify-fabric-prefetch-2c7cc804132a".to_string()));
        // Another session's helper is still not this one's.
        assert!(!owned.contains(&"kmplify-fabric-prefetch-000000000000".to_string()));
    }

    #[test]
    fn a_quiet_pull_names_its_layers_and_minutes() {
        let m = pull_heartbeat_message(3, 12, Duration::from_secs(785));
        assert!(m.contains("3 of 12 layers") && m.contains("13 min"), "{m}");
        assert!(pull_heartbeat_message(0, 0, Duration::from_secs(40)).contains("40s"));
    }

    #[test]
    fn a_session_is_started_by_one_task_at_a_time() {
        let first = StartGuard::claim("dup-session-1").unwrap();
        assert!(StartGuard::claim("dup-session-1").is_none());
        assert!(StartGuard::claim("dup-session-2").is_some());
        drop(first);
        assert!(StartGuard::claim("dup-session-1").is_some());
    }

    #[test]
    fn an_images_size_is_read_from_its_manifest() {
        let single =
            json!({"SchemaV2Manifest": {"layers": [{"size": 3u64 << 30}, {"size": 1u64 << 30}]}});
        assert_eq!(
            manifest_compressed_bytes(&single, "amd64"),
            Some(4u64 << 30)
        );
        let multi = json!([
            {"Descriptor": {"platform": {"os": "linux", "architecture": "arm64"}},
             "OCIManifest": {"layers": [{"size": 1}]}},
            {"Descriptor": {"platform": {"os": "linux", "architecture": "amd64"}},
             "OCIManifest": {"layers": [{"size": 5}, {"size": 7}]}},
        ]);
        assert_eq!(manifest_compressed_bytes(&multi, "amd64"), Some(12));
        assert_eq!(manifest_compressed_bytes(&json!([]), "amd64"), None);
        // An 8 GB download needs ~28 GB of disk.
        assert_eq!(image_disk_need_mb(8 * 1024), 28 * 1024);
    }

    #[test]
    fn an_interrupted_download_is_continued_not_restarted() {
        assert_eq!(part_state(None, 100), PartState::Absent);
        assert_eq!(part_state(Some(0), 100), PartState::Absent);
        assert_eq!(part_state(Some(40), 100), PartState::Resume(40));
        assert_eq!(part_state(Some(100), 100), PartState::Complete);
        assert_eq!(part_state(Some(140), 100), PartState::Oversized);
    }

    #[test]
    fn fetch_arguments_never_put_the_url_in_the_shell_text() {
        let argv = fetch_script_args(
            "checkpoints/m.safetensors",
            "https://huggingface.co/x';rm -rf /;'",
        );
        assert_eq!(argv[0], "sh");
        assert!(!argv[2].contains("rm -rf"));
        assert_eq!(argv.last().unwrap(), "https://huggingface.co/x';rm -rf /;'");
    }

    #[test]
    fn hostile_manifests_are_refused() {
        let m = comfy_mounts();
        let bad_host = json!([{"volume": COMFYUI_MODELS_VOLUME, "path": "a/b.safetensors",
            "url": "https://evil.example/x", "sha256": "a".repeat(64), "bytes": 10}]);
        assert!(parse_models(&bad_host, &m).is_err());
        let traversal = json!([{"volume": COMFYUI_MODELS_VOLUME, "path": "../etc/x",
            "url": "https://huggingface.co/x", "sha256": "a".repeat(64), "bytes": 10}]);
        assert!(parse_models(&traversal, &m).is_err());
    }

    #[test]
    fn only_taesd_preview_decoders_are_moved_out_of_vae() {
        for n in [
            "taesd_decoder.pth",
            "taesdxl_encoder.pth",
            "taef1_decoder.pth",
            "TAESD3_decoder.pth",
        ] {
            assert!(is_preview_decoder(n), "{n}");
        }
        for n in [
            "ae.safetensors",
            "sdxl_vae.safetensors",
            "vae-ft-mse.pt",
            "pixel_space",
        ] {
            assert!(!is_preview_decoder(n), "{n}");
        }
    }

    #[test]
    fn sessions_fetching_the_same_file_share_one_lock() {
        let a = file_lock("kmplify-fabric-comfyui-models", "vae/ae.safetensors");
        let b = file_lock("kmplify-fabric-comfyui-models", "vae/ae.safetensors");
        let other = file_lock("kmplify-fabric-comfyui-models", "vae/other.safetensors");
        assert!(Arc::ptr_eq(&a, &b));
        assert!(!Arc::ptr_eq(&a, &other));
        let held = a.clone().try_lock_owned().unwrap();
        assert!(b.clone().try_lock_owned().is_err());
        drop(held);
        assert!(b.try_lock_owned().is_ok());
    }

    #[test]
    fn space_freed_inside_dockers_disk_counts_as_room() {
        // A 190 GiB disk image holding 150 GB (decimal) of data: ~50 GiB to reuse.
        let slack = disk_slack_mb(190 * 1024, "100GB\n20GB\n30GB\n0B\n");
        assert!((51_000..52_000).contains(&slack), "{slack}");
        // Never negative.
        assert_eq!(disk_slack_mb(10, "50GB\n"), 0);
    }

    #[test]
    fn swaps_loopback_families() {
        assert_eq!(
            other_loopback("http://127.0.0.1:11434").as_deref(),
            Some("http://[::1]:11434")
        );
        assert_eq!(
            other_loopback("http://localhost:11434/").as_deref(),
            Some("http://[::1]:11434/")
        );
        assert_eq!(
            other_loopback("http://[::1]:11434").as_deref(),
            Some("http://127.0.0.1:11434")
        );
    }

    #[test]
    fn leaves_other_hosts_alone() {
        assert_eq!(other_loopback("http://192.168.1.5:11434"), None);
        assert_eq!(other_loopback("http://localhost.example:11434"), None);
        assert_eq!(other_loopback("http://ollama:11434"), None);
    }

    #[test]
    fn the_builtin_list_needs_the_models_volume_mounted() {
        // A session that does not mount the store cannot be used to write
        // into it.
        let only_install: std::collections::HashSet<String> =
            ["kmplify-fabric-comfyui-cu126".to_string()]
                .into_iter()
                .collect();
        assert!(parse_models(&builtin_models("comfyui"), &only_install).is_err());
    }

    #[test]
    fn the_first_error_is_shown_even_when_the_tail_only_has_the_last() {
        let mut log = String::from(
            "INFO starting\nTraceback (most recent call last):\n  File \"x.py\", line 1\n",
        );
        log.push_str(
            "ModuleNotFoundError: No module named 'lmcache.integration.vllm.vllm_v1_adapter'\n",
        );
        for i in 0..40 {
            log.push_str(&format!("noise {i}\n"));
        }
        log.push_str("RuntimeError: Engine core initialization failed");
        let msg = explain_log(&log, 15);
        assert!(
            msg.starts_with("cause: ModuleNotFoundError: No module named"),
            "{msg}"
        );
        assert!(msg.contains("Engine core initialization failed"));
        // When the cause is already in the tail it isn't repeated.
        assert!(!explain_log("PermissionError: denied", 15).starts_with("cause:"));
    }

    #[test]
    fn the_owner_disk_budget_is_respected() {
        // No budget declared: no refusal (as for every other disk use).
        assert!(disk_refusal(None, 0, 21 << 30).is_none());
        // 32 GB lent, 15 GB already used: 21 GB more do not fit.
        let why = disk_refusal(Some(32), 15 * 1024, 21 << 30).unwrap();
        assert!(why.contains("agreed to share"), "{why}");
        // Everything already present: nothing to refuse.
        assert!(disk_refusal(Some(32), 31 * 1024, 0).is_none());
        assert!(disk_refusal(Some(64), 10 * 1024, 21 << 30).is_none());
    }

    fn comfy_mounts() -> std::collections::HashSet<String> {
        ["kmplify-fabric-comfyui-cu126", COMFYUI_MODELS_VOLUME]
            .iter()
            .map(|s| s.to_string())
            .collect()
    }
}

#[cfg(test)]
mod restrict_log_tests {
    use super::*;

    /// A file written every few seconds whose restriction fails says so
    /// once, not on every write; another file still gets its own line.
    #[test]
    fn a_restrict_failure_is_reported_once_per_file() {
        let a = Path::new("/node/router.json.dedupe-test");
        let b = Path::new("/node/fabric_node.json.dedupe-test");
        assert!(first_restrict_failure(a));
        assert!(!first_restrict_failure(a));
        assert!(!first_restrict_failure(a));
        assert!(first_restrict_failure(b));
    }

    #[tokio::test]
    async fn state_writes_are_atomic_and_leave_no_temp_files() {
        let dir = std::env::temp_dir().join(format!(
            "kmplify-node-state-{}-{}",
            std::process::id(),
            crate::status::now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("router.json");
        let writers: Vec<_> = (0..8)
            .map(|i| {
                let target = target.clone();
                tokio::spawn(async move {
                    for _ in 0..20 {
                        write_private_state(&target, format!("{{\"w\":{i}}}").into_bytes())
                            .await
                            .expect("a writer never loses its temporary file");
                    }
                })
            })
            .collect();
        for w in writers {
            w.await.unwrap();
        }
        let v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&target).unwrap()).unwrap();
        assert!(v["w"].is_number());
        #[cfg(unix)]
        {
            let mode = std::fs::metadata(&target).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let leftovers = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
