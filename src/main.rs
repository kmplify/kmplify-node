//! kmplify-node — the headless KMPLIFY provider.
//!
//! The same fabric worker the desktop app runs (fabric_worker.rs, with all
//! its hardening: container-death reporting, reconnect-safe state, live
//! inventory, operator ceilings), with everything else stripped: no webview,
//! no chat, no RAG stack. For GUI-less Linux hosts, and anywhere else a
//! machine should lend GPU time without being someone's desktop.
//!
//! Six commands, `kmplify-node help` for the full text:
//!
//!   run       join the fabric and serve (the default)
//!   tui       full-screen dashboard: watch AND control the node
//!   check     preflight this host without connecting — run it first
//!   status    one-shot report of the node running here
//!   id        print this install's node id
//!   version   version and build stamp
//!
//! Configuration is environment variables, deliberately the SAME names the
//! desktop writes into its stack .env, so knowledge transfers 1:1. Every one
//! also has a flag (see `cli.rs`), which sets the variable rather than living
//! beside it, so there is only ever one configuration surface:
//!
//!   PROVIDER_GATEWAY_URL   gateway to join      (default: the public fabric)
//!   PROVIDER_WORKLOADS     template ids to host (default: EMPTY = sessions
//!                          off; running other people's containers is opt-in
//!                          here exactly as it is in the app)
//!   PROVIDER_MAX_CPUS      ceiling on CPUs lent to sessions
//!   PROVIDER_MAX_VRAM_MB   ceiling on advertised VRAM
//!   PROVIDER_MAX_RAM_MB    ceiling on advertised RAM
//!   PROVIDER_MAX_DISK_GB   ceiling on disk sessions may fill
//!   PROVIDER_COUNTRY       ISO alpha-2 for EU-only consumers, "" = undeclared
//!   PROVIDER_SHARE_INFERENCE  serve chat/embedding jobs (default true)
//!   PROVIDER_SHARE_CPU     lend spare CPU threads and RAM (default false)
//!   PROVIDER_MARKETPLACE   list this node in the marketplace (default false)
//!   PROVIDER_APPROVAL_MODE auto | manual consumer admission
//!   PROVIDER_DOCUMENT_TERMS the Peer Compute provider terms version the
//!                          operator accepted (e.g. 2026-11); only the current
//!                          one enables document jobs (page vision), unset =
//!                          none. Recorded with its first time in
//!                          <node dir>/provider-document-terms.json
//!   OLLAMA_BASE            host Ollama for model serving (default localhost)
//!   COLIBRI_BASE           optional colibri gateway for frontier models
//!   KMPLIFY_NODE_DIR       identity/credentials dir
//!                          (default: $XDG_CONFIG_HOME|~/.config /kmplify-node)
//!   KMPLIFY_GPU_BACKEND    force the accelerator: cuda|rocm|oneapi|metal|cpu
//!   KMPLIFY_CUDA           older CUDA-only override: 1/0
//!   PROVIDER_FUNCTIONS     host signed Wasm functions (true/false, default off)
//!   PROVIDER_FUNCTIONS_PUBKEY  hex Ed25519 key of the catalog to trust
//!   PROVIDER_MAX_FUNCTION_MB / _MS   per-call memory and wall-clock ceilings
//!   PROVIDER_SHARE_VECTORS lend vector-collection storage (default off)
//!   PROVIDER_MAX_VECTOR_MB ceiling on stored collections (default 1024)
//!
//! A malformed value is a startup error rather than a silent fallback. It was
//! the other way round, and `PROVIDER_MAX_CPUS=eigth` then meant "no ceiling"
//! on a machine whose owner believed they had set one.

mod cli;
mod onboard;
#[cfg(feature = "tui")]
mod tui;

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use kmplify_node::fabric_worker::{self, WorkerConfig};
use kmplify_node::gpu::{self, Backend};
use kmplify_node::settings::Settings;
use kmplify_node::{control, status, PUBLIC_FABRIC_URL};

/// Ready, or a clean stop.
const EXIT_OK: i32 = 0;
/// This host cannot serve as configured. Provisioning should stop here.
const EXIT_UNUSABLE: i32 = 1;
/// The command line or the configuration is wrong.
const EXIT_USAGE: i32 = 2;
/// `kmplify-node window` could not open a window here (no display, or a
/// build without one). The node that started it falls back to the browser
/// app window on this code (or any other failure in the first seconds).
#[cfg(not(feature = "native-gui"))]
const EXIT_NO_WINDOW: i32 = 3;
/// Another kmplify-node already serves from this node directory. Nothing
/// was started; the running node is untouched.
const EXIT_ALREADY_RUNNING: i32 = 4;

/// This process's serving lock on its node directory, once taken. Never
/// released by hand: the OS drops it with the process.
static SERVE_LOCK: std::sync::OnceLock<kmplify_node::node_dir::ServeLock> =
    std::sync::OnceLock::new();

/// Take the serving lock on `dir`, or refuse to serve.
///
/// Called by every path that serves (`run`, `init` going on to run, a `tui`
/// that starts its own node) and by nothing that only reads or attaches.
/// Idempotent within the process. Refusing prints why, adds a line to the
/// running node's `startup.log` without rotating it, and returns
/// [`EXIT_ALREADY_RUNNING`]. A node directory on a file system without locks
/// (some network shares) is served without one, with a warning: that is how
/// every release before this lock behaved.
pub(crate) fn take_serve_lock(dir: &std::path::Path) -> Result<(), i32> {
    use kmplify_node::node_dir::{self, LockError, ServeLock};
    if SERVE_LOCK.get().is_some() {
        return Ok(());
    }
    match ServeLock::acquire(dir) {
        Ok(lock) => {
            let _ = SERVE_LOCK.set(lock);
            kmplify_node::startup::step("node dir lock: taken");
            Ok(())
        }
        Err(LockError::Held { pid, started_at_ms }) => {
            let msg = node_dir::already_running_message(dir, pid, started_at_ms);
            eprintln!("kmplify-node: {msg}");
            kmplify_node::startup::step("node dir lock: held by another node, refused");
            kmplify_node::startup::append_note(
                dir,
                &format!(
                    "a second start (pid {}) was refused: {msg}",
                    std::process::id()
                ),
            );
            Err(EXIT_ALREADY_RUNNING)
        }
        Err(LockError::Io(e)) => {
            eprintln!(
                "kmplify-node: warning: cannot lock {} ({e}); a second node started in this \
                 directory would not be refused",
                dir.join(node_dir::LOCK_FILE).display()
            );
            kmplify_node::startup::step(format!("node dir lock: unavailable ({e})"));
            Ok(())
        }
    }
}

fn env_opt(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// A boolean from the environment, spelled the way people actually spell them.
///
/// The old parsing was two different rules — `!= "false"` for one variable and
/// `== "true"` for the rest — so `PROVIDER_SHARE_INFERENCE=0` meant ON and
/// `PROVIDER_FUNCTIONS=1` meant OFF. Both are now what they look like, and a
/// value that is neither is an error rather than a guess.
fn env_bool(key: &str, default: bool, errs: &mut Vec<String>) -> bool {
    match env_opt(key) {
        None => default,
        Some(v) => match v.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => {
                errs.push(format!(
                    "{key}={v} is not a boolean (true/false, 1/0, yes/no, on/off)"
                ));
                default
            }
        },
    }
}

fn env_num<T: std::str::FromStr>(key: &str, errs: &mut Vec<String>) -> Option<T> {
    let raw = env_opt(key)?;
    match raw.parse::<T>() {
        Ok(v) => Some(v),
        Err(_) => {
            errs.push(format!("{key}={raw} is not a number"));
            None
        }
    }
}

fn node_dir() -> PathBuf {
    if let Some(d) = env_opt("KMPLIFY_NODE_DIR") {
        return PathBuf::from(d);
    }
    // XDG first, then ~/.config, then the cwd as a last resort — a headless
    // box without HOME set (some service managers) still gets a stable path
    // relative to WorkingDirectory= rather than a panic.
    if let Some(x) = env_opt("XDG_CONFIG_HOME") {
        return PathBuf::from(x).join("kmplify-node");
    }
    if let Some(h) = env_opt("HOME").or_else(|| env_opt("USERPROFILE")) {
        return PathBuf::from(h).join(".config").join("kmplify-node");
    }
    PathBuf::from(".kmplify-node")
}

/// Run `cmd`, giving up after `timeout`.
///
/// The ceiling is the point: `docker version` against a wedged socket blocks
/// until the daemon answers, which on a broken host is never, and `check` is
/// exactly the command someone runs on a broken host. `kill_on_drop` so the
/// abandoned probe does not outlive us as an orphan.
async fn probe(timeout: Duration, cmd: &str, args: &[&str]) -> Option<String> {
    let child = kmplify_node::proc::command(cmd)
        .args(args)
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(timeout, child).await.ok()?.ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .to_string(),
    )
}

