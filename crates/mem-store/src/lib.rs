//! `mem-store` — a generic, content-addressed DAG over a [`kv::KvStore`] backend
//! (WP-0.2).
//!
//! This is the v1 replacement for `citrate_consensus::dag_store::DagStore`, which
//! is hardcoded to GHOSTDAG `Block`s and could not be reused (verified
//! 2026-06-05). `MemoryDagStore<N>` stores arbitrary content-addressed nodes plus
//! typed edges, with atomic batch commits and prefix-scanned neighbour queries.
//!
//! Grow-only + content-addressed = the substrate for the Belnap-CRDT federation
//! merge (a later WP): re-adding the same node/edge is idempotent.

pub mod kv;
#[cfg(feature = "rocksdb")]
pub mod rocks;
pub mod shred;
/// L9-WP15: the external key-encryption key for the tenant keyring.
pub mod kek;
/// L9-WP15: the keyring under an external KEK.
#[cfg(test)]
mod kek_tests;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::RwLock;

use serde::de::DeserializeOwned;
use serde::Serialize;

use mem_core::{ContentHash, Edge, EdgeKind, MemoryNode};

use kv::{KvOp, KvStore};

pub mod cf {
    pub const NODES: &str = "mem_nodes";
    pub const EDGES_OUT: &str = "mem_edges_out"; // key: from ‖ to ‖ kind
    pub const EDGES_IN: &str = "mem_edges_in"; // key: to ‖ from ‖ kind
    pub const META: &str = "mem_meta"; // small operational state: cursor, freshness watermark
    pub const KEYS: &str = "mem_keys"; // per-tenant crypto-shred keyring (WP-1.6)
}

/// Every column family a [`MemoryDagStore`] uses. Pass to `RocksKv::open`.
pub const ALL_CFS: &[&str] = &[cf::NODES, cf::EDGES_OUT, cf::EDGES_IN, cf::META, cf::KEYS];

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("backend error: {0}")]
    Backend(String),
    #[error("serialization error: {0}")]
    Serde(String),
    /// Sealing/opening an at-rest envelope failed (WP-1.6). Authentication
    /// failures are hard errors — tampering never reads as "missing".
    #[error("crypto error: {0}")]
    Crypto(String),
}

/// Why a supersession could not be applied. Mirrors the guards of the TLA+
/// `SupersededDag.Supersede` action — every rejected case here is a state the
/// spec never reaches.
#[derive(Debug, thiserror::Error)]
pub enum SupersessionError {
    #[error("edge kind is {0:?}, not Supersedes")]
    NotSupersedes(EdgeKind),
    #[error("a node cannot supersede itself")]
    SelfSupersede,
    #[error("node {0} not in store")]
    MissingNode(String),
    #[error("edge would close a supersession cycle")]
    Cycle,
    #[error("edge is quarantined (a proposal, not a load-bearing supersession)")]
    Quarantined,
    /// MEM-B-010: an Asserted-plane edge tried to retract a Derived-plane node.
    /// A Derived node is corrected by re-deriving it from source, never by a
    /// self-signed assertion — otherwise any keyholder could retroactively delete
    /// deterministic history from every decision-replay snapshot.
    #[error("an Asserted-plane edge cannot supersede a Derived-plane node")]
    PlaneViolation,
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// What [`MemoryDagStore::apply_supersession`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SupersessionReport {
    /// `true` if the target transitioned Active → Superseded now; `false` if it
    /// was already superseded/archived (idempotent re-apply — the edge is still
    /// written, but `status`/`valid_to` are left untouched).
    pub transitioned: bool,
}

/// What [`MemoryDagStore::migrate_seal_v2`] did (ENCRYPT-S1 WP-6 one-shot
/// migration: seal pre-WP-6 plaintext edge/meta rows in place).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SealMigrationReport {
    /// The marker was already present — nothing was scanned.
    pub already_done: bool,
    /// Plaintext edge rows (out + in adjacency) sealed in place.
    pub edges_sealed: usize,
    /// Plaintext meta rows sealed in place.
    pub meta_sealed: usize,
    /// Rows left plaintext because no owning tenant could be determined
    /// (dangling edge with both endpoints gone, or a meta key without the
    /// `prefix:{tenant}` shape). Reported, never silently dropped.
    pub skipped_unknown_tenant: usize,
}

/// META-cf marker row gating [`MemoryDagStore::migrate_seal_v2`]. Plaintext by
/// design (purely operational, carries nothing tenant-derived).
const SEAL_V2_MARKER_KEY: &[u8] = b"__shred_seal_v2_done";

/// Anything the DAG can store must know its own content-addressed id.
pub trait Identified {
    fn id(&self) -> ContentHash;
}

impl Identified for MemoryNode {
    fn id(&self) -> ContentHash {
        self.compute_id()
    }
}

/// Anything the DAG can store belongs to exactly one tenant — the unit of
/// crypto-shredding (WP-1.6: one key per tenant; forget = destroy the key).
pub trait Tenanted {
    fn tenant(&self) -> &str;
}

impl Tenanted for MemoryNode {
    fn tenant(&self) -> &str {
        &self.repo
    }
}

/// A content-addressed DAG of nodes `N` and [`Edge`]s, backed by any [`KvStore`].
pub struct MemoryDagStore<N> {
    kv: Box<dyn KvStore>,
    /// WP-1.6 + ENCRYPT-S1 WP-6: seal node payloads, edge values and
    /// operational-meta values (freshness watermark, anchors) with the owning
    /// tenant's key before they touch the backend. Storage KEYS stay plaintext
    /// — every edge read is a prefix scan by raw node id, issued by readers
    /// that don't know the owning tenant (see `shred` module docs for the
    /// accepted topology-visibility residual).
    encrypt_at_rest: bool,
    /// L9-WP15: the external KEK. When set, keyring entries hold their tenant key wrapped, never
    /// in clear ([`with_kek`](Self::with_kek)).
    kek: Option<zeroize::Zeroizing<[u8; kek::KEK_LEN]>>,
    /// Which readable node ids each tenant owns — see [`TenantIndex`].
    tenant_index: RwLock<Option<TenantIndex>>,
    _node: std::marker::PhantomData<N>,
}

/// Tenant → the ids of its readable nodes, id-sorted (the order a scan of the
/// node column family yields them in).
///
/// Node keys are bare content hashes, so the backend cannot answer "the nodes of
/// one tenant" without decoding every node in the store. This index answers it
/// from memory. It is derived state, never persisted: built by one full scan the
/// first time it is asked for (or by [`MemoryDagStore::warm_tenant_index`]) and
/// kept current by every node write, which all go through this store. A
/// crypto-shredded tenant's nodes decode to nothing and so are never in it.
type TenantIndex = BTreeMap<String, BTreeSet<ContentHash>>;

