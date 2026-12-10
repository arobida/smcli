# Dependency upgrades

Upgrade `notify` 8 → 9, `rusqlite` 0.40 → 0.43, `taladb` 0.12 → 0.13.4 and `model2vec-rs` 0.3 → 0.6, plus a lockfile refresh. Findings come from upstream changelogs and source (semble), not yet from compiling.

## Findings

- **taladb 0.13.4**: no storage, index, snapshot or vector format change from 0.11 through 0.13.4; no rebuild needed, so index file names stay. `TalaDbError` is now `#[non_exhaustive]` and upstream recommends `TalaDbError::code()` over matching variants. 0.12.1 replaced the unmaintained YAML chain (`serde_yaml_ng`) with a maintained fork (`serde_norway`), which is configuration-compatible.
- **model2vec-rs 0.6**: `StaticModel::from_bytes(tokenizer, model, config, normalize)`, `encode` and `encode_single` are unchanged. The tokenizer was rewritten (fast WordPiece), and `encode` now truncates at the config's `max_length` (512 if absent). Embeddings may drift while the model identity hash (raw files) stays the same, so stale vectors would not trigger a reindex.
- **notify 9**: direct use only in `crates/smcli-service/src/context_cache.rs:228-254`. 9.0.0-rc.6 → 9.0.0 also arrives transitively through `fff-search`.
- **rusqlite 0.43**: declared in `smcli-core`, `smcli-service`, `smcli-search` (dev). Used in `smcli-core` `history.rs` (open flags, `create_scalar_function`, migrations), `import.rs`, `prune.rs`, and `smcli-service/src/service.rs:121,1615`.

## Steps

Each step is coded, reviewed, then verified with its focused test only (run by kteam). `make test` runs once at the end.

1. **Lockfile refresh**: `cargo update`, `cargo check --workspace`. Test: `make test-rust PKG=smcli-service`.
2. **notify 9**: bump `crates/smcli-service/Cargo.toml`; fix the watcher in `context_cache.rs` if event types changed. Test: `make test-service`.
3. **rusqlite 0.43**: bump the three `Cargo.toml` entries (keep `bundled`, `functions`); fix compile errors. Test: `make test-rust PKG=smcli-core`.
4. **taladb 0.13**: bump `crates/smcli-search/Cargo.toml`; add a `_` arm to the error match at `index.rs:1410-1416`; replace the "Manual upgrade required" text match (`index.rs:1402-1419`) with `code()` where an equivalent exists. No index rename. Test: `make test-rust PKG=smcli-search`.
5. **model2vec 0.6**: bump the version; check parity with `make test-rust PKG=smcli-search FILTER=potion` (`tests/reference.json`), then `make ranking`.
   - Vectors match: done.
   - Vectors drift: fold the model2vec version into the index name or identity so old indexes rebuild, and refresh `reference.json` only if the new output is correct.
6. **Final check**: `make test`, then `make fresh` and a manual search against an existing index.

## Risks

- Step 5 is the only real unknown: silent embedding drift would degrade search without forcing a reindex.
- `TypeError` and `Migration` variants were not confirmed in taladb 0.13; the compiler will flag them.
