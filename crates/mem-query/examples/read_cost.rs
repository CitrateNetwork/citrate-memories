//! Measure what a read costs on a federation-sized RocksDB store.
//!
//! Builds a synthetic store shaped like production (many tenants, dense 768-d
//! embeddings, a commit spine and a branch layer per tenant, cross-references),
//! then times the read paths against ONE small tenant. The point it checks: a
//! read must cost the tenant it asks about, not the store. Before the tenant
//! index and seek-based edge lookups, every line below scaled with total nodes
//! and edges.
//!
//! Usage (the store directory is created, and reused if it already exists):
//!   cargo run --release -p mem-query --example read_cost --features rocksdb -- \
//!     <DB_DIR> [TOTAL_NODES=62000] [TENANTS=45] [SMALL_TENANT_NODES=284]

use std::time::Instant;

use mem_core::{
    Edge, EdgeKind, EdgeMethod, EdgeProvenance, MemoryNode, NodeKind, Plane, SourceRef, Status, TrustTier,
    VersionedVector, SCHEMA_VERSION,
};
use mem_query::{Recall, TenantIndexCache};
use mem_store::MemoryDagStore;

const DIM: usize = 768;
const SMALL: &str = "small-tenant";

/// Deterministic dense vector (xorshift), so the store is reproducible.
fn vector(seed: u64) -> VersionedVector {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let data = (0..DIM)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % 20_000) as f32 / 10_000.0 - 1.0
        })
        .collect();
    VersionedVector { model: "read-cost-synthetic".into(), data }
}

fn node(repo: &str, kind: NodeKind, key: &str, at: u64, seed: u64) -> MemoryNode {
    let source_ref = match kind {
        NodeKind::Commit => SourceRef::GitCommit { repo: repo.into(), sha: key.into() },
        _ => SourceRef::DagNative { key: key.into() },
    };
    MemoryNode {
        schema_version: SCHEMA_VERSION,
        plane: Plane::Derived,
        embedding: if kind == NodeKind::Branch { None } else { Some(vector(seed)) },
        kind,
        repo: repo.into(),
        author: "read-cost".into(),
        source_ref,
        content: format!("{repo} {key} storage consensus identity wallet").into_bytes(),
        valid_from: at,
        valid_to: None,
        observed_at: at,
        trust_tier: TrustTier::DerivedDeterministic,
        signature: None,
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
        provenance: EdgeProvenance { method: EdgeMethod::Ingest, asserter: "read-cost".into(), at: 0, evidence: None },
        confidence: vec![],
        quarantined: false,
        signature: None,
    }
}

/// One tenant: 60% commits on a spine, the rest docs referencing commits, plus
/// six branches each holding the newest (merged) commits and one unmerged one.
fn build_tenant(store: &MemoryDagStore<MemoryNode>, repo: &str, size: usize, seed: &mut u64) -> (usize, usize) {
    let commits_n = (size * 6 / 10).max(2);
    let mut next = || {
        *seed += 1;
        *seed
    };
    let commits: Vec<MemoryNode> =
        (0..commits_n).map(|i| node(repo, NodeKind::Commit, &format!("sha{i:07}"), i as u64, next())).collect();
    let docs: Vec<MemoryNode> = (0..size.saturating_sub(commits_n))
        .map(|i| node(repo, NodeKind::Doc, &format!("doc:{i}"), i as u64, next()))
        .collect();
    let mut edges = Vec::new();
    for w in commits.windows(2) {
        edges.push(edge(&w[1], &w[0], EdgeKind::TemporalNext));
    }
    for (i, d) in docs.iter().enumerate() {
        for k in 0..6 {
            edges.push(edge(d, &commits[(i * 7 + k * 13) % commits_n], EdgeKind::References));
        }
    }
    let mut extra = Vec::new();
    for b in 0..6 {
        let mut branch = node(repo, NodeKind::Branch, &format!("branch:feat/{b}"), 0, 0);
        branch.content = format!("feat/{b}@tip").into_bytes();
        let wip = node(repo, NodeKind::Commit, &format!("wip{b}"), 1_000_000 + b as u64, next());
        edges.push(edge(&wip, &commits[commits_n - 1], EdgeKind::TemporalNext));
        edges.push(edge(&branch, &wip, EdgeKind::BranchContains));
        for c in commits.iter().rev().take(5) {
            edges.push(edge(&branch, c, EdgeKind::BranchContains));
        }
        extra.push(branch);
        extra.push(wip);
    }
    let mut total_nodes = 0;
    let all: Vec<MemoryNode> = commits.into_iter().chain(docs).chain(extra).collect();
    for chunk in all.chunks(2_000) {
        store.commit(chunk, &[]).expect("commit nodes");
        total_nodes += chunk.len();
    }
    for chunk in edges.chunks(10_000) {
        store.commit(&[], chunk).expect("commit edges");
    }
    let wm = format!(
        r#"{{"repo":"{repo}","head":"sha{:07}","head_count":{commits_n},"ingested_at_ms":1}}"#,
        commits_n - 1
    );
    store
        .put_meta(repo, format!("derived_watermark:{repo}").as_bytes(), wm.as_bytes())
        .expect("watermark");
    (total_nodes, edges.len())
}

