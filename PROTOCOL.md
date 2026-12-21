# KMPLIFY Compute Fabric protocol

The wire contract between a **node** (this repository) and a **gateway**.
Published so a provider can verify what their machine agreed to, and so
anyone can write their own node or their own gateway. The gateway
implementation is not part of this repository; this document is the whole
of what it may ask a node to do.

The fabric connects **provider nodes** (kmplify-desktop installs sharing
their GPU) with **consumers** (rag-system deployments, desktop nodes in
`peer` mode, the portal). Nodes are anonymous and dial OUT — nothing on a
provider machine is ever reachable from the internet.

## Roles

```
Consumer ──HTTP──► Gateway ◄──WebSocket (outbound)── Provider node (worker)
   OpenAI /v1          job queue + registry              local Ollama
```

## Node lifecycle

1. `POST /fabric/register` → `{ "node_id": "...", "token": "..." }`
   Anonymous: no account, no PII. The worker persists the token locally.

   **Identity continuity (v2.3):** a re-registering worker may send
   `{ "previous_node_id": ..., "previous_token": ... }`. If the gateway has
   no record of that node_id (registry lost/reset) it **re-adopts** the old
   id under a fresh token; if the id is known and the token matches, the id
   is kept and the token rotated. Only a known id with a wrong token falls
   through to a brand-new identity (anti-hijack). Invitations are bound to
   the provider's node_id, so continuity is what lets a consumer's stored
   invitation UUID reconnect automatically after the provider or gateway
   comes back. Pre-v2.3 workers send no body — unchanged behaviour.
2. Worker opens `WS /fabric/connect`, first frame:
   `{ "type": "hello", "node_id": ..., "token": ..., "models": ["llama3:8b", ...],
      "gpu": { "backend": "metal|cuda|cpu", "name": "...", "vram_mb": 0 },
      "country": "DE" }`
   Gateway replies `{ "type": "welcome" }` or closes with 4001 (bad auth).

   `country` is an optional ISO-3166-1 alpha-2 code for where the machine
   physically is. Anything absent or malformed is stored as `"XX"`.

   **It is self-reported and the gateway cannot verify it.** It exists so
   consumers can *prefer* EU/EEA capacity (`X-KMPLIFY-Region: eu`), which is a
   data-residency preference — not an attestation, and not on its own a DSGVO
   compliance guarantee. Surfaces that expose it must say so. Requests that
   ask for EU fail closed: `"XX"` is never treated as EU.
   **Accelerators beyond CUDA (v2.8).** `gpu.backend` may now be `cuda`,
   `rocm`, `oneapi` (Intel Level Zero), `metal` or `cpu`, and the hello's
   `workloads` block carries `accelerator` alongside the legacy `cuda`
   boolean. `cuda` stays exactly as narrow as it always was, true only for
   NVIDIA, so a gateway predating this never schedules a CUDA image onto an
   AMD card. A gateway that understands `accelerator` can schedule
   vendor-specific templates by setting `accelerator` on `workload_start`;
   absent that field the older `cuda: true` still means "needs NVIDIA".

   Nodes refuse a session whose required accelerator is not the one they
   offer, and refuse an accelerator name they do not recognise rather than
   treating it as "no requirement". `metal` never hosts sessions: macOS has
   no GPU passthrough into the Docker VM, so an Apple node is an inference
   provider only, and says so instead of accepting work it would silently
   run on CPU.

   **`worker_version` (v2.7).** The build of THIS crate, always, alongside
   `version`. When a host application embeds the worker (the KMPLIFY desktop
   app), `version` reports the host's own release and therefore cannot say
   which worker is inside it: two installs reporting an identical `version`
   may carry different protocol support. `worker_version` answers that
   directly. Sent as its own key rather than folded into `version` because
   gateways truncate that field to 32 characters; gateways that do not know
   the key ignore it.

3. Heartbeat: gateway sends `{"type":"ping"}` every 20s; worker answers
   `{"type":"pong"}`. Two missed pongs → node marked offline, in-flight jobs
   rescheduled to other nodes.

## Data residency (consumer side)

`POST /v1/chat/completions`, `/v1/embeddings` and `/v1/workloads` accept an
optional `X-KMPLIFY-Region: eu` header. When set, the scheduler only considers
nodes that declared an EU/EEA `country`; if none is online it returns 503 with
a message distinguishing "nobody serves this model" from "nobody in the EU
does". A header is used rather than a body field because the request body is
forwarded verbatim to the serving node's Ollama.

`GET /fabric/nodes?eu_only=true` applies the same filter to the dashboard view.

## Jobs

Gateway → worker:
`{ "type": "job", "id": "...", "kind": "chat" | "embeddings", "payload": <verbatim OpenAI request> }`

Worker → gateway (streaming chat):
- `{ "type": "chunk", "id": ..., "data": <OpenAI chunk object> }` (0..n)
- `{ "type": "done",  "id": ..., "data": <final OpenAI response | null> }`
- `{ "type": "error", "id": ..., "message": "..." }`

The worker forwards payloads verbatim to the local Ollama OpenAI endpoint
(`/v1/chat/completions`, `/v1/embeddings`), so any model the node serves
works without fabric-side model knowledge.

## Consumer API

OpenAI-compatible, so every existing client just points its base_url here:
- `POST /v1/chat/completions` (stream and non-stream)
- `POST /v1/embeddings`
- `GET  /v1/models` — union of all online nodes' models
- `GET  /fabric/nodes` — anonymized node list (id prefix, models, GPU class,
  jobs served, reliability) for the portal dashboard

Scheduling: filter online nodes serving the requested model → pick the one
with the fewest active jobs. On node drop mid-job: error to the consumer in
v0 (retry lands in v1 together with result sampling).

Consumer auth: `FABRIC_API_KEY` env — when set, `Authorization: Bearer` is
required; unset = open (local/dev).

### One connection per node_id (v2.4)

`node_id` identifies a MACHINE; a WebSocket identifies a connection. The
gateway keeps exactly one connection per node_id — the newest — because a
worker that drops and redials must be able to take over immediately without
waiting out the ping timeout.

When a new connection displaces an existing one the gateway closes the old
socket with **`4003`** (distinct from `4001` bad credentials and `4002` no
pong). Workers should treat it as a normal disconnect and reconnect with
their usual backoff. Before this, the displaced socket stayed open and
received nothing: its worker went on answering pings, believing it was
sharing, while the scheduler — which only sees the newest connection — never
sent it work.

In-flight jobs are failed per CONNECTION, not per node_id, so a fast
reconnect no longer has its fresh jobs killed by the previous connection's
cleanup.

If the displaced connection was still answering pings, two live processes
hold the same credentials — a cloned VM image, a copied `fabric_node.json`,
or a headless node running beside the desktop app. The gateway cannot
arbitrate (both present valid tokens for one identity), so it logs
`DUPLICATE IDENTITY` naming the node id; give one of them its own identity
by deleting its credential file and letting it re-register.

## Per-model engines — colibri MoE streaming (v2.5)

