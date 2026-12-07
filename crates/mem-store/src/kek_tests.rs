//! L9-WP15: the tenant keyring under an external KEK. Red first: on main the keyring holds every
//! tenant key in clear next to the data, and none of `with_kek` / `new_auto_with_kek` exist.
use std::sync::Arc;

use crate::kv::{InMemoryKv, KvStore};
use crate::{cf, kek, MemoryDagStore};
use mem_core::MemoryNode;

/// One in-memory backend that several store handles open in turn (a reopened data dir).
#[derive(Clone)]
struct SharedKv(Arc<InMemoryKv>);

impl Default for SharedKv {
    fn default() -> Self {
        SharedKv(Arc::new(InMemoryKv::new()))
    }
}

impl KvStore for SharedKv {
    fn kv_get(&self, cf: &str, key: &[u8]) -> Result<Option<Vec<u8>>, String> {
        self.0.kv_get(cf, key)
    }
    fn kv_put(&self, cf: &str, key: &[u8], value: &[u8]) -> Result<(), String> {
        self.0.kv_put(cf, key, value)
    }
    fn kv_delete(&self, cf: &str, key: &[u8]) -> Result<(), String> {
        self.0.kv_delete(cf, key)
    }
    fn kv_exists(&self, cf: &str, key: &[u8]) -> Result<bool, String> {
        self.0.kv_exists(cf, key)
    }
    fn kv_iter_cf(&self, cf: &str) -> Result<Vec<(Vec<u8>, Vec<u8>)>, String> {
        self.0.kv_iter_cf(cf)
    }
}

fn kek(b: u8) -> zeroize::Zeroizing<[u8; kek::KEK_LEN]> {
    zeroize::Zeroizing::new([b; kek::KEK_LEN])
}

fn node(tenant: &str, content: &str) -> MemoryNode {
    let mut n = crate::tests::node(content);
    n.repo = tenant.into();
    n
}

fn raw_entry(kv: &SharedKv, tenant: &str) -> serde_json::Value {
    serde_json::from_slice(&kv.kv_get(cf::KEYS, tenant.as_bytes()).unwrap().unwrap()).unwrap()
}

#[test]
fn with_a_kek_no_tenant_key_is_stored_in_clear() {
    let kv = SharedKv::default();
    let s = MemoryDagStore::<MemoryNode>::new_encrypted(Box::new(kv.clone()))
        .with_kek(kek(7))
        .unwrap();
    let n = node("r1", "hello");
    let id = s.put_node(&n).unwrap();
    let e = raw_entry(&kv, "r1");
    assert!(e["key"].is_null(), "no clear key on disk: {e}");
    assert!(e["wrapped"].is_string());
    assert_eq!(s.get_node(&id).unwrap(), Some(n));
}

#[test]
fn an_existing_store_is_rewrapped_on_its_first_open_with_the_kek() {
    let kv = SharedKv::default();
    let s = MemoryDagStore::<MemoryNode>::new_encrypted(Box::new(kv.clone()));
    let n = node("r1", "before the kek");
    let id = s.put_node(&n).unwrap();
    assert!(
        raw_entry(&kv, "r1")["key"].is_string(),
        "main's layout: key in clear"
    );
    drop(s);

    let s = MemoryDagStore::<MemoryNode>::new_auto_with_kek(Box::new(kv.clone()), Some(kek(7)))
        .unwrap();
    assert!(raw_entry(&kv, "r1")["key"].is_null());
    assert_eq!(
        s.get_node(&id).unwrap(),
        Some(n),
        "same tenant key, now wrapped"
    );
}

#[test]
fn a_copy_of_the_store_without_the_kek_reads_nothing_and_a_wrong_kek_is_refused() {
    let kv = SharedKv::default();
    let s = MemoryDagStore::<MemoryNode>::new_encrypted(Box::new(kv.clone()))
        .with_kek(kek(7))
        .unwrap();
    let id = s.put_node(&node("r1", "secret")).unwrap();
    drop(s);

    let no_kek = MemoryDagStore::<MemoryNode>::new_encrypted(Box::new(kv.clone()));
    assert!(
        no_kek.get_node(&id).is_err(),
        "a wrapped keyring without its KEK fails closed"
    );
    assert!(
        MemoryDagStore::<MemoryNode>::new_auto_with_kek(Box::new(kv.clone()), Some(kek(8)))
            .is_err()
    );
}

#[test]
fn a_wrapped_key_moved_to_another_tenant_does_not_open() {
    let w = kek::wrap(&[7; 32], "r1", 1, &[9; 32]).unwrap();
    assert!(kek::unwrap(&[7; 32], "r1", 1, &w).is_ok());
    assert!(kek::unwrap(&[7; 32], "r2", 1, &w).is_err());
    assert!(kek::unwrap(&[7; 32], "r1", 2, &w).is_err());
    assert!(kek::unwrap(&[8; 32], "r1", 1, &w).is_err());
}

#[test]
fn shredding_still_forgets_under_a_kek() {
    let kv = SharedKv::default();
    let s = MemoryDagStore::<MemoryNode>::new_encrypted(Box::new(kv.clone()))
        .with_kek(kek(7))
        .unwrap();
    let id = s.put_node(&node("r1", "to forget")).unwrap();
    assert!(s.shred_tenant("r1").unwrap());
    let e = raw_entry(&kv, "r1");
    assert!(e["key"].is_null() && e.get("wrapped").is_none_or(|w| w.is_null()));
    assert_eq!(s.get_node(&id).unwrap(), None);
}

#[cfg(unix)]
#[test]
fn the_kek_file_must_be_owner_only_hex_of_32_bytes() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("mem-kek-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("kek");
    std::fs::write(&p, hex::encode([5u8; 32])).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        kek::kek_from_file(&p).is_err(),
        "group/other readable is refused"
    );
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(*kek::kek_from_file(&p).unwrap(), [5u8; 32]);
    std::fs::write(&p, "abcd").unwrap();
    assert!(kek::kek_from_file(&p).is_err(), "wrong length is refused");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_kek_from_the_store_key_is_stable_domain_separated_and_key_dependent() {
    let a = kek::kek_from_store_key(&[0xab; 32]);
    assert_eq!(
        *a,
        *kek::kek_from_store_key(&[0xab; 32]),
        "stable across restarts"
    );
    assert_ne!(*a, *kek::kek_from_store_key(&[0xac; 32]));
    assert_ne!(&a[..], &[0xab; 32][..], "never the store key itself");
}
