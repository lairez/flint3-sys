# flint3-sys

[FLINT](https://flintlib.org/) bindings for the Rust programming language, using [bindgen](https://github.com/rust-lang/rust-bindgen).

## Versioning

This crate follows FLINT's versioning, except for the patch version, which may increase faster.

## Optional Features

- `gmp-mpfr-sys`: Enables a dependency on the [gmp-mpfr-sys](https://crates.io/crates/gmp-mpfr-sys) crate and builds bundled FLINT against GMP and MPFR libraries provided by it. If this feature is *not* enabled, the bundled FLINT build relies on system GMP and MPFR.

- `run-bindgen`: Adds [bindgen](https://github.com/rust-lang/rust-bindgen) as a build dependency and regenerates the bindings. Useful for maintenance (see below) or for using system libraries.

- `use-system-libs`: Links dynamically against a system FLINT discovered with `pkg-config`. The detected FLINT major/minor version must match the bundled FLINT version,  unless `run-bindgen` is also enabled.

  This feature is experimental and will probably remain so forever. The reason is that we cannot provide a stable Rust API when linking against an unknown system library. But this sometimes works, and it cuts compilation time significantly.
  
  If `gmp-mpfr-sys` is enabled, then its own feature `gmp-mpfr-sys/use-system-libs` should also be enabled.

## Metadata

This crate passes the following metadata to its dependents:

- `DEP_FLINT_LIB_DIR`: Path to the directory containing FLINT, when available.
- `DEP_FLINT_INCLUDE_DIR`: Path to the directory containing FLINT headers, such as `DEP_FLINT_INCLUDE_DIR/flint/flint.h`.

This is useful for crates that need to compile a C library depending on FLINT. See the [Cargo book](https://doc.rust-lang.org/cargo/reference/build-scripts.html#the-links-manifest-key) for more details.

## System FLINT

To use a system FLINT instead of building the bundled source:

```sh
cargo test --features use-system-libs
```

This requires a `flint.pc` file visible to `pkg-config`. The system FLINT is linked dynamically. This feature also forwards `use-system-libs` to `gmp-mpfr-sys`, so the dependency graph consistently uses system FLINT, GMP, and MPFR instead of mixing a system FLINT with Rust-built GMP/MPFR libraries.

## Caching bundled FLINT

Bundled builds cache the FLINT archive and installed headers for reuse across Cargo projects and target directories on the same machine. On a cache hit, FLINT still runs its configuration checks for the current toolchain and GMP/MPFR libraries, then skips native compilation.

- Linux and other Unix hosts: `$XDG_CACHE_HOME/flint3-sys` or `$HOME/.cache/flint3-sys`
- macOS: `$HOME/Library/Caches/flint3-sys`
- Windows: `%LOCALAPPDATA%\flint3-sys`

Set `FLINT_SYS_CACHE` to choose another directory. Relative paths are resolved from the crate directory. An empty value or `_` disables the shared cache. You can delete the cache directory at any time to reclaim disk space.

`use-system-libs` bypasses the cache. Cross-compilation and native configurations the build script cannot fingerprint build locally. Cached archives may contain debug paths from the original build directory.

## Licensing

This crate is distributed under the MIT license.  
Note that FLINT itself is licensed under the LGPLv3.

## Why not [flint-sys](https://crates.io/crates/flint-sys)?

~~There seems to be too much manual work which makes the maintenance hard and the package often outdated.~~

That was the reason, but `flint-sys` is now up-to-date.
Choose what works for you.

## Architecture

Creating a `*-sys` crate involves several design decisions, as outlined by [Kornel](https://kornel.ski/rust-sys-crate). There is no perfect choice.

### Which FLINT library?

By default, this crate builds the bundled FLINT source and links it statically.
In this way, we control FLINT's version, and FLINT is compiled with applicable hardware optimizations, but compile times can be irritating.

The `use-system-libs` feature takes the opposite approach: it asks `pkg-config` for an installed FLINT and links to it dynamically.
In this way, there is no need to compile FLINT, but the bindings may not match the actual library. It may still work if you only use the common denominator of the bindings and the system library.

### When to run bindgen?

There are two strategies:

1. Generate bindings during maintenance and ship `bindgen/flint.rs`.
2. Run `bindgen` in the build script.

The default is to use the checked-in bindings. This keeps normal builds faster and avoids requiring `libclang`. It also gives downstream users a predictable Rust API. But *it is important to understand that the bindings may not be 100% accurate!* The FLINT API depends on *both* the version *and* the machine-dependent configuration. We assume `FLINT_BITS==64` and `FLINT_USES_PTHREAD`, but we don't assume anything about `FLINT_USES_CPUSET`; this is why `thread_pool.h` is not exposed.

The `run-bindgen` feature regenerates the bindings during the build. This ensures that the bindings are accurate, but it means that the Rust API is not fully predictable. This feature is also useful for package maintenance.

### Concretely

- *default features*. Use the bundled FLINT library and the bundled bindings.
    - :green_circle: Predictable FLINT version
    - :green_circle: Predictable Rust API
    - :red_circle: Large compile time

- `--features use-system-libs`. Uses the system FLINT library and the bundled bindings. You can use this option on your computer if you know what you are doing.
    - :green_circle: Fast compilation
    - :red_circle: Unpredictable FLINT version
    - :orange_circle: The Rust API may not match the system FLINT, but it may still be OK if only the minor version differs.

- `--features run-bindgen`. Uses the bundled FLINT library and generates the bindings at build time. This is especially useful when the maintainer updates the bundled FLINT library.
    - :green_circle: Predictable FLINT version
    - :green_circle: Predictable Rust API
    - :red_circle: Large compile time
    - :red_circle: Dependency on `bindgen` and `libclang`

- `--features run-bindgen,use-system-libs`. Uses the system FLINT library and generates the bindings at build time.
    - :red_circle: Unpredictable FLINT version
    - :red_circle: Unpredictable Rust API
    - :red_circle: Binding generation is a fragile process; on an unknown FLINT version, expect the unexpected
    - :green_circle: If it works, Rust API and FLINT will be compatible
    - :green_circle: Fast compilation

### GMP and MPFR

FLINT depends on GMP and MPFR. With the bundled FLINT build, this crate can either rely on system GMP/MPFR or, if the `gmp-mpfr-sys` feature is enabled, build and link against the libraries provided by the `gmp-mpfr-sys` crate.

The feature `use-system-libs` also enables `gmp-mpfr-sys/use-system-libs`. *Recall that this feature is experimental.*

## Maintenance

To update the bundled version of FLINT:

1. Update the `./flint` submodule.
2. Run `KEEP_BINDGEN_OUTPUT=1 cargo build -F run-bindgen` to regenerate `./bindgen/flint.rs`.
3. Test thoroughly.
4. Commit the changes.