// The trailing `..Default::default()` below is redundant TODAY, which is
// precisely why clippy objects and precisely why it stays: it is what makes
// the next field added to WorkerConfig a non-event here instead of a build
// break, and this binary is the example embedders copy.
#[allow(clippy::needless_update)]
fn resolve_config(errs: &mut Vec<String>) -> WorkerConfig {
    let dir = node_dir();

    // Trailing slashes are trimmed rather than tolerated: every URL here is
    // used with `format!("{base}/path")`, and `https://gw/` then produces a
    // double slash that some gateways route and others 404.
    let gateway_url = env_opt("PROVIDER_GATEWAY_URL")
        .unwrap_or_else(|| PUBLIC_FABRIC_URL.to_string())
        .trim_end_matches('/')
        .to_string();
    if !gateway_url.starts_with("http://") && !gateway_url.starts_with("https://") {
        errs.push(format!(
            "PROVIDER_GATEWAY_URL={gateway_url} must start with http:// or https:// \
             (the node derives its ws:// URL from it)"
        ));
    }

    // An alpha-2 code or nothing. The gateway turns anything else into "XX",
    // which quietly hides the node from every EU-only consumer — a typo that
    // costs work for weeks and shows up nowhere.
    let country = match env_opt("PROVIDER_COUNTRY") {
        None => String::new(),
        Some(c) => {
            let up = c.to_ascii_uppercase();
            if up.len() == 2 && up.chars().all(|ch| ch.is_ascii_alphabetic()) {
                up
            } else {
                errs.push(format!(
                    "PROVIDER_COUNTRY={c} is not an ISO-3166-1 alpha-2 code (DE, FR, US …)"
                ));
                String::new()
            }
        }
    };

    let approval_mode = match env_opt("PROVIDER_APPROVAL_MODE") {
        None => "auto".to_string(),
        Some(v) => match v.to_ascii_lowercase().as_str() {
            // Not fail-open on a typo: "Manual" used to resolve to "auto",
            // silently admitting every consumer on a node whose owner had
            // asked to vet them.
            m @ ("auto" | "manual") => m.to_string(),
            _ => {
                errs.push(format!("PROVIDER_APPROVAL_MODE={v} is not auto or manual"));
                "manual".to_string()
            }
        },
    };

    if let Some(forced) = env_opt("KMPLIFY_GPU_BACKEND") {
        if Backend::parse(&forced).is_none() {
            errs.push(format!(
                "KMPLIFY_GPU_BACKEND={forced} is not cuda, rocm, oneapi, metal or cpu"
            ));
        }
    }

    WorkerConfig {
        gateway_url,
        ollama_base: env_opt("OLLAMA_BASE")
            .unwrap_or_else(|| "http://127.0.0.1:11434".to_string())
            .trim_end_matches('/')
            .to_string(),
        // Both spellings on purpose: COLIBRI_BASE matches the reference
        // Python worker's env, PROVIDER_COLIBRI_BASE matches the desktop
        // stack's .env family. Empty = no colibri upstream.
        colibri_base: env_opt("COLIBRI_BASE")
            .or_else(|| env_opt("PROVIDER_COLIBRI_BASE"))
            .map(|v| v.trim_end_matches('/').to_string())
            .unwrap_or_default(),
        colibri_api_key: env_opt("COLIBRI_API_KEY")
            .or_else(|| env_opt("PROVIDER_COLIBRI_API_KEY"))
            .unwrap_or_default(),
        vllm_model: env_opt("KMPLIFY_VLLM_MODEL").unwrap_or_default(),
        vllm_max_model_len: env_opt("KMPLIFY_VLLM_MAX_MODEL_LEN")
            .and_then(|v| v.parse().ok())
            .unwrap_or(kmplify_node::vllm_managed::DEFAULT_MAX_MODEL_LEN),
        vllm_tuning: kmplify_node::vllm_managed::Tuning {
            kv_dtype: env_opt("KMPLIFY_VLLM_KV_DTYPE")
                .filter(|v| kmplify_node::vllm_managed::valid_kv_dtype(v))
                .unwrap_or_else(|| "auto".into()),
            gpu_util: env_opt("KMPLIFY_VLLM_GPU_UTIL")
                .and_then(|v| v.parse().ok())
                .filter(|v| kmplify_node::vllm_managed::valid_gpu_util(*v))
                .unwrap_or(kmplify_node::vllm_managed::DEFAULT_GPU_UTIL),
            offload_gb: env_opt("KMPLIFY_VLLM_OFFLOAD_GB")
                .and_then(|v| v.parse().ok())
                .filter(|v: &u32| *v <= 256)
                .unwrap_or(0),
        },
        creds_path: fabric_worker::default_creds_path(&dir),
        country,
        workload_templates: env_opt("PROVIDER_WORKLOADS")
            .map(|w| {
                w.split(',')
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default(),
        max_shared_cpus: env_num("PROVIDER_MAX_CPUS", errs),
        max_shared_vram_mb: env_num("PROVIDER_MAX_VRAM_MB", errs),
        max_inference_jobs: env_num("PROVIDER_MAX_INFERENCE_JOBS", errs),
        max_shared_ram_mb: env_num("PROVIDER_MAX_RAM_MB", errs),
        max_shared_disk_gb: env_num("PROVIDER_MAX_DISK_GB", errs),
        // Headless default: a node someone runs on purpose shares inference
        // unless it says otherwise — matching pre-switch behaviour.
        share_inference: env_bool("PROVIDER_SHARE_INFERENCE", true, errs),
        share_cpu: if std::env::var("PROVIDER_SHARE_CPU").is_ok() {
            env_bool("PROVIDER_SHARE_CPU", false, errs)
        } else {
            env_bool("KMPLIFY_SHARE_CPU", false, errs)
        },
        // Listed in the marketplace only when the operator says so.
        marketplace: env_bool("PROVIDER_MARKETPLACE", false, errs),
        approval_mode,
        // Filled in by the caller once the accelerator has been probed; doing
        // it here would make every command that merely reads configuration
        // pay for four subprocesses.
        cuda: false,
        accelerator: Backend::Cpu,
        // Protocol v3.0 lanes, both opt-in. Functions additionally need the
        // gateway's function key, or the node trusts nothing and refuses all.
        functions: kmplify_node::functions::FunctionsConfig {
            enabled: env_bool("PROVIDER_FUNCTIONS", false, errs),
            trusted_pubkey: env_opt("PROVIDER_FUNCTIONS_PUBKEY").unwrap_or_default(),
            max_memory_mb: env_num("PROVIDER_MAX_FUNCTION_MB", errs).unwrap_or(256),
            max_ms: env_num("PROVIDER_MAX_FUNCTION_MS", errs).unwrap_or(30_000),
        },
        vectors: kmplify_node::vectors::VectorsConfig {
            enabled: env_bool("PROVIDER_SHARE_VECTORS", false, errs),
            max_mb: env_num("PROVIDER_MAX_VECTOR_MB", errs).unwrap_or(1024),
        },
        // This binary IS the crate, so its own version is the right answer.
        client_version: None,
        events: None, // headless: the log IS the surface
        // Absorbs any field added later; see WorkerConfig's Default impl.
        ..Default::default()
    }
}

/// Everything `check` learned about this host, gathered once.
struct Preflight {
    docker: Option<String>,
    nvidia: Option<String>,
    rocm: bool,
    xpu: bool,
    gpus: Vec<gpu::Gpu>,
    installed: Backend,
    models: Vec<String>,
    engines: HashMap<String, String>,
    gateway: Result<u16, String>,
    /// The engine base KMPLIFY Desktop's provider mode on THIS machine is
    /// set to lend, when the app is installed and sharing is switched on.
    /// The two providers coexist by design — separate identities, no
    /// listening ports, ephemeral session ports — so this is a fact for one
    /// specific warning, not a conflict detector.
    desktop_lends: Option<String>,
    /// Stored sharing choices that are overriding the environment.
    overrides: Vec<String>,
    warnings: Vec<String>,
    errors: Vec<String>,
}

/// Can this host reach its gateway at all?
///
/// A GET at the registration endpoint: it answers (405, most likely) without
/// registering anything, so the preflight stays free of side effects while
/// still proving that DNS, routing, TLS and the far end all work. That is the
/// single most common reason a node "starts fine" and never appears.
async fn probe_gateway(client: &reqwest::Client, gateway: &str) -> Result<u16, String> {
    match client
        .get(format!("{gateway}/fabric/register"))
        .send()
        .await
    {
        Ok(r) => Ok(r.status().as_u16()),
        Err(e) => Err(e.to_string()),
    }
}

async fn gather(cfg: &WorkerConfig, timeout: Duration) -> Preflight {
    let client = kmplify_node::tls::http_client()
        .timeout(timeout)
        .build()
        .unwrap_or_default();
    // One round of probes, all at once. Sequentially this was the slowest
    // command in the binary on exactly the hosts where it matters: four
    // vendor tools, a docker socket and two HTTP round trips, one after the
    // other.
    let (docker, nvidia, rocm, xpu, gpus, (models, engines), gateway) = tokio::join!(
        probe(
            timeout,
            "docker",
            &["version", "--format", "{{.Server.Version}}"]
        ),
        probe(timeout, "nvidia-smi", &["-L"]),
        probe(timeout, "rocm-smi", &["--showid"]),
        probe(timeout, "xpu-smi", &["discovery", "-j"]),
        gpu::detect_all(),
        // The SAME question the worker asks, rather than a sign of life:
        // `/api/version` answering proved nothing (a vLLM endpoint 404s it,
        // and a 404 is still a response), while an Ollama with nothing pulled
        // also looked healthy and then refused every job. What decides
        // whether this node is useful is the MODEL LIST.
        fabric_worker::discover(&client, cfg),
        probe_gateway(&client, &cfg.gateway_url),
    );
    Preflight {
        docker,
        nvidia,
        rocm: rocm.is_some(),
        xpu: xpu.is_some(),
        gpus,
        installed: gpu::detect_installed(),
        models,
        engines,
        gateway,
        desktop_lends: desktop_provider_lends(),
        overrides: Vec::new(),
        warnings: Vec::new(),
        errors: Vec::new(),
    }
}

/// The engine base KMPLIFY Desktop's provider prefs lend, read from one
/// candidate directory. `None` when the file is absent or unreadable, or
/// when sharing is off — an installed-but-idle desktop is not lending.
///
/// Only `enabled` and `engine_base` are read. The file also carries the
/// desktop's colibri key; it is never touched, printed or kept, the same
/// way companions read `identity.json` and never `fabric_node.json`.
fn desktop_provider_lends_in(dir: &std::path::Path) -> Option<String> {
    let raw = std::fs::read_to_string(dir.join("provider_sharing.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    if !v.get("enabled").and_then(|b| b.as_bool()).unwrap_or(false) {
        return None;
    }
    Some(
        v.get("engine_base")
            .and_then(|s| s.as_str())
            .filter(|s| !s.is_empty())
            // The desktop's default when no engine was ever chosen.
            .unwrap_or("http://127.0.0.1:11434")
            .trim_end_matches('/')
            .to_string(),
    )
}

/// Where KMPLIFY Desktop (Tauri identifier `de.kmplify.desktop`) keeps its
/// app data on this OS. Checked in order; first readable prefs file wins.
fn desktop_provider_lends() -> Option<String> {
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    #[cfg(target_os = "macos")]
    if let Some(h) = std::env::var_os("HOME") {
        dirs.push(
            std::path::PathBuf::from(h).join("Library/Application Support/de.kmplify.desktop"),
        );
    }
    #[cfg(target_os = "windows")]
    if let Some(a) = std::env::var_os("APPDATA") {
        dirs.push(std::path::PathBuf::from(a).join("de.kmplify.desktop"));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(x) = std::env::var_os("XDG_DATA_HOME") {
            dirs.push(std::path::PathBuf::from(x).join("de.kmplify.desktop"));
        }
        if let Some(h) = std::env::var_os("HOME") {
            dirs.push(std::path::PathBuf::from(h).join(".local/share/de.kmplify.desktop"));
        }
    }
    dirs.iter().find_map(|d| desktop_provider_lends_in(d))
}

/// Turn the gathered facts into the verdicts, so the text and JSON renderings
/// can never disagree about whether this host is ready.
fn judge(cfg: &WorkerConfig, pf: &mut Preflight) {
    let advertised = cfg.accel();

    // Sessions without docker cannot work; a provisioning script must fail
    // loudly here instead of deploying a node that refuses every session.
    if !cfg.workload_templates.is_empty() && pf.docker.is_none() {
        pf.errors
            .push("PROVIDER_WORKLOADS is set but docker is unreachable".into());
    }
    // Same reasoning one layer up: a node that shares inference but lists no
    // models joins the fabric, counts toward online_nodes, and has every job
    // refused — silently, because connecting SUCCEEDED.
    //
    // With another lane shared (sessions, CPU, functions, vectors) the node
    // is NOT serving nothing: it is a node that lends no chat models, which
    // is a choice an operator may well have made. Then it is a warning,
    // worded so it does not read as the reason setup stopped.
    if cfg.share_inference && pf.models.is_empty() {
        let other_lanes = !cfg.workload_templates.is_empty()
            || cfg.share_cpu
            || cfg.functions.enabled
            || cfg.vectors.enabled;
        if other_lanes {
            pf.warnings.push(format!(
                "no language models found at {}: chat and embeddings are not shared. \
                 Everything else this node offers (serverless apps, CPU, functions, \
                 vectors as configured) still is. To share models, start the engine \
                 and check it lists them: curl {}/v1/models (vLLM, LiteLLM, TGI) or \
                 curl {}/api/tags (Ollama)",
                cfg.ollama_base, cfg.ollama_base, cfg.ollama_base
            ));
        } else {
            pf.errors.push(format!(
                "no models at {} — nothing to serve. Check the endpoint lists them:\n\
                 \x20   curl {}/v1/models      # vLLM, LiteLLM, TGI\n\
                 \x20   curl {}/api/tags       # Ollama",
                cfg.ollama_base, cfg.ollama_base, cfg.ollama_base
            ));
        }
    }
    // Every lane counts as sharing, the v3.0 ones included: a functions-only
    // node is a real provider, not a misconfiguration.
    if !cfg.share_inference
        && cfg.workload_templates.is_empty()
        && !cfg.share_cpu
        && !cfg.functions.enabled
        && !cfg.vectors.enabled
    {
        pf.errors.push(
            "nothing is shared: inference off, no session templates, no CPU sharing, \
             functions off, vectors off — this node would connect and offer the fabric \
             nothing"
                .into(),
        );
    }

    if let Err(e) = &pf.gateway {
        // A warning, not an error: the worker retries with backoff, and a
        // gateway having a bad minute must not fail an install.
        pf.warnings
            .push(format!("gateway {} unreachable: {e}", cfg.gateway_url));
    }
    if advertised != Backend::Cpu && !pf.gpus.iter().any(|g| g.backend == advertised) {
        pf.warnings.push(format!(
            "{} is forced but not detected here, so the hello frame will report cpu",
            advertised.as_str()
        ));
    }
    if cfg.country.is_empty() {
        pf.warnings.push(
            "PROVIDER_COUNTRY is undeclared, so the gateway records XX and consumers \
             filtering for EU residency will not see this node"
                .into(),
        );
    }
    // Desktop and node side by side is a supported setup, not a conflict:
    // separate fabric identities, no listening ports, session containers on
    // ephemeral host ports. The one thing worth saying out loud is the same
    // engine lent twice — while both are online, the fabric counts one GPU's
    // models as two nodes' capacity and peers can oversubscribe it.
    if cfg.share_inference {
        if let Some(base) = &pf.desktop_lends {
            if base == cfg.ollama_base.trim_end_matches('/') {
                pf.warnings.push(format!(
                    "KMPLIFY Desktop on this machine is also set to lend {base} — \
                     running both advertises the same engine twice. Fine to run in \
                     parallel; to avoid double-counting, lend a different engine here \
                     (`kmplify-node set engine=…`) or share from only one of them."
                ));
            }
        }
    }
    if cfg.functions.enabled && cfg.functions.trusted_pubkey.is_empty() {
        // Naming the endpoint, because the key is now the ONLY thing between
        // an operator and a working functions lane: the runtime ships.
        pf.errors.push(format!(
            "PROVIDER_FUNCTIONS is on but PROVIDER_FUNCTIONS_PUBKEY is empty — \
             every function job would be refused. The key this fabric signs with:\n\
             \x20   curl {}/v1/functions      # the \"pubkey\" field",
            cfg.gateway_url
        ));
    }
    if cfg.functions.enabled && !kmplify_node::functions::runtime_available() {
        pf.errors.push(
            "PROVIDER_FUNCTIONS is on but this build has no Wasm runtime — it was \
             built with --no-default-features. The released binaries include it; \
             rebuild with --features wasm."
                .into(),
        );
    }

    // Template-by-template rather than by substring: the catalog knows what
    // each one needs, so an unknown id is a typo and a mismatched one is a
    // session the gateway will never schedule here.
    for t in &cfg.workload_templates {
        match fabric_worker::template_accelerator(t) {
            None => pf.warnings.push(format!(
                "template {t:?} is unknown to this build; it will be refused unless \
                 KMPLIFY_FABRIC_EXTRA_IMAGE_PINS names it"
            )),
            Some(need) if need != Backend::Cpu && need != advertised => pf.warnings.push(format!(
                "template {t:?} needs {}, but this node advertises {} — it will not be scheduled here",
                need.as_str(),
                advertised.as_str()
            )),
            Some(_) => {}
        }
    }
    if !cfg.workload_templates.is_empty()
        && !advertised.hosts_container_sessions()
        && advertised != Backend::Cpu
    {
        pf.warnings.push(format!(
            "{} serves inference but cannot pass a GPU into a container, \
             so this node cannot host sessions",
            advertised.as_str()
        ));
    }
}

fn render_check_text(cfg: &WorkerConfig, pf: &Preflight) {
    let advertised = cfg.accel();
    println!("kmplify-node {}", kmplify_node::version_string());
    println!();
    println!("configuration");
    println!("  gateway    : {}", cfg.gateway_url);
    if let Err(e) = fabric_worker::check_gateway_url(&cfg.gateway_url) {
        // Printed here as well as enforced at startup, so `kmplify-node check`
        // (which the installer runs) reports it while the operator is still
        // watching, rather than at the first silent refusal to start.
        println!("               ^ REFUSED: {e}");
    }
    println!("  creds      : {}", cfg.creds_path.display());
    println!("  ollama     : {}", cfg.ollama_base);
    if !cfg.colibri_base.is_empty() {
        println!("  colibri    : {}", cfg.colibri_base);
    }
    println!(
        "  country    : {}",
        if cfg.country.is_empty() {
            "(undeclared -> XX)"
        } else {
            &cfg.country
        }
    );
    println!(
        "  inference  : {}",
        if cfg.share_inference {
            "ON"
        } else {
            "off (PROVIDER_SHARE_INFERENCE=false)"
        }
    );
    println!(
        "  cpu share  : {}",
        if cfg.share_cpu { "ON" } else { "off" }
    );
    println!("  approval   : {}", cfg.approval_mode);
    println!(
        "  sessions   : {}",
        if cfg.workload_templates.is_empty() {
            "OFF (set PROVIDER_WORKLOADS to opt in)".to_string()
        } else {
            cfg.workload_templates.join(",")
        }
    );
    println!(
        "  ceilings   : cpus={:?} vram_mb={:?} ram_mb={:?} disk_gb={:?}",
        cfg.max_shared_cpus, cfg.max_shared_vram_mb, cfg.max_shared_ram_mb, cfg.max_shared_disk_gb
    );
    println!(
        "  functions  : {}",
        if !cfg.functions.enabled {
            "OFF (set PROVIDER_FUNCTIONS=true to opt in)".to_string()
        } else {
            format!(
                "key {}…, {} MB / {} ms per call",
                &cfg.functions.trusted_pubkey[..8.min(cfg.functions.trusted_pubkey.len())],
                cfg.functions.max_memory_mb,
                cfg.functions.max_ms
            )
        }
    );
    println!(
        "  vectors    : {}",
        if cfg.vectors.enabled {
            format!("ON, up to {} MB of collections", cfg.vectors.max_mb)
        } else {
            "OFF (set PROVIDER_SHARE_VECTORS=true to opt in)".to_string()
        }
    );

    println!();
    println!("accelerator");
    if pf.gpus.is_empty() {
        println!("  detected   : none (CPU-only node)");
    } else {
        for g in &pf.gpus {
            let primary = if g.backend == advertised {
                " <- advertised"
            } else {
                ""
            };
            println!(
                "  {:<10} : {} ({} MB){}",
                g.backend.as_str(),
                g.name,
                g.total_mb,
                primary
            );
        }
    }
    // What actually goes on the wire, said plainly. Forcing a backend the
    // host does not have is otherwise invisible: the card list looks healthy
    // while the node advertises CPU.
    println!("  advertised : {}", advertised.as_str());
    // The two detectors can legitimately disagree, and this is where an
    // operator meets it: "I installed ROCm, why does it say cpu?".
    if pf.installed != advertised {
        println!(
            "  installed  : {} driver tooling is present",
            pf.installed.label()
        );
        if pf.gpus.iter().all(|g| g.backend != pf.installed) {
            println!("               but its tool did not answer, so nothing is advertised");
            println!("               for it. Local inference may still work; the fabric");
            println!("               only advertises what it can size and serve.");
        }
    }

    println!();
    println!("probes");
    println!(
        "  gateway    : {}",
        match &pf.gateway {
            Ok(code) => format!("reachable (http {code})"),
            Err(e) => format!("UNREACHABLE — {e}"),
        }
    );
    println!(
        "  docker     : {}",
        pf.docker.clone().unwrap_or_else(|| "NOT REACHABLE".into())
    );
    println!(
        "  nvidia-smi : {}",
        pf.nvidia.clone().unwrap_or_else(|| "not found".into())
    );
    if pf.rocm {
        println!("  rocm-smi   : present");
    }
    if pf.xpu {
        println!("  xpu-smi    : present");
    }
    if pf.models.is_empty() {
        println!("  models     : NONE");
    } else {
        let colibri = pf.engines.values().filter(|e| *e == "colibri").count();
        let via = if colibri > 0 {
            format!(" ({colibri} via colibri)")
        } else {
            String::new()
        };
        println!(
            "  models     : {}{via} ({})",
            pf.models.len(),
            pf.models.join(", ")
        );
    }

    if !pf.overrides.is_empty() {
        println!();
        println!("stored sharing settings (kmplify-node set --list) override the environment:");
        for line in &pf.overrides {
            println!("  {line}");
        }
    }
    if !pf.warnings.is_empty() {
        println!();
        for w in &pf.warnings {
            println!("WARNING: {w}");
        }
    }
    if !pf.errors.is_empty() {
        eprintln!();
        for e in &pf.errors {
            eprintln!("ERROR: {e}");
        }
    } else {
        println!();
        println!("ready.");
    }
}

fn render_check_json(cfg: &WorkerConfig, pf: &Preflight) {
    let body = serde_json::json!({
        "version": kmplify_node::version_string(),
        "ok": pf.errors.is_empty(),
        "config": {
            "gateway": cfg.gateway_url,
            "creds": cfg.creds_path.display().to_string(),
            "ollama": cfg.ollama_base,
            "colibri": cfg.colibri_base,
            "country": cfg.country,
            "share_inference": cfg.share_inference,
            "share_cpu": cfg.share_cpu,
            "approval_mode": cfg.approval_mode,
            "workloads": cfg.workload_templates,
            "max_cpus": cfg.max_shared_cpus,
            "max_vram_mb": cfg.max_shared_vram_mb,
            "max_inference_jobs": cfg.max_inference_jobs,
            "max_ram_mb": cfg.max_shared_ram_mb,
            "max_disk_gb": cfg.max_shared_disk_gb,
            "functions": cfg.functions.enabled,
            "vectors": cfg.vectors.enabled,
        },
        "accelerator": {
            "advertised": cfg.accel().as_str(),
            "installed": pf.installed.as_str(),
            "detected": pf.gpus.iter().map(|g| serde_json::json!({
                "backend": g.backend.as_str(), "name": g.name, "total_mb": g.total_mb,
            })).collect::<Vec<_>>(),
        },
        "probes": {
            "gateway_status": pf.gateway.as_ref().ok(),
            "gateway_error": pf.gateway.as_ref().err(),
            "docker": pf.docker,
            "nvidia_smi": pf.nvidia,
            "rocm_smi": pf.rocm,
            "xpu_smi": pf.xpu,
        },
        "models": pf.models,
        "engines": pf.engines,
        "overrides": pf.overrides,
        "warnings": pf.warnings,
        "errors": pf.errors,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&body).unwrap_or_default()
    );
}

/// `check`: resolve, probe, judge, report. Never connects to the fabric.
///
/// `gpus` is passed in rather than probed here because the caller already
/// needed the accelerator to build the config, and asking the vendor tools
/// twice doubled the wall-clock of the one command an operator runs when
/// something is already wrong.
async fn run_check(
    cfg: &WorkerConfig,
    stored: &Settings,
    from_env: &WorkerConfig,
    gpus: Vec<gpu::Gpu>,
    json: bool,
    timeout: Duration,
) -> i32 {
    let mut pf = gather(cfg, timeout).await;
    pf.gpus = gpus;
    pf.overrides = stored.conflicts(from_env);
    judge(cfg, &mut pf);
    if json {
        render_check_json(cfg, &pf);
    } else {
        render_check_text(cfg, &pf);
    }
    if pf.errors.is_empty() {
        EXIT_OK
    } else {
        EXIT_UNUSABLE
    }
}

/// Compute time, in the unit it actually happened in.
///
/// Seconds hide the answer when the answer is milliseconds: a node that
/// served two functions in 40 ms should not read "0s of compute" and look
/// like it did nothing.
fn human_compute(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        human_duration(Duration::from_millis(ms))
    }
}

fn human_duration(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m {:02}s", s / 60, s % 60),
        _ => format!("{}h {:02}m", s / 3600, s % 3600 / 60),
    }
}

/// `status`: what the node running here is doing, for scripts and `watch`.
fn run_status(dir: &std::path::Path, json: bool) -> i32 {
    let Some(snap) = status::read_published(dir) else {
        if json {
            println!("{}", serde_json::json!({"running": false}));
        } else {
            eprintln!(
                "no node has run in {} — start one with `kmplify-node` or `kmplify-node tui`",
                dir.display()
            );
        }
        return EXIT_UNUSABLE;
    };
    if json {
        let mut body = serde_json::to_value(&snap).unwrap_or_default();
        body["running"] = serde_json::json!(snap.is_fresh());
        body["trust"] = serde_json::to_value(kmplify_node::trust::standing(
            snap.security.as_ref(),
            snap.fabric_trust.as_ref(),
            kmplify_node::identity::now_s(),
        ))
        .unwrap_or_default();
        body["age_ms"] = serde_json::json!(snap.age().as_millis() as u64);
        println!(
            "{}",
            serde_json::to_string_pretty(&body).unwrap_or_default()
        );
        return if snap.is_fresh() {
            EXIT_OK
        } else {
            EXIT_UNUSABLE
        };
    }
    if !snap.is_fresh() {
        eprintln!(
            "node not running — last seen {} ago (pid {}, {})",
            human_duration(snap.age()),
            snap.pid,
            snap.link.label()
        );
        return EXIT_UNUSABLE;
    }
    println!(
        "{}{} pid {} up {}",
        snap.link.label(),
        if snap.paused { " (paused)" } else { "" },
        snap.pid,
        human_duration(snap.uptime())
    );
    println!("  node     : {}", snap.node_id);
    println!("  gateway  : {}", snap.gateway);
    println!(
        "  models   : {}",
        if snap.models.is_empty() {
            "none advertised".to_string()
        } else {
            snap.models.join(", ")
        }
    );
    println!(
        "  load     : cpu {:.0}%{}{}",
        snap.cpu_percent,
        match snap.gpu_percent {
            Some(p) => format!("  gpu {p}%"),
            None => String::new(),
        },
        if snap.ram_total_mb > 0 {
            format!(
                "  ram {}/{} GB",
                snap.ram_used_mb / 1024,
                snap.ram_total_mb / 1024
            )
        } else {
            String::new()
        }
    );
    println!(
        "  jobs     : {} active, {} finished, {} errors, avg {} ms",
        snap.jobs.active, snap.jobs.done, snap.jobs.failed, snap.jobs.avg_ms
    );
    println!("  sessions : {}", snap.sessions.len());
    let d = &snap.delivered;
    println!(
        "  delivered: {} calls ({} inference · {} functions · {} vector) in {} of compute",
        d.calls(),
        d.jobs,
        d.functions,
        d.vector_ops,
        human_compute(d.compute_ms())
    );
    if d.sessions > 0 || d.session_seconds > 0 {
        println!(
            "  hosted   : {} sessions, {} of machine time",
            d.sessions,
            human_duration(Duration::from_secs(d.session_seconds))
        );
    }
    // What is shared, in words, and where the node stands on the way to
    // Trusted: the same lines the startup summary prints.
    println!(
        "  chat     : {}",
        kmplify_node::summary::models_text(&snap, "")
    );
    let color = color_out();
    let now = kmplify_node::identity::now_s();
    let progress = snap.security_progress.clone().unwrap_or_default();
    match &snap.security {
        Some(r) => {
            for line in kmplify_node::summary::trust_lines(
                Some(r),
                snap.fabric_trust.as_ref(),
                &progress,
                now,
                color,
            ) {
                println!("{line}");
            }
            for line in kmplify_node::summary::checklist_lines(r, snap.fabric_trust.as_ref(), color)
            {
                println!("{line}");
            }
        }
        None if progress.running => {
            for line in kmplify_node::summary::readiness_lines(
                None,
                snap.fabric_trust.as_ref(),
                &progress,
                now,
                color,
            ) {
                println!("{line}");
            }
        }
        None => println!(
            "  Trust       the running node has not published a security check yet; \
             `kmplify-node security check` checks this machine now"
        ),
    }
    if let Some(url) = kmplify_node::dashboard::read_url_file(dir) {
        println!("  Dashboard   {url}  (opens only on this computer)");
    }
    println!("  Details     `kmplify-node security check`  every item with how to fix it");
    // KMPLIFY Credits, when the gateway reports them. No lines otherwise.
    // Last, so the output of a node without them is exactly the lines above.
    for line in kmplify_node::credits::status_lines(snap.credits.as_ref()) {
        println!("{line}");
    }
    EXIT_OK
}

/// `set`: change what this machine lends, durably.
///
/// The dashboard's sharing screen for a shell — same file, same effect, and
/// the same nudge to the running node, so `kmplify-node set max-cpus=6` from
/// a provisioning script lands exactly like dragging the slider.
fn run_set(dir: &std::path::Path, cli: &cli::Cli, from_env: &WorkerConfig) -> i32 {
    let mut stored = Settings::load(dir);
    if cli.list {
        let lines = stored.lines();
        if lines.is_empty() {
            println!("no settings stored here — this node runs on its environment alone");
        } else {
            println!("stored in {}", kmplify_node::settings::path(dir).display());
            for line in lines {
                println!("  {line}");
            }
            for line in stored.conflicts(from_env) {
                println!("  overriding {line}");
            }
        }
        return EXIT_OK;
    }

    if cli.clear_all {
        stored = Settings::default();
    }
    for key in &cli.clear {
        if let Err(e) = stored.clear(key) {
            eprintln!("kmplify-node: {e}");
            return EXIT_USAGE;
        }
    }
    for (key, value) in &cli.assignments {
        if let Err(e) = stored.set(key, value) {
            eprintln!("kmplify-node: {e}");
            return EXIT_USAGE;
        }
    }
    if let Err(e) = stored.save(dir) {
        eprintln!(
            "kmplify-node: cannot write {}: {e}",
            kmplify_node::settings::path(dir).display()
        );
        return EXIT_UNUSABLE;
    }

    // Show the outcome rather than echoing the input: what matters is what
    // this machine now lends, including the fields the change did not touch.
    let mut effective = from_env.clone();
    stored.apply(&mut effective);
    println!(
        "sharing: inference {} · cpu/ram {} · sessions {} · admission {}",
        onoff(effective.share_inference),
        onoff(effective.share_cpu),
        if effective.workload_templates.is_empty() {
            "off".to_string()
        } else {
            effective.workload_templates.join(",")
        },
        effective.approval_mode
    );
    println!(
        "ceilings: cpus {} · vram {} · ram {} · disk {} · inference jobs {}",
        ceiling(effective.max_shared_cpus, ""),
        ceiling(effective.max_shared_vram_mb, " MB"),
        ceiling(effective.max_shared_ram_mb, " MB"),
        ceiling(effective.max_shared_disk_gb, " GB"),
        ceiling(effective.max_inference_jobs, ""),
    );

    // Nudge the running node, if there is one. Without this the change would
    // be correct and invisible until the next restart.
    match status::read_published(dir).filter(kmplify_node::status::Snapshot::is_fresh) {
        Some(_) => match control::request(dir, &control::Command::Reload) {
            Ok(()) => println!("the node running here will re-advertise within a second"),
            Err(e) => eprintln!("saved, but the running node could not be told: {e}"),
        },
        None => println!("no node is running here; this takes effect when one starts"),
    }
    EXIT_OK
}

fn onoff(v: bool) -> &'static str {
    if v {
        "on"
    } else {
        "off"
    }
}

