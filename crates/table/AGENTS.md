# table

- **Polars computes `NaN` where R says `NA`** (`cor` over a constant group), so each IR lowering that can produce `NaN` decides which R means (`crates/table/tests/test_table/main.rs`).
