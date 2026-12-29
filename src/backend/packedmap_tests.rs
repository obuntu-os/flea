use super::*;
use std::collections::HashMap as StdMap;

#[test]
fn empty_map_returns_none() {
    let map = PackedMap::from_pairs(std::iter::empty::<(&str, &str)>());
    assert_eq!(map.get(""), None);
    assert_eq!(map.get(".txt"), None);
    assert!(map.arena.is_empty());
}

#[test]
fn duplicate_keys_keep_the_last_value_like_hashmap() {
    let pairs = [
        (".txt", "text/plain"),
        (".rs", "text/rust"),
        (".txt", "text/x-override"),
        (".rs", "text/x-rust-final"),
        (".txt", "text/x-final"),
    ];
    let map = PackedMap::from_pairs(pairs);
    let expected: StdMap<&str, &str> = pairs.into_iter().collect();
    for (k, v) in expected {
        assert_eq!(map.get(k), Some(v), "key={k}");
    }
    assert_eq!(map.map.entries.len(), 2);
}

#[test]
fn arena_deduplicates_shared_values_across_tables() {
    let mut keys = Vec::new();
    for i in 0..200 {
        keys.push(format!(".ext{i:03}"));
    }
    let shared = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
    let mut builder = ArenaBuilder::new();
    let t1 = builder.table(keys[..100].iter().map(|k| (k.as_str(), shared)));
    let t2 = builder.table(keys[100..].iter().map(|k| (k.as_str(), shared)));
    let arena = builder.finish();

    // 200 distinct 7-byte keys (1400 B) + 1 copy of the 71-byte value, not 200 copies.
    assert!(
        arena.len() < 2000,
        "arena should deduplicate repeated values, got {} bytes",
        arena.len()
    );
    for k in &keys[..100] {
        assert_eq!(t1.get(&arena, k), Some(shared));
        assert_eq!(t2.get(&arena, k), None);
    }
    for k in &keys[100..] {
        assert_eq!(t2.get(&arena, k), Some(shared));
        assert_eq!(t1.get(&arena, k), None);
    }
}

#[test]
fn differential_parity_with_hashmap_across_sizes_and_utf8() {
    for count in [1usize, 7, 8, 63, 64, 513] {
        let mut owned = Vec::with_capacity(count);
        for i in 0..count {
            let k = if i % 5 == 0 {
                format!("café_{i}_日本語.txt")
            } else {
                format!("key_{i:04}")
            };
            let v = format!("type/sub_{}", i % 17);
            owned.push((k, v));
        }
        let expected: StdMap<&str, &str> = owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let map = PackedMap::from_pairs(owned.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        for (k, v) in &expected {
            assert_eq!(map.get(k), Some(*v), "count={count} key={k}");
        }
        assert_eq!(map.get("missing_key"), None);
        assert_eq!(map.get(""), None);
    }
}

#[test]
fn empty_key_and_value_work_and_oversized_entries_are_skipped() {
    let huge = "x".repeat(usize::from(u16::MAX) + 1);
    let map = PackedMap::from_pairs([
        ("", "empty-key"),
        ("empty-val", ""),
        (huge.as_str(), "too-long-key"),
        ("too-long-val", huge.as_str()),
        ("ok", "value"),
    ]);
    assert_eq!(map.get(""), Some("empty-key"));
    assert_eq!(map.get("empty-val"), Some(""));
    assert_eq!(map.get(huge.as_str()), None);
    assert_eq!(map.get("too-long-val"), None);
    assert_eq!(map.get("ok"), Some("value"));
}
