//! Seeded simulation runs: a fixed set for CI, a replay of one seed, and a long local sweep
//!
//! - `cargo test -p cloudlease-sim --test dst` runs the fixed seeds
//! - `DST_SEED=<seed> cargo test -p cloudlease-sim --test dst -- --exact replay --nocapture` replays
//!   one seed and prints every event; a failure's replay line also sets `DST_ACTIVE_MS`,
//!   `DST_DRAIN_MS`, `DST_FAULTS` and `DST_SABOTAGE`, so nothing exported in the shell
//!   changes the replay
//! - `DST_SEEDS=<count> [DST_SEED_START=<first>] cargo test --release -p cloudlease-sim
//!   --test dst seed_sweep -- --ignored --nocapture` runs many more seeds, under the same
//!   `DST_FAULTS` and `DST_SABOTAGE` settings a replay takes

use std::{env, time::Duration};

use cloudlease_sim::{Config, Failure, Faults, PerProvider, Sabotage, Stats, run};

/// Seeds every CI run checks
const FIXED_SEEDS: u64 = 64;

/// Seeds that once broke an invariant, kept so the fix stays fixed
///
/// - 66: an alarm pass deleted the alarm, as no holding needed it, and committed that before
///   returning a permit; the batch recording the return then failed and reset the object
///   mid-pass, and since Cloudflare may not retry a handler that deleted its own alarm, the
///   record waited with no alarm
/// - 2782: phoenixNAP's token and tag lookups retried long enough that the create request
///   went out more than the tag search's settle time after the lease ended, so cleanup found
///   no server, released the holding and permit, and the server ran untracked
const REGRESSIONS: &[u64] = &[66, 2782];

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
    let lost = |provider: fn(&PerProvider) -> u64| {
        stats
            .iter()
            .map(|stats| provider(&stats.lost_creates))
            .sum::<u64>()
    };
    // a create the provider acted on whose response never came back, for every adapter
    assert!(
        lost(|count| count.digitalocean) > 0,
        "no droplet create lost its response"
    );
    assert!(
        lost(|count| count.phoenixnap) > 0,
        "no phoenixNAP create lost its response"
    );
    assert!(
        lost(|count| count.latitude) > 0,
        "no Latitude.sh create lost its response"
    );
    assert!(
        lost(|count| count.ec2) > 0,
        "no EC2 launch lost its response"
    );
    assert!(
        lost(|count| count.gcp) > 0,
        "no GCP create lost its response"
    );
    for (name, count) in [
        (
            "duplicated request",
            total(|stats| stats.duplicated_requests),
        ),
        ("429 with Retry-After", total(|stats| stats.rate_limited)),
        ("stock refusal", total(|stats| stats.out_of_stock)),
        ("reclaim", total(|stats| stats.reclaims)),
        ("sweep delete", total(|stats| stats.sweep_deletes)),
        ("lost gate answer", total(|stats| stats.lost_gate_answers)),
        ("object reset", total(|stats| stats.resets)),
        ("reset that lost writes", total(|stats| stats.lost_writes)),
        ("failed write", total(|stats| stats.failed_writes)),
        ("failed flush", total(|stats| stats.failed_flushes)),
        ("early alarm", total(|stats| stats.early_alarms)),
        ("late alarm", total(|stats| stats.late_alarms)),
        ("repeated alarm", total(|stats| stats.repeated_alarms)),
        ("lost client answer", total(|stats| stats.lost_answers)),
    ] {
        assert!(count > 0, "no {name} in {FIXED_SEEDS} seeds");
    }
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
        "DST_FAULTS= DST_SABOTAGE=return-permit-on-release DST_SEED={} cargo test -p \
         cloudlease-sim",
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
fn an_alarm_that_never_moves_earlier_is_caught() {
    let failure = first_failure(Sabotage::AlarmNeverEarlier);

    assert!(failure.message.contains("but the alarm is"), "{failure}");
    let replay = format!(
        "DST_FAULTS= DST_SABOTAGE=alarm-never-earlier DST_SEED={} cargo test -p cloudlease-sim",
        failure.seed
    );
    assert!(failure.to_string().contains(&replay), "{failure}");
}