impl<N> MemoryDagStore<N>
where
    N: Identified + Tenanted + Serialize + DeserializeOwned + Clone,
{
    pub fn new(kv: Box<dyn KvStore>) -> Self {
        Self {
            kv,
            encrypt_at_rest: false,
            kek: None,
            tenant_index: RwLock::new(None),
            _node: std::marker::PhantomData,
        }
    }

    /// A store that seals every node payload, edge value and meta value under
    /// its tenant's key (WP-1.6 + WP-6). Reading is backward-compatible:
    /// plaintext values written by an unencrypted (or pre-WP-6) store still
    /// parse — run [`migrate_seal_v2`](Self::migrate_seal_v2) to seal them.
    pub fn new_encrypted(kv: Box<dyn KvStore>) -> Self {
        Self {
            kv,
            encrypt_at_rest: true,
            kek: None,
            tenant_index: RwLock::new(None),
            _node: std::marker::PhantomData,
        }
    }

    /// Open in whatever mode the data already is: encrypted iff the keyring CF
    /// has entries. Keeps operators (daemon, backfill refresh) from accidentally
    /// writing plaintext into an encrypted store — reads work either way, but
    /// the write mode must match.
    ///
    /// WP-6: on an encrypted store this also runs the one-shot
    /// [`migrate_seal_v2`](Self::migrate_seal_v2) (marker-gated — a single
    /// point read once migrated), so pre-WP-6 stores with plaintext edge/meta
    /// rows get sealed on their first post-upgrade open.
    pub fn new_auto(kv: Box<dyn KvStore>) -> Result<Self, StoreError> {
        Self::new_auto_with_kek(kv, None)
    }

    /// [`new_auto`](Self::new_auto) with an optional external KEK (L9-WP15), applied before the
    /// one-shot seal migration reads any tenant key, so a KEK-wrapped store opens.
    pub fn new_auto_with_kek(
        kv: Box<dyn KvStore>,
        kek: Option<zeroize::Zeroizing<[u8; kek::KEK_LEN]>>,
    ) -> Result<Self, StoreError> {
        let encrypted = !kv.kv_iter_cf(cf::KEYS).map_err(StoreError::Backend)?.is_empty();
        let mut s = Self {
            kv,
            encrypt_at_rest: encrypted,
            kek: None,
            tenant_index: RwLock::new(None),
            _node: std::marker::PhantomData,
        };
        if let Some(k) = kek {
            s = s.with_kek(k)?;
        }
        if encrypted {
            s.migrate_seal_v2()?;
        }
        Ok(s)
    }

    /// Whether this store seals node payloads on write.
    pub fn is_encrypted_at_rest(&self) -> bool {
        self.encrypt_at_rest
    }

    /// Open a durable RocksDB-backed store at `path`, wiring all required column
    /// families. Requires the `rocksdb` feature.
    #[cfg(feature = "rocksdb")]
    pub fn open_rocksdb<P: AsRef<std::path::Path>>(path: P) -> Result<Self, StoreError> {
        let kv = crate::rocks::RocksKv::open(path, ALL_CFS).map_err(StoreError::Backend)?;
        Ok(Self::new(Box::new(kv)))
    }

    /// [`open_rocksdb`](Self::open_rocksdb), but encrypting at rest (WP-1.6).
    #[cfg(feature = "rocksdb")]
    pub fn open_rocksdb_encrypted<P: AsRef<std::path::Path>>(path: P) -> Result<Self, StoreError> {
        let kv = crate::rocks::RocksKv::open(path, ALL_CFS).map_err(StoreError::Backend)?;
        Ok(Self::new_encrypted(Box::new(kv)))
    }

    /// [`open_rocksdb`](Self::open_rocksdb), matching the DB's existing mode:
    /// encrypted iff its keyring has entries (see [`new_auto`](Self::new_auto)).
    #[cfg(feature = "rocksdb")]
    pub fn open_rocksdb_auto<P: AsRef<std::path::Path>>(path: P) -> Result<Self, StoreError> {
        let kv = crate::rocks::RocksKv::open(path, ALL_CFS).map_err(StoreError::Backend)?;
        Self::new_auto(Box::new(kv))
    }

    /// [`open_rocksdb_auto`](Self::open_rocksdb_auto), then the KEK named by
    /// [`kek::KEK_FILE_ENV`] when it is set ([`with_kek`](Self::with_kek)).
    #[cfg(feature = "rocksdb")]
    pub fn open_rocksdb_auto_kek_from_env<P: AsRef<std::path::Path>>(path: P) -> Result<Self, StoreError> {
        let kek = kek::kek_from_env()?;
        Self::open_rocksdb_auto_with_kek(path, kek)
    }

    /// [`open_rocksdb_auto`](Self::open_rocksdb_auto) with an optional external KEK
    /// ([`new_auto_with_kek`](Self::new_auto_with_kek)). The mem-mcp daemon opens its store
    /// through this.
    #[cfg(feature = "rocksdb")]
    pub fn open_rocksdb_auto_with_kek<P: AsRef<std::path::Path>>(
        path: P,
        kek: Option<zeroize::Zeroizing<[u8; kek::KEK_LEN]>>,
    ) -> Result<Self, StoreError> {
        let kv = crate::rocks::RocksKv::open(path, ALL_CFS).map_err(StoreError::Backend)?;
        Self::new_auto_with_kek(Box::new(kv), kek)
    }

    /// L9-WP15: use an external KEK for the tenant keyring. Every entry still in clear is
    /// re-wrapped now (an existing store upgrades on its first open with the KEK), and from here
    /// on every entry is written wrapped. A wrapped entry that does not open with this KEK is an
    /// error (fail closed), never a silent fresh key.
    pub fn with_kek(mut self, kek: zeroize::Zeroizing<[u8; kek::KEK_LEN]>) -> Result<Self, StoreError> {
        self.kek = Some(kek);
        let mut rewrapped = false;
        for (tenant, _) in self.kv.kv_iter_cf(cf::KEYS).map_err(StoreError::Backend)? {
            let tenant = String::from_utf8(tenant)
                .map_err(|_| StoreError::Crypto("keyring tenant is not UTF-8".into()))?;
            if let Some(raw) = self.raw_keyring_entry(&tenant)? {
                if raw.key.is_some() {
                    self.put_keyring_entry(&tenant, &raw)?;
                    rewrapped = true;
                } else if raw.wrapped.is_some() {
                    // Proves the KEK opens this store before anything is written with it.
                    self.keyring_entry(&tenant)?;
                }
            }
        }
        if rewrapped {
            // The clear keys just overwritten would otherwise survive in older SST files (and
            // the WAL) until RocksDB compacts on its own.
            self.kv.kv_purge_overwritten(cf::KEYS).map_err(StoreError::Backend)?;
        }
        Ok(self)
    }

    /// Whether the keyring is held under an external KEK.
    pub fn has_kek(&self) -> bool {
        self.kek.is_some()
    }

    // ---- crypto-shred keyring (WP-1.6) ----

    fn raw_keyring_entry(&self, tenant: &str) -> Result<Option<shred::KeyringEntry>, StoreError> {
        match self.kv.kv_get(cf::KEYS, tenant.as_bytes()).map_err(StoreError::Backend)? {
            None => Ok(None),
            Some(bytes) => Ok(Some(
                serde_json::from_slice(&bytes).map_err(|e| StoreError::Serde(e.to_string()))?,
            )),
        }
    }

    /// The tenant's entry with its key in clear (in memory only): a wrapped key is unwrapped with
    /// the KEK, and a wrapped key with no KEK set is an error.
    fn keyring_entry(&self, tenant: &str) -> Result<Option<shred::KeyringEntry>, StoreError> {
        let Some(mut e) = self.raw_keyring_entry(tenant)? else {
            return Ok(None);
        };
        if let Some(w) = e.wrapped.take() {
            let kek = self.kek.as_ref().ok_or_else(|| {
                StoreError::Crypto(format!(
                    "the keyring is wrapped under an external KEK; set {}",
                    kek::KEK_FILE_ENV
                ))
            })?;
            let key = kek::unwrap(kek, tenant, e.gen, &w)?;
            e.key = Some(hex::encode(&key[..]));
        }
        Ok(Some(e))
    }

    /// Write an entry: wrapped under the KEK when one is set (never in clear), as is otherwise.
    fn put_keyring_entry(&self, tenant: &str, entry: &shred::KeyringEntry) -> Result<(), StoreError> {
        let stored = match (&self.kek, &entry.key) {
            (Some(kek), Some(key_hex)) => {
                let key = zeroize::Zeroizing::new(
                    hex::decode(key_hex).map_err(|e| StoreError::Crypto(format!("keyring hex: {e}")))?,
                );
                shred::KeyringEntry { gen: entry.gen, key: None, wrapped: Some(kek::wrap(kek, tenant, entry.gen, &key)?) }
            }
            _ => shred::KeyringEntry { gen: entry.gen, key: entry.key.clone(), wrapped: None },
        };
        let bytes = serde_json::to_vec(&stored).map_err(|e| StoreError::Serde(e.to_string()))?;
        self.kv.kv_put(cf::KEYS, tenant.as_bytes(), &bytes).map_err(StoreError::Backend)
    }

    /// The tenant's live (generation, master key), minting generation 1 — or
    /// the next generation after a shred — on first use.
    fn ensure_tenant_key(&self, tenant: &str) -> Result<(u32, [u8; shred::KEY_LEN]), StoreError> {
        let (gen, existing) = match self.keyring_entry(tenant)? {
            Some(e) => (e.gen, e.key_bytes()?),
            None => (0, None),
        };
        if let Some(key) = existing {
            return Ok((gen, key));
        }
        // Absent or shredded: mint the next generation with fresh key material.
        let key = shred::generate_key()?;
        let entry = shred::KeyringEntry { gen: gen + 1, key: Some(hex::encode(key)), wrapped: None };
        self.put_keyring_entry(tenant, &entry)?;
        Ok((gen + 1, key))
    }

    /// Crypto-shred a tenant: destroy its key material (WP-1.6, decision #10).
    /// Every payload sealed under the destroyed generation becomes permanently
    /// unreadable — reads return `None`/skip, as if forgotten — while the
    /// ciphertext itself stays put (it can keep federating). The generation
    /// counter survives, so a tenant that writes again gets a *fresh* key under
    /// the next generation and its pre-shred history stays lost. Returns
    /// whether live key material existed.
    pub fn shred_tenant(&self, tenant: &str) -> Result<bool, StoreError> {
        match self.keyring_entry(tenant)? {
            None => Ok(false),
            Some(e) => {
                let existed = e.key.is_some();
                self.put_keyring_entry(tenant, &shred::KeyringEntry { gen: e.gen, key: None, wrapped: None })?;
                // Its nodes now read as forgotten, so they leave the tenant index.
                if let Some(ix) = self.tenant_index_write()?.as_mut() {
                    ix.remove(tenant);
                }
                Ok(existed)
            }
        }
    }

    /// One-shot WP-6 migration: seal every pre-WP-6 **plaintext** edge and
    /// meta row in place under its owning tenant's key. Chosen over
    /// rebuild-from-ingest because only the Derived plane is rebuildable —
    /// Asserted-plane edges (signed propose/confirm proposals) exist nowhere
    /// but in this store, so they must be re-encrypted, not re-derived.
    ///
    /// Properties:
    /// - **Marker-gated**: once complete, a `__shred_seal_v2_done` row in the
    ///   META cf short-circuits every later call to a single point read
    ///   ([`new_auto`](Self::new_auto) runs this on every encrypted open).
    /// - **Idempotent**: already-sealed rows are skipped by shape, so a crash
    ///   mid-migration (marker unwritten) safely re-runs.
    /// - **Per-tenant**: each row is sealed under its own tenant's live key
    ///   (edges via their `from`/`to` endpoint, meta via its `prefix:{tenant}`
    ///   key shape), minting keys for tenants that never wrote a node.
    /// - Rows whose tenant cannot be determined are left plaintext and
    ///   **counted** in the report — the marker is still written (those rows
    ///   are unprotectable dangling data, and re-scanning every open would
    ///   not change that).
    pub fn migrate_seal_v2(&self) -> Result<SealMigrationReport, StoreError> {
        if !self.encrypt_at_rest {
            return Err(StoreError::Crypto("seal migration requires an encrypted store".into()));
        }
        if self.kv.kv_get(cf::META, SEAL_V2_MARKER_KEY).map_err(StoreError::Backend)?.is_some() {
            return Ok(SealMigrationReport { already_done: true, ..Default::default() });
        }
        let mut report = SealMigrationReport::default();
        let empty_batch = HashMap::new();
        for cf_name in [cf::EDGES_OUT, cf::EDGES_IN] {
            for (k, v) in self.kv.kv_iter_cf(cf_name).map_err(StoreError::Backend)? {
                if shred::parse_envelope(&v).is_some() {
                    continue; // already sealed
                }
                let edge: Edge = serde_json::from_slice(&v).map_err(|e| StoreError::Serde(e.to_string()))?;
                let tenant = match self.edge_tenant(&edge, &empty_batch) {
                    Ok(t) => t,
                    // Dangling edge, both endpoints gone: unprotectable — count it.
                    Err(StoreError::Crypto(_)) => {
                        report.skipped_unknown_tenant += 1;
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                let (gen, master) = self.ensure_tenant_key(&tenant)?;
                let sealed = shred::seal_at(&master, &tenant, gen, cf_name, &k, &v)?;
                self.kv.kv_put(cf_name, &k, &sealed).map_err(StoreError::Backend)?;
                report.edges_sealed += 1;
            }
        }
        for (k, v) in self.kv.kv_iter_cf(cf::META).map_err(StoreError::Backend)? {
            if k == SEAL_V2_MARKER_KEY || shred::parse_envelope(&v).is_some() {
                continue;
            }
            // Meta keys are `prefix:{tenant}` (derived_watermark:, anchor:,
            // chain_anchor:) — the tenant is the suffix after the first ':'.
            let tenant = k
                .iter()
                .position(|&b| b == b':')
                .and_then(|i| std::str::from_utf8(&k[i + 1..]).ok())
                .filter(|t| !t.is_empty());
            let Some(tenant) = tenant else {
                report.skipped_unknown_tenant += 1;
                continue;
            };
            let (gen, master) = self.ensure_tenant_key(tenant)?;
            let sealed = shred::seal_at(&master, tenant, gen, cf::META, &k, &v)?;
            self.kv.kv_put(cf::META, &k, &sealed).map_err(StoreError::Backend)?;
            report.meta_sealed += 1;
        }
        self.kv
            .kv_put(cf::META, SEAL_V2_MARKER_KEY, b"1")
            .map_err(StoreError::Backend)?;
        Ok(report)
    }

    /// Serialize a node for storage: plaintext JSON, or a sealed envelope when
    /// encrypting at rest.
    fn encode_node(&self, node: &N) -> Result<Vec<u8>, StoreError> {
        let plain = serde_json::to_vec(node).map_err(|e| StoreError::Serde(e.to_string()))?;
        if !self.encrypt_at_rest {
            return Ok(plain);
        }
        let tenant = node.tenant();
        let (gen, key) = self.ensure_tenant_key(tenant)?;
        shred::seal(&key, tenant, gen, &node.id(), &plain)
    }

    /// Decode a stored node value. `Ok(None)` means the value is sealed under a
    /// destroyed key (the tenant was crypto-shredded — its generation's key
    /// material is gone, or the whole keyring row is). An authentication
    /// failure under the *live* matching generation is a hard error: that is
    /// tampering, not forgetting.
    fn decode_node(&self, id: &ContentHash, bytes: &[u8]) -> Result<Option<N>, StoreError> {
        let Some(env) = shred::parse_envelope(bytes) else {
            return Ok(Some(serde_json::from_slice(bytes).map_err(|e| StoreError::Serde(e.to_string()))?));
        };
        let Some(entry) = self.keyring_entry(&env.tenant)? else {
            return Ok(None);
        };
        let Some(key) = entry.key_bytes()? else {
            return Ok(None);
        };
        if entry.gen != env.kgen {
            return Ok(None);
        }
        let plain = shred::open(&key, &env, id)?;
        Ok(Some(serde_json::from_slice(&plain).map_err(|e| StoreError::Serde(e.to_string()))?))
    }

    // ---- edge/meta sealing (ENCRYPT-S1 WP-6) ----

    /// The tenant that owns a stored node, WITHOUT decrypting it: a sealed
    /// envelope carries its tenant label in the clear (the reader must know
    /// which key to fetch), and a plaintext node carries its repo. `None` if
    /// the node isn't stored. Works even for crypto-shredded nodes — an edge
    /// written after its endpoint's shred still resolves to the right tenant
    /// (and gets sealed under that tenant's next-generation key).
    fn stored_node_tenant(&self, id: &ContentHash) -> Result<Option<String>, StoreError> {
        let Some(bytes) = self.kv.kv_get(cf::NODES, id.as_bytes()).map_err(StoreError::Backend)? else {
            return Ok(None);
        };
        if let Some(env) = shred::parse_envelope(&bytes) {
            return Ok(Some(env.tenant));
        }
        let n: N = serde_json::from_slice(&bytes).map_err(|e| StoreError::Serde(e.to_string()))?;
        Ok(Some(n.tenant().to_string()))
    }

    /// The tenant an edge is sealed under: the tenant of its `from` (asserting)
    /// endpoint, falling back to `to`. `batch` lets `commit` resolve endpoints
    /// that arrive in the same atomic write. Only called when encrypting at
    /// rest — there, an edge with no known endpoint is unprotectable and is
    /// rejected rather than silently stored in the clear.
    fn edge_tenant(&self, edge: &Edge, batch: &HashMap<ContentHash, String>) -> Result<String, StoreError> {
        for id in [&edge.from, &edge.to] {
            if let Some(t) = batch.get(id) {
                return Ok(t.clone());
            }
            if let Some(t) = self.stored_node_tenant(id)? {
                return Ok(t);
            }
        }
        Err(StoreError::Crypto(format!(
            "cannot seal edge {} -> {}: neither endpoint is in the store, so no tenant key applies",
            edge.from.to_hex(),
            edge.to.to_hex()
        )))
    }

    /// The two `KvOp::Put`s an edge write expands to (out- and in-adjacency),
    /// sealing each row under the owning tenant's key when encrypting at rest.
    /// The AAD binds tenant ‖ cf ‖ storage-key, so the two rows carry distinct
    /// ciphertexts and neither can be replayed into the other's slot.
    fn edge_put_ops(&self, edge: &Edge, batch: &HashMap<ContentHash, String>) -> Result<[KvOp; 2], StoreError> {
        let plain = serde_json::to_vec(edge).map_err(|e| StoreError::Serde(e.to_string()))?;
        let (out_key, in_key) = (edge.key(), Self::in_key(edge));
        let (out_val, in_val) = if self.encrypt_at_rest {
            let tenant = self.edge_tenant(edge, batch)?;
            let (gen, key) = self.ensure_tenant_key(&tenant)?;
            (
                shred::seal_at(&key, &tenant, gen, cf::EDGES_OUT, &out_key, &plain)?,
                shred::seal_at(&key, &tenant, gen, cf::EDGES_IN, &in_key, &plain)?,
            )
        } else {
            (plain.clone(), plain)
        };
        Ok([
            KvOp::Put { cf: cf::EDGES_OUT.into(), key: out_key, value: out_val },
            KvOp::Put { cf: cf::EDGES_IN.into(), key: in_key, value: in_val },
        ])
    }

    /// Decode a stored edge value. `Ok(None)` means sealed under a destroyed
    /// key — the tenant was crypto-shredded, so its relationships read as
    /// forgotten (same contract as [`decode_node`](Self::decode_node)); a
    /// failure under the live matching generation is tampering and errors.
    /// `keys` caches keyring lookups across one scan.
    fn decode_edge(
        &self,
        cf: &str,
        key: &[u8],
        bytes: &[u8],
        keys: &mut HashMap<String, Option<(u32, [u8; shred::KEY_LEN])>>,
    ) -> Result<Option<Edge>, StoreError> {
        let Some(env) = shred::parse_envelope(bytes) else {
            return Ok(Some(serde_json::from_slice(bytes).map_err(|e| StoreError::Serde(e.to_string()))?));
        };
        let live = match keys.get(&env.tenant) {
            Some(cached) => *cached,
            None => {
                let live = match self.keyring_entry(&env.tenant)? {
                    None => None,
                    Some(e) => e.key_bytes()?.map(|k| (e.gen, k)),
                };
                keys.insert(env.tenant.clone(), live);
                live
            }
        };
        let Some((gen, master)) = live else { return Ok(None) };
        if gen != env.kgen {
            return Ok(None);
        }
        let plain = shred::open_at(&master, &env, cf, key)?;
        Ok(Some(serde_json::from_slice(&plain).map_err(|e| StoreError::Serde(e.to_string()))?))
    }

    // ---- nodes ----

    /// Insert (or overwrite-in-place) a node. Content-addressing means an
    /// overwrite with the same id carries the same identity-bearing content;
    /// only advisory fields (embedding, confidence, status) can differ.
    pub fn put_node(&self, node: &N) -> Result<ContentHash, StoreError> {
        let id = node.id();
        let bytes = self.encode_node(node)?;
        self.kv
            .kv_put(cf::NODES, id.as_bytes(), &bytes)
            .map_err(StoreError::Backend)?;
        self.index_written_nodes([(node.tenant(), id)])?;
        Ok(id)
    }

    /// `Ok(None)` for absent nodes — and for crypto-shredded ones (WP-1.6):
    /// a tenant whose key was destroyed reads as forgotten.
    pub fn get_node(&self, id: &ContentHash) -> Result<Option<N>, StoreError> {
        match self.kv.kv_get(cf::NODES, id.as_bytes()).map_err(StoreError::Backend)? {
            None => Ok(None),
            Some(bytes) => self.decode_node(id, &bytes),
        }
    }

    pub fn has_node(&self, id: &ContentHash) -> Result<bool, StoreError> {
        self.kv.kv_exists(cf::NODES, id.as_bytes()).map_err(StoreError::Backend)
    }

    pub fn node_count(&self) -> Result<usize, StoreError> {
        self.kv.kv_count_cf(cf::NODES).map_err(StoreError::Backend)
    }

    pub fn edge_count(&self) -> Result<usize, StoreError> {
        self.kv.kv_count_cf(cf::EDGES_OUT).map_err(StoreError::Backend)
    }

    // ---- tenant index ----

    fn tenant_index_write(&self) -> Result<std::sync::RwLockWriteGuard<'_, Option<TenantIndex>>, StoreError> {
        self.tenant_index
            .write()
            .map_err(|_| StoreError::Backend("tenant index lock poisoned".into()))
    }

    /// Record nodes that were just durably written. A no-op until the index has
    /// been built: the build scans the backend, so it sees them anyway. Called
    /// AFTER the backend write, and the build holds the write lock across its
    /// scan, so a node can be indexed twice (harmless, it is a set) but never
    /// missed.
    fn index_written_nodes<'t>(
        &self,
        written: impl IntoIterator<Item = (&'t str, ContentHash)>,
    ) -> Result<(), StoreError> {
        if let Some(ix) = self.tenant_index_write()?.as_mut() {
            for (tenant, id) in written {
                match ix.get_mut(tenant) {
                    Some(ids) => {
                        ids.insert(id);
                    }
                    None => {
                        ix.insert(tenant.to_string(), BTreeSet::from([id]));
                    }
                }
            }
        }
        Ok(())
    }

    /// Run `f` over the tenant index, building it first if this is the first
    /// use. The build is the one full node scan a process pays; every later call
    /// takes a shared lock and reads memory.
    fn with_tenant_index<T>(&self, f: impl FnOnce(&TenantIndex) -> T) -> Result<T, StoreError> {
        {
            let guard = self
                .tenant_index
                .read()
                .map_err(|_| StoreError::Backend("tenant index lock poisoned".into()))?;
            if let Some(ix) = guard.as_ref() {
                return Ok(f(ix));
            }
        }
        let mut guard = self.tenant_index_write()?;
        // Another caller may have built it while this one waited for the lock.
        let ix = match guard.take() {
            Some(ix) => ix,
            None => {
                let mut ix = TenantIndex::new();
                for n in self.all_nodes()? {
                    ix.entry(n.tenant().to_string()).or_default().insert(n.id());
                }
                ix
            }
        };
        let out = f(&ix);
        *guard = Some(ix);
        Ok(out)
    }

    /// Build the tenant index now instead of on the first tenant-scoped read. A
    /// long-running server calls this once at startup (off the request path) so
    /// no caller pays for the scan. Idempotent.
    pub fn warm_tenant_index(&self) -> Result<(), StoreError> {
        self.with_tenant_index(|_| ())
    }

    /// The ids of every readable node `tenant` owns, id-sorted. No backend read
    /// once the index is built.
    pub fn tenant_node_ids(&self, tenant: &str) -> Result<Vec<ContentHash>, StoreError> {
        self.with_tenant_index(|ix| ix.get(tenant).map(|ids| ids.iter().copied().collect()).unwrap_or_default())
    }

    /// How many readable nodes `tenant` owns.
    pub fn tenant_node_count(&self, tenant: &str) -> Result<usize, StoreError> {
        self.with_tenant_index(|ix| ix.get(tenant).map(|ids| ids.len()).unwrap_or(0))
    }

    /// Every tenant that owns at least one readable node, name-sorted.
    pub fn tenants(&self) -> Result<Vec<String>, StoreError> {
        self.with_tenant_index(|ix| ix.iter().filter(|(_, ids)| !ids.is_empty()).map(|(t, _)| t.clone()).collect())
    }

    /// Every readable node `tenant` owns, id-sorted: one point read per node,
    /// so the cost is the tenant, not the store. Equal to filtering
    /// [`all_nodes`](Self::all_nodes) by tenant.
    pub fn tenant_nodes(&self, tenant: &str) -> Result<Vec<N>, StoreError> {
        let ids = self.tenant_node_ids(tenant)?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(n) = self.get_node(&id)? {
                out.push(n);
            }
        }
        Ok(out)
    }

    /// The ids of stored nodes whose lowercase hex id starts with `hex_prefix`,
    /// id-sorted, WITHOUT decoding any node: a seek on the whole bytes of the
    /// prefix, then a filter for an odd trailing digit. Tenant-blind and
    /// includes unreadable (shredded) nodes, so a caller must still load each
    /// candidate and apply its own visibility rule. Text that is not lowercase
    /// hex matches nothing.
    pub fn node_ids_with_hex_prefix(&self, hex_prefix: &str) -> Result<Vec<ContentHash>, StoreError> {
        if !hex_prefix.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) || hex_prefix.len() > 64 {
            return Ok(Vec::new());
        }
        let whole = &hex_prefix[..hex_prefix.len() / 2 * 2];
        let seek = hex::decode(whole).map_err(|e| StoreError::Serde(e.to_string()))?;
        let mut out = Vec::new();
        for (k, _) in self.kv.kv_scan_prefix(cf::NODES, &seek).map_err(StoreError::Backend)? {
            let id_bytes: [u8; 32] = k
                .as_slice()
                .try_into()
                .map_err(|_| StoreError::Serde("node key is not a 32-byte content hash".into()))?;
            let id = ContentHash(id_bytes);
            if id.to_hex().starts_with(hex_prefix) {
                out.push(id);
            }
        }
        Ok(out)
    }

    /// Write a consistent point-in-time snapshot of the store to `dest` (which
    /// must not already exist). For the RocksDB backend this is a cheap,
    /// hard-linked recovery point; the in-memory backend reports `Unsupported`.
    /// The snapshot is a complete, independently-openable store (sealed values +
    /// keyring carried verbatim — no decryption involved). The daemon uses this
    /// to keep rolling recovery points so an unclean death can't strand the only
    /// on-disk copy.
    pub fn checkpoint<P: AsRef<std::path::Path>>(&self, dest: P) -> Result<(), StoreError> {
        self.kv.kv_checkpoint(dest.as_ref()).map_err(StoreError::Backend)
    }

    /// Deserialize every node. A scan and decode of the whole store — for
    /// CLI/report use and one-off builds only, never per request: a read scoped
    /// to one tenant uses [`tenant_nodes`](Self::tenant_nodes). Crypto-shredded nodes (sealed, key destroyed)
    /// are skipped — forgotten, not an error.
    pub fn all_nodes(&self) -> Result<Vec<N>, StoreError> {
        let mut out = Vec::new();
        for (k, v) in self.kv.kv_iter_cf(cf::NODES).map_err(StoreError::Backend)? {
            let id_bytes: [u8; 32] = k
                .as_slice()
                .try_into()
                .map_err(|_| StoreError::Serde("node key is not a 32-byte content hash".into()))?;
            if let Some(node) = self.decode_node(&ContentHash(id_bytes), &v)? {
                out.push(node);
            }
        }
        Ok(out)
    }

    /// Every edge in the store (one scan of the out-edge CF), O(edges). For
    /// CLI/report use only, never per request: walk from a node with
    /// [`out_edges`](Self::out_edges) / [`in_edges`](Self::in_edges) instead.
    pub fn all_edges(&self) -> Result<Vec<Edge>, StoreError> {
        self.scan_prefix(cf::EDGES_OUT, &[])
    }

    // ---- operational meta (cursor, freshness watermark) ----

    /// Store a small operational value (not part of the graph) owned by
    /// `tenant` — the freshness watermark and sync anchors are per-repo state,
    /// and WP-6 seals them under that repo's key so a crypto-shred forgets a
    /// tenant's freshness/anchor trail along with its nodes and edges.
    pub fn put_meta(&self, tenant: &str, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        let bytes = if self.encrypt_at_rest {
            let (gen, master) = self.ensure_tenant_key(tenant)?;
            shred::seal_at(&master, tenant, gen, cf::META, key, value)?
        } else {
            value.to_vec()
        };
        self.kv.kv_put(cf::META, key, &bytes).map_err(StoreError::Backend)
    }

    /// `Ok(None)` for absent values — and for values sealed under a destroyed
    /// key (the owning tenant was crypto-shredded). Plaintext (pre-WP-6)
    /// values pass through unchanged.
    pub fn get_meta(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(bytes) = self.kv.kv_get(cf::META, key).map_err(StoreError::Backend)? else {
            return Ok(None);
        };
        let Some(env) = shred::parse_envelope(&bytes) else {
            return Ok(Some(bytes));
        };
        let Some(entry) = self.keyring_entry(&env.tenant)? else {
            return Ok(None);
        };
        let Some(master) = entry.key_bytes()? else {
            return Ok(None);
        };
        if entry.gen != env.kgen {
            return Ok(None);
        }
        Ok(Some(shred::open_at(&master, &env, cf::META, key)?))
    }

    // ---- edges ----

    fn in_key(edge: &Edge) -> Vec<u8> {
        let mut k = Vec::with_capacity(65);
        k.extend_from_slice(edge.to.as_bytes());
        k.extend_from_slice(edge.from.as_bytes());
        k.push(edge.kind.tag());
        k
    }

    /// The stored edge with the same identity key (from, to, kind), if any.
    fn stored_edge(&self, edge: &Edge) -> Result<Option<Edge>, StoreError> {
        Ok(self
            .out_edges(&edge.from)?
            .into_iter()
            .find(|e| e.to == edge.to && e.kind == edge.kind))
    }

    /// A quarantined (proposal) write must never demote or overwrite an existing
    /// load-bearing edge with the same identity key. MEM-B-009: `Edge::key()` is
    /// only `from‖to‖kind`, so `memory.propose_edge` (or a re-signed edge in a
    /// merge diff) would otherwise silently clobber a confirmed, deterministically
    /// ingested edge — flipping `quarantined` back to true and replacing its
    /// provenance — which erases canonical structure from every agent-facing view.
    /// Quarantine is therefore monotone downward: once confirmed, a proposal
    /// cannot re-quarantine it. Mirrors the CRDT merge's `local && remote` rule.
    fn is_demoting_write(&self, edge: &Edge) -> Result<bool, StoreError> {
        if !edge.quarantined {
            return Ok(false);
        }
        Ok(matches!(self.stored_edge(edge)?, Some(existing) if !existing.quarantined))
    }

    /// Add an edge. Written to both the out- and in-adjacency CFs in one atomic
    /// batch so a half-written edge can never be observed. Idempotent by
    /// (from, to, kind). When encrypting at rest the value is sealed under the
    /// `from` endpoint's tenant key (fallback: `to`) — see `shred` module docs.
    ///
    /// A quarantined write over an already-confirmed edge is a no-op (MEM-B-009):
    /// proposals never demote load-bearing edges.
    pub fn add_edge(&self, edge: &Edge) -> Result<(), StoreError> {
        if self.is_demoting_write(edge)? {
            return Ok(());
        }
        let ops = self.edge_put_ops(edge, &HashMap::new())?;
        self.kv.kv_write_batch(&ops).map_err(StoreError::Backend)
    }

    /// Atomically commit a batch of nodes and edges (the unit a memory-diff
    /// merge or an ingest tick uses). Edges may reference nodes arriving in
    /// the same batch — tenant resolution sees them before they are written.
    pub fn commit(&self, nodes: &[N], edges: &[Edge]) -> Result<(), StoreError> {
        let mut ops = Vec::with_capacity(nodes.len() + edges.len() * 2);
        let mut batch_tenants: HashMap<ContentHash, String> = HashMap::with_capacity(nodes.len());
        for n in nodes {
            let bytes = self.encode_node(n)?;
            batch_tenants.insert(n.id(), n.tenant().to_string());
            ops.push(KvOp::Put {
                cf: cf::NODES.into(),
                key: n.id().as_bytes().to_vec(),
                value: bytes,
            });
        }
        for e in edges {
            // MEM-B-009: a re-signed quarantined edge in a merge diff must not
            // clobber a confirmed edge with the same key.
            if self.is_demoting_write(e)? {
                continue;
            }
            ops.extend(self.edge_put_ops(e, &batch_tenants)?);
        }
        self.kv.kv_write_batch(&ops).map_err(StoreError::Backend)?;
        self.index_written_nodes(batch_tenants.iter().map(|(id, tenant)| (tenant.as_str(), *id)))
    }

    fn scan_prefix(&self, cf: &str, prefix: &[u8]) -> Result<Vec<Edge>, StoreError> {
        let mut out = Vec::new();
        let mut keys = HashMap::new();
        // A backend seek, not a filtered scan: the edges of one node must cost
        // that node's degree, however many edges the store holds.
        for (k, v) in self.kv.kv_scan_prefix(cf, prefix).map_err(StoreError::Backend)? {
            // Crypto-shredded edges decode to None: forgotten, not an error.
            if let Some(e) = self.decode_edge(cf, &k, &v, &mut keys)? {
                out.push(e);
            }
        }
        Ok(out)
    }

    /// Edges leaving `from`.
    pub fn out_edges(&self, from: &ContentHash) -> Result<Vec<Edge>, StoreError> {
        self.scan_prefix(cf::EDGES_OUT, from.as_bytes())
    }

    /// Edges entering `to`.
    pub fn in_edges(&self, to: &ContentHash) -> Result<Vec<Edge>, StoreError> {
        self.scan_prefix(cf::EDGES_IN, to.as_bytes())
    }

    /// BFS over out-edges of a single kind. Returns reachable node ids (excluding
    /// the start). Cycle-safe via a visited set — important because supersession
    /// is *supposed* to be acyclic but we must never loop even if a bad edge
    /// slips in.
    pub fn reachable_via(&self, start: &ContentHash, kind: EdgeKind) -> Result<Vec<ContentHash>, StoreError> {
        let mut seen: HashSet<ContentHash> = HashSet::new();
        let mut queue: VecDeque<ContentHash> = VecDeque::new();
        queue.push_back(*start);
        seen.insert(*start);
        let mut result = Vec::new();
        while let Some(cur) = queue.pop_front() {
            for e in self.out_edges(&cur)? {
                if e.kind == kind && seen.insert(e.to) {
                    result.push(e.to);
                    queue.push_back(e.to);
                }
            }
        }
        Ok(result)
    }

    /// Would adding `from -supersedes-> to` create a cycle? (i.e. is `from`
    /// already reachable from `to` via Supersedes?) Enforces the TLA+
    /// `SupersededDag.Acyclic` invariant at the write boundary.
    pub fn would_cycle_supersedes(&self, from: &ContentHash, to: &ContentHash) -> Result<bool, StoreError> {
        Ok(self.reachable_via(to, EdgeKind::Supersedes)?.contains(from))
    }
}

