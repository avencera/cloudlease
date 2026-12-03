//! Seeded simulation runs: a fixed set for CI, a replay of one seed, and a long local sweep
//!
//! - `cargo test -p cloudlease-sim --test dst` runs the fixed seeds
//! - `DST_SEED=<seed> cargo test -p cloudlease-sim --test dst -- --exact replay --nocapture` replays
//!   one seed and prints every event; a failure's replay line also carries `DST_FAULTS`,
//!   `DST_SABOTAGE`, `DST_ACTIVE_MS` or `DST_DRAIN_MS` when its run set them
//! - `DST_SEEDS=<count> [DST_SEED_START=<first>] cargo test --release -p cloudlease-sim
//!   --test dst seed_sweep -- --ignored --nocapture` runs many more seeds

use std::{env, time::Duration};

use cloudlease_sim::{Config, Failure, Faults, Sabotage, Stats, run};

/// Seeds every CI run checks
const FIXED_SEEDS: u64 = 64;

/// Seeds that once broke an invariant, kept so the fix stays fixed
const REGRESSIONS: &[u64] = &[];

fn env_u64(name: &str) -> Option<u64> {
    let value = env::var(name).ok()?;

    Some(
        value
            .parse()
            .unwrap_or_else(|_| panic!("{name} must be a whole number, not {value:?}")),
    )
}

fn check(seed: u64, config: &Config) -> cloudlease_sim::Summary {
    run(seed, config).unwrap_or_else(|failure| panic!("{failure}"))
}

#[test]
fn fixed_seeds_hold_every_invariant() {
    let config = Config::default();
    let mut machines = 0;
    let mut resources = 0;
    let mut stats = Vec::new();
    for seed in (0..FIXED_SEEDS).chain(REGRESSIONS.iter().copied()) {
        let summary = check(seed, &config);
        machines += summary.machines;
        resources += summary.resources;
        stats.push(summary.stats);
    }

    // the runs do real work: dozens of machines each, most of them created
    assert!(machines > FIXED_SEEDS * 20, "only {machines} machines");
    assert!(resources > FIXED_SEEDS * 20, "only {resources} resources");
    // and every fault path runs in some seed; the sweep's permit release has its own test
    // below, since retried acquires leave it little to do here
    let total = |field: fn(&Stats) -> u64| stats.iter().map(field).sum::<u64>();
    assert!(
        total(|stats| stats.lost_creates) > 0,
        "no create lost its response"
    );
    assert!(
        total(|stats| stats.out_of_stock) > 0,
        "no create was refused for stock"
    );
    assert!(total(|stats| stats.reclaims) > 0, "no server was reclaimed");
    assert!(
        total(|stats| stats.sweep_deletes) > 0,
        "the sweep deleted nothing"
    );
    assert!(
        total(|stats| stats.lost_gate_answers) > 0,
        "no gate answer was lost"
    );
    assert!(
        total(|stats| stats.crashes) > 0,
        "no owner object was reset"
    );
}

#[test]
fn a_seed_replays_exactly() {
    let config = Config::default();

    assert_eq!(run(7, &config).ok(), run(7, &config).ok());
    assert_ne!(run(7, &config).ok(), run(8, &config).ok());
}

/// Runs a sabotaged app over seeds until one fails, returning that failure
fn first_failure(sabotage: Sabotage) -> Failure {
    let config = Config {
        sabotage: Some(sabotage),
        ..Config::default()
    };

    (0..FIXED_SEEDS)
        .find_map(|seed| run(seed, &config).err())
        .unwrap_or_else(|| panic!("no seed caught {sabotage:?}"))
}

#[test]
fn a_permit_returned_before_deletion_is_caught() {
    let failure = first_failure(Sabotage::ReturnPermitOnRelease);

    assert!(
        failure.message.contains("runs with no permit counting it"),
        "{failure}"
    );
    let replay = format!(
        "DST_SABOTAGE=return-permit-on-release DST_SEED={} cargo test -p cloudlease-sim",
        failure.seed
    );
    assert!(failure.to_string().contains(&replay), "{failure}");
    let replayed = Config::default()
        .with_env(|name| (name == "DST_SABOTAGE").then(|| "return-permit-on-release".to_owned()))
        .expect("a known sabotage");
    assert_eq!(
        run(failure.seed, &replayed)
            .err()
            .map(|again| again.message),
        Some(failure.message)
    );
}

