# Vendored ecgnet-rt

- Source: `ecg-net/runtime/ecgnet-rt` at commit `f42d07509e00b506a4c5e05e105abde67e08df31`
  (Nov 27, 2026), the same runtime that the browser demo at
  https://huggingface.co/spaces/mkieffer/ecg-af-early-warning compiles to WebAssembly.
  Copied unchanged: `Cargo.toml` and `src/`. Tests, examples and fixtures are left out.
- License: MIT (`LICENSE`, from the published `ecg-af-early-warning` repository).
- `models/gbm-vtvf.npz`: the VT/VF boosted trees from
  https://huggingface.co/mkieffer/ecg-af-early-warning (`trees-vtvf/gbm-vtvf.npz`),
  CC BY-NC-SA 4.0. SHA-256 `12b4215c3c613c8722d9bb3a68e45fd4070e7dac72943a16a0a2c4a6a3d43802`.

Pig Pal uses only `gbm` (trees, features, causal context) and `alarm`. Update by copying a
newer `src/` and checking `cargo run --release -- --rhythm-replay` on a saved session.
