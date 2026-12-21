//! Envelope encryption: a consumer seals its request to THIS node, and the
//! relay in between carries bytes it cannot read (protocol v5).
//!
//! The gateway used to see every prompt and every answer in the clear. That
//! makes its operator a processor of all of it, and a compromise of the
//! gateway a compromise of everything in flight. With the envelope the
//! gateway still routes, schedules and meters, on metadata alone.
//!
//! What this is NOT: the node decrypts. Whoever operates this machine can
//! read what it processes. This is not confidential computing and not zero
//! knowledge, and nothing may say so. The honest sentence is: *the relay
//! cannot read it.*
//!
//! The construction is HPKE (RFC 9180), base mode, ONE suite:
//! `DHKEM(X25519, HKDF-SHA256)`, `HKDF-SHA256`, `AES-256-GCM`. One suite and no
//! negotiation on purpose: a suite list is an attack surface, and the fabric
//! controls both ends. AES-256-GCM rather than the ChaCha20-Poly1305 the design
//! document first named, because WebCrypto has AES-GCM and X25519 natively and
//! has no ChaCha20: choosing it keeps the browser client free of WASM crypto
//! AND keeps the suite table at one row. The suite id travels on the wire so
//! this can change with a protocol version.
//!
//! - The node holds an X25519 key that is NOT its identity key. Signing and
//!   key agreement under one key is how a flaw in one becomes a break of the
//!   other, and KIP-1 promises the identity key only ever signs statements.
//! - The identity key ATTESTS the encryption key (KIP-1 purpose
//!   `node-encryption-key`). The consumer verifies that attestation itself,
//!   against a node identity it pinned. A consumer that takes the encryption
//!   key on the gateway's word has encrypted to whoever the gateway says.
//! - `info` binds a context to this node's identity, this key and the lane, so
//!   a context opened for inference cannot be replayed anywhere else. `aad`
//!   is the request's clear routing metadata, so the gateway cannot move a
//!   ciphertext under a different model.
//! - Answers go back under a key both sides derive from the context
//!   (`Export`), AES-256-GCM with a counter nonce, one per chunk. Streaming
//!   needs no second handshake, and a dropped, reordered or re-labelled chunk
//!   fails authentication instead of corrupting silently.
//!
//! No forward secrecy against a compromise of this key: HPKE base mode has
//! none. Whoever gets the secret reads every recorded conversation sealed to
//! it. Rotation (delete the key file, the node makes a new one and attests
//! it) bounds that window, and saying so is part of the design.
//!
//! ## Suite 2: hybrid post-quantum (X-Wing), protocol v5.1
//!
//! Suite 1 falls to "harvest now, decrypt later": a relay that records sealed
//! requests today can open them once X25519 can be broken by a quantum
//! computer. Suite 2 is the same envelope with the KEM swapped for **X-Wing**
//! (draft-connolly-cfrg-xwing-kem-11; X25519 + ML-KEM-768 (FIPS 203), shared
//! secrets combined with SHA3-256, HPKE KEM id `0x647a`): it stays sealed as
//! long as EITHER X25519 or ML-KEM-768 holds.
//!
//! - HPKE base mode as above, suite id `HPKE || 0x647a || 0x0001 || 0x0002`
//!   (X-Wing, HKDF-SHA256, AES-256-GCM). The `hpke` crate has no X-Wing, so
//!   the RFC 9180 key schedule for this suite is written out here (about forty
//!   lines, [`HpkeSchedule`]), and checked against the `hpke` crate on suite 1
//!   (same schedule, the DHKEM shared secret) and against the Python client.
//! - X-Wing is checked against the draft's test vectors. ML-KEM-768 is
//!   `libcrux-ml-kem` (formally verified); the Python client uses pyca
//!   `cryptography` (OpenSSL / AWS-LC); both agree with the vectors.
//! - A SECOND key: a 32 byte X-Wing seed beside the suite 1 seed
//!   (`seed_pq` in `envelope_key.json`), its own `key_id`, its own attestation
//!   under the same KIP-1 purpose `node-encryption-key` with `"suite":2` in the
//!   signed payload. The hello carries it as `envelope_pq` NEXT TO the
//!   unchanged `envelope`, so an older gateway or consumer keeps using suite 1
//!   and nothing breaks; a newer consumer seals with suite 2 when it is
//!   offered and verifies.
//! - `info` is `KMPLIFY-ENV-v2|<node identity pubkey>|<key_id>|<lane>` and the
//!   answer key is exported under `KMPLIFY-ENV-v2 response`; `aad`, the answer
//!   chunks and the replay rule are exactly suite 1's.
//! - What it does NOT change: the identity key and the attestation signature
//!   are Ed25519. A forged attestation needs a quantum computer at the time a
//!   consumer verifies it, not years later; that is a separate migration.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use hpke::aead::AesGcm256;
use hpke::kdf::HkdfSha256;
use hpke::kem::X25519HkdfSha256;
use hpke::{Deserializable, Kem as KemTrait, OpModeR, Serializable};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

type Kem = X25519HkdfSha256;

/// Suite 1: `DHKEM(X25519, HKDF-SHA256)`, `HKDF-SHA256`, `AES-256-GCM`. See
/// the module comment for why each suite is exactly one row.
pub const SUITE: u64 = 1;
/// Suite 2: `X-Wing` (X25519 + ML-KEM-768), `HKDF-SHA256`, `AES-256-GCM`.
pub const SUITE_HYBRID: u64 = 2;
/// KIP-1 purpose under which the identity key attests the encryption key.
pub const PURPOSE_NODE_ENCRYPTION_KEY: &str = "node-encryption-key";
/// Lane label bound into `info` for chat and embeddings jobs.
pub const LANE_INFERENCE: &str = "inference";

const INFO_PREFIX: &str = "KMPLIFY-ENV-v1";
const RESPONSE_EXPORT_LABEL: &[u8] = b"KMPLIFY-ENV-v1 response";
const INFO_PREFIX_HYBRID: &str = "KMPLIFY-ENV-v2";
const RESPONSE_EXPORT_LABEL_HYBRID: &[u8] = b"KMPLIFY-ENV-v2 response";

/// This node's encryption key pair, derived from a 32 byte seed.
pub struct EnvelopeKey {
    seed: [u8; 32],
    secret: <Kem as KemTrait>::PrivateKey,
    public: <Kem as KemTrait>::PublicKey,
}

