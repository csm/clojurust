# Benchmarks

Small synthetic benchmarks for comparing cljrs with Babashka and JVM Clojure.
They run from the repository root.

| File | Measures |
|---|---|
| `chunked_seqs.cljc` | `map`, `filter`, `reduce`, `for`, `doseq` and `first` over chunked sources |
| `map_reduce_profile.cljc` | 150 passes of `map` and `reduce` over 100,000 elements, for profiling and memory use |

## Timings

```bash
cargo build --release -p cljrs

# cljrs, default tiers
./target/release/cljrs run examples/benchmarks/chunked_seqs.cljc

# cljrs, eager JIT
./target/release/cljrs --ir-threshold 1 --jit-threshold 2 run examples/benchmarks/chunked_seqs.cljc

# cljrs, AOT
./target/release/cljrs compile examples/benchmarks/chunked_seqs.cljc -o target/chunked_seqs
./target/chunked_seqs

# Babashka and JVM Clojure
bb examples/benchmarks/chunked_seqs.cljc
clojure -M examples/benchmarks/chunked_seqs.cljc
```

## Memory and profiling

```bash
# macOS; on Linux use `/usr/bin/time -v`
/usr/bin/time -l ./target/release/cljrs run --gc-stats /tmp/gc.txt \
    examples/benchmarks/map_reduce_profile.cljc
```

On macOS, `sample <pid> 5` profiles the loop while it runs.