fn ceiling<T: std::fmt::Display>(v: Option<T>, unit: &str) -> String {
    v.map(|v| format!("{v}{unit}"))
        .unwrap_or_else(|| "unset".into())
}

/// `rewards`: what this node has delivered, and what a companion makes of it.
///
/// The node's own half is always here: its public identity, and what it has
/// actually served. The other half — accounts, wallets, tokens, payouts —
/// belongs to a separate program that an operator installs on purpose. If
/// none is installed, this command says so and the node carries on exactly
/// as before; nothing about serving depends on it.
async fn run_rewards(dir: &std::path::Path, cfg: &WorkerConfig, stored: &Settings) -> i32 {
    use kmplify_node::rewards::{self, Companion};

    let identity = kmplify_node::identity::Identity::read(dir);
    println!("this node");
    match &identity {
        Some(id) => {
            println!("  node id  : {}", id.node_id);
            println!("  gateway  : {}", id.gateway);
            println!(
                "  published: {}",
                kmplify_node::identity::path(dir).display()
            );
        }
        None => {
            println!("  node id  : none yet — start the node once so it registers");
            println!(
                "  gateway  : {}",
                match status::read_published(dir) {
                    Some(s) if !s.gateway.is_empty() => s.gateway,
                    _ => cfg.gateway_url.clone(),
                }
            );
        }
    }

    // What this machine has actually served. Not an accounting record, and
    // said so out loud: only the fabric's signed receipts settle anything.
    if let Some(snap) = status::read_published(dir) {
        let d = &snap.delivered;
        println!(
            "\ndelivered since this node started ({})",
            human_duration(snap.uptime())
        );
        println!(
            "  calls    : {} in {:.1} s of compute",
            d.calls(),
            d.compute_ms() as f64 / 1000.0
        );
        println!(
            "    inference {} ({:.1} s) · functions {} ({:.1} s) · vector {} ({:.1} s)",
            d.jobs,
            d.job_ms as f64 / 1000.0,
            d.functions,
            d.function_ms as f64 / 1000.0,
            d.vector_ops,
            d.vector_ms as f64 / 1000.0
        );
        println!(
            "  sessions : {} hosted, {} of machine time",
            d.sessions,
            human_duration(Duration::from_secs(d.session_seconds))
        );
        println!("  (the node's own count — the fabric's signed receipts are what settle)");
    }

    // KMPLIFY Credits: what the gateway says this node earned. Asked live,
    // with the node's own token, and only of a node that has registered.
    // A gateway with the credit system off, or without it, adds nothing here.
    if let kmplify_node::credits::Outcome::Report(report) =
        kmplify_node::credits::fetch_for(&cfg.gateway_url, &cfg.creds_path).await
    {
        let address = kmplify_node::peers::credential(&cfg.creds_path)
            .and_then(|c| c.key())
            .map(|k| k.address());
        println!();
        for line in kmplify_node::credits::detail_lines(&report, address.as_deref()) {
            println!("{line}");
        }
    }

    let enabled = stored.rewards_enabled();
    let companion = Companion::resolve(enabled);
    println!("\nrewards companion");
    match &companion {
        Companion::Off => {
            println!("  off. Rewards are optional and this node needs nothing to serve.");
            println!("  To use one: install a companion, then `kmplify-node set rewards=on`.");
            return EXIT_OK;
        }
        Companion::Missing(why) => {
            println!("  {why}");
            return EXIT_UNUSABLE;
        }
        Companion::Found(p) => println!("  {}", p.display()),
    }

    match rewards::ask(&companion, dir).await {
        Ok(report) => {
            println!("  {}", rewards::summary(&report));
            if !report.account.is_empty() {
                println!("  account  : {}", report.account);
            }
            if !report.destination.is_empty() {
                println!("  paid to  : {}", report.destination);
            }
            // Said once. The companion usually says it too, and two
            // sentences about the same thing read as boilerplate rather than
            // as a warning.
            if report.testnet && !report.note.to_ascii_lowercase().contains("test") {
                println!("  note     : this rail is a TEST network — the balance is not money");
            }
            if !report.note.is_empty() {
                println!("  note     : {}", report.note);
            }
            EXIT_OK
        }
        Err(e) => {
            println!("  {e}");
            EXIT_UNUSABLE
        }
    }
}