/// What [`MemoryDagStore::confirm_edge`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmOutcome {
    /// The edge was quarantined and is now load-bearing. For a `Supersedes`
    /// edge this includes the status transition (routed through
    /// `apply_supersession`).
    Confirmed,
    /// The edge was already load-bearing — idempotent no-op.
    AlreadyConfirmed,
    /// No such edge.
    NotFound,
}

impl MemoryDagStore<MemoryNode> {
    /// Promote a quarantined (proposed) edge to load-bearing (MEM-S4 WP-4.1,
    /// the confirm half of the propose→quarantine→confirm lifecycle, R1).
    /// Identified by (from, to, kind) — the edge's identity key. The
    /// `quarantined` flag is outside the signed message (`Edge::key`), so
    /// flipping it preserves the proposer's signature. Confirming a
    /// `Supersedes` edge routes through [`apply_supersession`]
    /// (cycle-guarded, atomic edge+status), so a proposal can never transition
    /// anyone's status before confirmation.
    ///
    /// PBA-L6b-002 pass 2: `now_ms` is the confirmation clock. A confirmed
    /// `Supersedes` is stamped with it (`provenance.at = now_ms`, hence the
    /// target's `valid_to`), NOT the proposal's unsigned, caller-chosen timestamp
    /// — a proposal backdated to t=1 used to erase its target from every `as_of`.
    pub fn confirm_edge(
        &self,
        from: &ContentHash,
        to: &ContentHash,
        kind: EdgeKind,
        now_ms: u64,
    ) -> Result<ConfirmOutcome, SupersessionError> {
        let Some(mut edge) = self
            .out_edges(from)?
            .into_iter()
            .find(|e| e.to == *to && e.kind == kind)
        else {
            return Ok(ConfirmOutcome::NotFound);
        };
        if !edge.quarantined {
            return Ok(ConfirmOutcome::AlreadyConfirmed);
        }
        edge.quarantined = false;
        if edge.kind == EdgeKind::Supersedes {
            edge.provenance.at = now_ms;
            self.apply_supersession(&edge)?;
        } else {
            self.add_edge(&edge)?;
        }
        Ok(ConfirmOutcome::Confirmed)
    }

