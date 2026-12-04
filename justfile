# check formatting
fmt:
    cargo fmt --all -- --check

# apply formatting
fmt-write:
    cargo fmt --all

# lint native and wasm targets with warnings as errors
clippy:
    cargo clippy --workspace --all-targets -- -D warnings
    cargo clippy -p cloudlease-worker -p cloudlease-queue -p cloudlease-test-worker -p cloudlease-machines-worker -p cloudlease-queue-worker --target wasm32-unknown-unknown -- -D warnings

# run the Rust tests
test:
    cargo test --workspace

# run more simulation seeds than CI does, in release mode
dst seeds="10000":
    DST_SEEDS={{seeds}} cargo test --release -p cloudlease-sim --test dst seed_sweep -- --ignored --nocapture

# build the test, machines and queue Workers and run their miniflare suites
test-worker:
    pnpm install --frozen-lockfile
    pnpm run typecheck
    pnpm run test:worker
    pnpm run test:machines
    pnpm run test:queue

# build the machines Worker and drive it under wrangler dev across a crash mid-lease,
# against a fake DigitalOcean (apps/machines/smoke)
machines-restart-smoke:
    pnpm install --frozen-lockfile
    pnpm run build:machines
    node --no-deprecation apps/machines/smoke/restart-smoke.mjs

# test, lint, format-check and type-check the command-only Modal adapter
test-modal:
    cd providers/modal && uv run --locked --group dev pytest
    cd providers/modal && uv run --locked --group dev ruff check
    cd providers/modal && uv run --locked --group dev ruff format --check
    cd providers/modal && uv run --locked --group dev mypy

# type-check, lint, unit-test and build the queue dashboard
test-dashboard:
    pnpm --dir apps/queue-dashboard install --frozen-lockfile
    pnpm --dir apps/queue-dashboard check
    pnpm --dir apps/queue-dashboard lint
    pnpm --dir apps/queue-dashboard test:unit
    pnpm --dir apps/queue-dashboard build

# everything CI runs
check: fmt clippy test test-worker machines-restart-smoke test-modal test-dashboard