/// `engines`: what is serving on this machine, and which one the node uses.
///
/// The read half of engine selection. The write half is one of:
/// `kmplify-node set engine=<name|url>` or the init wizard.
async fn run_engines(cfg: &WorkerConfig, json: bool) -> i32 {
    let found = kmplify_node::engines::scan().await;
    let active = cfg.ollama_base.trim_end_matches('/');
    // Same suggestion the init wizard highlights: what this hardware is
    // best served by, as advice with a reason — never applied by itself.
    let (rec_id, rec_why) = {
        let (accel, _) = kmplify_node::gpu::resolve_backend(&kmplify_node::gpu::detect_all().await);
        kmplify_node::engines::recommend(accel)
    };
    if json {
        let body = serde_json::json!({
            "active": active,
            "found": found,
            "suggested": { "id": rec_id, "why": rec_why },
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&body).unwrap_or_default()
        );
        return EXIT_OK;
    }
    if found.is_empty() {
        println!("no inference engine is answering on the usual localhost ports.");
        println!("the node can lend any of these once one runs:");
        for k in kmplify_node::engines::KNOWN {
            let tag = if k.id == rec_id {
                format!("  <- fits this machine ({rec_why})")
            } else {
                String::new()
            };
            println!("  {:<10} {}{tag}", k.id, k.hint);
        }
        println!("\nactive setting: {active} (nothing answered there)");
        return EXIT_UNUSABLE;
    }
    let mut active_seen = false;
    for f in &found {
        let mark = if f.base == active {
            active_seen = true;
            " <- active"
        } else {
            ""
        };
        let models = if f.models.is_empty() {
            "0 models (online, but would refuse every job)".to_string()
        } else if f.models.len() <= 4 {
            format!("{} ({})", f.models.len(), f.models.join(", "))
        } else {
            format!("{} ({}, …)", f.models.len(), f.models[..3].join(", "))
        };
        println!("  {:<12} {:<28} {models}{mark}", f.name, f.base);
    }
    let missing: Vec<&kmplify_node::engines::Known> = kmplify_node::engines::KNOWN
        .iter()
        .filter(|k| {
            !found
                .iter()
                .any(|f| f.base == k.default_base || f.id == k.id)
        })
        .collect();
    if !missing.is_empty() {
        // The roster is part of the answer: "what could this machine run"
        // matters exactly when the wanted engine is not up yet.
        println!("\nnot running (pick one now, start it later):");
        for k in missing {
            // Colibri is the SECOND upstream, lent alongside the engine,
            // and its setting says so.
            let cmd = if k.id == "colibri" {
                format!("kmplify-node set colibri={}", k.default_base)
            } else {
                format!("kmplify-node set engine={}", k.id)
            };
            println!("  {:<10} {:<44} {}", k.name, cmd, k.hint);
        }
    }
    if !active_seen {
        println!(
            "\nactive setting: {active} — which is NOT one of the engines that answered.\n\
             pick one:  kmplify-node set engine=<name or URL from the list above>"
        );
    }
    let active_is_rec = found.iter().any(|f| f.base == active && f.id == rec_id);
    if !active_is_rec {
        let verb = if found.iter().any(|f| f.id == rec_id) {
            "it is running"
        } else {
            "it is not running yet"
        };
        println!(
            "\nsuggestion: {rec_id} fits this machine ({rec_why}), {verb} — kmplify-node set engine={rec_id}"
        );
    }
    EXIT_OK
}

/// `peers`: who may use this machine, and the verbs that decide.
///
/// The dashboard's peers screen for a shell — same gateway calls, same
/// wording — because the machines that most need manual admission are the
/// ones nobody is sitting in front of. Works whether or not a node is
/// running here: the decision lives on the gateway, and this speaks to it
/// with the node's stored credential.
async fn run_peers(dir: &std::path::Path, cfg: &WorkerConfig, cli: &cli::Cli) -> i32 {
    // The gateway the RUNNING node uses wins over this shell's environment:
    // asking the wrong gateway about "my consumers" answers about a node
    // that is not this one.
    let gateway = match status::read_published(dir) {
        Some(s) if !s.gateway.is_empty() => s.gateway,
        _ => cfg.gateway_url.clone(),
    };
    let Some(creds) = kmplify_node::peers::credential(&cfg.creds_path) else {
        eprintln!(
            "no node identity at {} — nothing has run here yet, so there is nobody to admit",
            cfg.creds_path.display()
        );
        return EXIT_UNUSABLE;
    };
    let timeout = Duration::from_secs(10);

    match cli.args.first().map(String::as_str) {
        Some(verb @ ("approve" | "deny" | "block" | "clear")) => {
            let consumer = &cli.args[1];
            let decision = match verb {
                "approve" => Some("approved"),
                "deny" => Some("denied"),
                "block" => Some("blocked"),
                _ => None,
            };
            match kmplify_node::peers::decide(&gateway, &creds.token, consumer, decision, timeout)
                .await
            {
                Ok(()) => {
                    println!(
                        "{consumer}: {}",
                        match decision {
                            Some("approved") => "approved — admitted from now on",
                            Some("denied") =>
                                "denied — refused quietly while manual admission is on",
                            Some("blocked") => "blocked — refused in every mode",
                            _ => "standing rule cleared — the admission mode decides again",
                        }
                    );
                    EXIT_OK
                }
                Err(e) => {
                    eprintln!("the gateway refused: {e}");
                    EXIT_UNUSABLE
                }
            }
        }
        Some("invite") => {
            let label = cli.args.get(1).cloned().unwrap_or_default();
            match kmplify_node::peers::invite(&gateway, &creds.token, &label, timeout).await {
                Ok(inv) => {
                    // The id is the whole point of the command, so it goes on
                    // stdout alone and unadorned: `INV=$(kmplify-node peers
                    // invite laptop)` has to work.
                    println!("{}", inv.invitation_id);
                    if !inv.invite_url.is_empty() {
                        eprintln!("share: {}", inv.invite_url);
                    }
                    eprintln!("an invitation always connects, manual admission or not");
                    EXIT_OK
                }
                Err(e) => {
                    eprintln!("could not mint an invitation: {e}");
                    EXIT_UNUSABLE
                }
            }
        }
        Some("revoke") => {
            match kmplify_node::peers::revoke(&gateway, &creds.token, &cli.args[1], timeout).await {
                Ok(()) => {
                    println!("{}: revoked", cli.args[1]);
                    EXIT_OK
                }
                Err(e) => {
                    eprintln!("could not revoke: {e}");
                    EXIT_UNUSABLE
                }
            }
        }
        // Bare `peers` lists.
        _ => match kmplify_node::peers::fetch(&gateway, &creds.token, timeout).await {
            Ok(p) => {
                if cli.json {
                    print_peers_json(&p, cfg);
                } else {
                    print_peers_text(&p, cfg);
                }
                EXIT_OK
            }
            Err(e) => {
                eprintln!("cannot ask {gateway}: {e}");
                EXIT_UNUSABLE
            }
        },
    }
}

fn print_peers_text(p: &kmplify_node::peers::Peers, cfg: &WorkerConfig) {
    let mode = p.approval_mode.clone().unwrap_or_else(|| {
        // Offline: the gateway has no live hello to report, so say what this
        // node WOULD advertise rather than nothing.
        format!(
            "{} (node offline; this is the configured mode)",
            cfg.approval_mode
        )
    });
    println!("admission : {mode}");

    // What the GATEWAY believes, falling back to the configured value only
    // while the node is offline: the two differ exactly when a change has
    // not been re-advertised yet, and the gateway's answer is the one that
    // decides who gets in.
    let manual = p.approval_mode.as_deref().unwrap_or(&cfg.approval_mode) == "manual";
    println!("\nwaiting for a decision ({})", p.pending.len());
    if p.pending.is_empty() && !manual {
        println!("  none — admission is automatic, so nobody has to wait");
    } else if p.pending.is_empty() {
        println!("  none right now; unknown consumers appear here until you decide");
    }
    for x in &p.pending {
        println!(
            "  {:<24} waiting {:<8} asked for {}",
            x.consumer,
            human_duration(Duration::from_secs(x.first_seen_seconds.max(0) as u64)),
            if x.model.is_empty() { "—" } else { &x.model }
        );
        println!("      kmplify-node peers approve {}", x.consumer);
    }

    println!("\nconsumers seen recently ({})", p.consumers.len());
    for c in &p.consumers {
        println!(
            "  {:<24} {:<7} via {:<18} last seen {:<8} {}",
            c.consumer,
            if c.active { "active" } else { "idle" },
            if c.via.is_empty() { "—" } else { &c.via },
            human_duration(Duration::from_secs(c.last_seen_seconds.max(0) as u64)),
            c.rule.clone().unwrap_or_default()
        );
    }

    let live: Vec<_> = p.invitations.iter().filter(|i| !i.revoked).collect();
    println!("\ninvitations ({})", live.len());
    for i in live {
        println!(
            "  {}  {:<20} {}",
            i.invitation_id,
            if i.label.is_empty() {
                "(no label)"
            } else {
                &i.label
            },
            if i.paused {
                "held".to_string()
            } else if i.consumer_active {
                "in use".to_string()
            } else {
                "idle".to_string()
            }
        );
    }
}

fn print_peers_json(p: &kmplify_node::peers::Peers, cfg: &WorkerConfig) {
    let body = serde_json::json!({
        "approval_mode": p.approval_mode.clone().unwrap_or_else(|| cfg.approval_mode.clone()),
        "online": p.approval_mode.is_some(),
        "pending": p.pending.iter().map(|x| serde_json::json!({
            "consumer": x.consumer,
            "waiting_seconds": x.first_seen_seconds,
            "last_seen_seconds": x.last_seen_seconds,
            "model": x.model,
        })).collect::<Vec<_>>(),
        "consumers": p.consumers.iter().map(|c| serde_json::json!({
            "consumer": c.consumer,
            "active": c.active,
            "via": c.via,
            "connected_for_seconds": c.connected_for_seconds,
            "last_seen_seconds": c.last_seen_seconds,
            "rule": c.rule,
        })).collect::<Vec<_>>(),
        "invitations": p.invitations.iter().filter(|i| !i.revoked).map(|i| serde_json::json!({
            "invitation_id": i.invitation_id,
            "label": i.label,
            "paused": i.paused,
            "consumer_active": i.consumer_active,
        })).collect::<Vec<_>>(),
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&body).unwrap_or_default()
    );
}

