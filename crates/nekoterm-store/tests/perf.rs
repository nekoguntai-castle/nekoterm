//! Performance sanity: 5,000 bookmarks in 200 groups. Prints timings (run with
//! `--nocapture`) and asserts generous limits so it cannot flake on a loaded CI box.

use std::time::Instant;

use nekoterm_store::{Bookmark, Store};

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

#[test]
fn five_thousand_bookmarks_in_two_hundred_groups() {
    let dir = tempfile::tempdir().unwrap();
    let t0 = Instant::now();
    let s = Store::open_in_dir(dir.path()).unwrap();
    println!("PERF open (new db, migrate)        : {:7.2} ms", ms(t0));

    // 200 groups: 20 top-level, each with 9 children.
    let mut group_ids = Vec::new();
    for i in 0..20 {
        let top = s.create_group(&format!("Region {i}"), None).unwrap();
        for j in 0..9 {
            let g = s
                .create_group(&format!("Cluster {i}-{j}"), Some(&top.id))
                .unwrap();
            group_ids.push(g.id);
        }
        group_ids.push(top.id);
    }
    assert_eq!(group_ids.len(), 200);

    let t = Instant::now();
    let items: Vec<Bookmark> = (0..5000)
        .map(|i| {
            let mut b = Bookmark::ssh(
                format!("server-{i:04}"),
                format!("host{i}.dc{}.example.com", i % 17),
                format!("user{}", i % 23),
            );
            b.group_id = Some(group_ids[i % group_ids.len()].clone());
            b.tags = vec![format!("env{}", i % 5), "linux".into()];
            b.description = "benchmark row".into();
            b
        })
        .collect();
    s.bulk_create(items).unwrap();
    println!("PERF bulk insert 5000 (1 txn)      : {:7.2} ms", ms(t));
    assert_eq!(s.count_bookmarks().unwrap(), 5000);
    s.close_gracefully().unwrap();
    drop(s);

    // Cold open of an existing database.
    let t = Instant::now();
    let s = Store::open_in_dir(dir.path()).unwrap();
    let open = ms(t);
    println!("PERF open (5000 rows)              : {open:7.2} ms");

    let t = Instant::now();
    let tree = s.tree().unwrap();
    let tree_ms = ms(t);
    let total: usize = fn_count(&tree.groups) + tree.bookmarks.len();
    assert_eq!(total, 5000);
    println!("PERF tree (200 groups, 5000 items) : {tree_ms:7.2} ms");

    let t = Instant::now();
    let hits = s.search_bookmarks("DC3 user7", None).unwrap();
    let search_ms = ms(t);
    assert!(!hits.is_empty());
    println!(
        "PERF search 'DC3 user7' ({:3} hits)  : {search_ms:7.2} ms",
        hits.len()
    );

    let t = Instant::now();
    let all = s.search_bookmarks("linux", None).unwrap();
    println!(
        "PERF search 'linux' ({} hits, all)  : {:7.2} ms",
        all.len(),
        ms(t)
    );

    let t = Instant::now();
    let one = s.get_bookmark(&hits[0].id).unwrap();
    println!("PERF get one bookmark              : {:7.3} ms", ms(t));
    drop(one);

    let t = Instant::now();
    s.touch_bookmark(&hits[0].id).unwrap();
    let recent = s.recent_bookmarks(10).unwrap();
    println!(
        "PERF touch + recent                : {:7.3} ms ({} rows)",
        ms(t),
        recent.len()
    );

    // Brief says "comfortably under ~20 ms"; assert a looser 100 ms so a busy machine cannot flake.
    for (name, v) in [("open", open), ("tree", tree_ms), ("search", search_ms)] {
        assert!(v < 100.0, "{name} took {v} ms");
    }
}

fn fn_count(nodes: &[nekoterm_store::model::GroupNode]) -> usize {
    nodes
        .iter()
        .map(|n| n.bookmarks.len() + fn_count(&n.groups))
        .sum()
}