#[test]
fn a_drain_that_ends_mid_admission_fails() {
    // seed 1's first machine is still creating its user data at 143 seconds, so a run that
    // stops there must fail on the create in flight before anything else
    let config = Config {
        active: Duration::from_secs(143),
        drain: Duration::ZERO,
        ..Config::default()
    };
    let failure = run(1, &config).expect_err("a create is still in flight");
    assert_eq!(
        failure.message,
        "still acquiring when the drain ended, so a permit or resource may follow: \
         create run1/1, create UserData run1/1"
    );
}

#[test]
fn a_replay_restores_a_shortened_run() {
    // no drain leaves resources and permits behind, so the drained checks fail
    let config = Config {
        // a fraction of a second, so a replay that rounds the duration runs differently
        active: Duration::from_millis(30 * 60 * 1_000 + 250),
        drain: Duration::ZERO,
        ..Config::default()
    };
    let failure = run(3, &config).expect_err("a run with no drain leaves work behind");
    assert!(
        failure
            .replay
            .starts_with("DST_ACTIVE_MS=1800250 DST_DRAIN_MS=0 DST_SEED=3 "),
        "{failure}"
    );

    let replayed = Config::default()
        .with_env(|name| match name {
            "DST_ACTIVE_MS" => Some("1800250".to_owned()),
            "DST_DRAIN_MS" => Some("0".to_owned()),
            _ => None,
        })
        .expect("valid durations");
    assert_eq!(
        run(3, &replayed).err().map(|again| again.message),
        Some(failure.message)
    );
}

#[test]
fn the_sweep_releases_permits_their_owners_never_return() {
    let config = Config {
        sabotage: Some(Sabotage::KeepPermits),
        ..Config::default()
    };

    for seed in 0..8 {
        let summary = check(seed, &config);
        // every permit of a machine that got a lease came back through the sweep
        assert!(
            summary.stats.sweep_released > 0,
            "seed {seed} released nothing: {summary:?}"
        );
    }
}

#[test]
fn replay() {
    let Some(seed) = env_u64("DST_SEED") else {
        return;
    };
    let config = Config {
        verbose: true,
        ..Config::default()
    }
    .with_env(|name| env::var(name).ok())
    .unwrap_or_else(|error| panic!("{error}"));

    let summary = check(seed, &config);
    eprintln!("seed {seed} held every invariant: {summary:?}");
}

#[test]
#[ignore = "a long sweep; run it locally with DST_SEEDS"]
fn seed_sweep() {
    let count = env_u64("DST_SEEDS").unwrap_or(10_000);
    let start = env_u64("DST_SEED_START").unwrap_or(FIXED_SEEDS);
    let config = Config::default();

    let failures: Vec<Failure> = (start..start + count)
        .filter_map(|seed| run(seed, &config).err())
        .collect();
    for failure in &failures {
        eprintln!("{failure}");
    }

    assert!(
        failures.is_empty(),
        "{} of {count} seeds failed: {:?}",
        failures.len(),
        failures
            .iter()
            .map(|failure| failure.seed)
            .collect::<Vec<_>>()
    );
}

/// Reads by ID that miss a new resource, as EC2's may for seconds after a launch, let a
/// cleanup that starts right after a create take "not found" as proof the server is gone
///
/// This is a known gap outside the provider contract the core relies on, so it is pinned
/// here rather than fixed: the holding is released and its permit returned while the server
/// runs, until the sweep finds it unclaimed. A fix that makes the core wait out the read lag
/// should flip this test to expect a pass.
#[test]
fn a_lagging_read_by_id_releases_a_running_server() {
    let config = Config {
        faults: Faults { id_read_lag: true },
        ..Config::default()
    };

    let failure = run(247, &config).expect_err("seed 247 hits the read lag");
    assert!(
        failure.message.starts_with("Server ")
            && failure
                .message
                .contains("still exists, but run1/4 was released"),
        "{failure}"
    );
}