/// `id`: the handle consumers pin and invite. Registers if this install has
/// never had one, because a node id that does not exist yet cannot be pinned.
/// `kmplify-node link-code`: a fresh link code from the credential in the
/// node directory. Reads that one file; no network, nothing written. The
/// same library call makes the code in the dashboards and in KMPLIFY Desktop.
fn run_link_code(dir: &std::path::Path, nonce: Option<&str>, json: bool) -> i32 {
    match kmplify_node::link::for_credentials(&fabric_worker::default_creds_path(dir), nonce) {
        Ok(c) => {
            if json {
                println!("{}", serde_json::json!(c));
            } else {
                // The code alone on the first line, for scripts and copying.
                println!("{}", c.code);
                for line in kmplify_node::link::instructions(&c, nonce.is_some()) {
                    eprintln!("{line}");
                }
            }
            EXIT_OK
        }
        Err(e) => {
            eprintln!("kmplify-node: {e}");
            EXIT_UNUSABLE
        }
    }
}

async fn run_id(cfg: &WorkerConfig) -> i32 {
    match fabric_worker::ensure_identity(&cfg.gateway_url, &cfg.creds_path).await {
        Ok(c) => {
            // The id on its own line first, exactly as before, so scripts that
            // read `kmplify-node id` keep working; the address (v3.7) follows
            // for a person claiming this node from their KMPLIFY account.
            println!("{}", c.node_id);
            if let Some(key) = c.key() {
                println!("address: {}", key.address());
            }
            EXIT_OK
        }
        Err(e) => {
            eprintln!("no identity yet: {e}");
            EXIT_UNUSABLE
        }
    }
}

/// A running node: the worker plus the two side tasks that make it
/// observable and controllable from outside this process.
///
/// Shared by `run` and by the dashboard's standalone mode, so a node started
/// from a terminal is the same node in every respect as one started by
/// systemd — same publishing, same control path, same teardown.
pub(crate) struct Node {
    stop: tokio::sync::watch::Sender<bool>,
    worker: tokio::task::JoinHandle<()>,
    publisher: tokio::task::JoinHandle<()>,
    commands: tokio::task::JoinHandle<()>,
    dir: PathBuf,
}

pub(crate) async fn start_node(cfg: WorkerConfig, dir: PathBuf) -> Node {
    if !cfg.creds_path.exists() {
        // The one network call before the dashboard; 10 s at most.
        println!("[kmplify-node] registering this node with the gateway (10 s at most)…");
        kmplify_node::startup::step("register: begin");
    } else {
        kmplify_node::startup::step("identity: reading the stored credential");
    }
    let identity = fabric_worker::ensure_identity(&cfg.gateway_url, &cfg.creds_path).await;
    kmplify_node::startup::step(match &identity {
        Ok(_) => "identity: established",
        Err(_) => "identity: not established yet (the worker keeps trying)",
    });
    match identity {
        Ok(c) => {
            let id = c.node_id.clone();
            status::update(move |s| s.node_id = id);
            // The PUBLIC half, in its own file, so a companion never has to
            // open the credential to learn the node id — see identity.rs.
            kmplify_node::identity::publish_for(
                &dir,
                &c.node_id,
                &cfg.gateway_url,
                c.key().as_ref(),
            );
            status::push_log(format!(
                "node identity {}…",
                &c.node_id[..16.min(c.node_id.len())]
            ));
        }
        Err(e) => {
            // Not fatal: run() retries with backoff and self-heals a rejected
            // identity; a gateway that is briefly down should not kill a
            // service-managed node at boot.
            status::push_log(format!(
                "identity not established yet ({e}) — the worker will keep trying"
            ));
        }
    }
    let accel = cfg.accel();
    let (gateway_url, creds_path) = (cfg.gateway_url.clone(), cfg.creds_path.clone());
    let trust_gateway = cfg.gateway_url.clone();
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(fabric_worker::run(cfg, stop_rx.clone()));
    // Publish for `status` and for a dashboard attaching from another
    // process, and accept the commands such a dashboard sends back.
    let publisher = tokio::spawn(status::publish_loop(dir.clone(), accel, stop_rx.clone()));
    // Earned credits for `status` and the dashboard, for as long as the
    // node runs. Ends with the stop signal; nothing waits on it.
    tokio::spawn(kmplify_node::credits::poll_loop(
        gateway_url,
        creds_path,
        stop_rx.clone(),
    ));
    // The fabric's view of this node (trust level, baseline as evaluated),
    // read from the gateway's public node list for the summary, `status`
    // and the dashboard.
    tokio::spawn(kmplify_node::trust::poll_loop(
        trust_gateway,
        stop_rx.clone(),
    ));
    // The LAN router: off unless the operator turned it on, and then on
    // loopback unless LAN mode was chosen (src/router). It follows its
    // settings live and ends with the stop signal.
    #[cfg(feature = "router")]
    tokio::spawn(kmplify_node::router::run(dir.clone(), stop_rx.clone()));
    let commands = tokio::spawn(control::watch(dir.clone(), stop_rx));
    Node {
        stop,
        worker,
        publisher,
        commands,
        dir,
    }
}

impl Node {
    /// Stop serving and leave nothing of other people's running on this
    /// machine.
    async fn shutdown(self) {
        status::set_link(status::Link::Stopping, "stopping");
        let _ = self.stop.send(true);
        // run() tears down every hosted session container before it returns.
        let _ = self.worker.await;
        let _ = self.publisher.await;
        self.commands.abort();
        status::clear_published(&self.dir);
    }
}

/// Whether to paint the terminal.
fn color_out() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

/// Print the startup summary once the node is connected (or has tried for a
/// while), and the trusted node part again if the self-check finishes later.
async fn startup_summary(engine: String, dashboard_url: Option<String>) {
    let started = std::time::Instant::now();
    let wait_until = |secs: u64| started + Duration::from_secs(secs);
    // Connected, or 30 s of trying: either way the person should hear what
    // is going on rather than watch reconnect lines.
    while status::snapshot().link != status::Link::Online
        && std::time::Instant::now() < wait_until(30)
    {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // A little longer for the self-check and the fabric's first reading.
    while (kmplify_node::security::latest().is_none() || kmplify_node::trust::latest().is_none())
        && std::time::Instant::now() < wait_until(45)
    {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let snap = status::snapshot();
    let report = kmplify_node::security::latest();
    let fabric = kmplify_node::trust::latest();
    print!(
        "{}",
        kmplify_node::summary::render(&kmplify_node::summary::Facts {
            snap: &snap,
            report: report.as_ref(),
            fabric: fabric.as_ref(),
            progress: &kmplify_node::security::progress(),
            engine: &engine,
            dashboard_url: dashboard_url.as_deref(),
            now_s: kmplify_node::identity::now_s(),
            color: color_out(),
        })
    );
    if report.is_some() {
        return;
    }
    // Windows' update search may take two minutes; say the result when it
    // is there instead of leaving "still running" as the last word.
    while kmplify_node::security::latest().is_none() && std::time::Instant::now() < wait_until(300)
    {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    if let Some(r) = kmplify_node::security::latest() {
        println!("[kmplify-node] security check finished:");
        for line in kmplify_node::summary::trust_lines(
            Some(&r),
            kmplify_node::trust::latest().as_ref(),
            &kmplify_node::security::progress(),
            kmplify_node::identity::now_s(),
            color_out(),
        ) {
            println!("{line}");
        }
    }
}

/// Join the fabric and serve until told to stop. Returns the exit code.
async fn serve(mut cfg: WorkerConfig, dir: PathBuf) -> i32 {
    use kmplify_node::dashboard::{self, UiMode};
    // Already held for `run`; this is the one for `init` going on to run.
    if let Err(code) = take_serve_lock(&dir) {
        return code;
    }
    kmplify_node::startup::step("view: choosing");
    let ui = match start_view(&dir) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("kmplify-node: {e}");
            return EXIT_USAGE;
        }
    };
    kmplify_node::startup::step(format!("view: {}", ui.as_str()));
    let interactive = interactive_console();
    kmplify_node::startup::step(format!("interactive console: {interactive}"));
    let ui_port = match dashboard::parse_port(env_opt("KMPLIFY_NODE_UI_PORT").as_deref()) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("kmplify-node: {e}");
            return EXIT_USAGE;
        }
    };
    if let Err(e) = fabric_worker::check_gateway_url(&cfg.gateway_url) {
        // Before ensure_identity, which is the call that would hand the token
        // over. Exits non-zero so a service manager reports a failed unit
        // rather than restarting into the same misconfiguration forever.
        eprintln!("\nERROR: {e}");
        return EXIT_UNUSABLE;
    }
    // `set vllm-model=<hf id>`: the node runs vLLM itself and lends it. A
    // vLLM that cannot start leaves the configured engine in place, so the
    // node still lends something; without the setting, a container a
    // previous run left behind is removed.
    let managed_vllm = !cfg.vllm_model.trim().is_empty();
    if managed_vllm {
        // The backend main() already resolved from its one probe round
        // (overrides included): probing every vendor tool again here cost a
        // second wait on a wedged nvidia-smi.
        let backend = cfg.accelerator;
        println!(
            "[kmplify-node] starting vLLM with {} (a first start downloads the engine and the model)…",
            cfg.vllm_model
        );
        kmplify_node::startup::step("vLLM start: begin");
        match kmplify_node::vllm_managed::start(
            backend,
            cfg.vllm_model.trim(),
            cfg.vllm_max_model_len,
            &cfg.vllm_tuning,
        )
        .await
        {
            Ok(base) => {
                kmplify_node::startup::step("vLLM start: ready");
                println!("[kmplify-node] vLLM is ready at {base}; lending it");
                cfg.ollama_base = base;
            }
            Err(e) => eprintln!(
                "[kmplify-node] vLLM did not start ({e}); lending {} instead",
                cfg.ollama_base
            ),
        }
    } else if kmplify_node::proc::find("docker").is_some() {
        // Asked once, 5 s at most, so a Docker Desktop that is installed but
        // not started (or wedged) is one clear line and not a silent wait.
        println!("[kmplify-node] checking Docker…");
        kmplify_node::startup::step("docker check: begin");
        match fabric_worker::docker_daemon().await {
            Ok(()) => {
                kmplify_node::startup::step("docker check: running; clean-up begin");
                kmplify_node::vllm_managed::remove().await;
                kmplify_node::startup::step("docker clean-up: end");
            }
            Err(why) => {
                kmplify_node::startup::step("docker check: not usable");
                let state = if why.contains("did not answer") {
                    "Docker does not answer"
                } else {
                    "Docker is not running"
                };
                println!(
                    "[kmplify-node] {state}: containerised sessions are off until it is; \
                     chat models keep working ({why})"
                );
            }
        }
    }
    println!("[kmplify-node] joining {}", cfg.gateway_url);
    kmplify_node::startup::step("joining the gateway");
    let engine = cfg.ollama_base.clone();
    let gateway = cfg.gateway_url.clone();
    // What the terminal view needs to talk to the gateway as this node.
    let view_bits = (cfg.creds_path.clone(), cfg.gateway_url.clone(), cfg.accel());
    let node = start_node(cfg, dir).await;
    let snap = status::snapshot();
    if !snap.node_id.is_empty() {
        println!(
            "[kmplify-node] node identity {}…",
            &snap.node_id[..16.min(snap.node_id.len())]
        );
    }
    let mut control_rx = fabric_worker::subscribe_control();

    // SIGTERM is what systemd sends on stop; Ctrl-C covers interactive use.
    // Either one flips the stop signal, and run() tears down every hosted
    // session container before returning — a stopped node must leave nothing
    // running on the owner's GPU.
    #[cfg(unix)]
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("SIGTERM handler");
    #[cfg(unix)]
    let terminate = async move {
        sigterm.recv().await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    let Node {
        stop,
        mut worker,
        publisher,
        commands,
        dir,
    } = node;

    // The local dashboard: for the web view and the app window, and in every
    // interactive start so any view can be switched to without a restart.
    // The startup summary: everywhere but `none`.
    let mut dash = None;
    if matches!(ui, UiMode::Gui | UiMode::App) || (interactive && ui != UiMode::None) {
        let ctx = dashboard::Ctx {
            token: dashboard::new_token(),
            node_dir: dir.clone(),
            engine: engine.clone(),
            gateway,
        };
        kmplify_node::startup::step("dashboard bind: begin");
        match dashboard::start(dashboard::loopback(ui_port), ctx, stop.subscribe()).await {
            Ok(d) => {
                kmplify_node::startup::step(format!(
                    "dashboard bind: listening on port {}",
                    d.addr.port()
                ));
                let url = d.url();
                let port = d.addr.port();
                status::update(move |s| s.dashboard_port = Some(port));
                if let Err(e) = dashboard::write_url_file(&dir, &url) {
                    eprintln!("[kmplify-node] could not save the dashboard link: {e}");
                }
                println!("[kmplify-node] dashboard on this computer: {url}");
                let mut errs = Vec::new();
                let open = env_bool("KMPLIFY_NODE_UI_OPEN", true, &mut errs);
                if open && ui == UiMode::Gui {
                    if let Err(e) = dashboard::open_browser(&url) {
                        println!(
                            "[kmplify-node] could not open a browser ({e}); open the link above yourself"
                        );
                    }
                }
                dash = Some(d);
            }
            Err(e) => {
                kmplify_node::startup::step("dashboard bind: failed");
                eprintln!(
                    "[kmplify-node] the dashboard did not start ({e}); carrying on in the terminal. \
                     Try another port with --ui-port, or --ui terminal."
                )
            }
        }
    }
    // Views can be switched only with a person at the console.
    let switchable = interactive && ui != UiMode::None;
    control::set_view_host(switchable, switchable && cfg!(feature = "tui"), ui.as_str());
    let mut views = ViewHost {
        url: dash.as_ref().map(dashboard::Dashboard::url),
        dir: dir.clone(),
        engine: engine.clone(),
        bits: view_bits,
        terminal: None,
        window: None,
        quit: tokio::sync::watch::channel(false).0,
    };
    // The app view at start: the native window, or its browser fallback.
    if ui == UiMode::App {
        let mut errs = Vec::new();
        if env_bool("KMPLIFY_NODE_UI_OPEN", true, &mut errs) {
            views.show("app");
        }
    }
    #[cfg(feature = "tui")]
    let mut keys = switchable.then(|| {
        kmplify_node::startup::step("console keys: listening (interactive console)");
        tui::console_keys()
    });
    #[cfg(not(feature = "tui"))]
    let mut keys: Option<tokio::sync::mpsc::UnboundedReceiver<char>> = None;
    if ui != UiMode::None {
        tokio::spawn(startup_summary(
            engine,
            dash.as_ref().map(dashboard::Dashboard::url),
        ));
    }
    if ui == UiMode::Tui {
        kmplify_node::startup::step("terminal view: opening");
        views.show("terminal");
    } else if switchable && cfg!(feature = "tui") {
        println!(
            "[kmplify-node] views: t terminal view, w web view, a app window \
             (type the letter, then Enter)"
        );
    }
    let end_dashboard = |dash: Option<dashboard::Dashboard>, dir: &std::path::Path| {
        if let Some(d) = dash {
            d.stop();
            dashboard::remove_url_file(dir);
        }
    };
    kmplify_node::startup::step("start complete, serving");
    let mut code = EXIT_OK;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate => {}
        // The worker returns only when asked to stop, so reaching this arm
        // means it panicked. Exiting non-zero is what gets a service-managed
        // node restarted; sitting here would leave a healthy-looking process
        // that lends nothing.
        joined = &mut worker => {
            if let Err(e) = joined {
                eprintln!("[kmplify-node] worker stopped unexpectedly: {e}");
                code = EXIT_UNUSABLE;
            }
            let _ = stop.send(true);
            views.close().await;
            let _ = publisher.await;
            commands.abort();
            status::clear_published(&dir);
            end_dashboard(dash, &dir);
            if managed_vllm {
                kmplify_node::vllm_managed::remove().await;
            }
            return code;
        }
        // A dashboard, here or attached, asking this node to stop; and the
        // views being switched meanwhile.
        _ = control_loop(&mut control_rx, &mut views, &mut keys) => {}
    }

    views.close().await;
    kmplify_node::startup::step("stopping");
    println!("[kmplify-node] stopping — tearing down hosted sessions…");
    end_dashboard(dash, &dir);
    Node {
        stop,
        worker,
        publisher,
        commands,
        dir,
    }
    .shutdown()
    .await;
    // Nothing may keep running on the owner's GPU after the node stops.
    if managed_vllm {
        kmplify_node::vllm_managed::remove().await;
    }
    println!("[kmplify-node] stopped cleanly");
    code
}

