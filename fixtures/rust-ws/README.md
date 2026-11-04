# rust-ws

Phase 8 acceptance fixture: a two-crate workspace with a seeded bug that
spans both crates. `cargo test` fails until `shapes::Rect::area` multiplies
and `report::total_area` sums areas (not perimeters).

The tests copy it to a temp dir and `git init` it there.