    /// Apply a supersession (WP-1.4): write `from -Supersedes-> to` and
    /// transition the target Active → Superseded (stamping `valid_to` from the
    /// edge's provenance time) in ONE atomic batch — a reader can never observe
    /// the edge without the status, or vice versa.
    ///
    /// This is the runtime image of the TLA+ `SupersededDag.Supersede` action:
    /// both endpoints must exist, self-supersession is rejected, the
    /// `would_cycle_supersedes` guard preserves `Acyclic`, and the transition
    /// preserves `LatestWellDefined` (an Active node has no incoming
    /// supersedes edge). Re-applying the same edge is idempotent: the edge
    /// rewrites in place and an already-superseded target keeps its original
    /// `status`/`valid_to`. Quarantined edges are rejected — a proposal must be
    /// confirmed (de-quarantined) before it can change anyone's status.
    pub fn apply_supersession(&self, edge: &Edge) -> Result<SupersessionReport, SupersessionError> {
        if edge.kind != EdgeKind::Supersedes {
            return Err(SupersessionError::NotSupersedes(edge.kind));
        }
        if edge.quarantined {
            return Err(SupersessionError::Quarantined);
        }
        if edge.from == edge.to {
            return Err(SupersessionError::SelfSupersede);
        }
        if !self.has_node(&edge.from)? {
            return Err(SupersessionError::MissingNode(edge.from.to_hex()));
        }
        let mut target = self
            .get_node(&edge.to)?
            .ok_or_else(|| SupersessionError::MissingNode(edge.to.to_hex()))?;
        // MEM-B-010: plane/tier guard. An Asserted-plane supersession must not
        // retract a Derived-plane node — the two planes are not interchangeable
        // authorities. `apply_diff`/`merge_bundle` verify only the edge signature,
        // so without this a keyholder could assert a throwaway Asserted edge and
        // supersede any `DerivedDeterministic` node (stamping an attacker-chosen
        // `valid_to`), retroactively hiding it from `as_of` replay.
        if edge.plane == mem_core::Plane::Asserted && target.plane == mem_core::Plane::Derived {
            return Err(SupersessionError::PlaneViolation);
        }
        if self.would_cycle_supersedes(&edge.from, &edge.to)? {
            return Err(SupersessionError::Cycle);
        }

        let transitioned = target.status == mem_core::Status::Active;
        // Sealed under the from-endpoint's tenant key when encrypting at rest
        // (both endpoints are guaranteed present by the guards above).
        let mut ops: Vec<KvOp> = self.edge_put_ops(edge, &HashMap::new())?.into();
        if transitioned {
            target.status = mem_core::Status::Superseded;
            // PBA-L6b-002 follow-up: the edge time is unsigned and caller-chosen;
            // never let it end the target's validity before it began (a backdated
            // edge would drop the node from as_of snapshots it was valid in).
            target.valid_to = Some(edge.provenance.at.max(target.valid_from));
            // status/valid_to are excluded from compute_id, so this overwrites in
            // place (sealed under the tenant's key when encrypting at rest).
            let node_bytes = self.encode_node(&target)?;
            ops.push(KvOp::Put { cf: cf::NODES.into(), key: edge.to.as_bytes().to_vec(), value: node_bytes });
        }
        self.kv.kv_write_batch(&ops).map_err(StoreError::Backend)?;
        Ok(SupersessionReport { transitioned })
    }

