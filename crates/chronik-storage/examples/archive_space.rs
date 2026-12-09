//! Where an archive's bytes go, per field and per index structure.
//!
//! usage: cargo run --release -p chronik-storage --example archive_space -- <archive.tar>...
use std::collections::BTreeMap;
use tantivy::Index;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut totals: BTreeMap<(String, &'static str), u64> = BTreeMap::new();
    let mut store = 0u64;
    let mut docs = 0u64;
    for path in std::env::args().skip(1) {
        let dir = tempfile::tempdir()?;
        tar::Archive::new(std::fs::File::open(&path)?).unpack(dir.path())?;
        let index = Index::open_in_dir(dir.path().join("index"))?;
        let usage = index.reader()?.searcher().space_usage()?;
        for seg in usage.segments() {
            docs += seg.num_docs() as u64;
            store += seg.store().total().get_bytes();
            for (label, part) in [
                ("postings", seg.postings()),
                ("positions", seg.positions()),
                ("terms", seg.termdict()),
                ("fast", seg.fast_fields()),
                ("fieldnorms", seg.fieldnorms()),
            ] {
                for usage in part.fields() {
                    *totals.entry((usage.field_name().to_string(), label)).or_default() += usage.total().get_bytes();
                }
            }
        }
    }
    let mb = |b: u64| b as f64 / 1e6;
    let all: u64 = store + totals.values().sum::<u64>();
    println!("docs {docs}, total {:.1} MB, {:.1} B/doc", mb(all), all as f64 / docs.max(1) as f64);
    println!("{:<14} {:>10.1} MB  {:>5.1}%", "store", mb(store), 100.0 * store as f64 / all as f64);
    let mut rows: Vec<_> = totals.into_iter().filter(|(_, b)| *b > 0).collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1));
    for ((field, label), bytes) in rows {
        println!("{:<14} {:<10} {:>10.1} MB  {:>5.1}%", field, label, mb(bytes), 100.0 * bytes as f64 / all as f64);
    }
    Ok(())
}
