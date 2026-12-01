# check formatting
fmt:
    cargo fmt --all -- --check

# apply formatting
fmt-write:
    cargo fmt --all

# lint native and wasm targets with warnings as errors
clippy:
    cargo clippy --workspace --all-targets -- -D warnings
    cargo clippy -p cloudlease-worker -p cloudlease-test-worker -p cloudlease-machines-worker --target wasm32-unknown-unknown -- -D warnings

# run the Rust tests
test:
    cargo test --workspace

# build the test and machines Workers and run their miniflare suites
test-worker:
    pnpm install --frozen-lockfile
    pnpm run typecheck
    pnpm run test:worker
    pnpm run test:machines

# stage and pull a run through fake S3 and CloudFront with the infra/aws-staging scripts
test-staging:
    infra/aws-staging/test.sh

# check the machines deploy guard against a fake Wrangler
test-deploy:
    apps/machines/deploy-test.sh

# everything CI runs
check: fmt clippy test test-worker test-staging test-deploy
