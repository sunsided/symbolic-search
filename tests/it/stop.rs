//! The stop check of [`SymbolicTask::new_until`].

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use sas_plus::random::{RandomTaskParams, random_task};
use symbolic_search::{Config, Error, SymbaConfig, SymbolicTask};

/// A table that is too small at first, so that runs also grow it. When it
/// fills up varies, and with it the number of operations of a run.
const GROWING: Config = Config {
    node_capacity: 1 << 8,
    cache_capacity: 1 << 6,
    ..crate::SMALL
};

/// Compiles a random task and runs a search on it, both with a stop check
/// that says yes from question number `limit` on. Returns the plan cost, and
/// how often the check was asked.
fn run(seed: u64, config: Config, limit: usize) -> (Result<Option<u64>, Error>, usize) {
    let asked = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&asked);
    let stop = move || counter.fetch_add(1, Ordering::Relaxed) >= limit;
    let symba = SymbaConfig {
        frontier_node_limit: 1,
        ..SymbaConfig::default()
    };

    let cost = SymbolicTask::new_until(
        &random_task(seed, RandomTaskParams::default()),
        config,
        stop,
    )
    .and_then(|symbolic| {
        let result = symbolic.symba_with(&symba);
        if result == Err(Error::Stopped) {
            let later = symbolic.forward_bfs();
            assert_eq!(later, Err(Error::Stopped), "a stop is final");
        }

        Ok(result?.map(|solution| solution.cost))
    });

    (cost, asked.load(Ordering::Relaxed))
}

/// Wherever the check says yes, the run ends right there and says so. It
/// never claims that there is no plan, or that memory ran out.
#[test]
fn stops_at_any_point() {
    for seed in 0..8 {
        let (expected, questions) = run(seed, crate::SMALL, usize::MAX);
        assert!(expected.is_ok() && questions > 100, "seed {seed}");

        for limit in (0..questions).step_by(questions / 40) {
            let (result, asked) = run(seed, crate::SMALL, limit);
            assert_eq!(result, Err(Error::Stopped), "seed {seed}, limit {limit}");
            assert_eq!(asked, limit + 1, "seed {seed}: asked after the stop");
        }

        assert_eq!(run(seed, crate::SMALL, questions).0, expected);
    }
}

/// The check also covers the attempts with a larger table: a run ends with
/// a stop or with the right answer.
#[test]
fn stops_while_the_table_grows() {
    for seed in 0..8 {
        let (expected, questions) = run(seed, GROWING, usize::MAX);
        assert!(expected.is_ok(), "seed {seed}");

        for limit in (0..questions).step_by(questions / 40) {
            let (result, _) = run(seed, GROWING, limit);
            assert!(
                result == Err(Error::Stopped) || result == expected,
                "seed {seed}, limit {limit}: {result:?}"
            );
        }
    }
}
