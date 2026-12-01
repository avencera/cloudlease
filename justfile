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

# stage and pull a run through fake S3 and CloudFront with the infra/aws-staging scripts
test-staging:
    infra/aws-staging/test.sh

# check the machines deploy guard against a fake Wrangler
test-deploy:
    apps/machines/deploy-test.sh

# everything CI runs
check: fmt clippy test test-worker test-staging test-modal test-dashboard test-deploy