impl EnvelopeKey {
    /// Deterministic from the seed (RFC 9180 `DeriveKeyPair`), so the file on
    /// disk holds 32 bytes and nothing format-specific.
    pub fn from_seed(seed: [u8; 32]) -> Self {
        let (secret, public) = Kem::derive_keypair(&seed);
        Self {
            seed,
            secret,
            public,
        }
    }

    pub fn from_seed_hex(seed_hex: &str) -> Option<Self> {
        let seed: [u8; 32] = crate::functions::hex_decode(seed_hex.trim())?
            .try_into()
            .ok()?;
        Some(Self::from_seed(seed))
    }

    pub fn generate() -> Self {
        use rand_core::RngCore;
        let mut seed = [0u8; 32];
        rand_core::OsRng.fill_bytes(&mut seed);
        Self::from_seed(seed)
    }

    pub fn seed_hex(&self) -> String {
        crate::identity::hex_encode(&self.seed)
    }

    pub fn public_hex(&self) -> String {
        crate::identity::hex_encode(&self.public.to_bytes())
    }

    /// First 8 bytes of SHA-256 of the public key, hex. Lets a consumer and
    /// the gateway say WHICH key a request was sealed to, so a rotation
    /// produces a clear "key changed" instead of an opaque decrypt failure.
    pub fn key_id(&self) -> String {
        crate::identity::hex_encode(&Sha256::digest(self.public.to_bytes())[..8])
    }

    /// The `envelope` block of a hello: the public key and the identity
    /// key's signature over it.
    pub fn attestation(&self, identity: &crate::identity::NodeKey, ts: u64) -> Value {
        let enc_pubkey = self.public_hex();
        let key_id = self.key_id();
        let sig = identity.sign(
            PURPOSE_NODE_ENCRYPTION_KEY,
            &canonical_attestation(&enc_pubkey, &key_id, &identity.public_hex(), ts),
        );
        json!({
            "suite": SUITE, "enc_pubkey": enc_pubkey, "key_id": key_id,
            "pubkey": identity.public_hex(), "ts": ts, "sig": sig,
        })
    }

    /// Open a sealed request and get the means to seal its answer.
    ///
    /// Every failure is the same error on purpose: telling a caller WHY a
    /// ciphertext did not open (wrong key, wrong aad, wrong lane) is an
    /// oracle, and none of them is something the caller can fix by retrying.
    pub fn open(
        &self,
        node_pubkey_hex: &str,
        lane: &str,
        enc: &[u8],
        ciphertext: &[u8],
        aad: &[u8],
    ) -> Result<(Vec<u8>, ResponseSealer), OpenError> {
        let encapped = <Kem as KemTrait>::EncappedKey::from_bytes(enc).map_err(|_| OpenError)?;
        let mut ctx = hpke::setup_receiver::<AesGcm256, HkdfSha256, Kem>(
            &OpModeR::Base,
            &self.secret,
            &encapped,
            &info(node_pubkey_hex, &self.key_id(), lane),
        )
        .map_err(|_| OpenError)?;
        let plaintext = ctx.open(ciphertext, aad).map_err(|_| OpenError)?;
        let mut key = [0u8; 32];
        ctx.export(RESPONSE_EXPORT_LABEL, &mut key)
            .map_err(|_| OpenError)?;
        Ok((plaintext, ResponseSealer { key, next: 0 }))
    }
}

/// A sealed request did not open. Deliberately carries no reason.
#[derive(Debug, PartialEq, Eq)]
pub struct OpenError;

/// What binds an HPKE context to one node, one key and one lane.
pub fn info(node_pubkey_hex: &str, key_id: &str, lane: &str) -> Vec<u8> {
    format!("{INFO_PREFIX}|{node_pubkey_hex}|{key_id}|{lane}").into_bytes()
}

/// [`info`] for suite 2: its own prefix, so a context can never be confused
/// across suites even beside the suite id the key schedule already binds.
pub fn info_hybrid(node_pubkey_hex: &str, key_id: &str, lane: &str) -> Vec<u8> {
    format!("{INFO_PREFIX_HYBRID}|{node_pubkey_hex}|{key_id}|{lane}").into_bytes()
}

/// Canonical JSON of the attestation payload: keys sorted, no whitespace.
/// No node id in it: consumers only ever see a node's id PREFIX, and an
/// attestation they cannot rebuild is one they cannot verify.
pub fn canonical_attestation(enc_pubkey: &str, key_id: &str, pubkey: &str, ts: u64) -> Vec<u8> {
    canonical_attestation_suite(enc_pubkey, key_id, pubkey, SUITE, ts)
}

/// [`canonical_attestation`] for a given suite. The suite is inside the
/// signed bytes, so a suite 1 attestation can never be passed off as a
/// suite 2 one or the other way round.
pub fn canonical_attestation_suite(
    enc_pubkey: &str,
    key_id: &str,
    pubkey: &str,
    suite: u64,
    ts: u64,
) -> Vec<u8> {
    format!(
        "{{\"enc_pubkey\":{},\"key_id\":{},\"pubkey\":{},\"suite\":{},\"ts\":{}}}",
        json!(enc_pubkey),
        json!(key_id),
        json!(pubkey),
        suite,
        ts
    )
    .into_bytes()
}

// ----- suite 2: X-Wing and the RFC 9180 key schedule ------------------------

/// X-Wing's combiner label, ASCII `\./` then `/^\`, hex 5c2e2f2f5e5c (draft section 5.3).
const XWING_LABEL: &[u8; 6] = &[0x5c, 0x2e, 0x2f, 0x2f, 0x5e, 0x5c];
/// HPKE KEM id of X-Wing (draft section 5.6, IANA HPKE KEM registry).
const KEM_ID_XWING: u16 = 0x647a;
const KDF_ID_HKDF_SHA256: u16 = 0x0001;
const AEAD_ID_AES_256_GCM: u16 = 0x0002;
/// X-Wing sizes: encapsulation key, ciphertext (= HPKE `enc`).
pub const XWING_PK_LEN: usize = 1216;
pub const XWING_CT_LEN: usize = 1120;
const MLKEM768_PK_LEN: usize = 1184;
const MLKEM768_CT_LEN: usize = 1088;

fn hpke_suite_id(kem: u16) -> Vec<u8> {
    let mut id = b"HPKE".to_vec();
    id.extend_from_slice(&kem.to_be_bytes());
    id.extend_from_slice(&KDF_ID_HKDF_SHA256.to_be_bytes());
    id.extend_from_slice(&AEAD_ID_AES_256_GCM.to_be_bytes());
    id
}

