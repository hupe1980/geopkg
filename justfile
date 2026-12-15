# CI sets this for every job. A local gate that does not deny warnings cannot
# reproduce a CI failure.
export RUSTFLAGS := "-D warnings"

default: ci

# Everything CI gates on, runnable locally (site aside).
ci: test lint deny

# Check the tools the recipes need.
doctor:
    #!/usr/bin/env bash
    set -uo pipefail
    for tool in cargo rustup just zola cargo-deny cargo-fuzz uv sqlite3; do
        if command -v "$tool" >/dev/null; then echo "ok       $tool"; else echo "missing  $tool"; fi
    done
    rustup toolchain list | grep -q '^1.85.0' && echo "ok       rust 1.85.0 (MSRV)" || echo "missing  rustup toolchain install 1.85.0"
    rustup toolchain list | grep -q '^nightly' && echo "ok       nightly (docs, fuzz)" || echo "missing  rustup toolchain install nightly"
    rustup target list --installed | grep -q '^wasm32-unknown-unknown' && echo "ok       wasm32-unknown-unknown" || echo "missing  rustup target add wasm32-unknown-unknown"

test:
    cargo test --locked
    cargo +1.85.0 test --locked
    # The two-second bound of tests/scale.rs holds for release builds.
    cargo test --locked --release --test scale

lint:
    cargo fmt --all -- --check
    cargo clippy --locked --all-targets --all-features -- -D warnings
    # As docs.rs builds it: nightly, every feature, `--cfg docsrs`.
    RUSTDOCFLAGS="-D warnings --cfg docsrs" cargo +nightly doc --locked --all-features --no-deps
    # The crate as published builds on its own (dirty: a local tree has uncommitted work).
    cargo package --locked --allow-dirty
    # The core is no_std: it builds for the browser.
    cargo build --locked --lib --target wasm32-unknown-unknown
    RUSTFLAGS="-D warnings" cargo build --locked --lib --no-default-features --target wasm32-unknown-unknown

# SQLite, GDAL and geodiff as oracles on seeded corpora (needs uv).
oracle scenarios="1000" seed="1":
    cargo build --locked --release --example geopkg
    uv run --quiet --isolated --python 3.12 --with pygeodiff==2.3.2 python -I oracle/run.py target/release/examples/geopkg {{scenarios}} {{seed}}
    uv run --quiet --isolated --python 3.12 --with pygeodiff==2.3.2 python -I oracle/diff.py target/release/examples/geopkg {{scenarios}} {{seed}}
    uv run --quiet --isolated --python 3.12 python -I oracle/read.py target/release/examples/geopkg {{scenarios}} {{seed}}
    uv run --quiet --isolated --python 3.12 --with fiona==1.10.1 --with pyogrio==0.11.1 --with pyarrow==26.0.1 python -I oracle/gdal.py target/release/examples/geopkg 200 {{seed}}
    uv run --quiet --isolated --python 3.12 --with pygeodiff==2.3.2 --with fiona==1.10.1 python -I oracle/write.py target/release/examples/geopkg {{scenarios}} {{seed}}
    just validator
    uv run --quiet --isolated --python 3.12 --with pyogrio==0.11.1 python -I oracle/create.py target/release/examples/geopkg 200 {{seed}} target/oracle/validate_gpkg.py
    uv run --quiet --isolated --python 3.12 python -I oracle/validate.py target/release/examples/geopkg target/oracle/validate_gpkg.py
    uv run --quiet --isolated --python 3.12 python -I oracle/check.py target/release/examples/geopkg {{scenarios}} {{seed}}
    rm -rf target/crash && GEOPKG_CRASH_DIR=target/crash cargo test --locked --lib --all-features survives
    uv run --quiet --isolated --python 3.12 python -I oracle/crash.py target/crash

# GDAL's GeoPackage validator, pinned by its SHA-256 (runs on Python's sqlite3 alone).
validator:
    mkdir -p target/oracle
    test -f target/oracle/validate_gpkg.py || curl -fsSL -o target/oracle/validate_gpkg.py https://raw.githubusercontent.com/OSGeo/gdal/v3.13.4/swig/python/gdal-utils/osgeo_utils/samples/validate_gpkg.py
    echo "fcfddfab1383da4361e7bc54a8e5a8c2b539289ed39c570d128b3c0c05a25848  target/oracle/validate_gpkg.py" | shasum -a 256 -c -

# geopkg's reader and writer beside GDAL's on one million points (writes target/bench/points.gpkg once).
bench:
    cargo build --locked --release --example bench --example bench_write
    uv run --quiet --isolated --python 3.12 --with pyogrio==0.11.1 --with pyarrow==26.0.1 --with numpy python -I oracle/bench.py target/release/examples/bench target/release/examples/bench_write

# Rewrite the GDAL-made test fixtures under tests/data.
fixtures:
    uv run --quiet --isolated --python 3.12 --with fiona==1.10.1 python -I oracle/fixtures.py tests/data

# Fuzz one target (changeset, geometry, roundtrip, database, schema, edit, validate) for a number of seconds.
fuzz target="changeset" seconds="600":
    cd fuzz && cargo +nightly fuzz run {{target}} -- -max_total_time={{seconds}} -rss_limit_mb=2048 -timeout=10

fmt:
    cargo fmt --all

# Licences, advisories, sources (deny.toml).
deny:
    cargo deny --all-features check

# The documentation site (site/).
site:
    zola --root site build