/// Is a person at this console: stdin and stdout both a terminal? Services,
/// systemd units, containers without `-t` and redirected runs are not.
fn interactive_console() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// The view this start begins with: `--ui` / `KMPLIFY_NODE_UI`, else the
/// one remembered from the chooser, else (a person at the console) the
/// chooser, else the default: `gui` in a desktop session, `terminal`
/// elsewhere. Without a person at the console nothing is asked and nothing
/// changes from before.
fn start_view(dir: &std::path::Path) -> Result<kmplify_node::dashboard::UiMode, String> {
    use kmplify_node::dashboard::{self, UiMode};
    #[allow(unused_mut)]
    let mut stored = Settings::load(dir);
    #[allow(unused_mut)]
    let mut setting = env_opt("KMPLIFY_NODE_UI").or_else(|| stored.ui.clone());
    #[cfg(feature = "tui")]
    {
        use std::io::IsTerminal;
        if kmplify_node::views::should_prompt(
            std::io::stdin().is_terminal(),
            std::io::stdout().is_terminal(),
            setting.is_some(),
        ) {
            let default = UiMode::resolve(None, dashboard::desktop_session())?;
            let shown = match default {
                UiMode::Gui => "web",
                _ => "terminal summary",
            };
            if let Some(c) = tui::ask_start_view(shown, Duration::from_secs(15)) {
                if c.remember {
                    stored.ui = Some(c.ui.to_string());
                    match stored.save(dir) {
                        Ok(()) => println!(
                            "[kmplify-node] remembered; `kmplify-node set --clear ui` asks again"
                        ),
                        Err(e) => eprintln!("[kmplify-node] could not remember the choice: {e}"),
                    }
                }
                setting = Some(c.ui.to_string());
            }
        }
    }
    let ui = UiMode::resolve(setting.as_deref(), dashboard::desktop_session())?;
    // The terminal view needs a console; without one, the summary it was.
    if ui == UiMode::Tui && (!interactive_console() || cfg!(not(feature = "tui"))) {
        return Ok(UiMode::Terminal);
    }
    Ok(ui)
}

/// Opens the views of the node serving in this process.
struct ViewHost {
    /// The dashboard link, token included, when the dashboard runs.
    url: Option<String>,
    #[cfg_attr(not(feature = "tui"), allow(dead_code))]
    dir: PathBuf,
    #[cfg_attr(not(feature = "tui"), allow(dead_code))]
    engine: String,
    /// Credential path, gateway and accelerator, for the terminal view.
    #[cfg_attr(not(feature = "tui"), allow(dead_code))]
    bits: (PathBuf, String, Backend),
    /// The terminal view, while it is up.
    terminal: Option<tokio::task::JoinHandle<()>>,
    /// The native app window (its own process, `kmplify-node window`),
    /// while it is open.
    window: Option<std::sync::Arc<std::sync::Mutex<tokio::process::Child>>>,
    /// Closes the terminal view when the node stops.
    quit: tokio::sync::watch::Sender<bool>,
}

impl ViewHost {
    /// Say something without drawing over the terminal view.
    fn say(&self, msg: impl Into<String>) {
        let msg = msg.into();
        if control::terminal_up() {
            status::push_log(msg);
        } else {
            println!("[kmplify-node] {msg}");
        }
    }

    fn show(&mut self, view: &str) {
        match view {
            "app" if self.show_native() => {}
            "web" | "app" => {
                let Some(url) = self.url.clone() else {
                    self.say("this build has no local dashboard, so there is no web view");
                    return;
                };
                let outcome = if view == "web" {
                    kmplify_node::dashboard::open_browser(&url)
                        .map(|()| "opened the web view in your browser".to_string())
                } else {
                    kmplify_node::dashboard::open_app_window(&url)
                };
                match outcome {
                    Ok(m) => self.say(m),
                    Err(e) => self.say(format!("could not open it ({e}); open {url} yourself")),
                }
            }
            "terminal" => self.show_terminal(),
            _ => {}
        }
    }

    /// Open the native app window, a process of its own attached to this
    /// node. `false` when it cannot be tried here (not built in, or no
    /// display), so the caller falls back to the browser app window. A
    /// window that dies during its first seconds (a display that would not
    /// open after all) falls back too, by itself.
    #[cfg(feature = "native-gui")]
    fn show_native(&mut self) -> bool {
        use std::sync::{Arc, Mutex};
        if !kmplify_node::native::display_available() {
            self.say("no display for the native app window here; using the browser app window");
            return false;
        }
        if let Some(w) = &self.window {
            let running = w
                .lock()
                .map(|mut c| matches!(c.try_wait(), Ok(None)))
                .unwrap_or(false);
            if running {
                self.say("the app window is already open");
                return true;
            }
        }
        let exe = match std::env::current_exe() {
            Ok(e) => e,
            Err(_) => return false,
        };
        let child = kmplify_node::proc::command(exe)
            .arg("window")
            .env("KMPLIFY_NODE_DIR", &self.dir)
            .env(kmplify_node::native::ENGINE_ENV, &self.engine)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        let child = match child {
            Ok(c) => Arc::new(Mutex::new(c)),
            Err(e) => {
                self.say(format!("the native app window did not start ({e})"));
                return false;
            }
        };
        self.window = Some(child.clone());
        self.say("opened the app window");
        let url = self.url.clone();
        tokio::spawn(async move {
            let started = std::time::Instant::now();
            while started.elapsed() < kmplify_node::native::START_GRACE {
                let exited = child
                    .lock()
                    .ok()
                    .and_then(|mut c| c.try_wait().ok().flatten());
                match exited {
                    Some(code) if !code.success() => {
                        let msg = match &url {
                            Some(url) => match kmplify_node::dashboard::open_app_window(url) {
                                Ok(m) => {
                                    format!("the native app window could not start ({code}); {m}")
                                }
                                Err(e) => format!(
                                    "the native app window could not start ({code}), nor a browser \
                                     window ({e}); open {url} yourself"
                                ),
                            },
                            None => format!("the native app window could not start ({code})"),
                        };
                        if control::terminal_up() {
                            status::push_log(msg);
                        } else {
                            println!("[kmplify-node] {msg}");
                        }
                        return;
                    }
                    Some(_) => return,
                    None => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
        });
        true
    }

    #[cfg(not(feature = "native-gui"))]
    fn show_native(&mut self) -> bool {
        false
    }

    #[cfg(feature = "tui")]
    fn show_terminal(&mut self) {
        if self.terminal.as_ref().is_some_and(|t| !t.is_finished()) {
            return;
        }
        let (creds, gateway, accel) = self.bits.clone();
        self.terminal = Some(tokio::spawn(tui::embedded(
            self.dir.clone(),
            creds,
            gateway,
            self.engine.clone(),
            accel,
            self.quit.subscribe(),
        )));
    }

    #[cfg(not(feature = "tui"))]
    fn show_terminal(&mut self) {
        self.say("this build has no terminal view (built without the `tui` feature)");
    }

    /// Close the terminal view, so the console is a console again, and the
    /// app window, which sees the node stop and closes by itself; one still
    /// open after three seconds is ended.
    async fn close(&mut self) {
        let _ = self.quit.send(true);
        if let Some(t) = self.terminal.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), t).await;
        }
        if let Some(w) = self.window.take() {
            let started = std::time::Instant::now();
            while started.elapsed() < Duration::from_secs(3) {
                let done = w
                    .lock()
                    .map(|mut c| !matches!(c.try_wait(), Ok(None)))
                    .unwrap_or(true);
                if done {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            if let Ok(mut c) = w.lock() {
                let _ = c.start_kill();
            }
        }
    }
}

/// Resolves when someone asks this node to stop; never otherwise. Meanwhile
/// it opens the views asked for: by the dashboard's View buttons, the
/// terminal view's keys, or the console keys (t, w or b, a).
async fn control_loop(
    rx: &mut tokio::sync::broadcast::Receiver<serde_json::Value>,
    views: &mut ViewHost,
    keys: &mut Option<tokio::sync::mpsc::UnboundedReceiver<char>>,
) {
    loop {
        tokio::select! {
            frame = rx.recv() => match frame {
                Ok(f) if f["type"] == "node_shutdown" => return,
                Ok(f) if f["type"] == "node_view" => {
                    let v = f["view"].as_str().unwrap_or_default().to_string();
                    let was_up = views.terminal.as_ref().is_some_and(|t| !t.is_finished());
                    views.show(&v);
                    if v == "terminal" && !was_up {
                        status::push_log("terminal view opened in the console");
                    }
                }
                Ok(_) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                // The channel is process-global and never closed, but a future
                // refactor must not turn this into a busy loop.
                Err(_) => std::future::pending::<()>().await,
            },
            key = async {
                match keys.as_mut() {
                    Some(k) => k.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                let view = match key {
                    Some('t') => "terminal",
                    Some('w') | Some('b') => "web",
                    Some('a') => "app",
                    Some(_) => continue,
                    None => {
                        *keys = None;
                        continue;
                    }
                };
                // The same path as the dashboard's buttons.
                if let Err(e) = control::submit(&control::Command::View(view.into())) {
                    views.say(e);
                }
            }
        }
    }
}

/// Stack for the thread the node's async main runs on. Windows gives the
/// process's main thread 1 MB (macOS and Linux 8 MB), and `block_on` keeps
/// the whole top-level future on that stack; a start that overflowed it
/// would end on Windows only. 16 MB removes the difference.
const MAIN_STACK_BYTES: usize = 16 * 1024 * 1024;

fn main() {
    // First, before anything can panic: a crash leaves a report on stderr
    // and in startup-crash.log instead of a silent exit.
    kmplify_node::startup::install_panic_hook();
    // Before any TLS client exists: aws-lc-rs as the one rustls provider,
    // post-quantum hybrid key exchange (X25519MLKEM768) first. See src/tls.rs.
    kmplify_node::tls::install_default_provider();
    let ran = std::thread::Builder::new()
        .name("main".into())
        .stack_size(MAIN_STACK_BYTES)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("the async runtime")
                .block_on(async_main())
        })
        .expect("the main thread")
        .join();
    if ran.is_err() {
        // The hook has already said why.
        exit(EXIT_PANIC);
    }
}

/// The exit code after a panic, as Rust's own default.
const EXIT_PANIC: i32 = 101;

/// [`take_serve_lock`] for a `tui` that has not decided yet whether it will
/// serve or attach: taken when free, nothing said when not.
fn take_serve_lock_quietly(dir: &std::path::Path) -> bool {
    use kmplify_node::node_dir::ServeLock;
    if SERVE_LOCK.get().is_some() {
        return true;
    }
    match ServeLock::acquire(dir) {
        Ok(lock) => {
            let _ = SERVE_LOCK.set(lock);
            true
        }
        Err(_) => false,
    }
}

/// `std::process::exit`, with the code as the trace's last line.
fn exit(code: i32) -> ! {
    kmplify_node::startup::step(format!("exit with code {code}"));
    std::process::exit(code)
}

