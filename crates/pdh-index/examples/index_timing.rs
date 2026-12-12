//! How long indexing a session's log takes: `cargo run -p pdh-index
//! --example index_timing -- <session.jsonl>` (on a copy: it writes
//! `index.sqlite` beside it).

fn main() {
    for arg in std::env::args().skip(1) {
        let log = std::path::PathBuf::from(&arg);
        for what in ["first", "again"] {
            let clock = std::time::Instant::now();
            match pdh_index::Index::open(&log) {
                Ok(index) => println!(
                    "{what}: {:?}, {} events",
                    clock.elapsed(),
                    index.count().unwrap_or(0)
                ),
                Err(e) => println!("{what}: {e}"),
            }
        }
    }
}
