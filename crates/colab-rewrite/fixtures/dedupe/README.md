# Duplicate-extract fixture

Real output of rust-analyzer's "Extract into function", for
`dedupe_plan`'s tests. Never edit these by hand: regenerate them.

- `source.rs.txt`: a crate's `src/lib.rs` with one run (lines 8–13 and
  17–22) in two functions.
- `extract-a.rs.txt`, `extract-b.rs.txt`: that file after rust-analyzer's
  extract at the first copy and at the second, each made in its own copy of
  a scratch `git init` crate (with a scratch `CARGO_TARGET_DIR`):

```sh
colab action --at src/lib.rs:8:5-13:16 --kind refactor.extract \
  --title "Extract into function" --write        # extract-a
colab action --at src/lib.rs:17:5-22:16 --kind refactor.extract \
  --title "Extract into function" --write        # extract-b
```

Made 2026-12-07 with the rust-analyzer of Rust 1.100.