async fn async_main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    kmplify_node::startup::step(format!(
        "kmplify-node {} on {}/{}, args: {}",
        kmplify_node::version_string(),
        std::env::consts::OS,
        std::env::consts::ARCH,
        kmplify_node::startup::redact_args(&argv)
    ));
    let cli = match cli::parse(&argv) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("kmplify-node: {e}\n");
            eprint!("{}", cli::usage());
            exit(EXIT_USAGE);
        }
    };
    // Before anything reads the environment, so `check` reports what `run`
    // would use.
    cli.apply_env();

    match cli.cmd {
        cli::Cmd::Help => {
            print!("{}", cli::usage());
            return;
        }
        cli::Cmd::Version => {
            println!("kmplify-node {}", kmplify_node::version_string());
            return;
        }
        // Needs no configuration and no node directory: it reads this
        // machine, not the node.
        cli::Cmd::Security => exit(run_security(cli.json).await),
        _ => {}
    }

    let dir = node_dir();
    // `status` and `link-code` only read; creating the directory for them
    // would invent a node that never ran.
    if cli.cmd == cli::Cmd::LinkCode {
        std::process::exit(run_link_code(&dir, cli.nonce.as_deref(), cli.json));
    }
    if cli.cmd != cli::Cmd::Status {
        if let Err(e) = tokio::fs::create_dir_all(&dir).await {
            eprintln!("cannot create node dir {}: {e}", dir.display());
            exit(EXIT_UNUSABLE);
        }
    }

    if cli.cmd == cli::Cmd::Status {
        exit(run_status(&dir, cli.json));
    }
    // Only the commands that start a node own the trace: `status` or `set`
    // run next to a node must not overwrite the trace of its start.
    //
    // `run` takes the node directory's serving lock first of all, before the
    // GPU probe and long before anything connects: a second node in one
    // directory shares its identity with the first, and the gateway would
    // hand the link back and forth between them (close 4003) for as long as
    // both run. Refused, it leaves the running node's trace as it is.
    // A `tui` may only attach to the node that runs here, so it tries the
    // lock without insisting; it insists right before it starts a node.
    let owns_trace = match cli.cmd {
        cli::Cmd::Run => match take_serve_lock(&dir) {
            Ok(()) => true,
            Err(code) => exit(code),
        },
        cli::Cmd::Tui => cli.attach || take_serve_lock_quietly(&dir),
        _ => false,
    };
    if owns_trace {
        kmplify_node::startup::set_dir(&dir);
        kmplify_node::startup::step(format!("node dir {}", dir.display()));
    }

    let mut errs = Vec::new();
    let mut cfg = resolve_config(&mut errs);
    // The environment alone, kept for two jobs: reporting which stored
    // choices are overriding it, and giving `set --clear` something to fall
    // back to.
    let from_env = cfg.clone();
    let stored = Settings::load(&dir);

    // `set` runs BEFORE the configuration gate on purpose: a unit file with a
    // bad value is exactly when an operator needs to change a setting, and
    // refusing to let them would be a trap.
    if cli.cmd == cli::Cmd::Set {
        if !errs.is_empty() {
            eprintln!("note: the environment has problems the node would refuse to start on:");
            for e in &errs {
                eprintln!("  {e}");
            }
        }
        exit(run_set(&dir, &cli, &from_env));
    }

    if !errs.is_empty() {
        for e in &errs {
            eprintln!("kmplify-node: {e}");
        }
        eprintln!("\nnothing was started. Fix the configuration and try again.");
        exit(EXIT_USAGE);
    }
    // Provider terms for document content: the version the operator states
    // in the environment is recorded with its first time; without the
    // variable (or with an old version) the record is dropped and the node
    // takes no document jobs.
    match env_opt("PROVIDER_DOCUMENT_TERMS") {
        Some(v) => match kmplify_node::provider_terms::accept(&dir, &v) {
            Ok(a) => eprintln!(
                "kmplify-node: provider document terms {} accepted at {}",
                a.version, a.accepted_at
            ),
            Err(e) => {
                let _ = kmplify_node::provider_terms::withdraw(&dir);
                eprintln!("kmplify-node: PROVIDER_DOCUMENT_TERMS not used: {e}. No document jobs.");
            }
        },
        None => {
            let _ = kmplify_node::provider_terms::withdraw(&dir);
        }
    }
    // What the operator chose in the dashboard or with `set` wins over the
    // environment; see the settings module for why round that way.
    stored.apply(&mut cfg);

    // One detection round, shared by the config and by `check`'s card list —
    // and skipped entirely for the commands that never look at the hardware,
    // because probing four vendor tools to print a node id is pure latency in
    // whatever script called it.
    let gpus = if matches!(cli.cmd, cli::Cmd::Check | cli::Cmd::Run | cli::Cmd::Tui) {
        // Said before the probes, so a slow vendor tool is not a silent start.
        // The node dir is named here so an operator knows where
        // startup.log and startup-crash.log are.
        if !cli.json {
            eprintln!(
                "[kmplify-node] {} starting (node dir {}): looking for GPUs…",
                kmplify_node::version_string(),
                dir.display()
            );
        }
        kmplify_node::startup::step("GPU probe: begin");
        let found = gpu::detect_all().await;
        kmplify_node::startup::step(format!("GPU probe: end, {} card(s)", found.len()));
        found
    } else {
        Vec::new()
    };
    let (accel, primary) = gpu::resolve_backend(&gpus);
    cfg.accelerator = accel;
    cfg.cuda = accel == Backend::Cuda;
    {
        let (name, total) = primary
            .map(|g| (g.name, g.total_mb))
            .unwrap_or_else(|| (String::new(), 0));
        status::update(move |s| {
            s.accelerator = accel.as_str().to_string();
            s.gpu_name = name;
            s.vram_total_mb = total;
        });
    }

    let code = match cli.cmd {
        cli::Cmd::Check => {
            run_check(&cfg, &stored, &from_env, gpus, cli.json, cli.probe_timeout).await
        }
        cli::Cmd::Id => run_id(&cfg).await,
        cli::Cmd::Peers => run_peers(&dir, &cfg, &cli).await,
        cli::Cmd::Init => onboard::run(&cfg, &dir).await,
        cli::Cmd::Engines => run_engines(&cfg, cli.json).await,
        cli::Cmd::Rewards => run_rewards(&dir, &cfg, &stored).await,
        cli::Cmd::Set => unreachable!("handled above"),
        cli::Cmd::Run => serve(cfg, dir).await,
        cli::Cmd::Tui => run_tui(cfg, dir, &cli).await,
        cli::Cmd::Window => run_window(&dir, &cfg),
        cli::Cmd::Router => run_router(&dir, &cli).await,
        cli::Cmd::Status
        | cli::Cmd::Help
        | cli::Cmd::Version
        | cli::Cmd::Security
        | cli::Cmd::LinkCode => {
            unreachable!("handled above")
        }
    };
    exit(code);
}

/// `kmplify-node window`: the native app window of the node running here.
/// The node opens it itself for `--ui app`; this is the same window for a
/// node that runs as a service, or one started with another view.
fn run_window(dir: &std::path::Path, cfg: &WorkerConfig) -> i32 {
    #[cfg(feature = "native-gui")]
    {
        // A node that has just opened this window may not have published
        // its first status yet: give it a few seconds.
        let mut live = None;
        let waited = std::time::Instant::now();
        while live.is_none() && waited.elapsed() < Duration::from_secs(6) {
            match status::read_published_result(dir) {
                Ok(snap) => live = snap.filter(status::Snapshot::is_fresh),
                Err(_) => break,
            }
            if live.is_none() {
                std::thread::sleep(Duration::from_millis(200));
            }
        }
        let live = match status::read_published_result(dir) {
            Ok(snap) => snap.filter(status::Snapshot::is_fresh).or(live),
            Err(e) => {
                eprintln!(
                    "cannot read {}: {e}\nThe node here runs as another user; open its window \
                     as that user.",
                    status::status_path(dir).display()
                );
                return 1;
            }
        };
        if live.is_none() {
            eprintln!(
                "no node is running in {}. Start one with its app window: kmplify-node --ui app",
                dir.display()
            );
            return 1;
        }
        let engine = env_opt(kmplify_node::native::ENGINE_ENV).unwrap_or(cfg.ollama_base.clone());
        // The window toolkit needs this thread (the process's main thread,
        // which macOS insists on); the runtime's workers carry on.
        tokio::task::block_in_place(|| kmplify_node::native::run(dir.to_path_buf(), engine))
    }
    #[cfg(not(feature = "native-gui"))]
    {
        let _ = (dir, cfg);
        eprintln!(
            "this build has no native app window (built without the `native-gui` feature); \
             `--ui app` opens the dashboard in a browser app window instead"
        );
        EXIT_NO_WINDOW
    }
}

/// `kmplify-node router [key | join | new-key | pair]`.
async fn run_router(dir: &std::path::Path, cli: &cli::Cli) -> i32 {
    #[cfg(feature = "router")]
    {
        use kmplify_node::router::{self, auth};
        match cli.args.first().map(String::as_str) {
            None => {
                let stored = Settings::load(dir);
                let key = auth::load_key(dir);
                let node_id = status::read_published(dir)
                    .map(|s| s.node_id)
                    .unwrap_or_default();
                let cfg = router::Config::resolve(&stored, &node_id, key.is_some());
                println!(
                    "router      : {} (asked: {})",
                    cfg.mode.as_str(),
                    cfg.asked.as_str()
                );
                if !cfg.problem.is_empty() {
                    println!("note        : {}", cfg.problem);
                }
                println!("name        : {}", cfg.name);
                println!("port        : {}", cfg.port);
                println!(
                    "allowlist   : {}",
                    if cfg.allow_text.is_empty() {
                        "(none: nothing on the network may connect)".to_string()
                    } else {
                        cfg.allow_text.join(", ")
                    }
                );
                println!(
                    "cluster key : {}",
                    key.map(|k| format!("fingerprint {}", k.fingerprint()))
                        .unwrap_or_else(|| {
                            "none yet (made on the first start in local or lan mode)".into()
                        })
                );
                match router::read_published(dir).filter(router::RouterState::is_fresh) {
                    Some(st) => {
                        println!(
                            "listening   : {}",
                            if st.listening.is_empty() {
                                "no"
                            } else {
                                &st.listening
                            }
                        );
                        println!("discovery   : {}", st.discovery);
                        for p in &st.peers {
                            println!(
                                "peer        : {} {} {}{}",
                                p.name,
                                p.address,
                                p.state.label(),
                                if p.detail.is_empty() {
                                    String::new()
                                } else {
                                    format!(" ({})", p.detail)
                                }
                            );
                        }
                    }
                    None => println!("running     : no (no node with the router on runs here)"),
                }
                println!(
                    "\nTurn it on: kmplify-node set router=local (this computer) or router=lan \
                     router-allow=192.168.1.0/24 (the network). Add another device with \
                     kmplify-node router pair here and Join with PIN there."
                );
                EXIT_OK
            }
            Some("key") => {
                let key = match auth::load_key(dir) {
                    Some(k) => k,
                    None => {
                        let k = auth::ClusterKey::generate();
                        if let Err(e) = auth::save_key(dir, &k).await {
                            eprintln!("cannot store the cluster key: {e}");
                            return EXIT_UNUSABLE;
                        }
                        k
                    }
                };
                eprintln!(
                    "This is the cluster key of this node (fingerprint {}). Anyone holding it \
                     can read this node's report on an allowlisted address. On another node run \
                     `kmplify-node router join` and paste it there; do not send it by e-mail or chat.",
                    key.fingerprint()
                );
                println!("{}", key.reveal());
                EXIT_OK
            }
            Some("pair") => {
                use router::pairing::{self, PairState};
                let keys = router::FileKeyStore::new(dir);
                let mut host = match pairing::Host::open(dir, &keys, cli.lan, pairing::pair_port())
                {
                    Ok(h) => h,
                    Err(e) => {
                        eprintln!("cannot open pairing: {e}");
                        return EXIT_UNUSABLE;
                    }
                };
                let v = host.view();
                println!("Pair a device: on the other device choose Join with PIN, or run");
                println!(
                    "  kmplify-node router join --pin --at {}",
                    v.addresses.first().cloned().unwrap_or_default()
                );
                println!();
                println!("  PIN          {} {}", &v.pin[..3], &v.pin[3..]);
                println!("  address      {}", v.addresses.join(", "));
                println!("  reachable on {}", v.scope);
                println!(
                    "  fingerprint  {} (the other device must show the same)",
                    v.fingerprint
                );
                println!();
                println!("Valid for two minutes and three wrong PINs. Ctrl-C closes it.");
                let last = loop {
                    tokio::select! {
                        _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
                        _ = tokio::signal::ctrl_c() => {
                            host.close();
                            break PairState::Closed;
                        }
                    }
                    let v = host.view();
                    if v.state != PairState::Waiting {
                        break v.state;
                    }
                };
                let v = host.view();
                match last {
                    PairState::Paired => {
                        println!("paired: {} joined the cluster {}.", v.joined, v.fingerprint);
                        EXIT_OK
                    }
                    other => {
                        println!("pairing {}.", other.label());
                        EXIT_UNUSABLE
                    }
                }
            }
            Some("join") if cli.pin.is_some() => {
                use std::io::BufRead;
                let keys = router::FileKeyStore::new(dir);
                let at = match &cli.at {
                    Some(a) => a.clone(),
                    None => {
                        eprintln!(
                            "where is the device showing the PIN? add --at ADDRESS[:PORT], as it \
                             shows it"
                        );
                        return EXIT_USAGE;
                    }
                };
                let mut pin = cli.pin.clone().unwrap_or_default();
                if pin.is_empty() {
                    eprintln!("Enter the six-digit PIN the other device shows, then Enter:");
                    if std::io::stdin().lock().read_line(&mut pin).is_err() {
                        eprintln!("nothing read");
                        return EXIT_USAGE;
                    }
                }
                let dir = dir.to_path_buf();
                let joined = tokio::task::spawn_blocking(move || {
                    router::pairing::join_blocking(&dir, &keys, &at, &pin)
                })
                .await;
                match joined {
                    Ok(Ok(j)) => {
                        println!(
                            "joined {}'s cluster: fingerprint {}. Check that the other device \
                             shows the same. A running router picks the key up within a second.",
                            j.inviter_name, j.fingerprint
                        );
                        EXIT_OK
                    }
                    Ok(Err(e)) => {
                        eprintln!("not joined: {e}");
                        EXIT_UNUSABLE
                    }
                    Err(_) => EXIT_UNUSABLE,
                }
            }
            Some("join") => {
                use std::io::BufRead;
                eprintln!("Paste the cluster key from `kmplify-node router key` on the other node, then Enter:");
                let mut line = String::new();
                if std::io::stdin().lock().read_line(&mut line).is_err() {
                    eprintln!("nothing read");
                    return EXIT_USAGE;
                }
                let key = match auth::ClusterKey::parse(&line) {
                    Ok(k) => k,
                    Err(e) => {
                        eprintln!("{e}");
                        return EXIT_USAGE;
                    }
                };
                if let Err(e) = auth::save_key(dir, &key).await {
                    eprintln!("cannot store the cluster key: {e}");
                    return EXIT_UNUSABLE;
                }
                println!(
                    "joined: this node now holds the cluster key with fingerprint {}. A running \
                     router picks it up within a second.",
                    key.fingerprint()
                );
                EXIT_OK
            }
            Some("new-key") => {
                let key = auth::ClusterKey::generate();
                if let Err(e) = auth::save_key(dir, &key).await {
                    eprintln!("cannot store the cluster key: {e}");
                    return EXIT_UNUSABLE;
                }
                println!(
                    "new cluster key, fingerprint {}. Every other node must join again \
                     (kmplify-node router key here, router join there).",
                    key.fingerprint()
                );
                EXIT_OK
            }
            Some(other) => {
                eprintln!("unknown router verb {other:?}");
                EXIT_USAGE
            }
        }
    }
    #[cfg(not(feature = "router"))]
    {
        let _ = (dir, cli);
        eprintln!("this build has no LAN router (built without the `router` feature)");
        EXIT_USAGE
    }
}