/// RFC 9180 section 4 `LabeledExtract`.
fn labeled_extract(salt: &[u8], suite_id: &[u8], label: &[u8], ikm: &[u8]) -> [u8; 32] {
    let mut input = b"HPKE-v1".to_vec();
    input.extend_from_slice(suite_id);
    input.extend_from_slice(label);
    input.extend_from_slice(ikm);
    // An empty salt is HMAC with a zero key, as RFC 5869 says.
    let (prk, _) = hkdf::Hkdf::<Sha256>::extract(Some(salt), &input);
    prk.into()
}

/// RFC 9180 section 4 `LabeledExpand`.
fn labeled_expand(prk: &[u8; 32], suite_id: &[u8], label: &[u8], info: &[u8], out: &mut [u8]) {
    let mut li = (out.len() as u16).to_be_bytes().to_vec();
    li.extend_from_slice(b"HPKE-v1");
    li.extend_from_slice(suite_id);
    li.extend_from_slice(label);
    li.extend_from_slice(info);
    hkdf::Hkdf::<Sha256>::from_prk(prk)
        .expect("a 32 byte PRK is valid for HKDF-SHA256")
        .expand(&li, out)
        .expect("HPKE never asks HKDF-SHA256 for more than 255 blocks");
}

/// The receiver's side of an HPKE base-mode context for AES-256-GCM, from a
/// KEM shared secret: RFC 9180 section 5.1 `KeySchedule`, written out because
/// the `hpke` crate has no X-Wing. Only what a sealed request needs: the
/// first `Open` (sequence 0) and `Export`.
pub(crate) struct HpkeSchedule {
    suite_id: Vec<u8>,
    key: [u8; 32],
    base_nonce: [u8; 12],
    exporter_secret: [u8; 32],
}

impl HpkeSchedule {
    pub(crate) fn base(kem_id: u16, shared_secret: &[u8], info: &[u8]) -> Self {
        let suite_id = hpke_suite_id(kem_id);
        let psk_id_hash = labeled_extract(b"", &suite_id, b"psk_id_hash", b"");
        let info_hash = labeled_extract(b"", &suite_id, b"info_hash", info);
        let mut context = vec![0u8]; // mode_base
        context.extend_from_slice(&psk_id_hash);
        context.extend_from_slice(&info_hash);
        let secret = labeled_extract(shared_secret, &suite_id, b"secret", b"");
        let mut key = [0u8; 32];
        let mut base_nonce = [0u8; 12];
        let mut exporter_secret = [0u8; 32];
        labeled_expand(&secret, &suite_id, b"key", &context, &mut key);
        labeled_expand(&secret, &suite_id, b"base_nonce", &context, &mut base_nonce);
        labeled_expand(&secret, &suite_id, b"exp", &context, &mut exporter_secret);
        Self {
            suite_id,
            key,
            base_nonce,
            exporter_secret,
        }
    }

    /// `Open` of the context's FIRST message (sequence 0, nonce = base
    /// nonce). A sealed request is one message; there is no second.
    fn open_first(&self, ciphertext: &[u8], aad: &[u8]) -> Result<Vec<u8>, OpenError> {
        Aes256Gcm::new_from_slice(&self.key)
            .expect("32 byte key")
            .decrypt(
                Nonce::from_slice(&self.base_nonce),
                Payload {
                    msg: ciphertext,
                    aad,
                },
            )
            .map_err(|_| OpenError)
    }

    #[cfg(test)]
    fn seal_first(&self, plaintext: &[u8], aad: &[u8]) -> Vec<u8> {
        Aes256Gcm::new_from_slice(&self.key)
            .expect("32 byte key")
            .encrypt(
                Nonce::from_slice(&self.base_nonce),
                Payload {
                    msg: plaintext,
                    aad,
                },
            )
            .expect("in-memory AES-GCM")
    }

    /// RFC 9180 section 5.3 `Export`.
    fn export(&self, label: &[u8], out: &mut [u8]) {
        labeled_expand(&self.exporter_secret, &self.suite_id, b"sec", label, out);
    }
}

impl Drop for HpkeSchedule {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.key.zeroize();
        self.base_nonce.zeroize();
        self.exporter_secret.zeroize();
    }
}

/// X-Wing's combiner (draft section 5.3).
fn xwing_combiner(ss_m: &[u8], ss_x: &[u8], ct_x: &[u8], pk_x: &[u8]) -> [u8; 32] {
    let mut input = Vec::with_capacity(32 * 4 + XWING_LABEL.len());
    input.extend_from_slice(ss_m);
    input.extend_from_slice(ss_x);
    input.extend_from_slice(ct_x);
    input.extend_from_slice(pk_x);
    input.extend_from_slice(XWING_LABEL);
    let out = libcrux_sha3::sha256(&input);
    use zeroize::Zeroize;
    input.zeroize();
    out
}

/// This node's suite 2 key: an X-Wing decapsulation key, kept as the 32 byte
/// seed the draft defines (`sk`), expanded once at load.
pub struct HybridKey {
    seed: [u8; 32],
    sk_m: libcrux_ml_kem::mlkem768::MlKem768PrivateKey,
    sk_x: x25519_dalek::StaticSecret,
    /// `pk_M || pk_X`, 1216 bytes.
    public: Vec<u8>,
}

impl HybridKey {
    /// X-Wing `expandDecapsulationKey` / `GenerateKeyPairDerand`: SHAKE256
    /// stretches the seed to 96 bytes, the first 64 are ML-KEM-768's
    /// `KeyGen_internal(d, z)`, the last 32 the X25519 secret.
    pub fn from_seed(seed: [u8; 32]) -> Self {
        use zeroize::Zeroize;
        let mut expanded: [u8; 96] = libcrux_sha3::shake256::<96>(&seed);
        let mut dz = [0u8; 64];
        dz.copy_from_slice(&expanded[..64]);
        let pair = libcrux_ml_kem::mlkem768::generate_key_pair(dz); // zeroizes dz
        let mut sk_x_bytes = [0u8; 32];
        sk_x_bytes.copy_from_slice(&expanded[64..]);
        expanded.zeroize();
        let sk_x = x25519_dalek::StaticSecret::from(sk_x_bytes);
        sk_x_bytes.zeroize();
        let pk_x = x25519_dalek::PublicKey::from(&sk_x);
        let (sk_m, pk_m) = pair.into_parts();
        let mut public = pk_m.as_slice().to_vec();
        public.extend_from_slice(pk_x.as_bytes());
        Self {
            seed,
            sk_m,
            sk_x,
            public,
        }
    }