A worker may run a **second local upstream** next to Ollama: a
[colibri](https://github.com/JustVugg/colibri) `coli serve` gateway
(`COLIBRI_BASE`, optional `COLIBRI_API_KEY`). Colibri executes frontier MoE
models (284B–2.8T parameters) by treating storage, RAM and VRAM as one
placement hierarchy — experts stream from NVMe on demand — so the models a
provider can lend are **no longer bounded by its VRAM**, and a CPU-only
node can serve a 744B model.

Protocol surface (all backward compatible):

- `hello` and the `models` refresh frame may carry
  `"engines": { "<model>": "colibri" }` — ONLY the non-default entries.
  Models absent from the map are served by the node's primary upstream
  exactly as before. Pre-v2.5 gateways ignore the key; pre-v2.5 workers
  never send it.
- Routing happens **on the worker**: jobs whose `model` is tagged go to
  `COLIBRI_BASE`, everything else takes the unchanged primary path. A model
  id served by both upstreams stays on the primary. Colibri is chat-only —
  embeddings jobs for a colibri model fail with a named error instead of a
  forwarded 404.
- `GET /fabric/nodes` exposes each node's `engines` map; `GET /v1/models`
  sets `owned_by: "colibri"` when EVERY online node serving that id serves
  it through colibri (one primary-engine copy makes the pooled answer's
  engine unknowable, so the default label wins).

Scheduling is unchanged — colibri models are matched by name like any
other. The GPU-first preference keeps applying; a colibri-only model is
typically advertised by nodes that all run colibri, so the preference
simply picks the least-loaded of them. Expect colibri answers to trade
latency for size: the point is that a 744B-class model is REACHABLE on
community hardware at all.

## Invitations — the provider→consumer connection contract

A provider can address a **specific** consumer instead of serving the
anonymous pool: it mints a **UUIDv4 invitation ID** and shares it (raw, or as
the returned `invite_url`). The invitation is the contract of that peer GPU
relationship — revocable by the provider at any time, no accounts involved on
either side.

Provider surface (auth: the node's own registration token as bearer):
- `POST   /fabric/invitations {label?}` → `{invitation_id, invite_url, …}`
- `GET    /fabric/invitations` — all minted invitations incl. revoked
- `DELETE /fabric/invitations/{id}` — revoke (kept listed, polls as revoked)
- `PUT    /fabric/invitations/{id} {label?, paused?}` — idempotently
  **re-assert** a mirrored invitation (v2.3). Workers keep a local mirror of
  their minted invitations; after connecting to a gateway that lists *zero*
  invitations for this node (including revoked — i.e. the registry was
  lost), the worker re-asserts each mirrored id so consumers' stored
  invitation UUIDs keep working. Ids are never reassigned across nodes
  (409), and a revoked invitation stays revoked.

Consumer surface:
- Send `X-KMPLIFY-Invitation: <uuid>` on `/v1/chat/completions` /
  `/v1/embeddings` to **pin** the job to the inviting node. The EU filter is
  not applied on pinned jobs — the consumer chose this provider deliberately.
- `GET /v1/invitations/{id}` → `{valid, revoked, provider_online, models,
  country}` — the poll target for "wait until the peer returns".

Pinned-job failures are **structured** (`detail` is an object with a `code`),
because client chat UIs render an interactive recovery dialog from them:
- `403 {code: "invitation_invalid"}` — unknown or revoked contract
- `503 {code: "peer_provider_offline"}` — provider not connected right now
- `503 {code: "peer_model_unavailable", models: […]}` — online, wrong model

## Protocol v2 — serverless container workloads

RunPod-serverless model on community peers: a consumer picks a **template**
(ComfyUI, vLLM, ...), the fabric schedules it onto a capable node, the node
runs the container on its GPU, and the consumer reaches the app through the
gateway — relayed over the node's existing outbound WebSocket, so providers
still never open a port.

Trust model (non-negotiable for community peers):
- **Curated templates only.** Consumers pick a template id and can never
  supply an image; the catalog (`GET /v1/templates`) is the gateway's.
- **Node-side image pinning (v2.6).** The node holds its own
  `template → image repository` table and refuses a `workload_start` whose
  image does not match, before pulling anything. The template id was always
  re-validated against the provider's opt-in list, but the id and the image
  arrive in the same frame, so until v2.6 enabling `ollama` meant accepting
  whatever image the gateway attached to that name. The pin is a repository,
  not a full reference: tags and digests may move (the ComfyUI template was
  repinned cu124 → cu126 in flight) but the publisher cannot change. Template
  ids the node has no pin for are refused rather than waved through.
  Operators running their own gateway add pins explicitly with
  `KMPLIFY_FABRIC_EXTRA_IMAGE_PINS="template=repo,..."`.
  Gateways need no change: the field is still sent and is still authoritative
  for *which* tag, just no longer for *whose* image.
- Containers run with no host mounts, `--cap-drop ALL`,
  `--security-opt no-new-privileges`, private 127.0.0.1-only port binding,
  memory/PID caps, and are destroyed at session end. GPU passthrough
  (`--gpus all`) is the only privilege.
- CUDA templates require an NVIDIA node (Linux/Windows-WSL2 with
  nvidia-container-toolkit). macOS nodes cannot host container workloads at
  all (no GPU passthrough into containers) — they stay inference providers.

### Capability advertising (hello v2, backward compatible)

The worker's `hello` may add:
`"workloads": { "enabled": true, "cuda": true, "templates": ["vllm-openai", ...] }`
Absent = inference-only node (v1 behavior, unchanged).

### Session lifecycle

- Consumer: `POST /v1/workloads {"template": "comfyui"}` →
  `{ "session_id", "url": "<absolute>/w/<session_id>/", "node": "<prefix>" }`
  (503 if no capable node). `GET /v1/workloads/{id}` → state; `DELETE` →
  teardown. The session id is the capability token — treat the URL as
  secret. The `url` is absolute (v2.1): built from `FABRIC_PUBLIC_URL` when
  set, else the request's own base URL — a relative path rendered 404s
  against whatever origin the consumer UI happens to be served from.
- Gateway → node: `{ "type": "workload_start", "session", "template",
  "image", "port", "env": {}, "cuda": bool, "mem_gb"?, "volume"? }`,
  `{ "type": "workload_stop", "session" }`. `mem_gb` caps container memory
  (node clamps 1–64, default 8). `volume` is a NAMED volume mount
  `kmplify-fabric-*:<abs path>`; nodes refuse any other shape so a host
  path can never reach `docker run -v`. Both ignored by pre-v2.1 nodes.
  v2.2 adds `env` (template-defined container env vars — the field was
  always sent, empty, so old gateways and nodes interoperate unchanged)
  and `args`: container CMD arguments a node appends AFTER the image name,
  so they reach the container's entrypoint and can never become host-side
  `docker run` flags. First user: the `vllm-openai-lmcache` template's
  `--kv-transfer-config` (docs/LMCACHE.md). A pre-v2.2 node ignores
  `args`, and that template's entrypoint then exits instead of serving —
  a visible failure, never a silently un-cached session.
- Node → gateway: `{ "type": "workload_status", "session",
  "state": "pulling|starting|running|stopped|error", "message"?,
  "progress"? }`. `progress` (0–100, v2.1) is image-pull progress derived
  from layer completion; the gateway exposes it on `GET /v1/workloads/{id}`
  while state is pulling/starting.
- CUDA sessions (v2.1): after starting the container the node verifies the
  GPU is visible INSIDE it (`docker exec … nvidia-smi -L`) and fails the
  session rather than silently serving CPU inference at minutes per answer.
- Node drop → all its sessions are marked `error` and cleaned up locally
  (`docker rm -f`) when the node comes back or exits.

### HTTP relay

`ANY /w/{session}/{path}` on the gateway is forwarded as
`{ "type": "http", "session", "req_id", "method", "path", "query",
   "headers", "body_b64" }`; the node answers
`{ "type": "http_resp", "req_id", "status", "headers", "body_b64" }` after
proxying to the container's private port.

### Node telemetry on `pong` (v2.2)

A node's `pong` may carry live hardware state, refreshed every ping (~20s):

```json
{ "type": "pong",
  "gpu_used_mb": 9826,
  "loaded_models": [
    {"name": "qwen2.5:7b-instruct", "size_vram_mb": 6683, "expires_in_s": 1450}
  ] }
```

`gpu_used_mb` is `nvidia-smi memory.used`. The gateway computes headroom as
`total - max(session reservations, gpu_used_mb)`: reservations know about
sessions before their models load, telemetry knows about everything else on
the machine that reservations cannot see. Reporting reservations alone made
a card with 8 GB parked look completely free.

`loaded_models` mirrors the host Ollama's `/api/ps`, so both the provider's
own UI and consumers can see WHY a peer's VRAM is spoken for — and that it
will free itself when the keep-alive expires. Both fields are optional;
pre-v2.2 workers simply omit them and the gateway falls back to
reservation-only accounting.

Also v2.2: the gateway measures ping->pong round-trip per node and schedules
**nearest-first** (all session traffic relays through the gateway, so
gateway<->node RTT is the honest latency proxy for any consumer), and a node
that declares no `country` gets one derived from its connecting IP — an
undeclared provider used to be invisible to every EU-only consumer, even one
on the same LAN.

### Reasoning control (`think`, v2.1)

Consumers may send `think: true|false` in a chat body. The gateway is
`extra: allow` and forwards it verbatim, but that alone does nothing:
Ollama's OpenAI-compatible endpoint accepts the field and **ignores** it —
measured against qwen3, a reasoning model still burns the whole budget on
the hidden channel and returns `content: ""` with `finish_reason: length`.

A v2.1 node therefore routes any chat job carrying `think` to Ollama's
**native** `/api/chat`, the only endpoint that honors it, translating the
request (`max_tokens` -> `options.num_predict`; `temperature`/`top_p`/
`seed`/`stop` -> `options`) and translating each NDJSON line back to the
OpenAI chunk shape. `message.thinking` maps to `delta.reasoning`, matching
Ollama's own OpenAI surface — never folded into `content`, never dropped.

Omitting `think` keeps the plain OpenAI-compat path, so non-reasoning
models and pre-v2.1 nodes are unaffected.

Streamed responses (v2.1): when the container answers with
`text/event-stream` (SSE — OpenAI-compatible chat) or
`application/x-ndjson` (Ollama's native API), the node forwards it
incrementally instead of buffering the whole generation:
`{ "type": "http_resp_start", "req_id", "status", "headers" }`, then any
number of `{ "type": "http_resp_chunk", "req_id", "body_b64" }`, then
`{ "type": "http_resp_end", "req_id" }`. The gateway relays them as a
chunked HTTP response with a 300s inter-chunk idle timeout. Non-streaming
responses keep the single buffered `http_resp` frame.

Relayed WebSockets (v2.2): a workload's own socket is now carried too, which
ComfyUI needs to work at all — it fetches its page over HTTP and then drives
everything else on `/ws`: execution progress, queue state, binary preview
frames, and the `executed` event delivering the finished image. Over an
HTTP-only relay the page loaded and then sat inert, indistinguishable from a
wedged GPU.

The consumer opens `ws://<gateway>/w/<session_id>/<path>` — the same path as
the HTTP relay, since an Upgrade request routes to the WebSocket handler and
everything else to the HTTP one. Frames:

| Direction | Frame |
| --- | --- |
| gateway -> node | `{ "type": "ws_open", "session", "ws_id", "path", "query" }` |
| gateway -> node | `{ "type": "ws_send", "ws_id", "data_b64", "binary" }` |
| gateway -> node | `{ "type": "ws_close", "ws_id" }` |
| node -> gateway | `{ "type": "ws_opened", "ws_id" }` |
| node -> gateway | `{ "type": "ws_recv", "ws_id", "data_b64", "binary" }` |
| node -> gateway | `{ "type": "ws_closed", "ws_id" }` |
| node -> gateway | `{ "type": "ws_error", "ws_id", "message" }` |

`binary` is carried explicitly rather than inferred: ComfyUI sends previews
as binary frames, and delivering them as text corrupts every image. The node
dials the container and reports `ws_opened` BEFORE any traffic is piped, so a
container listening on HTTP but not upgrading fails with a clean close rather
than a socket that accepts and stays mute (30s open timeout). A pre-v2.2 node
simply ignores `ws_open`, so the consumer's socket times out and closes — an
older provider degrades to today's behaviour instead of breaking.

## Protocol v3.4 — template model prefetch

A `workload_start` frame may carry a **model manifest**: files this node
downloads into one of the session's named fabric volumes before the container
starts. First user: the ComfyUI templates, whose default Krea-2 Turbo
workflows reference ~19.5 GB of weights the image does not carry — without
the manifest, every cold peer greeted its first consumer with a "4 required
models are missing" dialog.

```json
"models": [
  { "volume": "kmplify-fabric-comfyui-models",
    "path": "diffusion_models/krea2_turbo_int8_convrot.safetensors",
    "url": "https://huggingface.co/Comfy-Org/Krea-2/resolve/main/…",
    "sha256": "8e4eeda7…",
    "bytes": 13492686496 }
]
```

The frame is a request, not an instruction; the node re-validates everything
and refuses the whole manifest on the first violation:

- `volume` must be fabric-namespaced **and** one this very session mounts.
- `path` is relative, traversal-free, `[A-Za-z0-9._/-]` only.
- `url` must be https on an allow-listed host — `huggingface.co` by default,
  extendable with `KMPLIFY_FABRIC_MODEL_HOSTS="host1,host2"`. Redirects from
  an allow-listed host are followed (Hugging Face resolves to its CDN).
- `sha256` and `bytes` are mandatory; after download the node hashes the file
  and **discards it on mismatch**, failing the session — a moved or tampered
  URL cannot poison the provider's volume.
- At most 16 entries, with per-file and whole-manifest size ceilings.

Downloads run in throwaway hardened helper containers (`alpine`, cap-drop,
no-new-privileges, memory/pid caps, argv only — no shell ever sees a
manifest string) mounting only the target volume. Files land under a `.part`
name and are renamed only after the digest verifies, so a presence check can
never mistake a torso for a model; a file already present is skipped, making
the manifest cost each provider its size once per volume, not per session.
Progress rides the existing `pulling` state as byte progress across the whole
manifest. A node predating v3.4 ignores the field: the session starts as
before and the app reports its own missing files.

Still on the optimization path: an optional P2P data channel (WebRTC/QUIC)
for heavy image/video traffic.

## Protocol v3.5 — isolation levels, runtimes, owned-by label

- The hello's `workloads` block carries `runtimes`: the sandbox levels this
  Docker daemon can run a session under. `"container"` (plain docker) is
  always present; `"gvisor"` is added only when `runsc` is registered as a
  Docker runtime on the host (`docker info` `.Runtimes`); `"microvm"` is
  reserved. The gateway only schedules a template whose `isolation` is
  stronger than `container` onto a node that advertised that level.
- `workload_start` may carry `isolation` (`container` | `gvisor` |
  `microvm`; absent = `container`). The node refuses, never downgrades: a
  `gvisor` request without runsc answers `workload_status: error`; an
  unknown name fails closed; `microvm` is refused by this build. A `gvisor`
  session runs with `--runtime runsc` on top of every existing hardening
  flag.
- Every session container carries the Docker label
  `kmplify.fabric.node=<8-char node id>`. On connect, before the hello, the
  node lists containers under its own label and removes any session
  container it does not know (a predecessor of this node that was
  SIGKILLed never reached `cleanup_sessions`). Containers of a sibling
  worker on the same machine carry a different label and are untouched;
  containers from builds predating the label are left alone and remain a
  manual repair.
- Operator facts (peer/managed, operator, region) are set by the gateway's
  deployer through its admin API and are never part of this protocol's
  node-side frames: a node cannot declare itself KMPLIFY-managed.

## Protocol v3.6 — no-egress guard, consumer env, per-consumer volumes

- A `network: none` session used to be unhostable on this node: Docker
  publishes no host port for a container on `--network none`, and none for
  one on an `--internal` network either, so `-p` was silently ignored and
  the session died with "could not resolve the container's host port".
  Now such a session runs on an internal Docker network of its own,
  `<container>-net`, and the node starts a guard, `<container>-guard`
  (`alpine/socat:1.8.0.0`, `--cap-drop ALL`, `no-new-privileges`,
  read-only, 64 MB, a quarter core), on the default bridge that publishes
  the port and forwards it to the session's address on that network. The
  workload keeps no route to the internet or the provider's LAN; the guard
  forwards one listening port back to it and nothing else. Two sessions on
  one machine never share a network. The host port is resolved from the
  guard, the readiness probe and the relay are unchanged, and the guard and
  the network are removed with the session. Guards carry the owned-by label
  and are swept with the session they belong to.
- `workload_start.env` may carry entries the CONSUMER set, already checked
  by the gateway against the template's `consumer_env` allow-list. The node
  applies the same key rule it always did (`env_key_ok`), so the frame
  shape is unchanged.
- Volume names arrive rendered: the gateway replaced `{consumer}` before
  sending. The node's rule is unchanged: fabric-namespaced named volumes
  only.
- Managed-only templates (`n8n`, `jupyter`) are decided on the gateway
  from operator facts; the node's pin table lists their repositories so a
  mis-tagged node still cannot run them under another image.



## Protocol v3.7 — node identity keys

A node carries an Ed25519 **identity key** (`src/identity.rs`), generated
before it first registers and kept as a hex seed in `fabric_node.json` beside
the token. The public half is a `kmpn1…` bech32m address, published in
`identity.json` and printed by `kmplify-node id`. Contract:
`kmplify-infrastructure/docs/IDENTITY_KEYS.md` (KIP-1).

* `POST /fabric/register` carries `{ "pubkey", "gateway", "ts", "sig" }`
  where `sig` is the Ed25519 signature over
  `"KMPLIFY-ID-v1/node-register\n" + {"gateway":…,"pubkey":…,"ts":…}`
  (canonical JSON: sorted keys, no whitespace). `ts` must be within 300 s.
  The response gains `address`. A KNOWN key gets its `node_id` back with a
  fresh token even without `previous_token` — the signature is the proof.
  A known `node_id` presented with a *different* key is never re-adopted.
* The hello frame carries `{ "pubkey", "ts", "sig" }` with `sig` over
  `"KMPLIFY-ID-v1/node-hello\n" + {"node_id":…,"pubkey":…,"ts":…}`. The
  first signed hello under a valid token **binds** the key to the node.
  From then on a hello without a valid signature closes with 4001, exactly
  like a bad token, so the worker re-registers (with its key) instead of
  retrying forever.
* Workers predating v3.7 send none of these fields and keep working
  token-only; on upgrade they add a seed to their credential file and bind
  the key at the next hello. Gateways predating v3.7 ignore the fields.
* The key is not a wallet and never leaves the credential file; the rewards
  boundary in `docs/REWARDS.md` is unchanged. Claiming a node as "mine" is a
  signed statement in the operator's KMPLIFY account, not on the fabric.

## v3.8 — one provider per consumer, many consumers per provider

Three facts the fabric used to get wrong, and the frames that fix them.

**Consumer affinity (gateway).** Inference requests were scheduled one by one
with no memory of who asked; two chats a person sent seconds apart could land
on two different machines. The gateway now remembers, per consumer (the node
token plus `X-KMPLIFY-Consumer`, or the anonymous address label), which
provider the POOL placed them on, and sends their next request there while
that node is online, serves the model, passes the EU filter and still admits
them. The binding lives while jobs run and for `FABRIC_CONSUMER_AFFINITY_S`
(180 s) after the last one ends. Invitations and strict grid selections are
explicit choices and bypass the memory. A bound consumer keeps queuing on its
provider even when that provider is at capacity.

**`X-KMPLIFY-Consumer` on inference.** The consumer-side (kmplify-rag-system)
now sends the person's opaque sub-identity on chat, embeddings, agent and
video-studio calls, the same derivation the DWS proxy uses. Without it every
user of a shared deployment was one consumer to the gateway.

**`inference_slots` (hello, node → gateway).** How many inference jobs the
node takes at once from the pool; omitted = no cap (every pre-v3.8 worker).
The pool stops placing NEW consumers on a node at its cap and answers
`503 {"code": "peer_pool_saturated"}` when every serving node is full.
kmplify-node defaults to 4 per accelerator (Ollama's parallel default before
it queues) and 2 on a CPU-only host; `PROVIDER_MAX_INFERENCE_JOBS` /
`max-inference-jobs` set it. `/fabric/nodes` publishes it.

**`cancel` (gateway → node).** `{"type": "cancel", "id": <job id>}` when the
consumer went away before the node finished (closed the stream, timed out at
the gateway). The gateway releases the node's `active_jobs` slot the moment the
consumer leaves, which it did not before (a closed stream left the count one
too high for the rest of the connection), and the node aborts the upstream
request so nothing generates for nobody. A node predating v3.8 ignores the
frame and finishes the job into the void.

**`gpus` / `gpu_count` (hello, node → gateway).** One entry per lent
accelerator: `{index, name, vram_mb, backend}`, index order. `gpu` stays the
first device, as every older reader expects; an 8-GPU rig used to advertise
itself as its first card. `gpus_used_mb` (pong) carries used MB per device.
`/fabric/nodes` publishes `gpus` (with `free_mb` each), `gpu_count` and
`vram_total_mb`.

**Per-device placement (`workload_start`).** The gateway reserves VRAM per
device and sends `gpu_index`; a node passes `--gpus device=N` to the container
instead of every card (ROCm/oneAPI keep their device nodes). Two half-empty
cards never add up to one. `cpus` (already in the frame) is now reserved
against the operator's `cpu_share.threads` ceiling, so eight sessions on a
24-core box no longer each get the whole ceiling.

**Per-user grid selection (consumer side).** `fabric.preferred_node` was
deployment-wide and written by an endpoint open to every chat user; the
selection now lives in usermanagement `user_settings.fabric_preferred_node`
(migration 041) and rides per request as `X-KMPLIFY-Node`, with the
deployment value as the superuser default, exactly like the invitation.

**Frames are accepted only from the node that owes them (v3.8).** A `chunk`,
`done` or `error` for a job, an `http_resp*` for a relayed request, a `ws_*`
frame for a relayed socket, a `workload_status` for a session and a
`model_fetch_status` for a fetch are matched against the node the gateway
dispatched that work to, and dropped (logged with both ids) when another node
sends them. Ids were the only key before, so a connected provider that learned
or guessed an id could answer, poison or end another consumer's work. Nothing
changes for a correct node.

## Protocol v4 — the transport round

Additive. Every item degrades to the earlier behaviour against a peer that
predates it, so v3.x nodes and gateways keep working.

### Reconnect backoff

Workers redial with exponential backoff and jitter: the step doubles from 1 s
to a 60 s ceiling while dials keep failing, half of each step is fixed and half
is random, and a connection that stayed up for 60 s resets it. An operator's
own reconnect and an identity re-registration dial at once and do not count as
failures. (Before v4: a flat 10 s, which made every node redial in the same
instant after a gateway restart.)

### Sessions survive a lost link

A lost link no longer ends a session.

- **Node.** When the gateway link is LOST, the node keeps its session
  containers for a grace window (`KMPLIFY_SESSION_GRACE_S`, default 180 s,
  capped at 900 s, `0` = tear down at once as before v4). If no gateway
  connection is re-established inside the window, the node removes every
  container on its own clock: nothing keeps running on an owner's hardware
  with no link to stop it by. A stop signal, a clean end and an operator's
  reload still tear down immediately. Pulls in flight at a teardown are
  tombstoned so they cannot launch a container afterwards.
- **Hello.** The node announces what it still runs:
  `"sessions": [{"session": "<id>", "state": "pulling|starting|running"}]`.
  An empty list means "nothing was kept". A pre-v4 node sends no key.
- **Gateway.** Announced sessions it knows and has not ended are kept (and a
  phase that advanced during the gap is picked up). Announced sessions it does
  not know, or has already ended, are answered with `workload_stop`. Sessions
  it holds that the node did not announce are failed, as since v3.
- **One grace, two sides.** The node's default equals the gateway's
  `NODE_RETURN_GRACE_S`. The gateway's grace runs from the moment the NODE
  went away, not from the session's `state_since`.

### Every large response streams

The node forwards a relayed HTTP response with the `http_resp_start` /
`http_resp_chunk` / `http_resp_end` trio (v2.1) unless the body is KNOWN to be
small (`Content-Length` at most 256 KiB), which still travels as one
`http_resp` frame. Before v4 only SSE and NDJSON streamed and everything else
was buffered whole and sent as one frame, so a body past the frame cap could
not be delivered at all. Chunks carry at most 256 KiB of payload. No gateway
change was needed for this: the trio was always content-type agnostic there.

### Credit-based flow control

Negotiated, per stream, in payload bytes (before base64).

- **Hello** carries `"protocol": 4`. **Welcome** carries `"protocol": 4` and
  `"window": <bytes>` (default 4 MiB). A node that sees a window paces; a
  gateway only sends the frames below to a node that announced protocol 4.
- Each response stream (`req_id`) and each relayed socket (`ws_id`) starts
  with one window of credit on the node. Sending a chunk or a `ws_recv`
  spends its payload size; with no credit left the node stops READING the
  container, so a slow consumer slows the container, not the gateway.
- Gateway → node `{"type":"credit","stream":"<req_id|ws_id>","bytes":N}`,
  sent as the consumer actually takes the bytes, batched at half a window.
- Gateway → node `{"type":"stream_cancel","stream":"<id>"}` when a consumer
  leaves mid-stream; the node ends the stream at its next chunk and closes
  the container's connection. A node that gets no credit for 120 s ends the
  stream by itself.
- **The bound behind the credit.** The gateway holds at most two windows per
  stream. A stream that would exceed it (a pre-v4 node, or one ignoring
  credit, feeding a consumer that is not reading) is ended alone; control
  frames (`http_resp_end`, `ws_closed`, `ws_error`) are never refused.
  Inference job queues are bounded by frame count the same way.

### Streamed uploads

Toward a node that announced protocol 4, a relayed request whose body is
larger than 256 KiB, or of unannounced length (`Transfer-Encoding: chunked`),
is not sent as one frame:

- `{"type":"http", ..., "body_stream": true, "body_length": N?}` with no
  `body_b64`. `body_length` is the consumer's `Content-Length` when there was
  one; the node sends it on to the container so the upload stays a plain
  sized body rather than a chunked one.
- `{"type":"http_req_chunk","req_id":...,"body_b64":...}`, 256 KiB of payload
  each except the last.
- `{"type":"http_req_end","req_id":...,"abort":bool}`. With `abort` the node
  fails the request toward the container: half a body must never look like a
  whole one.

Credit runs the other way here. The gateway starts with one window and sends
only while it holds credit; the node grants `{"type":"credit","stream":
"<req_id>","bytes":N}` as the CONTAINER consumes the body, batched at half a
window, so the consumer uploads exactly as fast as the app reads. The node
holds at most two windows per upload and fails one that exceeds it. A
container that answers before its body was fully sent ends the upload at
once (the answer closes the send window); the rest of the body is dropped
and `http_req_end` carries `abort: false`.

The most one request may upload is `FABRIC_RELAY_MAX_UPLOAD_BYTES` (default
1 GiB, `0` = unlimited), refused with `413` from the declared length where
there is one. A pre-v4 node still gets a single frame and therefore the
16 MiB cap, and that cap is now enforced while reading, not after.

### Limits

Backstops against a loop or an abusive client, not quality-of-service tuning.
Each is off at `0`.

- **Per consumer**, inference, embeddings and function invokes:
  `FABRIC_RATE_INFERENCE_PER_MIN` (default 1200), keyed like the
  one-live-session rule (the credential, refined by `X-KMPLIFY-Consumer`).
- **Per session**, the workload relay: `FABRIC_RATE_RELAY_PER_MIN` (default
  6000; one ComfyUI page load is a couple of hundred requests).
- Both are token buckets with a ten second burst and answer `429` with
  `Retry-After` and `{"code":"rate_limited"}`.
- **Per node**, jobs in flight: twice the node's declared threads, between 8
  and 64, or `FABRIC_NODE_MAX_INFLIGHT`. The pool scheduler skips a full node.
  When every provider of a model is full the answer is `429`
  `{"code":"fabric_busy"}`; when the node a consumer is bound to (invitation,
  strict pin) is full it is `429` `{"code":"provider_busy"}`. Neither is
  `503`: the provider is present and healthy, and a client should retry
  rather than fall back or report it offline.

### Binary bulk frames

Control frames stay JSON. The frames that move payload may be sent as
WebSocket BINARY messages instead, with the payload raw behind a fixed header:

```
byte 0       kind    1 http_resp_chunk (node→gw)   2 http_req_chunk (gw→node)
                     3 ws_recv         (node→gw)   4 ws_send        (gw→node)
byte 1       flags   bit 0: the relayed WebSocket message was binary
bytes 2..18  stream id: the 16 raw bytes of the 32 character hex req_id/ws_id
bytes 18..   payload
```

Negotiated in both directions: the hello carries `"binary_frames": true`, and
so does the welcome. Each side sends binary only to a peer that said it reads
it. The JSON forms (`body_b64`, `data_b64`) remain valid and are what every
older pairing keeps using; an id that is not 32 hex characters is sent as
JSON. Credit and the byte bounds count payload bytes identically for both
forms. Unknown kinds and frames shorter than the header are dropped.

## Protocol v4.1 — trust

### Signed node facts and `signedBy` placement

The deployer facts of v3.5 (`operator_class`, `operator`, `region`) may carry
a KIP-1 signature, purpose **`node-facts`**, over

```json
{"node_id": "<full id>", "operator_class": "...", "operator": "...",
 "region": "...", "signer_pubkey": "<hex>", "signed_at": 1800000000}
```

- `PUT /v1/admin/nodes/{node}/facts` accepts `signer_pubkey`, `signed_at` and
  `sig` made OFFLINE by whoever vouches for the facts. A signature that does
  not verify over exactly these facts and the node's FULL id is a `422`; the
  facts are never stored "unsigned instead". Without those fields the gateway
  signs with `FABRIC_FACTS_SIGNING_SEED_HEX` when it has one, and stores the
  facts unsigned otherwise.
- The signature is re-verified against the stored row every time the node
  connects and every time it is listed, so a registry edited behind the API
  reads as unsigned. New facts always replace the old signature in the same
  statement.
- `GET /fabric/nodes` and `GET /v1/admin/nodes` show `facts_signed_by`, the
  signer's `kmp1…` address.
- **`X-KMPLIFY-Facts-Signed-By: <kmp1… | 64 hex>[, …]`** joins the placement
  headers: only nodes whose facts are signed by one of those keys are
  admitted. Anything unparseable is a `400`, never "no filter". This is
  Akash's `signedBy` without a chain; an auditor is one more key.

### Country evidence

`country` stays self-declared. With `FABRIC_COUNTRY_EVIDENCE=true` the gateway
resolves the address a declaring node connects from and records
`country_verified`: `true`, `false`, or `null` when there is nothing to compare
(a private or unresolvable address). A node whose declaration was CONTRADICTED
is not used for EU-only placement (`in_eu` reads false); `null` changes
nothing.

Off by default, and that is a data-protection decision rather than a technical
one: the lookup hands the node's IP address to the GeoIP service behind
`registry.country_from_ip`, today a third party. It is evidence, not
attestation: it says where an address is routed, a VPN exit passes it, and no
copy may call it verification of where a machine is.

### Two-sided work receipts

A v4.1 node with an identity key adds `receipts` to every `pong`: one entry per
session RUNNING on it,

```json
{"session": "<id>", "running_s": 90, "ts": 1800000000, "sig": "<hex>"}
```

signed KIP-1, purpose **`node-receipt`**, over
`{"node_id","pubkey","running_s","session","ts"}`. `running_s` counts whole
seconds since the container became `running` on that node (pull time is not
compute) and is CUMULATIVE: a lost pong costs nothing, the next receipt
supersedes it. The gateway keeps a receipt only if it verifies under the key
bound to that node at hello, is fresh, names a session that node hosts here,
and does not go backwards.

On every attestation tick the receipts of the nodes in the in-flight batch are
filed in `FABRIC_RECEIPTS_DIR/<sequence>.json`, each beside the gateway's own
count and a `disagrees` flag (more than 30 s and 10 % apart).
`GET /v1/admin/receipts/{sequence}` serves the file. Anyone holding it can
verify every line without trusting the gateway.

The attestation batch sent to the rewards service is **unchanged**: its
canonical bytes are a contract with another service. Carrying node signatures
inside it is for that contract's v2.

### The isolation ladder, as it stands

| rung | what runs the session | who offers it |
|---|---|---|
| `container` | Docker, hardened: all capabilities dropped, `no-new-privileges`, read-only rootfs unless the template opts out, per-session network, memory/CPU/pids caps, `nofile` capped at 65536, and no root inside the container for templates that declare `user` | every node |
| `gvisor` | the same, under `runsc` | nodes whose Docker lists `runsc` |
| `microvm` | the same, under Kata Containers: Docker runtimes `kata`, `kata-clh`, `kata-qemu`, `kata-fc`, preferred in that order | nodes with Kata installed; refused everywhere else |

Firecracker (`kata-fc`) has no PCIe and cannot pass a GPU through, by design.
For a GPU session behind a VM boundary the rungs are Kata with Cloud Hypervisor
or QEMU (VFIO); gVisor with `nvproxy` is the lighter option on managed NVIDIA
hosts. An unknown runtime name is never mapped to a rung.

`workload_start` may carry **`user`**: a numeric, non-root `uid[:gid]` the
container runs as. Declared per template (today `echo-test` only, the one
image verified to run that way), signed nowhere yet, and enforced by the node:
a value that is not numeric non-root REFUSES the session rather than running
it as root, because the catalog asked for the opposite. Most of the catalog
cannot take it (CUDA images write under `/root`), which is why it is opt-in.

The guard container's image is pinned by the digest of its multi-platform
index, not by tag.

Not done, and not claimable: a seccomp profile per template family (Docker's
default profile applies), and `userns-remap`, which is a daemon setting for
managed hosts rather than something a node can set per session.

## Protocol v5 — envelope encryption over the relay

The inference lane is implemented (2026-09-19); sealed relay sessions, functions and
vectors are not. [ENVELOPE-ENCRYPTION.md](ENVELOPE-ENCRYPTION.md) is the contract, and
its "As built" section is what the code does. In short: HPKE (RFC 9180, base mode,
`DHKEM(X25519, HKDF-SHA256)` / `HKDF-SHA256` / `AES-256-GCM`, one suite) from the
consumer to the node it chose. The gateway routes on `model` and `stream`, which the
consumer authenticates, and cannot read the rest.

- **Hello** `"envelope": {"suite":1,"enc_pubkey","key_id","pubkey","ts","sig"}`, KIP-1
  purpose `node-encryption-key`, verified against the identity key bound to the node.
  `/fabric/nodes` shows `sealed: true`.
- **`POST /v1/route`** `{"model"}` → `{"node", "envelope"}`, under the same region,
  placement and **invitation** headers the request will carry (an invitation names the
  node, and the answer then carries `"via": "invitation"`);
  **`GET /v1/nodes/{node}/encryption-key`** for a known node. The CONSUMER verifies the
  attestation against a node identity it already holds.
- **Sealed request** to `/v1/chat/completions` or `/v1/embeddings`:
  `{"model","stream","sealed":{"suite","key_id","ts","enc","ct"}}` and nothing else.
  Routed only to the node attesting `key_id`. `ts` is the consumer's clock,
  authenticated; the node opens a request once, and only within 300 s of it, because a
  replayed request would make it seal a second answer under the same key and nonces.
- **Sealed answer**: `data: {"sealed":{"n","k","ct"}}` per chunk and for the result;
  errors carry `sealed` beside a fixed message.
- Errors: `400 sealed_malformed`, `400 sealed_required` (`FABRIC_REQUIRE_SEALED`),
  `409 envelope_key_changed`, `503 sealed_recipient_unavailable`, `503 no_sealed_route`.

The node decrypts. This is not zero knowledge and not confidential computing. The only
sentence it supports is "the relay cannot read it", and only for traffic that is
actually sealed.

### v5.1: suite 2, post-quantum hybrid (X-Wing)

Against "harvest now, decrypt later": a relay that records suite 1 requests today could
open them once X25519 falls to a quantum computer. Suite 2 is the same envelope with the
KEM swapped for **X-Wing** (draft-connolly-cfrg-xwing-kem-11: X25519 + ML-KEM-768,
FIPS 203, combined with SHA3-256; HPKE KEM id `0x647a`), so a request stays sealed while
EITHER of the two holds.

- **HPKE** base mode, suite id `HPKE || 0x647a || 0x0001 || 0x0002` (X-Wing,
  HKDF-SHA256, AES-256-GCM). `enc` is the 1120 byte X-Wing ciphertext, the public key
  1216 bytes. `info` = `KMPLIFY-ENV-v2|<node identity pubkey>|<key_id>|<lane>`, the
  answer key `Export("KMPLIFY-ENV-v2 response", 32)`. `aad`, the answer chunks, `ts`
  and the replay rule are suite 1's.
- **Hello** `"envelope_pq": {"suite":2,"enc_pubkey","key_id","pubkey","ts","sig"}`
  BESIDE the unchanged `envelope`: same KIP-1 purpose `node-encryption-key`, `"suite":2`
  inside the signed canonical JSON (keys sorted), `key_id` = first 8 bytes of
  SHA-256 over the 1216 byte key, hex. An older gateway ignores the key and keeps
  routing suite 1.
- **Sealed request** `"sealed": {"suite": 2, "key_id": <the envelope_pq key id>, ...}`.
  A node without a suite 2 key answers `envelope_unsupported`; a stale key id
  `envelope_key_changed`, exactly as for suite 1.
- **Consumers** seal with suite 2 whenever the node offers it and its attestation
  verifies against the node identity they hold, and fall back to suite 1 only when it is
  not offered. A consumer that must not fall back refuses instead (the reference client's
  `pq="required"`): a relay that strips `envelope_pq` is otherwise a downgrade.
- **Keys** `envelope_key.json` holds `seed` (suite 1) and `seed_pq` (suite 2, the 32 byte
  X-Wing seed). A file from before v5.1 gains `seed_pq` and keeps `seed`.
- What stays classical: the identity key and the attestation signature (Ed25519).

## Protocol v5.5: trusted node baseline and operator session

### `security`: the node's own baseline check

The node checks its own security settings at start and every 3 hours
(`src/security/`) and sends the result in the hello and in every pong:

```json
"security": {
  "os": "linux", "disk_encrypted": true, "patch_age_days": 12,
  "pending_security_updates": 0, "firewall_on": true, "screen_lock": null, "ssh_password_auth": false,
  "ssh_root_login": false, "checked_at": 1763856000, "checker_version": "2",
  "hints": [], "sig": "<hex>"
}
```

- `sig`: KIP-1, purpose **`node-security`**, by the node's identity key, over the
  canonical JSON (sorted keys, no whitespace) of the ten facts plus `node_id` and
  `pubkey`:
  `{"checked_at","checker_version","disk_encrypted","firewall_on","node_id","os","patch_age_days","pending_security_updates","pubkey","screen_lock","ssh_password_auth","ssh_root_login"}`.
- `pending_security_updates` (checker version 2): security updates offered for this
  machine and not installed; `0` is fully up to date, `null` unknown. The update check
  passes with `0`, or with `patch_age_days` at most 30. Read without elevation from
  what is already on the machine or one vendor query: Windows Update search
  (`IsInstalled=0 and IsHidden=0`, "Security Updates" classification), `softwareupdate -l`
  (recommended macOS and security entries, 30 s), `apt-get -s dist-upgrade` lines from a
  `-security` pocket and `dnf -C updateinfo list --security --available`, each only when
  the package metadata is at most 7 days old. pacman cannot tell security updates apart:
  `null`.
  Null when the node has no identity key; the gateway reads that as unsigned.
- `hints`: plain-language reasons a value is null (for example "needs administrator
  rights"). Advisory, NOT signed, never used for a decision.
- A value the node could not read is `null`, never a guess. `screen_lock` is null on
  a headless machine, the two `ssh_*` facts are null when no sshd runs. The gateway's
  rule fails closed on a required null.
- A hello sent before the first check has finished leaves the key out (it does not
  send `null`, which would withdraw the block the gateway kept); the next pong carries
  it. A pong without the key keeps the last block.
- The node never sends a trust level. The gateway computes it.

### `operator_session`: who is signed in on this node

Present only when an embedder (the desktop app) has a signed-in KMPLIFY session and
reported it with `operator_session::set`, and the node has an identity key:

```json
"operator_session": {"session_id": "<public id>", "expires_at": 1763900000,
                     "ts": 1763856000, "sig": "<hex>"}
```

- `sig`: KIP-1, purpose **`node-operator-session`**, over
  `{"expires_at","node_id","pubkey","session_id","ts"}`. `ts` is fresh on every pong,
  so the signature also says the node is live with that session now.
- `session_id` is the session's PUBLIC id (8 to 64 characters of `A-Za-z0-9_-`),
  never its token; the node refuses anything token-shaped. No account id, name or
  e-mail address is ever sent. Logout clears it; an expired session is not sent.
- What the session means (whose it is, its role, whether it is still valid) is for
  the service that issued it to decide. The headless binary has no login and never
  sends one.

## Link codes: proof of running a node (KIP-1 `node-link`)

A provider links a machine to their KMPLIFY account so the marketplace can show
their @alias on its card. The node id is public (the gateway publishes all 32
characters), so knowing it proves nothing. A **link code** proves possession of
the node's identity key, which the gateway bound to the node id at the first
signed hello (v3.7).

```text
kmplink1.<base64url(payload)>.<base64url(signature)>      (no padding)
```

`payload` is canonical JSON (sorted keys, no whitespace, ASCII only):

| key | value |
|---|---|
| `exp` | unix seconds after which the code is refused; `exp - iat` is at most 900 |
| `iat` | unix seconds the code was made |
| `jti` | 32 random hex characters; a verifier accepts a code once |
| `node_id` | the public node id, 32 lowercase hex characters |
| `nonce` | optional: a challenge the account service handed out, binding the code to that account (`--nonce`) |
| `pubkey` | the node's Ed25519 identity key, 64 lowercase hex |
| `purpose` | `"link"` |
| `v` | `1` |

The signature is Ed25519 over `"KMPLIFY-ID-v1/node-link\n" + payload`. The
purpose is this statement's alone: a hello, register, receipt, security or
encryption-key signature never verifies as a link code, and a link code is good
for nothing else. It carries no personal data.

A verifier (the account service) checks, in this order: the form and canonical
spelling, the signature under `pubkey`, the times (300 s clock skew either
way), that `jti` was not used before, the nonce when present, and finally asks
the gateway whether `pubkey` is the key bound to `node_id`:

```text
POST /v1/nodes/key-check   Authorization: Bearer <FABRIC_API_KEY or FABRIC_ADMIN_KEY>
{"node": "<32 hex>", "pubkey": "<64 hex>"}   ->   {"bound": true | false}
```

The answer is yes or no for a pair the caller already holds: the gateway never
hands out a node's key or address. A node token does not open it.

**Binding.** A code with a `nonce` links only the account that asked for that
challenge (`POST /provider-nodes/link-challenge`, one use, 10 minutes); the
account service refuses another account's nonce. KMPLIFY Desktop always fetches
the challenge for the signed-in account, so every code it shows is bound. A code
without a nonce (the CLI and the dashboards unless a challenge is given) can be
redeemed by whoever has it within its lifetime; the views say so.

Made by `kmplify-node link-code [--nonce X] [--json]`, the dashboard's Earnings
tab ("Make a link code", `POST /api/link-code`), the terminal view (key `L`),
and by embedders through `kmplify_node::link::for_credentials` (part of the
`provider-core` surface). Each reads the credential file and nothing else.

## Reference: every key of `hello` and `pong`

What this crate sends, key by key, for the headless binary and for every
application that embeds the crate as a library (the KMPLIFY desktop app since
it runs this worker, so both send exactly this). `tests/protocol_golden.rs`
connects the real worker to a local gateway and fails when a frame carries a
key this table does not list, or misses one it lists as always sent: a new
field lands here in the same change, or the build fails.

Gateways ignore keys they do not know, so every key below beyond `type`,
`node_id` and `token` is optional for a gateway to understand. An empty
"Since" is a key that predates the versioned sections of this document or
was added without a protocol bump.

### `hello` (protocol 4)

| Key | Sent | Since | What |
|---|---|---|---|
| `type` | always | v1 | `"hello"` |
| `node_id` | always | v1 | The node's anonymous id from `POST /fabric/register` |
| `token` | always | v1 | Its token |
| `pubkey` | always (null without an identity key) | v3.7 | Ed25519 identity public key, hex |
| `ts` | always (null without an identity key) | v3.7 | Unix seconds the signature was made |
| `sig` | always (null without an identity key) | v3.7 | Signature over `node-hello` (see v3.7) |
| `models` | always | v1 | Models lent, `[]` when inference sharing is off or paused |
| `engines` | always | v2.5 | Per-model upstream overrides, `{model: "colibri"}` |
| `contexts` | always | | Served context window per model where the engine says (vLLM `max_model_len`), `{}` otherwise |
| `gpu` | always | v1, v2.8 | `backend`, `name`, `vram_mb` of the first accelerator |
| `gpus` | always | v3.8 | Every accelerator |
| `gpu_count` | always | v3.8 | How many |
| `inference_slots` | always | v3.8 | Parallel inference jobs this node accepts |
| `workloads` | always | v2 | Container session capability (templates, accelerator, runtimes, disk, images) |
| `version` | always | | The build, or the embedding application's own release |
| `worker_version` | always | v2.7 | The build of this crate |
| `protocol` | always | v4 | Node-link level, `4` |
| `envelope` | always (null without an identity key) | v5 | Encryption key attested by the identity key |
| `envelope_pq` | always (null without an identity key or a stored second key) | v5.1 | Post-quantum hybrid (X-Wing) encryption key, suite 2, attested by the identity key |
| `catalog_version` | always | | Highest signed workload catalog held, `0` when none is trusted |
| `binary_frames` | always | v4 | Bulk frames may arrive as binary messages |
| `os` | always | | `macos`, `linux`, `windows` (from the compiler) |
| `arch` | always | | `aarch64`, `x86_64` (from the compiler) |
| `country` | always | v1 | ISO alpha-2, `""` when undeclared |
| `approval` | always | v2.4 | `auto` or `manual` consumer admission |
| `functions` | always (null when not offered) | v3.0 | Functions lane capability |
| `vectors` | always (null when not offered) | v3.0 | Vector lane capability |
| `collections` | always | v3.0 | Vector collections stored here |
| `sessions` | always | v4 | Sessions still running from before this connection |
| `cpu` | always | v2.4 | CPU model, cores, threads, total RAM |
| `marketplace` | always | v5.1 | `true` only when the operator listed the node |
| `document_terms` | always (null without an acceptance) | v5.3 | Provider terms version and time accepted |
| `operator_session` | always (null when nobody is signed in) | v5.5 | Signed public session id and expiry |
| `cpu_share` | always (null when CPU lending is off) | v2.3 | Threads and RAM lent |
| `security` | once the first check finished | v5.5 | Signed trusted node baseline |

### `pong` (protocol 4)

| Key | Sent | Since | What |
|---|---|---|---|
| `type` | always | v1 | `"pong"` |
| `loaded_models` | always, `[]` included | v2.2 | Models resident in the engine |
| `gpu_used_mb` | when measurable | v2.2 | Accelerator memory in use |
| `gpus_used_mb` | when measurable | v3.8 | The same per accelerator |
| `vectors_used_mb` | when the vector lane is on | v3.0 | Storage held by collections |
| `receipts` | while sessions run | v4.1 | Signed cumulative work receipts |
| `security` | once the first check finished | v5.5 | Signed trusted node baseline |
| `operator_session` | while an operator is signed in | v5.5 | Signed public session id and expiry |
| `cpu_percent` | once the CPU sampler ran | v2.4 | Live CPU load |
| `ram_used_mb` | when RAM is known | v2.4 | Live RAM in use |

## Credits: what a node earned (read-only)

Optional, and outside the node link: one HTTP read with the node token. A
gateway without the credit system answers 404 or `{"enabled": false}` and the
node shows nothing (`src/credits.rs`, `docs/CREDITS.md`).

```
GET /fabric/credits/node
Authorization: Bearer <node token>
```

```
200 {"enabled": true,
     "linked": true,
     "gpu_class": "s"|"m"|"l"|"xl"|null,
     "vram_gb": 24,
     "credits_per_minute": <int>,
     "platform_fee_percent": <number>,
     "earned_this_month": <int>,
     "earned_total": <int>,
     "held": <int>,
     "history": [{"at": "<RFC 3339>", "kind": "earning", "credits": <int>,
                  "session_id": "...", "gpu_class": "m", "seconds": <int>,
                  "fee_credits": <int>}]}
```

- `linked`: the node is claimed by a KMPLIFY account (the signed
  node-ownership statement of v3.7). `held`: credits waiting for an unlinked
  node; they move to the account when it is claimed.
- `gpu_class` and `vram_gb`: how the gateway classed the `gpu.vram_mb` of the
  node's hello. `credits_per_minute` is what a renter is charged on that
  class; `platform_fee_percent` is the share the platform keeps. Both come
  from the gateway's configuration and the node repeats them, nothing more.
- `earned_*` and `history[].credits` are whole credits after the fee, for
  THIS node only. `history` is newest first and may be short or absent.
- The answer never carries an account id, a name, an e-mail address or the
  account's balance.
- Every field but `enabled` is optional; unknown fields are ignored. `401` is
  a rejected token, as on every other call with it.

Credits are a prepaid balance for KMPLIFY services. The node cannot spend,
move or pay them out, and nothing in scheduling or admission reads them.

## LAN router: protocol v1 and v2 (node to node, not the gateway)

The LAN router (docs/ROUTER.md) is separate from the gateway protocol above.
v2 (2026-11-23) is **additive**; v1 stays served:

| | v1 | v2 |
|---|---|---|
| mDNS TXT | `v=1`, `kf` | `v=2`, `kf` |
| Node-info `:14418` | signed plain HTTP (`x-kmplify-router-auth: v1.…`, `x-kmplify-router-sig`) | the same request and answer inside TLS 1.3 with client certificates bound to the cluster key |
| Joining a cluster | type the 64-hex key (`router join`) | PIN pairing on `:14419` (`/v2/pair/start`, `/v2/pair/finish`), SPAKE2 + HKDF + AES-256-GCM |
| `router.json` | `schema: 1` | `schema: 2`: `cert_fingerprint`; peers `proto`, `secure` |

The node-info port tells the two apart by the first byte (0x16 = TLS
handshake). A v2 node asks a `v=2` peer over TLS only. Key format and
fingerprint are unchanged, so v1 and v2 nodes with the same key form one
cluster. Wire details: docs/ROUTER.md, "Pairing" and "Mutual TLS".

### Remote settings (v2 only, 2026-11-24)

One request changes something: `PUT /v2/node-settings` on the node-info
port. It is answered **only inside the v2 mutual TLS session**; the same
request in plain v1 is refused (`403 tls_required`) even with a valid
signature. Details: docs/ROUTER.md, "Remote settings".

| | |
|---|---|
| Header | `x-kmplify-router-auth: v2.<unix ms>.<nonce>.<sig>`, `sig` = HMAC-SHA256(cluster key, `kmplify-router-v1\nreq-body\nPUT\n/v2/node-settings\n<ms>\n<nonce>\n<sha256 hex of the body>`); 30 s window, nonce once |
| Body | JSON object with any of `name`, `paused`, `marketplace`, `max_cpus`, `max_vram_mb`, `max_ram_mb`, `max_disk_gb`, and an optional `request_id` (up to 64 of `A-Z a-z 0-9 - _ .`) |
| Answer | signed as every answer (`x-kmplify-router-sig`); `200 {ok, applied}`, `400 {error: field_not_allowed / invalid_value / nothing_to_change / invalid_body, field}`, `403 {error: remote_settings_off / tls_required}`, `409/500 {error: apply_failed, applied}`, `401` for anything unsigned |
| Never settable | the router mode, the allowlist, the cluster key, credentials, engine and gateway addresses, `router-remote-settings` itself; a ceiling cannot be cleared |
| Opt-in | `router-remote-settings` (`KMPLIFY_ROUTER_REMOTE_SETTINGS`), off by default, changed only on the machine |

The node report (`GET /v1/node-info`) gains `remote_settings`,
`marketplace`, `max_cpus`, `max_vram_mb`, `max_ram_mb` and `max_disk_gb`
(additive; absent from older nodes, read as off / none).