/// `kmplify-node security check`: run the baseline now and print it. Exit 0
/// when the machine meets it, 1 when it does not.
async fn run_security(json: bool) -> i32 {
    use std::io::IsTerminal;
    let report = kmplify_node::security::check().await;
    let now = kmplify_node::identity::now_s();
    let ok = report.baseline_ok(now);
    if json {
        let mut v = serde_json::to_value(&report).unwrap_or_default();
        v["baseline_ok"] = serde_json::json!(ok);
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
    } else {
        print!(
            "{}",
            kmplify_node::security::render(&report, now, std::io::stdout().is_terminal())
        );
    }
    if ok {
        0
    } else {
        1
    }
}

#[cfg(feature = "tui")]
async fn run_tui(cfg: WorkerConfig, dir: PathBuf, cli: &cli::Cli) -> i32 {
    tui::main(cfg, dir, cli.attach, cli.standalone).await
}

#[cfg(not(feature = "tui"))]
async fn run_tui(_cfg: WorkerConfig, _dir: PathBuf, _cli: &cli::Cli) -> i32 {
    eprintln!(
        "this build has no dashboard (built without the `tui` feature).\n\
         Rebuild with `cargo build --release --features tui`, or use \
         `kmplify-node status` for a one-shot report."
    );
    EXIT_USAGE
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The environment is process-global, so these run under one lock rather
    /// than racing each other through `cargo test`'s thread pool.
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        match LOCK.get_or_init(|| std::sync::Mutex::new(())).lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    fn clear() {
        for k in [
            "PROVIDER_GATEWAY_URL",
            "PROVIDER_COUNTRY",
            "PROVIDER_MAX_CPUS",
            "PROVIDER_SHARE_INFERENCE",
            "PROVIDER_SHARE_CPU",
            "KMPLIFY_SHARE_CPU",
            "PROVIDER_MARKETPLACE",
            "PROVIDER_APPROVAL_MODE",
            "PROVIDER_WORKLOADS",
            "OLLAMA_BASE",
            "KMPLIFY_GPU_BACKEND",
        ] {
            std::env::remove_var(k);
        }
    }

    #[test]
    fn defaults_join_the_public_fabric_and_share_inference() {
        let _g = env_lock();
        clear();
        let mut errs = Vec::new();
        let cfg = resolve_config(&mut errs);
        assert!(errs.is_empty(), "{errs:?}");
        assert_eq!(cfg.gateway_url, PUBLIC_FABRIC_URL);
        assert!(cfg.share_inference);
        assert!(!cfg.share_cpu);
        assert_eq!(cfg.approval_mode, "auto");
        assert!(cfg.workload_templates.is_empty());
    }

    #[test]
    fn a_mistyped_ceiling_is_an_error_not_an_unlimited_node() {
        let _g = env_lock();
        clear();
        std::env::set_var("PROVIDER_MAX_CPUS", "eigth");
        let mut errs = Vec::new();
        let cfg = resolve_config(&mut errs);
        assert_eq!(cfg.max_shared_cpus, None);
        assert!(errs.iter().any(|e| e.contains("PROVIDER_MAX_CPUS")));
        clear();
    }

    #[test]
    fn booleans_mean_what_they_look_like() {
        let _g = env_lock();
        clear();
        // "0" used to mean ON here, because the rule was `!= "false"`.
        std::env::set_var("PROVIDER_SHARE_INFERENCE", "0");
        std::env::set_var("PROVIDER_SHARE_CPU", "yes");
        let mut errs = Vec::new();
        let cfg = resolve_config(&mut errs);
        assert!(errs.is_empty(), "{errs:?}");
        assert!(!cfg.share_inference);
        assert!(cfg.share_cpu);

        std::env::set_var("PROVIDER_SHARE_CPU", "maybe");
        let mut errs = Vec::new();
        resolve_config(&mut errs);
        assert!(errs.iter().any(|e| e.contains("PROVIDER_SHARE_CPU")));
        clear();
    }

    #[test]
    fn the_older_cpu_switch_still_works_but_the_new_one_wins() {
        let _g = env_lock();
        clear();
        std::env::set_var("KMPLIFY_SHARE_CPU", "true");
        let mut errs = Vec::new();
        assert!(resolve_config(&mut errs).share_cpu);
        std::env::set_var("PROVIDER_SHARE_CPU", "false");
        assert!(!resolve_config(&mut errs).share_cpu);
        assert!(errs.is_empty(), "{errs:?}");
        clear();
    }

    #[test]
    fn a_gateway_url_without_a_scheme_is_refused() {
        let _g = env_lock();
        clear();
        std::env::set_var("PROVIDER_GATEWAY_URL", "fabric.kmplify.io");
        let mut errs = Vec::new();
        resolve_config(&mut errs);
        assert!(errs.iter().any(|e| e.contains("http")));
        clear();
    }

    #[test]
    fn trailing_slashes_are_trimmed_from_every_base_url() {
        let _g = env_lock();
        clear();
        std::env::set_var("PROVIDER_GATEWAY_URL", "https://gw.example/");
        std::env::set_var("OLLAMA_BASE", "http://127.0.0.1:11434/");
        let mut errs = Vec::new();
        let cfg = resolve_config(&mut errs);
        assert_eq!(cfg.gateway_url, "https://gw.example");
        assert_eq!(cfg.ollama_base, "http://127.0.0.1:11434");
        clear();
    }

    #[test]
    fn a_country_is_alpha_2_or_nothing() {
        let _g = env_lock();
        clear();
        std::env::set_var("PROVIDER_COUNTRY", "de");
        let mut errs = Vec::new();
        assert_eq!(resolve_config(&mut errs).country, "DE");
        assert!(errs.is_empty());

        std::env::set_var("PROVIDER_COUNTRY", "DEU");
        let mut errs = Vec::new();
        // Left to the gateway this silently became "XX" and the node vanished
        // from every EU-only search.
        assert_eq!(resolve_config(&mut errs).country, "");
        assert!(errs.iter().any(|e| e.contains("alpha-2")));
        clear();
    }

    #[test]
    fn a_mistyped_approval_mode_fails_closed() {
        let _g = env_lock();
        clear();
        std::env::set_var("PROVIDER_APPROVAL_MODE", "Manual");
        let mut errs = Vec::new();
        assert_eq!(resolve_config(&mut errs).approval_mode, "manual");
        assert!(errs.is_empty());

        std::env::set_var("PROVIDER_APPROVAL_MODE", "vet-everyone");
        let mut errs = Vec::new();
        let cfg = resolve_config(&mut errs);
        assert!(!errs.is_empty());
        // Whatever else happens, an unreadable admission policy must not
        // resolve to "admit everyone".
        assert_eq!(cfg.approval_mode, "manual");
        clear();
    }

    #[test]
    fn a_node_that_shares_nothing_is_a_configuration_error() {
        let _g = env_lock();
        clear();
        std::env::set_var("PROVIDER_SHARE_INFERENCE", "false");
        let mut errs = Vec::new();
        let cfg = resolve_config(&mut errs);
        let mut pf = empty_preflight();
        judge(&cfg, &mut pf);
        assert!(pf.errors.iter().any(|e| e.contains("nothing is shared")));
        // …but any single lane, the v3.0 ones included, is a real provider.
        let mut cfg2 = cfg.clone();
        cfg2.functions.enabled = true;
        cfg2.functions.trusted_pubkey = "ab".repeat(32);
        let mut pf2 = empty_preflight();
        judge(&cfg2, &mut pf2);
        assert!(
            !pf2.errors.iter().any(|e| e.contains("nothing is shared")),
            "a functions-only node shares plenty"
        );
        clear();
    }

    #[test]
    fn no_models_stops_setup_only_when_nothing_else_is_shared() {
        let _g = env_lock();
        clear();
        let mut errs = Vec::new();
        let cfg = resolve_config(&mut errs);
        // Inference only, no models: nothing to serve, an error.
        let mut pf = empty_preflight();
        pf.docker = Some("29".into());
        judge(&cfg, &mut pf);
        assert!(pf.errors.iter().any(|e| e.contains("no models at")));
        // Serverless apps too: the node serves those, so a warning that
        // says what still works, and setup continues.
        let mut cfg2 = cfg.clone();
        cfg2.workload_templates = vec!["comfyui".into()];
        let mut pf2 = empty_preflight();
        pf2.docker = Some("29".into());
        judge(&cfg2, &mut pf2);
        assert!(
            !pf2.errors.iter().any(|e| e.contains("models")),
            "{:?}",
            pf2.errors
        );
        let w = pf2
            .warnings
            .iter()
            .find(|w| w.contains("no language models"))
            .expect("a warning");
        assert!(w.contains("serverless apps"), "{w}");
        clear();
    }

    #[test]
    fn sessions_without_docker_stop_a_provisioning_run() {
        let _g = env_lock();
        clear();
        std::env::set_var("PROVIDER_WORKLOADS", "vllm-openai");
        let mut errs = Vec::new();
        let cfg = resolve_config(&mut errs);
        let mut pf = empty_preflight();
        pf.models.push("llama3".into());
        judge(&cfg, &mut pf);
        assert!(pf.errors.iter().any(|e| e.contains("docker")));
        clear();
    }

    #[test]
    fn a_template_this_node_cannot_run_is_a_warning() {
        let _g = env_lock();
        clear();
        std::env::set_var("PROVIDER_WORKLOADS", "vllm-openai,not-a-template");
        let mut errs = Vec::new();
        let cfg = resolve_config(&mut errs);
        let mut pf = empty_preflight();
        pf.docker = Some("27.0".into());
        pf.models.push("llama3".into());
        judge(&cfg, &mut pf);
        // CPU node: the CUDA template cannot be scheduled here, and the typo
        // is unknown to the catalog.
        assert!(pf.warnings.iter().any(|w| w.contains("vllm-openai")));
        assert!(pf.warnings.iter().any(|w| w.contains("not-a-template")));
        clear();
    }

    #[test]
    fn desktop_prefs_are_read_narrowly_and_only_when_enabled() {
        let dir = std::env::temp_dir().join(format!("kmplify-coexist-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("provider_sharing.json");

        // Sharing off: an installed-but-idle desktop is not lending.
        std::fs::write(
            &p,
            r#"{"enabled": false, "engine_base": "http://127.0.0.1:1234"}"#,
        )
        .unwrap();
        assert_eq!(desktop_provider_lends_in(&dir), None);

        // Enabled with no engine choice: the desktop's default Ollama.
        std::fs::write(&p, r#"{"enabled": true}"#).unwrap();
        assert_eq!(
            desktop_provider_lends_in(&dir).as_deref(),
            Some("http://127.0.0.1:11434")
        );

        // Enabled with a chosen engine, trailing slash normalized away.
        std::fs::write(
            &p,
            r#"{"enabled": true, "engine_base": "http://127.0.0.1:1234/"}"#,
        )
        .unwrap();
        assert_eq!(
            desktop_provider_lends_in(&dir).as_deref(),
            Some("http://127.0.0.1:1234")
        );

        // Unreadable JSON and a missing file both answer None, not a panic.
        std::fs::write(&p, "not json").unwrap();
        assert_eq!(desktop_provider_lends_in(&dir), None);
        std::fs::remove_file(&p).unwrap();
        assert_eq!(desktop_provider_lends_in(&dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lending_the_engine_the_desktop_lends_is_a_warning_not_an_error() {
        let _g = env_lock();
        clear();
        let mut errs = Vec::new();
        let cfg = resolve_config(&mut errs);
        let mut pf = empty_preflight();
        pf.models = vec!["m".into()];
        pf.desktop_lends = Some(cfg.ollama_base.trim_end_matches('/').to_string());
        judge(&cfg, &mut pf);
        assert!(
            pf.warnings.iter().any(|w| w.contains("KMPLIFY Desktop")),
            "same engine lent twice must be said out loud: {:?}",
            pf.warnings
        );
        assert!(
            !pf.errors.iter().any(|e| e.contains("KMPLIFY Desktop")),
            "coexistence is supported, never an error"
        );

        // A different engine is full coexistence — nothing to say.
        let mut pf = empty_preflight();
        pf.models = vec!["m".into()];
        pf.desktop_lends = Some("http://127.0.0.1:1234".into());
        judge(&cfg, &mut pf);
        assert!(!pf.warnings.iter().any(|w| w.contains("KMPLIFY Desktop")));
        clear();
    }

    fn empty_preflight() -> Preflight {
        Preflight {
            docker: None,
            nvidia: None,
            rocm: false,
            xpu: false,
            gpus: Vec::new(),
            installed: Backend::Cpu,
            models: Vec::new(),
            engines: HashMap::new(),
            gateway: Ok(405),
            desktop_lends: None,
            overrides: Vec::new(),
            warnings: Vec::new(),
            errors: Vec::new(),
        }
    }

    #[test]
    fn durations_read_like_a_person_wrote_them() {
        assert_eq!(human_duration(Duration::from_secs(9)), "9s");
        assert_eq!(human_duration(Duration::from_secs(605)), "10m 05s");
        assert_eq!(human_duration(Duration::from_secs(7_800)), "2h 10m");
    }
}