fn timed<T>(label: &str, f: impl FnOnce() -> T) -> T {
    let t = Instant::now();
    let out = f();
    println!("  {label:<44} {:>10.1} ms", t.elapsed().as_secs_f64() * 1000.0);
    out
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let Some(dir) = args.get(1) else {
        eprintln!("usage: read_cost <DB_DIR> [TOTAL_NODES] [TENANTS] [SMALL_TENANT_NODES]");
        std::process::exit(2);
    };
    let arg = |i: usize, d: usize| args.get(i).and_then(|s| s.parse().ok()).unwrap_or(d);
    let (total, tenants, small) = (arg(2, 62_000), arg(3, 45).max(2), arg(4, 284));

    let fresh = !std::path::Path::new(dir).exists();
    let store = MemoryDagStore::<MemoryNode>::open_rocksdb(dir).expect("open store");
    if fresh {
        let t = Instant::now();
        let mut seed = 0u64;
        let per = (total.saturating_sub(small)) / (tenants - 1);
        let (mut n, mut e) = build_tenant(&store, SMALL, small, &mut seed);
        for i in 0..tenants - 1 {
            let (a, b) = build_tenant(&store, &format!("tenant-{i:02}"), per, &mut seed);
            n += a;
            e += b;
        }
        println!("built {n} nodes / {e} edges across {tenants} tenants in {:.1}s", t.elapsed().as_secs_f64());
    }

    println!("store: {dir}");
    let nodes = timed("node_count", || store.node_count().expect("count"));
    let edges = timed("edge_count", || store.edge_count().expect("count"));
    println!("  = {nodes} nodes / {edges} edges");

    println!("reads against '{SMALL}' ({small} nodes):");
    let first = timed("storyline (first call in this process)", || {
        Recall::new(&store).storyline(SMALL, 15).expect("storyline")
    });
    timed("storyline (again)", || Recall::new(&store).storyline(SMALL, 15).expect("storyline"));
    timed("storyline, include_in_flight", || {
        Recall::new(&store).with_in_flight(true).storyline(SMALL, 15).expect("storyline")
    });
    println!("  = {} items of {} in tenant", first.items.len(), first.total_in_tenant);
    let cache = std::sync::Arc::new(TenantIndexCache::new());
    timed("search, cached index (build)", || {
        Recall::new(&store).with_index_cache(cache.clone()).search(SMALL, "storage", 10).expect("search")
    });
    timed("search, cached index (hit)", || {
        Recall::new(&store).with_index_cache(cache.clone()).search(SMALL, "storage", 10).expect("search")
    });
    let anchor = first.items.first().map(|i| i.id).expect("the small tenant has nodes");
    let prefix = anchor.to_hex()[..12].to_string();
    timed("resolve_prefix_in (12 hex digits)", || {
        Recall::new(&store).resolve_prefix_in(SMALL, &prefix).expect("resolve")
    });
    timed("neighbors", || Recall::new(&store).neighbors(&anchor, 20).expect("neighbors"));
    timed("verify", || Recall::new(&store).verify(&anchor).expect("verify"));
    timed("critique over the storyline", || Recall::new(&store).critique(&first, 2).expect("critique"));
}