    pub fn from_seed_hex(seed_hex: &str) -> Option<Self> {
        let seed: [u8; 32] = crate::functions::hex_decode(seed_hex.trim())?
            .try_into()
            .ok()?;
        Some(Self::from_seed(seed))
    }

    pub fn generate() -> Self {
        use rand_core::RngCore;
        let mut seed = [0u8; 32];
        rand_core::OsRng.fill_bytes(&mut seed);
        Self::from_seed(seed)
    }

    pub fn seed_hex(&self) -> String {
        crate::identity::hex_encode(&self.seed)
    }

    pub fn public_hex(&self) -> String {
        crate::identity::hex_encode(&self.public)
    }

    /// First 8 bytes of SHA-256 of the 1216 byte public key, hex: the same
    /// rule as suite 1, so a consumer and the gateway name it the same way.
    pub fn key_id(&self) -> String {
        crate::identity::hex_encode(&Sha256::digest(&self.public)[..8])
    }

    /// The `envelope_pq` block of a hello: the X-Wing public key and the
    /// identity key's signature over it, `"suite":2` inside the signed bytes.
    pub fn attestation(&self, identity: &crate::identity::NodeKey, ts: u64) -> Value {
        let enc_pubkey = self.public_hex();
        let key_id = self.key_id();
        let sig = identity.sign(
            PURPOSE_NODE_ENCRYPTION_KEY,
            &canonical_attestation_suite(
                &enc_pubkey,
                &key_id,
                &identity.public_hex(),
                SUITE_HYBRID,
                ts,
            ),
        );
        json!({
            "suite": SUITE_HYBRID, "enc_pubkey": enc_pubkey, "key_id": key_id,
            "pubkey": identity.public_hex(), "ts": ts, "sig": sig,
        })
    }

    /// X-Wing `Decapsulate` (draft section 5.5). `None` only for a
    /// ciphertext of the wrong length: ML-KEM decapsulation never fails, it
    /// returns an implicit-rejection secret that simply does not open.
    fn decapsulate(&self, ct: &[u8]) -> Option<[u8; 32]> {
        if ct.len() != XWING_CT_LEN {
            return None;
        }
        let ct_m: [u8; MLKEM768_CT_LEN] = ct[..MLKEM768_CT_LEN].try_into().ok()?;
        let ct_x: [u8; 32] = ct[MLKEM768_CT_LEN..].try_into().ok()?;
        let ss_m = libcrux_ml_kem::mlkem768::decapsulate(&self.sk_m, &ct_m.into());
        let ss_x = self
            .sk_x
            .diffie_hellman(&x25519_dalek::PublicKey::from(ct_x));
        Some(xwing_combiner(
            &ss_m,
            ss_x.as_bytes(),
            &ct_x,
            &self.public[MLKEM768_PK_LEN..],
        ))
    }

    /// Open a suite 2 sealed request; the same contract as
    /// [`EnvelopeKey::open`], including one error for every failure.
    pub fn open(
        &self,
        node_pubkey_hex: &str,
        lane: &str,
        enc: &[u8],
        ciphertext: &[u8],
        aad: &[u8],
    ) -> Result<(Vec<u8>, ResponseSealer), OpenError> {
        let mut ss = self.decapsulate(enc).ok_or(OpenError)?;
        let ctx = HpkeSchedule::base(
            KEM_ID_XWING,
            &ss,
            &info_hybrid(node_pubkey_hex, &self.key_id(), lane),
        );
        use zeroize::Zeroize;
        ss.zeroize();
        let plaintext = ctx.open_first(ciphertext, aad)?;
        let mut key = [0u8; 32];
        ctx.export(RESPONSE_EXPORT_LABEL_HYBRID, &mut key);
        Ok((plaintext, ResponseSealer { key, next: 0 }))
    }
}

impl Drop for HybridKey {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.seed.zeroize();
    }
}

/// The clear routing metadata of an inference request, as `aad`. The node
/// rebuilds it from what the GATEWAY put in the job, so if the gateway
/// changed the model or the streaming flag, the ciphertext does not open.
pub fn inference_aad(kind: &str, model: &str, stream: bool, ts: u64) -> Vec<u8> {
    format!(
        "{{\"kind\":{},\"model\":{},\"stream\":{},\"ts\":{}}}",
        json!(kind),
        json!(model),
        stream,
        ts
    )
    .into_bytes()
}

/// How far a sealed request's `ts` may be from this node's clock.
pub const FRESHNESS_S: u64 = 300;

/// Refuses a sealed request this node has already opened.
///
/// This is not tidiness, it is what keeps AES-GCM safe here. The answer key
/// and its counter nonces are derived from the REQUEST. A relay that replays
/// a captured request makes the node run the job again, and a language model
/// does not give the same answer twice, so two different plaintexts would be
/// sealed under the same key and the same nonces. With GCM that leaks the XOR
/// of the answers and the authentication key. The relay is exactly the party
/// this design does not trust, so a replay has to fail BEFORE a job runs.
///
/// The consumer puts a timestamp in the request and authenticates it (it is
/// part of `aad`). A request outside the freshness window is refused, which
/// bounds how long an `enc` value has to be remembered; one from before this
/// process started is refused too, because the memory that would have caught
/// its replay did not survive the restart.
pub struct ReplayGuard {
    started: u64,
    seen: std::collections::HashMap<Vec<u8>, u64>,
}

impl ReplayGuard {
    pub fn new(now: u64) -> Self {
        Self {
            started: now,
            seen: std::collections::HashMap::new(),
        }
    }

    /// True exactly once per `enc`, and only for a fresh timestamp.
    pub fn admit(&mut self, enc: &[u8], ts: u64, now: u64) -> bool {
        if ts < self.started || ts + FRESHNESS_S < now || ts > now + FRESHNESS_S {
            return false;
        }
        // Anything older than the window can no longer be admitted at all, so
        // it no longer has to be remembered.
        self.seen
            .retain(|_, seen_ts| *seen_ts + 2 * FRESHNESS_S >= now);
        self.seen.insert(enc.to_vec(), ts).is_none()
    }
}

/// Seals the answer to one opened request, chunk by chunk.
pub struct ResponseSealer {
    key: [u8; 32],
    next: u64,
}