    /// Overwrite a node's advisory `status` (and optionally `valid_to`) in place.
    /// `status`/`valid_to` are outside `compute_id`, so the node id is preserved —
    /// this is an advisory update, not a new node. Returns `true` if the node
    /// existed and its status actually changed. Used by the in-flight branch layer
    /// (ADR-09 B.3) to archive merged/deleted branch nodes.
    pub fn set_node_status(
        &self,
        id: &ContentHash,
        status: mem_core::Status,
        valid_to: Option<mem_core::Timestamp>,
    ) -> Result<bool, StoreError> {
        let mut node = match self.get_node(id)? {
            Some(n) => n,
            None => return Ok(false),
        };
        if node.status == status {
            return Ok(false);
        }
        node.status = status;
        if valid_to.is_some() {
            node.valid_to = valid_to;
        }
        let node_bytes = self.encode_node(&node)?;
        self.kv
            .kv_write_batch(&[KvOp::Put { cf: cf::NODES.into(), key: id.as_bytes().to_vec(), value: node_bytes }])
            .map_err(StoreError::Backend)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kv::InMemoryKv;
    use mem_core::{
        Edge, EdgeKind, EdgeMethod, EdgeProvenance, MemoryNode, NodeKind, Plane, SourceRef, Status,
        TrustTier, SCHEMA_VERSION,
    };

    pub(super) fn node(content: &str) -> MemoryNode {
        MemoryNode {
            schema_version: SCHEMA_VERSION,
            plane: Plane::Derived,
            kind: NodeKind::Commit,
            repo: "r".into(),
            author: "ingest".into(),
            source_ref: SourceRef::DagNative { key: content.into() },
            content: content.as_bytes().to_vec(),
            valid_from: 0,
            valid_to: None,
            observed_at: 0,
            trust_tier: TrustTier::DerivedDeterministic,
            signature: None,
            embedding: None,
            confidence: vec![],
            anchors: vec![],
            status: Status::Active,
        }
    }

    fn edge(from: &MemoryNode, to: &MemoryNode, kind: EdgeKind) -> Edge {
        Edge {
            from: from.compute_id(),
            to: to.compute_id(),
            kind,
            plane: Plane::Derived,
            trust_tier: TrustTier::DerivedDeterministic,
            provenance: EdgeProvenance {
                method: EdgeMethod::Ingest,
                asserter: "ingest".into(),
                at: 0,
                evidence: None,
            },
            confidence: vec![],
            quarantined: false,
            signature: None,
        }
    }

    fn store() -> MemoryDagStore<MemoryNode> {
        MemoryDagStore::new(Box::new(InMemoryKv::new()))
    }

    #[test]
    fn put_then_get_roundtrips() {
        let s = store();
        let n = node("a");
        let id = s.put_node(&n).unwrap();
        assert_eq!(id, n.compute_id());
        assert_eq!(s.get_node(&id).unwrap(), Some(n));
        assert!(s.has_node(&id).unwrap());
        assert_eq!(s.node_count().unwrap(), 1);
    }

    #[test]
    fn put_is_idempotent_by_id() {
        let s = store();
        let n = node("a");
        s.put_node(&n).unwrap();
        s.put_node(&n).unwrap();
        assert_eq!(s.node_count().unwrap(), 1, "same content -> same id -> one node");
    }

    #[test]
    fn edges_are_queryable_both_directions() {
        let s = store();
        let (a, b) = (node("a"), node("b"));
        s.put_node(&a).unwrap();
        s.put_node(&b).unwrap();
        s.add_edge(&edge(&a, &b, EdgeKind::Implements)).unwrap();

        let out = s.out_edges(&a.compute_id()).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].to, b.compute_id());

        let inc = s.in_edges(&b.compute_id()).unwrap();
        assert_eq!(inc.len(), 1);
        assert_eq!(inc[0].from, a.compute_id());