#[test]
fn a_drain_that_ends_mid_admission_fails() {
    // seed 1's first droplet create is in flight at 260 seconds, so a run that stops there
    // must fail on it before anything else
    let config = Config {
        active: Duration::from_secs(260),
        drain: Duration::ZERO,
        ..Config::default()
    };
    let failure = run(1, &config).expect_err("a create is still in flight");
    assert_eq!(
        failure.message,
        "still acquiring when the drain ended, so a permit or resource may follow: \
         create machine 1 of run_7f656e36ab9d37ef07564d77, handle create machine 1 of \
         run_7f656e36ab9d37ef07564d77, digitalocean POST /v2/droplets"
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
    // most seeds leave work behind; which ones depends on every random draw the run makes
    let (seed, failure) = (0..16)
        .find_map(|seed| run(seed, &config).err().map(|failure| (seed, failure)))
        .expect("a run with no drain leaves work behind");
    assert!(
        failure.replay.starts_with(&format!(
            "DST_ACTIVE_MS=1800250 DST_DRAIN_MS=0 DST_FAULTS= DST_SABOTAGE= DST_SEED={seed} "
        )),
        "{failure}"
    );

    // the settings the replay line names win over ones already in the environment
    let replayed = Config::default()
        .with_env(|name| match name {
            "DST_ACTIVE_MS" => Some("1800250".to_owned()),
            "DST_DRAIN_MS" => Some("0".to_owned()),
            "DST_FAULTS" | "DST_SABOTAGE" => Some(String::new()),
            _ => None,
        })
        .expect("valid settings");
    assert_eq!(replayed, config);
    let again = run(seed, &replayed).expect_err("the replay fails the same way");
    assert_eq!(
        (again.message, again.trace),
        (failure.message, failure.trace)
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
    let config = Config::default()
        .with_env(|name| env::var(name).ok())
        .unwrap_or_else(|error| panic!("{error}"));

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

/// Reads by ID that miss a new resource, as EC2's may for seconds after a launch, no longer
/// let a cleanup that starts right after a create take "not found" as proof the server is gone
///
/// The reaper waits out [`TAG_SEARCH_SETTLE`] after the lease's end before an unseen read
/// counts as absence, as it does for an empty tag search. Without that wait, fixed seed 35
/// releases the holding of an EC2 instance that is still running.
///
/// [`TAG_SEARCH_SETTLE`]: cloudlease_core::holding::TAG_SEARCH_SETTLE
#[test]
fn a_lagging_read_by_id_waits_out_the_settle_before_releasing() {
    let config = Config {
        faults: Faults {
            id_read_lag: true,
            ..Faults::default()
        },
        ..Config::default()
    };

    for seed in 0..FIXED_SEEDS {
        check(seed, &config);
    }
}

/// A provider that acts twice on one create leaves a twin no holding records, which only the
/// sweep removes; these runs check it always does, within [`MAX_TWIN_LIFE`], for every
/// adapter whose creates are not idempotent
///
/// [`MAX_TWIN_LIFE`]: cloudlease_sim::MAX_TWIN_LIFE
#[test]
fn the_sweep_removes_twins_of_a_create_delivered_twice() {
    let config = Config {
        faults: Faults {
            twin_creates: true,
            ..Faults::default()
        },
        ..Config::default()
    };

    // every fixed seed, then more until each adapter made a twin, so a change to how many
    // calls a run makes cannot quietly leave one adapter unexercised
    let mut twins = PerProvider::default();
    for seed in 0..FIXED_SEEDS * 4 {
        let every_one = twins.digitalocean > 0 && twins.phoenixnap > 0 && twins.latitude > 0;
        if seed >= FIXED_SEEDS && every_one {
            break;
        }
        let made = check(seed, &config).stats.twin_creates;
        twins.digitalocean += made.digitalocean;
        twins.phoenixnap += made.phoenixnap;
        twins.latitude += made.latitude;
        twins.ec2 += made.ec2;
        twins.gcp += made.gcp;
    }

    assert!(twins.digitalocean > 0, "no droplet twin: {twins:?}");
    assert!(twins.phoenixnap > 0, "no phoenixNAP twin: {twins:?}");
    assert!(twins.latitude > 0, "no Latitude.sh twin: {twins:?}");
    // a launch's client token / requestId makes repeated EC2 and GCP creates return the first answer
    assert_eq!(twins.ec2, 0, "{twins:?}");
    assert_eq!(twins.gcp, 0, "{twins:?}");
}