impl ResponseSealer {
    /// `{"n", "k", "ct"}`: the chunk's index, its kind ("chunk", "done",
    /// "error") and the ciphertext, base64. Index and kind are authenticated,
    /// so a relay can neither reorder chunks nor pass one off as the end.
    pub fn seal(&mut self, kind: &str, plaintext: &[u8]) -> Value {
        let n = self.next;
        self.next += 1;
        let cipher = Aes256Gcm::new_from_slice(&self.key).expect("32 byte key");
        let ct = cipher
            .encrypt(
                &response_nonce(n),
                Payload {
                    msg: plaintext,
                    aad: response_aad(kind, n).as_bytes(),
                },
            )
            .expect("AES-GCM encryption does not fail for in-memory buffers");
        json!({"n": n, "k": kind, "ct": b64(&ct)})
    }
}

/// 96 bit nonce: the chunk counter, big endian, in the low 8 bytes. One key
/// per request and a counter that only goes up means a nonce never repeats.
fn response_nonce(n: u64) -> Nonce<aes_gcm::aes::cipher::consts::U12> {
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(&n.to_be_bytes());
    nonce.into()
}

fn response_aad(kind: &str, n: u64) -> String {
    format!("{kind}|{n}")
}

fn b64(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub fn unb64(text: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEED: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
    const NODE_PUBKEY: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
    /// The Python client's suite 1 request (fixed ephemeral key), see
    /// `a_request_sealed_by_the_python_client_opens_here`.
    const PY_ENC: &str = "37fda3567bdbd628e88668c3c8d7e97d1d1253b6d4ea6d44c150f741f1bf4431";
    const PY_CT: &str = "00e4c3a6a39797dfae9350fa0c89888de245e831a4d9e5f127702ae711af08b0588522efb7ba03cdae8e7c530056cc536e308460447fae3349eaa50dc27493b1d2b339036afa5169a35b401e29f43840d592f9b183e0ae978eec0d33616dbf68bebceb74c1563f0811";

    fn key() -> EnvelopeKey {
        EnvelopeKey::from_seed_hex(SEED).unwrap()
    }

    /// The HPKE crate wants rand_core 0.9, the rest of this crate has 0.6.
    /// Only the SENDER needs randomness, and this node never sends, so the
    /// bridge lives in the tests and the binary carries no second RNG.
    struct TestRng;
    impl hpke::rand_core::RngCore for TestRng {
        fn next_u32(&mut self) -> u32 {
            rand_core::RngCore::next_u32(&mut rand_core::OsRng)
        }
        fn next_u64(&mut self) -> u64 {
            rand_core::RngCore::next_u64(&mut rand_core::OsRng)
        }
        fn fill_bytes(&mut self, dst: &mut [u8]) {
            rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, dst)
        }
    }
    impl hpke::rand_core::CryptoRng for TestRng {}

    /// Seal the way a consumer does, with the same crate, for round trips.
    fn seal_for(
        k: &EnvelopeKey,
        lane: &str,
        aad: &[u8],
        msg: &[u8],
    ) -> (Vec<u8>, Vec<u8>, [u8; 32]) {
        use hpke::OpModeS;
        let mut rng = TestRng;
        let (enc, mut ctx) = hpke::setup_sender::<AesGcm256, HkdfSha256, Kem, _>(
            &OpModeS::Base,
            &k.public,
            &info(NODE_PUBKEY, &k.key_id(), lane),
            &mut rng,
        )
        .unwrap();
        let ct = ctx.seal(msg, aad).unwrap();
        let mut rk = [0u8; 32];
        ctx.export(RESPONSE_EXPORT_LABEL, &mut rk).unwrap();
        (enc.to_bytes().to_vec(), ct, rk)
    }

    #[test]
    fn a_sealed_request_opens_and_the_answer_key_matches_the_consumer_s() {
        let k = key();
        let aad = inference_aad("chat", "llama3.1:8b", true, 1_800_000_000);
        let (enc, ct, consumer_key) = seal_for(&k, LANE_INFERENCE, &aad, b"{\"messages\":[]}");
        let (pt, mut sealer) = k
            .open(NODE_PUBKEY, LANE_INFERENCE, &enc, &ct, &aad)
            .unwrap();
        assert_eq!(pt, b"{\"messages\":[]}");
        assert_eq!(sealer.key, consumer_key);
        // The consumer opens the answer with the exported key.
        let sealed = sealer.seal("chunk", b"hello");
        let cipher = Aes256Gcm::new_from_slice(&consumer_key).unwrap();
        let back = cipher
            .decrypt(
                &response_nonce(0),
                Payload {
                    msg: &unb64(sealed["ct"].as_str().unwrap()).unwrap(),
                    aad: b"chunk|0",
                },
            )
            .unwrap();
        assert_eq!(back, b"hello");
        assert_eq!(sealer.seal("done", b"x")["n"], 1);
    }

    /// The gateway cannot move a ciphertext under a different model or flip
    /// streaming, and a context for one lane or node opens nowhere else.
    #[test]
    fn anything_the_relay_could_change_stops_it_opening() {
        let k = key();
        let aad = inference_aad("chat", "llama3.1:8b", true, 1_800_000_000);
        let (enc, ct, _) = seal_for(&k, LANE_INFERENCE, &aad, b"secret");
        let open = |node: &str, lane: &str, aad: &[u8], ct: &[u8]| {
            k.open(node, lane, &enc, ct, aad).map(|r| r.0)
        };
        assert!(open(NODE_PUBKEY, LANE_INFERENCE, &aad, &ct).is_ok());
        assert_eq!(
            open(
                NODE_PUBKEY,
                LANE_INFERENCE,
                &inference_aad("chat", "gpt-oss:120b", true, 1_800_000_000),
                &ct
            ),
            Err(OpenError)
        );
        assert_eq!(
            open(
                NODE_PUBKEY,
                LANE_INFERENCE,
                &inference_aad("chat", "llama3.1:8b", false, 1_800_000_000),
                &ct
            ),
            Err(OpenError)
        );
        assert_eq!(open(NODE_PUBKEY, "relay", &aad, &ct), Err(OpenError));
        assert_eq!(
            open(&"ab".repeat(32), LANE_INFERENCE, &aad, &ct),
            Err(OpenError)
        );
        let mut flipped = ct.clone();
        flipped[0] ^= 1;
        assert_eq!(
            open(NODE_PUBKEY, LANE_INFERENCE, &aad, &flipped),
            Err(OpenError)
        );
        // Another node's key: nothing.
        let other = EnvelopeKey::from_seed([9u8; 32]);
        assert!(other
            .open(NODE_PUBKEY, LANE_INFERENCE, &enc, &ct, &aad)
            .is_err());
        assert!(k
            .open(NODE_PUBKEY, LANE_INFERENCE, b"short", &ct, &aad)
            .is_err());
    }

    /// The property that keeps GCM safe: a request opens ONCE.
    #[test]
    fn a_replayed_or_stale_request_is_never_admitted() {
        let now = 1_800_000_000;
        let mut guard = ReplayGuard::new(now - 1000);
        assert!(guard.admit(b"enc-1", now, now));
        assert!(!guard.admit(b"enc-1", now, now), "replay");
        assert!(!guard.admit(b"enc-1", now, now + 10), "replay, later");
        assert!(guard.admit(b"enc-2", now, now));
        // Outside the window in either direction.
        assert!(!guard.admit(b"enc-3", now - FRESHNESS_S - 1, now));
        assert!(!guard.admit(b"enc-4", now + FRESHNESS_S + 1, now));
        // From before this process started: its replay memory is gone.
        let mut restarted = ReplayGuard::new(now);
        assert!(!restarted.admit(b"enc-5", now - 1, now));
        assert!(restarted.admit(b"enc-5", now, now));
        // Forgotten only once it could no longer be admitted anyway.
        let later = now + 2 * FRESHNESS_S + 1;
        assert!(guard.admit(b"enc-9", later, later));
        assert!(!guard.seen.contains_key(b"enc-1".as_slice()));
        assert!(!guard.admit(b"enc-1", now, later), "too old to come back");
    }

    /// A chunk passed off as the end, or chunks swapped, fail authentication.
    #[test]
    fn answer_chunks_cannot_be_reordered_or_relabelled() {
        let mut sealer = ResponseSealer {
            key: [7u8; 32],
            next: 0,
        };
        let first = sealer.seal("chunk", b"one");
        let cipher = Aes256Gcm::new_from_slice(&[7u8; 32]).unwrap();
        let ct = unb64(first["ct"].as_str().unwrap()).unwrap();
        let try_open = |n: u64, aad: &str| {
            cipher
                .decrypt(
                    &response_nonce(n),
                    Payload {
                        msg: &ct,
                        aad: aad.as_bytes(),
                    },
                )
                .is_ok()
        };
        assert!(try_open(0, "chunk|0"));
        assert!(!try_open(0, "done|0"));
        assert!(!try_open(1, "chunk|1"));
    }

    #[test]
    fn the_attestation_verifies_under_the_identity_key_and_no_other_purpose() {
        let identity = crate::identity::NodeKey::generate();
        let k = key();
        let att = k.attestation(&identity, 1_800_000_000);
        assert_eq!(att["suite"], 1);
        assert_eq!(att["key_id"].as_str().unwrap().len(), 16);
        let canonical = canonical_attestation(
            &k.public_hex(),
            &k.key_id(),
            &identity.public_hex(),
            1_800_000_000,
        );
        let sig = att["sig"].as_str().unwrap();
        assert!(crate::identity::verify(
            &identity.public_hex(),
            PURPOSE_NODE_ENCRYPTION_KEY,
            &canonical,
            sig
        ));
        assert!(!crate::identity::verify(
            &identity.public_hex(),
            crate::identity::PURPOSE_NODE_HELLO,
            &canonical,
            sig
        ));
    }

    // ----- suite 2 -----------------------------------------------------------

    /// X-Wing `EncapsulateDerand` (draft section 5.4.1): what a consumer
    /// does, with the randomness passed in so vectors can be checked.
    fn xwing_encaps_derand(pk: &[u8], eseed: &[u8; 64]) -> ([u8; 32], Vec<u8>) {
        let pk_m: [u8; MLKEM768_PK_LEN] = pk[..MLKEM768_PK_LEN].try_into().unwrap();
        let pk_m = libcrux_ml_kem::mlkem768::MlKem768PublicKey::from(pk_m);
        assert!(libcrux_ml_kem::mlkem768::validate_public_key(&pk_m));
        let pk_x: [u8; 32] = pk[MLKEM768_PK_LEN..].try_into().unwrap();
        let ek_x = x25519_dalek::StaticSecret::from(<[u8; 32]>::try_from(&eseed[32..]).unwrap());
        let ct_x = x25519_dalek::PublicKey::from(&ek_x);
        let ss_x = ek_x.diffie_hellman(&x25519_dalek::PublicKey::from(pk_x));
        let (ct_m, ss_m) = libcrux_ml_kem::mlkem768::encapsulate(
            &pk_m,
            <[u8; 32]>::try_from(&eseed[..32]).unwrap(),
        );
        let ss = xwing_combiner(&ss_m, ss_x.as_bytes(), ct_x.as_bytes(), &pk_x);
        let mut ct = ct_m.as_slice().to_vec();
        ct.extend_from_slice(ct_x.as_bytes());
        (ss, ct)
    }

    /// Seal a suite 2 request the way a consumer does.
    fn seal_hybrid_for(
        k: &HybridKey,
        lane: &str,
        aad: &[u8],
        msg: &[u8],
    ) -> (Vec<u8>, Vec<u8>, [u8; 32]) {
        use rand_core::RngCore;
        let mut eseed = [0u8; 64];
        rand_core::OsRng.fill_bytes(&mut eseed);
        let (ss, enc) = xwing_encaps_derand(&k.public, &eseed);
        let ctx = HpkeSchedule::base(
            KEM_ID_XWING,
            &ss,
            &info_hybrid(NODE_PUBKEY, &k.key_id(), lane),
        );
        let ct = ctx.seal_first(msg, aad);
        let mut rk = [0u8; 32];
        ctx.export(RESPONSE_EXPORT_LABEL_HYBRID, &mut rk);
        (enc, ct, rk)
    }

    fn hybrid_key() -> HybridKey {
        HybridKey::from_seed_hex(SEED).unwrap()
    }

    /// The draft's own test vectors (draft-connolly-cfrg-xwing-kem-11,
    /// appendix C), all three: key generation from the seed, derandomized
    /// encapsulation, and decapsulation agree on every byte.
    #[test]
    fn x_wing_matches_the_draft_test_vectors() {
        let vectors: Value =
            serde_json::from_str(include_str!("fixtures/xwing-draft-11-vectors.json")).unwrap();
        let hex =
            |v: &Value, k: &str| crate::functions::hex_decode(v[k].as_str().unwrap()).unwrap();
        let vectors = vectors.as_array().unwrap();
        assert_eq!(vectors.len(), 3);
        for v in vectors {
            let k = HybridKey::from_seed(hex(v, "seed").try_into().unwrap());
            assert_eq!(k.public, hex(v, "pk"));
            let eseed: [u8; 64] = hex(v, "eseed").try_into().unwrap();
            let (ss, ct) = xwing_encaps_derand(&k.public, &eseed);
            assert_eq!(ct, hex(v, "ct"));
            assert_eq!(ss.to_vec(), hex(v, "ss"));
            assert_eq!(k.decapsulate(&ct).unwrap().to_vec(), hex(v, "ss"));
        }
    }

    /// The hand-written key schedule against the `hpke` crate's: the Python
    /// client's suite 1 request (below) opened a second time, through
    /// [`HpkeSchedule`] with the DHKEM(X25519) shared secret worked out by
    /// hand, gives the same plaintext and the same answer key. That is the
    /// same schedule suite 2 runs, with only the KEM swapped.
    #[test]
    fn the_hand_written_key_schedule_agrees_with_the_hpke_crate() {
        let k = key();
        let enc = crate::functions::hex_decode(PY_ENC).unwrap();
        let ct = crate::functions::hex_decode(PY_CT).unwrap();
        let aad = inference_aad("chat", "llama3.1:8b", true, 1_800_000_000);
        // DHKEM(X25519, HKDF-SHA256) Encap/Decap, RFC 9180 section 4.1.
        let sk_r: [u8; 32] = k.secret.to_bytes().as_slice().try_into().unwrap();
        let dh = x25519_dalek::StaticSecret::from(sk_r).diffie_hellman(
            &x25519_dalek::PublicKey::from(<[u8; 32]>::try_from(enc.as_slice()).unwrap()),
        );
        let kem_suite = [b"KEM".as_slice(), &0x0020u16.to_be_bytes()].concat();
        let eae_prk = labeled_extract(b"", &kem_suite, b"eae_prk", dh.as_bytes());
        let mut kem_context = enc.clone();
        kem_context.extend_from_slice(&k.public.to_bytes());
        let mut ss = [0u8; 32];
        labeled_expand(
            &eae_prk,
            &kem_suite,
            b"shared_secret",
            &kem_context,
            &mut ss,
        );
        let ctx = HpkeSchedule::base(0x0020, &ss, &info(NODE_PUBKEY, &k.key_id(), LANE_INFERENCE));
        let pt = ctx.open_first(&ct, &aad).unwrap();
        let (expected, sealer) = k
            .open(NODE_PUBKEY, LANE_INFERENCE, &enc, &ct, &aad)
            .unwrap();
        assert_eq!(pt, expected);
        let mut rk = [0u8; 32];
        ctx.export(RESPONSE_EXPORT_LABEL, &mut rk);
        assert_eq!(rk, sealer.key);
    }

    #[test]
    fn a_hybrid_sealed_request_opens_and_the_answer_key_matches() {
        let k = hybrid_key();
        assert_eq!(k.public.len(), XWING_PK_LEN);
        assert_eq!(k.key_id().len(), 16);
        assert_ne!(k.key_id(), key().key_id(), "two keys, two ids");
        let aad = inference_aad("chat", "llama3.1:8b", true, 1_800_000_000);
        let (enc, ct, consumer_key) =
            seal_hybrid_for(&k, LANE_INFERENCE, &aad, b"{\"messages\":[]}");
        assert_eq!(enc.len(), XWING_CT_LEN);
        let (pt, mut sealer) = k
            .open(NODE_PUBKEY, LANE_INFERENCE, &enc, &ct, &aad)
            .unwrap();
        assert_eq!(pt, b"{\"messages\":[]}");
        assert_eq!(sealer.key, consumer_key);
        let sealed = sealer.seal("chunk", b"hello");
        let back = Aes256Gcm::new_from_slice(&consumer_key)
            .unwrap()
            .decrypt(
                &response_nonce(0),
                Payload {
                    msg: &unb64(sealed["ct"].as_str().unwrap()).unwrap(),
                    aad: b"chunk|0",
                },
            )
            .unwrap();
        assert_eq!(back, b"hello");
    }

    /// Everything suite 1 refuses, suite 2 refuses, and a ciphertext of one
    /// suite opens under no key of the other.
    #[test]
    fn anything_the_relay_could_change_stops_a_hybrid_request_opening() {
        let k = hybrid_key();
        let aad = inference_aad("chat", "llama3.1:8b", true, 1_800_000_000);
        let (enc, ct, _) = seal_hybrid_for(&k, LANE_INFERENCE, &aad, b"secret");
        let open = |node: &str, lane: &str, enc: &[u8], aad: &[u8], ct: &[u8]| {
            k.open(node, lane, enc, ct, aad).map(|r| r.0)
        };
        assert!(open(NODE_PUBKEY, LANE_INFERENCE, &enc, &aad, &ct).is_ok());
        let other_model = inference_aad("chat", "gpt-oss:120b", true, 1_800_000_000);
        assert_eq!(
            open(NODE_PUBKEY, LANE_INFERENCE, &enc, &other_model, &ct),
            Err(OpenError)
        );
        let fresher = inference_aad("chat", "llama3.1:8b", true, 1_800_000_001);
        assert_eq!(
            open(NODE_PUBKEY, LANE_INFERENCE, &enc, &fresher, &ct),
            Err(OpenError)
        );
        assert_eq!(open(NODE_PUBKEY, "relay", &enc, &aad, &ct), Err(OpenError));
        assert_eq!(
            open(&"ab".repeat(32), LANE_INFERENCE, &enc, &aad, &ct),
            Err(OpenError)
        );
        // Either half of the X-Wing ciphertext altered: nothing opens. The
        // ML-KEM half is what keeps a recorded request sealed after X25519
        // falls; the X25519 half is what keeps it sealed if ML-KEM does.
        for at in [0, MLKEM768_CT_LEN - 1, MLKEM768_CT_LEN, XWING_CT_LEN - 1] {
            let mut bad = enc.clone();
            bad[at] ^= 1;
            assert_eq!(
                open(NODE_PUBKEY, LANE_INFERENCE, &bad, &aad, &ct),
                Err(OpenError),
                "{at}"
            );
        }
        assert_eq!(
            open(NODE_PUBKEY, LANE_INFERENCE, &enc[..100], &aad, &ct),
            Err(OpenError)
        );
        let mut flipped = ct.clone();
        flipped[0] ^= 1;
        assert_eq!(
            open(NODE_PUBKEY, LANE_INFERENCE, &enc, &aad, &flipped),
            Err(OpenError)
        );
        // Another node's hybrid key, and this node's suite 1 key: nothing.
        let other = HybridKey::from_seed([9u8; 32]);
        assert!(other
            .open(NODE_PUBKEY, LANE_INFERENCE, &enc, &ct, &aad)
            .is_err());
        assert!(key()
            .open(NODE_PUBKEY, LANE_INFERENCE, &enc, &ct, &aad)
            .is_err());
        let (enc1, ct1, _) = seal_for(&key(), LANE_INFERENCE, &aad, b"secret");
        assert!(k
            .open(NODE_PUBKEY, LANE_INFERENCE, &enc1, &ct1, &aad)
            .is_err());
    }

    /// The suite is inside the signed bytes: a suite 2 attestation verifies
    /// as suite 2 only, under the identity key and the same KIP-1 purpose.
    #[test]
    fn the_hybrid_attestation_verifies_as_suite_2_only() {
        let identity = crate::identity::NodeKey::generate();
        let k = hybrid_key();
        let att = k.attestation(&identity, 1_800_000_000);
        assert_eq!(att["suite"], 2);
        assert_eq!(att["enc_pubkey"].as_str().unwrap().len(), 2 * XWING_PK_LEN);
        let sig = att["sig"].as_str().unwrap();
        let as_suite = |suite| {
            canonical_attestation_suite(
                &k.public_hex(),
                &k.key_id(),
                &identity.public_hex(),
                suite,
                1_800_000_000,
            )
        };
        assert!(crate::identity::verify(
            &identity.public_hex(),
            PURPOSE_NODE_ENCRYPTION_KEY,
            &as_suite(SUITE_HYBRID),
            sig
        ));
        assert!(!crate::identity::verify(
            &identity.public_hex(),
            PURPOSE_NODE_ENCRYPTION_KEY,
            &as_suite(SUITE),
            sig
        ));
        assert_eq!(
            String::from_utf8(canonical_attestation_suite("aa", "bb", "cc", 2, 5)).unwrap(),
            r#"{"enc_pubkey":"aa","key_id":"bb","pubkey":"cc","suite":2,"ts":5}"#
        );
        assert_eq!(
            String::from_utf8(info_hybrid("pk", "kid", "inference")).unwrap(),
            "KMPLIFY-ENV-v2|pk|kid|inference"
        );
    }

    /// A suite 2 request sealed by the gateway repo's PYTHON client (pyca
    /// ML-KEM, hand-written X-Wing and key schedule), captured verbatim: two
    /// independent X-Wing and ML-KEM implementations agree here. The answer
    /// sealed back is pinned in the Python test as the one it must open.
    #[test]
    fn a_hybrid_request_sealed_by_the_python_client_opens_here() {
        let v: Value =
            serde_json::from_str(include_str!("fixtures/envelope-suite2-python.json")).unwrap();
        let hex = |k: &str| crate::functions::hex_decode(v[k].as_str().unwrap()).unwrap();
        let k = hybrid_key();
        assert_eq!(k.key_id(), v["key_id"].as_str().unwrap());
        let aad = inference_aad("chat", "llama3.1:8b", true, 1_800_000_000);
        let (pt, mut sealer) = k
            .open(NODE_PUBKEY, LANE_INFERENCE, &hex("enc"), &hex("ct"), &aad)
            .unwrap();
        assert_eq!(
            String::from_utf8(pt).unwrap(),
            r#"{"messages":[{"content":"hello node","role":"user"}],"model":"llama3.1:8b","stream":true}"#
        );
        assert_eq!(sealer.key.to_vec(), hex("response_key"));
        let sealed = sealer.seal("chunk", b"hello consumer");
        assert_eq!(
            sealed,
            json!({"n": 0, "k": "chunk", "ct": "FdEkunBpyRCce7SCgbyYcFURwUtgxp/wFVms58yC"})
        );
    }

    /// Pinned against the gateway's Python reference client
    /// (tests/test_envelope.py pins the same values): same seed, same public
    /// key, same key id, same canonical bytes.
    #[test]
    fn the_key_derivation_and_canonical_forms_match_the_python_client() {
        let k = key();
        assert_eq!(k.seed_hex(), SEED);
        assert_eq!(
            String::from_utf8(canonical_attestation("aa", "bb", "cc", 5)).unwrap(),
            r#"{"enc_pubkey":"aa","key_id":"bb","pubkey":"cc","suite":1,"ts":5}"#
        );
        assert_eq!(
            String::from_utf8(inference_aad("chat", "m", true, 7)).unwrap(),
            r#"{"kind":"chat","model":"m","stream":true,"ts":7}"#
        );
        assert_eq!(
            String::from_utf8(info("pk", "kid", "inference")).unwrap(),
            "KMPLIFY-ENV-v1|pk|kid|inference"
        );
    }

    /// A request sealed by the gateway repo's PYTHON reference client
    /// (sdk/python/kmplify_envelope.py, fixed ephemeral key), pasted verbatim.
    /// Two independent HPKE implementations, one hand-written against the
    /// CFRG vector and one a crate, have to agree on every byte for this to
    /// open, and the Python side's test opens the answer sealed here.
    #[test]
    fn a_request_sealed_by_the_python_client_opens_here() {
        let k = key();
        assert_eq!(
            k.public_hex(),
            "b1f1b840de7a3241b02748cf9b05b74dc8c5e8451298738817bd76aa8ebe8c2b"
        );
        assert_eq!(k.key_id(), "01520b9fd72dc69a");
        let enc = crate::functions::hex_decode(PY_ENC).unwrap();
        let ct = crate::functions::hex_decode(PY_CT).unwrap();
        let aad = inference_aad("chat", "llama3.1:8b", true, 1_800_000_000);
        let (pt, mut sealer) = k
            .open(NODE_PUBKEY, LANE_INFERENCE, &enc, &ct, &aad)
            .unwrap();
        assert_eq!(
            String::from_utf8(pt).unwrap(),
            r#"{"messages":[{"content":"hello node","role":"user"}],"model":"llama3.1:8b","stream":true}"#
        );
        assert_eq!(
            crate::identity::hex_encode(&sealer.key),
            "e2ae444d83320cf4110265ac4366f139d37e1b5dc9927499a092d6f5ccd1dc84"
        );
        // Deterministic (counter nonce, exported key), so it can be pinned in
        // the Python test as the answer it must be able to open.
        let sealed = sealer.seal("chunk", b"hello consumer");
        assert_eq!(
            sealed,
            json!({"n": 0, "k": "chunk", "ct": "KDgl9jZ4HTDq+h0Z1UCjJHbTZykc/sJ3/CXjgw6h"})
        );
    }
}