        // No phantom edges the other way.
        assert!(s.out_edges(&b.compute_id()).unwrap().is_empty());
    }

    #[test]
    fn commit_is_atomic_batch() {
        let s = store();
        let (a, b, c) = (node("a"), node("b"), node("c"));
        let edges = vec![edge(&a, &b, EdgeKind::TemporalNext), edge(&b, &c, EdgeKind::TemporalNext)];
        s.commit(&[a.clone(), b.clone(), c.clone()], &edges).unwrap();
        assert_eq!(s.node_count().unwrap(), 3);
        assert_eq!(s.out_edges(&a.compute_id()).unwrap().len(), 1);
    }

    #[test]
    fn reachable_and_cycle_guard() {
        let s = store();
        let (a, b, c) = (node("a"), node("b"), node("c"));
        for n in [&a, &b, &c] {
            s.put_node(n).unwrap();
        }
        // a supersedes b, b supersedes c
        s.add_edge(&edge(&a, &b, EdgeKind::Supersedes)).unwrap();
        s.add_edge(&edge(&b, &c, EdgeKind::Supersedes)).unwrap();

        let reach = s.reachable_via(&a.compute_id(), EdgeKind::Supersedes).unwrap();
        assert!(reach.contains(&b.compute_id()));
        assert!(reach.contains(&c.compute_id()));

        // Adding c -supersedes-> a would close a cycle a->b->c->a.
        assert!(s
            .would_cycle_supersedes(&c.compute_id(), &a.compute_id())
            .unwrap());
        // Adding a fresh node superseding a does not.
        let d = node("d");
        s.put_node(&d).unwrap();
        assert!(!s
            .would_cycle_supersedes(&d.compute_id(), &a.compute_id())
            .unwrap());
    }

    fn supersedes_at(from: &MemoryNode, to: &MemoryNode, at: u64) -> Edge {
        let mut e = edge(from, to, EdgeKind::Supersedes);
        e.provenance.at = at;
        e
    }

    #[test]
    fn apply_supersession_transitions_target_atomically() {
        let s = store();
        let (new, old) = (node("new understanding"), node("old understanding"));
        s.put_node(&new).unwrap();
        s.put_node(&old).unwrap();

        let report = s.apply_supersession(&supersedes_at(&new, &old, 42)).unwrap();
        assert!(report.transitioned);

        let old_now = s.get_node(&old.compute_id()).unwrap().unwrap();
        assert_eq!(old_now.status, Status::Superseded);
        assert_eq!(old_now.valid_to, Some(42), "valid_to stamped from edge provenance");
        // Edge visible in both directions (LatestWellDefined: active ⇒ no in-edge).
        assert_eq!(s.out_edges(&new.compute_id()).unwrap().len(), 1);
        assert_eq!(s.in_edges(&old.compute_id()).unwrap().len(), 1);
        // The superseder itself stays active.
        assert_eq!(s.get_node(&new.compute_id()).unwrap().unwrap().status, Status::Active);
    }

    #[test]
    fn apply_supersession_is_idempotent_and_preserves_first_valid_to() {
        let s = store();
        let (a, b, c) = (node("a"), node("b"), node("c"));
        for n in [&a, &b, &c] {
            s.put_node(n).unwrap();
        }
        assert!(s.apply_supersession(&supersedes_at(&a, &c, 10)).unwrap().transitioned);
        // Re-apply: no transition, valid_to untouched.
        assert!(!s.apply_supersession(&supersedes_at(&a, &c, 99)).unwrap().transitioned);
        // A second superseder of the same (already superseded) target: edge lands,
        // but status/valid_to stay as the first transition wrote them.
        assert!(!s.apply_supersession(&supersedes_at(&b, &c, 99)).unwrap().transitioned);
        let c_now = s.get_node(&c.compute_id()).unwrap().unwrap();
        assert_eq!(c_now.status, Status::Superseded);
        assert_eq!(c_now.valid_to, Some(10));
        assert_eq!(s.in_edges(&c.compute_id()).unwrap().len(), 2);
    }

    #[test]
    fn apply_supersession_rejects_cycle_without_partial_write() {
        let s = store();
        let (a, b) = (node("a"), node("b"));
        s.put_node(&a).unwrap();
        s.put_node(&b).unwrap();
        s.apply_supersession(&supersedes_at(&a, &b, 1)).unwrap();

        let err = s.apply_supersession(&supersedes_at(&b, &a, 2)).unwrap_err();
        assert!(matches!(err, SupersessionError::Cycle));
        // Rejection is total: no edge written, superseder a still active.
        assert!(s.in_edges(&a.compute_id()).unwrap().is_empty());
        assert_eq!(s.get_node(&a.compute_id()).unwrap().unwrap().status, Status::Active);
    }

    fn tenant_node(repo: &str, content: &str) -> MemoryNode {
        let mut n = node(content);
        n.repo = repo.into();
        n
    }

    fn enc_store() -> MemoryDagStore<MemoryNode> {
        MemoryDagStore::new_encrypted(Box::new(InMemoryKv::new()))
    }

    #[test]
    fn encrypted_store_roundtrips_and_hides_plaintext_at_rest() {
        let s = enc_store();
        let n = tenant_node("r1", "TOP-SECRET design rationale");
        let id = s.put_node(&n).unwrap();
        assert_eq!(s.get_node(&id).unwrap(), Some(n.clone()), "sealed roundtrip");
        assert_eq!(s.all_nodes().unwrap(), vec![n]);

        // The REAL at-rest check: raw backend bytes are an envelope and contain
        // no plaintext.
        let raw = s.kv.kv_get(cf::NODES, id.as_bytes()).unwrap().unwrap();
        assert!(shred::parse_envelope(&raw).is_some(), "value stored as sealed envelope");
        let raw_str = String::from_utf8_lossy(&raw);
        assert!(!raw_str.contains("TOP-SECRET"), "plaintext must not touch the backend");

        // Determinism: re-putting the same node writes identical bytes.
        s.put_node(&s.get_node(&id).unwrap().unwrap()).unwrap();
        assert_eq!(s.kv.kv_get(cf::NODES, id.as_bytes()).unwrap().unwrap(), raw);
    }

    #[test]
    fn encrypted_store_seals_edges_at_rest() {
        let s = enc_store();
        let (a, b) = (tenant_node("r1", "node a"), tenant_node("r1", "node b"));
        s.put_node(&a).unwrap();
        s.put_node(&b).unwrap();
        let mut e = edge(&a, &b, EdgeKind::Refutes);
        e.provenance.asserter = "SECRET-ASSERTER".into();
        e.provenance.evidence = Some("SECRET-EVIDENCE rationale".into());
        s.add_edge(&e).unwrap();

        // Round-trip through both adjacency views.
        assert_eq!(s.out_edges(&a.compute_id()).unwrap(), vec![e.clone()]);
        assert_eq!(s.in_edges(&b.compute_id()).unwrap(), vec![e.clone()]);

        // The at-rest probe: both raw rows are envelopes and leak no content.
        for (cf_name, key) in [(cf::EDGES_OUT, e.key()), (cf::EDGES_IN, MemoryDagStore::<MemoryNode>::in_key(&e))] {
            let raw = s.kv.kv_get(cf_name, &key).unwrap().unwrap();
            assert!(shred::parse_envelope(&raw).is_some(), "{cf_name} value stored sealed");
            let raw_str = String::from_utf8_lossy(&raw);
            assert!(!raw_str.contains("SECRET"), "{cf_name} must not leak edge content");
            assert!(!raw_str.contains("quarantined"), "{cf_name} must not leak edge structure fields");
        }

        // Determinism: re-adding the same edge rewrites identical bytes.
        let raw_before = s.kv.kv_get(cf::EDGES_OUT, &e.key()).unwrap().unwrap();
        s.add_edge(&e).unwrap();
        assert_eq!(s.kv.kv_get(cf::EDGES_OUT, &e.key()).unwrap().unwrap(), raw_before);
    }

    #[test]
    fn encrypted_store_seals_meta_at_rest() {
        let s = enc_store();
        let key = b"derived_watermark:r1";
        s.put_meta("r1", key, b"SECRET-HEAD-SHA state").unwrap();
        assert_eq!(s.get_meta(key).unwrap().unwrap(), b"SECRET-HEAD-SHA state");

        let raw = s.kv.kv_get(cf::META, key).unwrap().unwrap();
        assert!(shred::parse_envelope(&raw).is_some(), "meta value stored sealed");
        assert!(!String::from_utf8_lossy(&raw).contains("SECRET"), "meta must not leak");
    }

    #[test]
    fn encrypted_commit_resolves_tenants_from_the_batch() {
        // Edges referencing nodes that arrive in the SAME atomic batch.
        let s = enc_store();
        let (a, b) = (tenant_node("r1", "batch a"), tenant_node("r1", "batch b"));
        let e = edge(&a, &b, EdgeKind::TemporalNext);
        s.commit(&[a.clone(), b.clone()], std::slice::from_ref(&e)).unwrap();
        assert_eq!(s.out_edges(&a.compute_id()).unwrap(), vec![e.clone()]);
        let raw = s.kv.kv_get(cf::EDGES_OUT, &e.key()).unwrap().unwrap();
        assert!(shred::parse_envelope(&raw).is_some());
    }

    #[test]
    fn encrypted_add_edge_rejects_unknown_endpoints() {
        // An edge with no stored endpoint has no tenant key to seal under —
        // storing it in the clear would silently undermine crypto-shred.
        let s = enc_store();
        let (a, b) = (tenant_node("r1", "never stored a"), tenant_node("r1", "never stored b"));
        let err = s.add_edge(&edge(&a, &b, EdgeKind::References)).unwrap_err();
        assert!(matches!(err, StoreError::Crypto(_)));
    }

    #[test]
    fn tampered_edge_ciphertext_is_a_hard_error_not_a_skip() {
        let s = enc_store();
        let (a, b) = (tenant_node("r1", "ta"), tenant_node("r1", "tb"));
        s.put_node(&a).unwrap();
        s.put_node(&b).unwrap();
        let e = edge(&a, &b, EdgeKind::Implements);
        s.add_edge(&e).unwrap();

        let mut raw = s.kv.kv_get(cf::EDGES_OUT, &e.key()).unwrap().unwrap();
        let pos = String::from_utf8_lossy(&raw).find("\"ct\":\"").unwrap() + 7;
        raw[pos] = if raw[pos] == b'0' { b'1' } else { b'0' };
        s.kv.kv_put(cf::EDGES_OUT, &e.key(), &raw).unwrap();
        assert!(matches!(s.out_edges(&a.compute_id()).unwrap_err(), StoreError::Crypto(_)));

        // Replaying a valid ciphertext into another slot also fails (AAD binds
        // tenant ‖ cf ‖ storage-key): copy the untouched IN row over the OUT row.
        let in_raw = s.kv.kv_get(cf::EDGES_IN, &MemoryDagStore::<MemoryNode>::in_key(&e)).unwrap().unwrap();
        s.kv.kv_put(cf::EDGES_OUT, &e.key(), &in_raw).unwrap();
        assert!(matches!(s.out_edges(&a.compute_id()).unwrap_err(), StoreError::Crypto(_)));
    }

    #[test]
    fn encrypted_store_reads_plaintext_edges_and_meta() {
        // Pre-WP-6 rows (sealed nodes, plaintext edges/meta) stay readable
        // before the migration runs.
        let s = enc_store();
        let (a, b) = (tenant_node("r1", "pa"), tenant_node("r1", "pb"));
        s.put_node(&a).unwrap();
        s.put_node(&b).unwrap();
        let e = edge(&a, &b, EdgeKind::References);
        let plain = serde_json::to_vec(&e).unwrap();
        s.kv.kv_put(cf::EDGES_OUT, &e.key(), &plain).unwrap();
        s.kv.kv_put(cf::EDGES_IN, &MemoryDagStore::<MemoryNode>::in_key(&e), &plain).unwrap();
        s.kv.kv_put(cf::META, b"derived_watermark:r1", b"legacy watermark").unwrap();

        assert_eq!(s.out_edges(&a.compute_id()).unwrap(), vec![e]);
        assert_eq!(s.get_meta(b"derived_watermark:r1").unwrap().unwrap(), b"legacy watermark");
    }

    #[test]
    fn migration_seals_plaintext_edges_and_meta_in_place() {
        // A pre-WP-6 store: nodes sealed, edges + meta plaintext.
        let s = enc_store();
        let (a, b) = (tenant_node("r1", "ma"), tenant_node("r1", "mb"));
        let c = tenant_node("r2", "mc other tenant");
        for n in [&a, &b, &c] {
            s.put_node(n).unwrap();
        }
        let e1 = edge(&a, &b, EdgeKind::Implements);
        let e2 = edge(&b, &c, EdgeKind::References); // owned by r1 (from-endpoint)
        for e in [&e1, &e2] {
            let plain = serde_json::to_vec(e).unwrap();
            s.kv.kv_put(cf::EDGES_OUT, &e.key(), &plain).unwrap();
            s.kv.kv_put(cf::EDGES_IN, &MemoryDagStore::<MemoryNode>::in_key(e), &plain).unwrap();
        }
        s.kv.kv_put(cf::META, b"derived_watermark:r1", b"WM-SECRET").unwrap();
        s.kv.kv_put(cf::META, b"anchor:r2", b"ANCHOR-SECRET").unwrap();
        // A dangling edge (both endpoints absent) cannot be protected: counted.
        let orphan = edge(&tenant_node("rx", "gone1"), &tenant_node("rx", "gone2"), EdgeKind::References);
        s.kv.kv_put(cf::EDGES_OUT, &orphan.key(), &serde_json::to_vec(&orphan).unwrap()).unwrap();

        let report = s.migrate_seal_v2().unwrap();
        assert!(!report.already_done);
        assert_eq!(report.edges_sealed, 4, "2 edges x 2 adjacency rows");
        assert_eq!(report.meta_sealed, 2);
        assert_eq!(report.skipped_unknown_tenant, 1);

        // Ciphertext probe post-migration + full round-trip.
        for e in [&e1, &e2] {
            let raw = s.kv.kv_get(cf::EDGES_OUT, &e.key()).unwrap().unwrap();
            assert!(shred::parse_envelope(&raw).is_some());
        }
        let raw = s.kv.kv_get(cf::META, b"derived_watermark:r1").unwrap().unwrap();
        assert!(shred::parse_envelope(&raw).is_some());
        assert!(!String::from_utf8_lossy(&raw).contains("WM-SECRET"));
        assert_eq!(s.out_edges(&a.compute_id()).unwrap(), vec![e1]);
        assert_eq!(s.out_edges(&b.compute_id()).unwrap(), vec![e2.clone()]);
        assert_eq!(s.get_meta(b"derived_watermark:r1").unwrap().unwrap(), b"WM-SECRET");
        assert_eq!(s.get_meta(b"anchor:r2").unwrap().unwrap(), b"ANCHOR-SECRET");

        // Marker-gated: the second run is a no-op point read.
        let again = s.migrate_seal_v2().unwrap();
        assert!(again.already_done);
        assert_eq!(again.edges_sealed, 0);

        // And the sealed edge now dies with its tenant: shred r1 forgets e1+e2.
        s.shred_tenant("r1").unwrap();
        assert!(s.out_edges(&a.compute_id()).unwrap().is_empty());
        assert!(s.out_edges(&b.compute_id()).unwrap().is_empty());
        assert_eq!(s.get_meta(b"derived_watermark:r1").unwrap(), None);
        assert_eq!(s.get_meta(b"anchor:r2").unwrap().unwrap(), b"ANCHOR-SECRET", "r2 unaffected");
    }

    #[test]
    fn cross_tenant_edge_is_owned_by_its_from_endpoint() {
        let s = enc_store();
        let (a, b) = (tenant_node("r1", "anchor"), tenant_node("r2", "analog"));
        s.put_node(&a).unwrap();
        s.put_node(&b).unwrap();
        let e = edge(&a, &b, EdgeKind::AnalogousTo);
        s.add_edge(&e).unwrap();
        let raw = s.kv.kv_get(cf::EDGES_OUT, &e.key()).unwrap().unwrap();
        assert_eq!(shred::parse_envelope(&raw).unwrap().tenant, "r1");

        // Shredding the ASSERTING tenant forgets the relationship — from both
        // adjacency views — while the r2 endpoint node itself survives.
        s.shred_tenant("r1").unwrap();
        assert!(s.out_edges(&a.compute_id()).unwrap().is_empty());
        assert!(s.in_edges(&b.compute_id()).unwrap().is_empty());
        assert_eq!(s.get_node(&b.compute_id()).unwrap(), Some(b));
    }

    #[test]
    fn edge_scan_overhead_is_bounded() {
        // Coarse hot-path guard (recall/neighbors ride out_edges/in_edges):
        // sealing edge values must not blow scans up by an order of magnitude.
        // Bound is deliberately loose to stay CI-safe; the printed ratio is the
        // honest number.
        const N: usize = 150;
        const PASSES: usize = 20;
        let build = |s: &MemoryDagStore<MemoryNode>| {
            let nodes: Vec<MemoryNode> = (0..N).map(|i| tenant_node("r1", &format!("n{i}"))).collect();
            let edges: Vec<Edge> = nodes.windows(2).map(|w| edge(&w[0], &w[1], EdgeKind::TemporalNext)).collect();
            s.commit(&nodes, &edges).unwrap();
            nodes.iter().map(|n| n.compute_id()).collect::<Vec<_>>()
        };
        let time_scans = |s: &MemoryDagStore<MemoryNode>, ids: &[ContentHash]| {
            let start = std::time::Instant::now();
            let mut total = 0usize;
            for _ in 0..PASSES {
                for id in ids {
                    total += s.out_edges(id).unwrap().len() + s.in_edges(id).unwrap().len();
                }
            }
            assert_eq!(total, PASSES * (N - 1) * 2);
            start.elapsed()
        };

        let plain = store();
        let ids = build(&plain);
        let enc = enc_store();
        build(&enc);
        let (t_plain, t_enc) = (time_scans(&plain, &ids), time_scans(&enc, &ids));
        eprintln!(
            "edge-scan overhead: plaintext {t_plain:?}, sealed {t_enc:?} ({:.1}x)",
            t_enc.as_secs_f64() / t_plain.as_secs_f64().max(f64::EPSILON)
        );
        assert!(
            t_enc < t_plain * 25 + std::time::Duration::from_millis(500),
            "sealed edge scans blew the coarse overhead bound: plaintext {t_plain:?} vs sealed {t_enc:?}"
        );
    }

    #[test]
    fn shred_forgets_one_tenant_and_rekeys_cleanly() {
        let s = enc_store();
        let n1 = tenant_node("r1", "tenant one memory");
        let n2 = tenant_node("r2", "tenant two memory");
        let (id1, id2) = (s.put_node(&n1).unwrap(), s.put_node(&n2).unwrap());

        assert!(s.shred_tenant("r1").unwrap(), "live key existed");
        // r1 is forgotten: point reads and scans, no errors.
        assert_eq!(s.get_node(&id1).unwrap(), None);
        assert_eq!(s.all_nodes().unwrap(), vec![n2.clone()]);
        // The ciphertext row itself remains (it may keep federating).
        assert_eq!(s.node_count().unwrap(), 2);
        // r2 unaffected.
        assert_eq!(s.get_node(&id2).unwrap(), Some(n2));
        // Idempotent: shredding again reports no live key.
        assert!(!s.shred_tenant("r1").unwrap());
        // Unknown tenant: no key to destroy.
        assert!(!s.shred_tenant("never-written").unwrap());

        // r1 writes again: fresh key, new data readable — old data still lost.
        let n1b = tenant_node("r1", "post-shred memory");
        let id1b = s.put_node(&n1b).unwrap();
        assert_eq!(s.get_node(&id1b).unwrap(), Some(n1b), "new generation readable");
        assert_eq!(s.get_node(&id1).unwrap(), None, "pre-shred generation stays forgotten");
    }

    #[test]
    fn tampered_ciphertext_is_a_hard_error_not_a_skip() {
        let s = enc_store();
        let id = s.put_node(&tenant_node("r1", "integrity matters")).unwrap();
        let mut raw = s.kv.kv_get(cf::NODES, id.as_bytes()).unwrap().unwrap();
        // Flip one hex char of the ciphertext field.
        let pos = String::from_utf8_lossy(&raw).find("\"ct\":\"").unwrap() + 7;
        raw[pos] = if raw[pos] == b'0' { b'1' } else { b'0' };
        s.kv.kv_put(cf::NODES, id.as_bytes(), &raw).unwrap();
        assert!(
            matches!(s.get_node(&id).unwrap_err(), StoreError::Crypto(_)),
            "tampering must error, never read as absent"
        );
    }

    #[test]
    fn encrypted_store_reads_plaintext_values() {
        // A pre-WP-1.6 (or unencrypted-mode) value must stay readable when the
        // store is later opened in encrypted mode.
        let s = enc_store();
        let n = tenant_node("r1", "legacy plaintext node");
        let plain = serde_json::to_vec(&n).unwrap();
        s.kv.kv_put(cf::NODES, n.compute_id().as_bytes(), &plain).unwrap();
        assert_eq!(s.get_node(&n.compute_id()).unwrap(), Some(n));
    }

    #[test]
    fn auto_mode_follows_keyring() {
        let s = MemoryDagStore::<MemoryNode>::new_auto(Box::new(InMemoryKv::new())).unwrap();
        assert!(!s.is_encrypted_at_rest(), "no keyring → plaintext mode");

        // A kv that an encrypted store has written to carries keyring rows.
        let kv = InMemoryKv::new();
        kv.kv_put(cf::KEYS, b"r1", br#"{"gen":1,"key":null}"#).unwrap();
        let s = MemoryDagStore::<MemoryNode>::new_auto(Box::new(kv)).unwrap();
        assert!(s.is_encrypted_at_rest(), "keyring entries → encrypted writes");
    }

    #[test]
    fn supersession_on_encrypted_store_stays_sealed() {
        let s = enc_store();
        let (new, old) = (tenant_node("r1", "new"), tenant_node("r1", "old"));
        s.put_node(&new).unwrap();
        s.put_node(&old).unwrap();
        s.apply_supersession(&supersedes_at(&new, &old, 9)).unwrap();

        let old_now = s.get_node(&old.compute_id()).unwrap().unwrap();
        assert_eq!(old_now.status, Status::Superseded);
        let raw = s.kv.kv_get(cf::NODES, old.compute_id().as_bytes()).unwrap().unwrap();
        assert!(shred::parse_envelope(&raw).is_some(), "transitioned node re-sealed, not leaked");
        // WP-6: the supersedes edge itself is sealed too, in both adjacency CFs.
        let e = &s.out_edges(&new.compute_id()).unwrap()[0];
        for (cf_name, key) in [(cf::EDGES_OUT, e.key()), (cf::EDGES_IN, MemoryDagStore::<MemoryNode>::in_key(e))] {
            let raw = s.kv.kv_get(cf_name, &key).unwrap().unwrap();
            assert!(shred::parse_envelope(&raw).is_some(), "{cf_name} supersedes edge sealed");
        }
    }

    #[test]
    fn proposed_supersession_is_inert_until_confirmed() {
        let s = store();
        let (new, old) = (node("new view"), node("old view"));
        s.put_node(&new).unwrap();
        s.put_node(&old).unwrap();

        // A quarantined proposal can be STORED as a plain edge but must not
        // transition anyone (apply_supersession rejects it; WP-1.4 guard).
        let mut proposal = supersedes_at(&new, &old, 5);
        proposal.quarantined = true;
        s.add_edge(&proposal).unwrap();
        assert_eq!(s.get_node(&old.compute_id()).unwrap().unwrap().status, Status::Active);

        // Confirming flips it load-bearing AND applies the supersession.
        let outcome = s.confirm_edge(&new.compute_id(), &old.compute_id(), EdgeKind::Supersedes, 50).unwrap();
        assert_eq!(outcome, ConfirmOutcome::Confirmed);
        let old_now = s.get_node(&old.compute_id()).unwrap().unwrap();
        assert_eq!(old_now.status, Status::Superseded);
        // PBA-L6b-002 pass 2: stamped with the confirm clock (50), not the
        // proposal's timestamp (5).
        assert_eq!(old_now.valid_to, Some(50));
        let stored = &s.out_edges(&new.compute_id()).unwrap()[0];
        assert!(!stored.quarantined, "edge is load-bearing after confirm");

        // Idempotent re-confirm; unknown edge reads NotFound.
        assert_eq!(
            s.confirm_edge(&new.compute_id(), &old.compute_id(), EdgeKind::Supersedes, 50).unwrap(),
            ConfirmOutcome::AlreadyConfirmed
        );
        assert_eq!(
            s.confirm_edge(&old.compute_id(), &new.compute_id(), EdgeKind::References, 50).unwrap(),
            ConfirmOutcome::NotFound
        );
    }

    #[test]
    fn confirming_a_cyclic_supersession_proposal_is_rejected() {
        let s = store();
        let (a, b) = (node("a"), node("b"));
        s.put_node(&a).unwrap();
        s.put_node(&b).unwrap();
        s.apply_supersession(&supersedes_at(&a, &b, 1)).unwrap();

        // Propose the cycle-closing edge; storage is fine (quarantined), but
        // confirmation hits the Acyclic guard and the proposal stays inert.
        let mut proposal = supersedes_at(&b, &a, 2);
        proposal.quarantined = true;
        s.add_edge(&proposal).unwrap();
        let err = s.confirm_edge(&b.compute_id(), &a.compute_id(), EdgeKind::Supersedes, 50).unwrap_err();
        assert!(matches!(err, SupersessionError::Cycle));
        assert!(s.out_edges(&b.compute_id()).unwrap()[0].quarantined, "proposal stays quarantined");
        assert_eq!(s.get_node(&a.compute_id()).unwrap().unwrap().status, Status::Active);
    }

    #[test]
    fn proposing_over_a_confirmed_edge_cannot_demote_it() {
        // MEM-B-009: a confirmed, deterministically-ingested edge must survive a
        // later quarantined proposal with the same (from, to, kind) key — its
        // provenance and load-bearing status intact.
        let s = store();
        let (a, b) = (node("a"), node("b"));
        s.put_node(&a).unwrap();
        s.put_node(&b).unwrap();

        // Canonical, load-bearing edge from ingest.
        let mut canonical = edge(&a, &b, EdgeKind::Implements);
        canonical.provenance.evidence = Some("git trailer Implements:".into());
        canonical.provenance.asserter = "ingest".into();
        s.add_edge(&canonical).unwrap();

        // A hostile quarantined proposal with attacker provenance over the same key.
        let mut proposal = edge(&a, &b, EdgeKind::Implements);
        proposal.quarantined = true;
        proposal.trust_tier = TrustTier::InferredAdvisory;
        proposal.provenance.evidence = Some("mallory says maybe".into());
        proposal.provenance.asserter = "mallory".into();
        s.add_edge(&proposal).unwrap(); // no-op, not an error

        let stored = &s.out_edges(&a.compute_id()).unwrap()[0];
        assert!(!stored.quarantined, "confirmed edge must not be re-quarantined");
        assert_eq!(stored.trust_tier, TrustTier::DerivedDeterministic, "tier preserved");
        assert_eq!(
            stored.provenance.evidence.as_deref(),
            Some("git trailer Implements:"),
            "canonical provenance preserved"
        );
        assert_eq!(stored.provenance.asserter, "ingest", "canonical asserter preserved");
    }

    #[test]
    fn asserted_edge_cannot_supersede_a_derived_node() {
        // MEM-B-010: a self-signed Asserted-plane Supersedes edge must not retract
        // a Derived-plane node (which is corrected by re-deriving, never asserted).
        let s = store();
        let (attacker, victim) = (node("throwaway assertion"), node("canonical derived memory"));
        s.put_node(&attacker).unwrap();
        s.put_node(&victim).unwrap(); // Plane::Derived (see `node` helper)
        let mut e = supersedes_at(&attacker, &victim, 1);
        e.plane = Plane::Asserted;
        let err = s.apply_supersession(&e).unwrap_err();
        assert!(matches!(err, SupersessionError::PlaneViolation));
        assert_eq!(
            s.get_node(&victim.compute_id()).unwrap().unwrap().status,
            Status::Active,
            "Derived node not superseded by an Asserted edge"
        );
    }

    #[test]
    fn apply_supersession_rejects_bad_inputs() {
        let s = store();
        let (a, b) = (node("a"), node("b"));
        s.put_node(&a).unwrap();

        // wrong kind
        let e = edge(&a, &b, EdgeKind::Implements);
        assert!(matches!(s.apply_supersession(&e).unwrap_err(), SupersessionError::NotSupersedes(_)));
        // self-supersession
        let e = supersedes_at(&a, &a, 1);
        assert!(matches!(s.apply_supersession(&e).unwrap_err(), SupersessionError::SelfSupersede));
        // missing target (b never stored)
        let e = supersedes_at(&a, &b, 1);
        assert!(matches!(s.apply_supersession(&e).unwrap_err(), SupersessionError::MissingNode(_)));
        // quarantined proposals don't change anyone's status
        s.put_node(&b).unwrap();
        let mut e = supersedes_at(&a, &b, 1);
        e.quarantined = true;
        assert!(matches!(s.apply_supersession(&e).unwrap_err(), SupersessionError::Quarantined));
        assert_eq!(s.get_node(&b.compute_id()).unwrap().unwrap().status, Status::Active);
    }

    /// PBA-L6b-002 follow-up: a supersession can never stamp a `valid_to` earlier
    /// than the target's own `valid_from` (a backdated edge used to push the node
    /// out of every `as_of` snapshot, including ones it was valid in).
    #[test]
    fn supersession_valid_to_is_clamped_to_target_valid_from() {
        let s = store();
        let new = node("newer");
        let mut old = node("older");
        old.valid_from = 1_000;
        s.put_node(&new).unwrap();
        s.put_node(&old).unwrap();
        s.apply_supersession(&supersedes_at(&new, &old, 1)).unwrap();
        assert_eq!(s.get_node(&old.compute_id()).unwrap().unwrap().valid_to, Some(1_000));
        // A later edge time is kept as-is.
        let (a, mut b) = (node("a2"), node("b2"));
        b.valid_from = 10;
        s.put_node(&a).unwrap();
        s.put_node(&b).unwrap();
        s.apply_supersession(&supersedes_at(&a, &b, 11)).unwrap();
        assert_eq!(s.get_node(&b.compute_id()).unwrap().unwrap().valid_to, Some(11));
    }

    /// PBA-L6b-002 pass 2: confirming a Supersedes proposal stamps the target's
    /// valid_to with the CONFIRM clock, not the proposal's (unsigned) timestamp.
    #[test]
    fn confirm_supersession_uses_the_confirm_clock() {
        let s = store();
        let new = node("p2 newer");
        let mut old = node("p2 older");
        old.valid_from = 1_000;
        s.put_node(&new).unwrap();
        s.put_node(&old).unwrap();
        let mut p = supersedes_at(&new, &old, 1);
        p.quarantined = true;
        s.add_edge(&p).unwrap();
        s.confirm_edge(&new.compute_id(), &old.compute_id(), EdgeKind::Supersedes, 5_000).unwrap();
        assert_eq!(s.get_node(&old.compute_id()).unwrap().unwrap().valid_to, Some(5_000));
        let stored = s.out_edges(&new.compute_id()).unwrap();
        assert_eq!(stored[0].provenance.at, 5_000, "the confirmed edge records when it was confirmed");
        assert!(!stored[0].quarantined);
    }

    /// Mutation-hardening: confirm_edge matches the full (to, kind) key.
    #[test]
    fn confirm_edge_matches_the_full_key() {
        let s = store();
        let (a, b, c) = (node("k-a"), node("k-b"), node("k-c"));
        for n in [&a, &b, &c] {
            s.put_node(n).unwrap();
        }
        for t in [&b, &c] {
            let mut p = supersedes_at(&a, t, 1);
            p.quarantined = true;
            s.add_edge(&p).unwrap();
        }
        s.confirm_edge(&a.compute_id(), &b.compute_id(), EdgeKind::Supersedes, 10).unwrap();
        assert_eq!(s.get_node(&b.compute_id()).unwrap().unwrap().status, Status::Superseded);
        assert_eq!(s.get_node(&c.compute_id()).unwrap().unwrap().status, Status::Active, "only the named edge");
        assert_eq!(
            s.confirm_edge(&a.compute_id(), &c.compute_id(), EdgeKind::Supersedes, 11).unwrap(),
            ConfirmOutcome::Confirmed
        );
        assert_eq!(s.get_node(&c.compute_id()).unwrap().unwrap().valid_to, Some(11));
        assert_eq!(
            s.confirm_edge(&a.compute_id(), &c.compute_id(), EdgeKind::References, 12).unwrap(),
            ConfirmOutcome::NotFound
        );
    }

    /// The batch path (`commit`, used by diff merges and ingest ticks) must not
    /// let a quarantined copy demote a confirmed edge either.
    #[test]
    fn batch_commit_cannot_demote_a_confirmed_edge() {
        let s = store();
        let (a, b) = (node("a"), node("b"));
        s.put_node(&a).unwrap();
        s.put_node(&b).unwrap();
        let mut canonical = edge(&a, &b, EdgeKind::Implements);
        canonical.provenance.asserter = "ingest".into();
        s.add_edge(&canonical).unwrap();

        let mut proposal = edge(&a, &b, EdgeKind::Implements);
        proposal.quarantined = true;
        proposal.trust_tier = TrustTier::InferredAdvisory;
        proposal.provenance.asserter = "mallory".into();
        s.commit(&[], &[proposal]).unwrap();

        let stored = s.out_edges(&a.compute_id()).unwrap();
        assert_eq!(stored.len(), 1);
        assert!(!stored[0].quarantined, "confirmed edge must not be re-quarantined by a batch commit");
        assert_eq!(stored[0].provenance.asserter, "ingest", "canonical provenance preserved");
    }

    // ---- read cost: seeks and the tenant index, never a whole-store scan ----

    /// A store over a scan-counting backend, plus the handle on its count of
    /// whole-column-family scans.
    fn counted_store() -> (MemoryDagStore<MemoryNode>, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let kv = kv::ScanCountingKv::new(InMemoryKv::new());
        let scans = kv.full_scans_handle();
        (MemoryDagStore::new(Box::new(kv)), scans)
    }

    fn scans(h: &std::sync::atomic::AtomicUsize) -> usize {
        h.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[test]
    fn edge_lookups_and_edge_writes_never_scan_the_column_family() {
        let (s, h) = counted_store();
        let (a, b, c) = (node("a"), node("b"), node("c"));
        s.commit(&[a.clone(), b.clone(), c.clone()], &[edge(&a, &b, EdgeKind::Supersedes)]).unwrap();
        s.add_edge(&edge(&b, &c, EdgeKind::Supersedes)).unwrap();
        assert_eq!(scans(&h), 0, "writing an edge (incl. the demotion check) is a seek");

        assert_eq!(s.out_edges(&a.compute_id()).unwrap().len(), 1);
        assert_eq!(s.in_edges(&c.compute_id()).unwrap().len(), 1);
        assert!(s.out_edges(&c.compute_id()).unwrap().is_empty());
        assert_eq!(
            s.reachable_via(&a.compute_id(), EdgeKind::Supersedes).unwrap(),
            vec![b.compute_id(), c.compute_id()]
        );
        assert!(s.would_cycle_supersedes(&c.compute_id(), &a.compute_id()).unwrap());
        assert_eq!(s.node_count().unwrap(), 3);
        assert_eq!(s.edge_count().unwrap(), 2);
        assert_eq!(scans(&h), 0, "edge lookups, walks and counts are seeks, not scans");
    }

    /// An edge lookup returns exactly the edges of that node — not those of a
    /// node whose id merely sorts next to it.
    #[test]
    fn out_edges_returns_only_that_nodes_edges() {
        let s = store();
        let nodes: Vec<MemoryNode> = (0..40).map(|i| node(&format!("n{i}"))).collect();
        let mut edges = Vec::new();
        for w in nodes.windows(2) {
            edges.push(edge(&w[0], &w[1], EdgeKind::TemporalNext));
        }
        edges.push(edge(&nodes[0], &nodes[5], EdgeKind::References));
        s.commit(&nodes, &edges).unwrap();
        for (i, n) in nodes.iter().enumerate() {
            let id = n.compute_id();
            let out = s.out_edges(&id).unwrap();
            assert!(out.iter().all(|e| e.from == id));
            let expect_out = match i {
                0 => 2,
                39 => 0,
                _ => 1,
            };
            assert_eq!(out.len(), expect_out, "out-degree of node {i}");
            let inn = s.in_edges(&id).unwrap();
            assert!(inn.iter().all(|e| e.to == id));
            let expect_in = match i {
                0 => 0,
                5 => 2,
                _ => 1,
            };
            assert_eq!(inn.len(), expect_in, "in-degree of node {i}");
        }
        assert_eq!(s.all_edges().unwrap().len(), 40);
    }

    fn sorted_tenant(s: &MemoryDagStore<MemoryNode>, tenant: &str) -> Vec<MemoryNode> {
        s.all_nodes().unwrap().into_iter().filter(|n| n.repo == tenant).collect()
    }

    #[test]
    fn tenant_nodes_equals_a_full_scan_filtered_by_tenant() {
        let s = store();
        // Written BEFORE the index exists: the lazy build must find them.
        s.put_node(&tenant_node("r1", "one")).unwrap();
        s.commit(&[tenant_node("r1", "two"), tenant_node("r2", "three")], &[]).unwrap();
        for t in ["r1", "r2", "absent"] {
            assert_eq!(s.tenant_nodes(t).unwrap(), sorted_tenant(&s, t), "tenant {t} after lazy build");
        }
        assert_eq!(s.tenants().unwrap(), vec!["r1".to_string(), "r2".to_string()]);

        // Written AFTER it exists: every node write keeps it current.
        s.put_node(&tenant_node("r2", "four")).unwrap();
        s.commit(&[tenant_node("r3", "five"), tenant_node("r1", "six")], &[]).unwrap();
        // Re-writing a node (same id) does not duplicate it.
        s.put_node(&tenant_node("r1", "one")).unwrap();
        for t in ["r1", "r2", "r3", "absent"] {
            assert_eq!(s.tenant_nodes(t).unwrap(), sorted_tenant(&s, t), "tenant {t} after writes");
            assert_eq!(s.tenant_node_count(t).unwrap(), sorted_tenant(&s, t).len());
        }
        assert_eq!(s.tenant_node_count("r1").unwrap(), 3);
        assert_eq!(s.tenants().unwrap(), vec!["r1".to_string(), "r2".to_string(), "r3".to_string()]);
        // id-sorted, like a scan of the node column family.
        let ids = s.tenant_node_ids("r1").unwrap();
        assert!(ids.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn tenant_reads_scan_the_store_once_then_never_again() {
        let (s, h) = counted_store();
        s.commit(&[tenant_node("r1", "one"), tenant_node("r2", "two")], &[]).unwrap();
        assert_eq!(scans(&h), 0);
        s.warm_tenant_index().unwrap();
        assert_eq!(scans(&h), 1, "the index build is one scan of the node column family");
        s.warm_tenant_index().unwrap();
        s.put_node(&tenant_node("r1", "three")).unwrap();
        assert_eq!(s.tenant_nodes("r1").unwrap().len(), 2);
        assert_eq!(s.tenant_node_ids("r2").unwrap().len(), 1);
        assert_eq!(s.tenant_node_count("r1").unwrap(), 2);
        assert_eq!(s.tenants().unwrap().len(), 2);
        assert_eq!(scans(&h), 1, "tenant reads and node writes after the build never scan");
    }

    /// Supersession and status changes overwrite a node in place (same id, same
    /// tenant): the index keeps pointing at it and the read sees the new state.
    #[test]
    fn tenant_nodes_reflects_in_place_status_changes() {
        let s = store();
        let (old, new) = (tenant_node("r1", "old"), tenant_node("r1", "new"));
        s.commit(&[old.clone(), new.clone()], &[]).unwrap();
        s.warm_tenant_index().unwrap();
        s.apply_supersession(&edge(&new, &old, EdgeKind::Supersedes)).unwrap();
        let got = s.tenant_nodes("r1").unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(
            got.iter().find(|n| n.compute_id() == old.compute_id()).map(|n| n.status),
            Some(Status::Superseded)
        );
    }

    #[test]
    fn shredded_tenant_leaves_the_index_and_returns_when_it_writes_again() {
        let s = enc_store();
        s.commit(&[tenant_node("r1", "one"), tenant_node("r2", "two")], &[]).unwrap();
        s.warm_tenant_index().unwrap();
        assert!(s.shred_tenant("r1").unwrap());
        assert!(s.tenant_nodes("r1").unwrap().is_empty(), "forgotten tenant has no readable nodes");
        assert_eq!(s.tenant_node_count("r1").unwrap(), 0);
        assert_eq!(s.tenants().unwrap(), vec!["r2".to_string()]);
        assert_eq!(s.tenant_nodes("r2").unwrap(), sorted_tenant(&s, "r2"));

        let again = tenant_node("r1", "post-shred");
        s.put_node(&again).unwrap();
        assert_eq!(s.tenant_nodes("r1").unwrap(), vec![again]);
        assert_eq!(s.tenants().unwrap(), vec!["r1".to_string(), "r2".to_string()]);

        // A store that builds its index AFTER the shred agrees.
        let late = enc_store();
        late.commit(&[tenant_node("r1", "one"), tenant_node("r2", "two")], &[]).unwrap();
        late.shred_tenant("r1").unwrap();
        assert!(late.tenant_nodes("r1").unwrap().is_empty());
        assert_eq!(late.tenants().unwrap(), vec!["r2".to_string()]);
    }

    #[test]
    fn hex_prefix_lookup_matches_a_scan_and_never_scans() {
        let (s, h) = counted_store();
        let nodes: Vec<MemoryNode> = (0..200).map(|i| node(&format!("n{i}"))).collect();
        s.commit(&nodes, &[]).unwrap();
        let all: Vec<ContentHash> = {
            let mut v: Vec<_> = nodes.iter().map(|n| n.compute_id()).collect();
            v.sort();
            v
        };
        let full = all[17].to_hex();
        // Even, odd, empty, full-length, and a 1-digit prefix shared by several ids.
        for p in [&full[..8], &full[..7], &full[..1], &full[..2], &full[..3], "", full.as_str()] {
            let want: Vec<ContentHash> = all.iter().copied().filter(|id| id.to_hex().starts_with(p)).collect();
            assert_eq!(s.node_ids_with_hex_prefix(p).unwrap(), want, "prefix {p:?}");
        }
        assert_eq!(s.node_ids_with_hex_prefix(&full).unwrap(), vec![all[17]]);
        // Ids are lowercase hex: anything else matches nothing (as a scan would).
        assert!(s.node_ids_with_hex_prefix(&full[..8].to_uppercase().replace(char::is_numeric, "A")).unwrap().is_empty());
        assert!(s.node_ids_with_hex_prefix("zz").unwrap().is_empty());
        assert!(s.node_ids_with_hex_prefix(&format!("{full}0")).unwrap().is_empty());
        assert_eq!(scans(&h), 0, "prefix lookups seek on the node key");
    }
}
