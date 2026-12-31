//! `SymBA*`: bidirectional symbolic A* with perimeter abstraction
//! heuristics (Torralba et al. 2014, 2016).
//!
//! ```mermaid
//! graph TD
//!     Pick[pick the direction with the smaller next bucket] --> Big{bucket over the frontier limit and abstract work left?}
//!     Big -- no --> Expand[expand concretely, check meetings]
//!     Big -- yes --> Resume[resume or start this side's abstract search]
//!     Resume --> Slice[expand up to one slice the other way]
//!     Slice -- paused --> Install[h = max of frozen perimeters and the current one, refile open]
//!     Slice -- over the abstract limit --> Freeze[freeze it, next level drops one more variable]
//!     Slice -- exhausted --> Done[freeze it, no more abstract work on this side]
//!     Freeze --> Install
//!     Done --> Install
//!     Install --> Expand
//!     Expand --> Pick
//!     Big -- merge-and-shrink hierarchy --> MS[build merge-and-shrink distances once]
//!     MS --> Install
//! ```
//!
//! With [`AbstractionHierarchy::MergeAndShrink`] there are no levels: the
//! first abstract work of a side builds the merge-and-shrink distances from
//! the opposite end in one go (one budget unit; the time limit is not
//! checked while it builds) and installs them; the side does no more
//! abstract work.
//!
//! Both concrete frontiers start blind, so the search is bidirectional
//! Dijkstra until a frontier grows past the frontier node limit. From then
//! on, each time that side is about to expand, it first gets one slice of
//! abstract work: an abstract search in the opposite direction (backward from
//! the abstract goal for the forward frontier, forward from the abstract
//! initial state for the backward frontier). Each side keeps its abstract
//! search between slices and resumes it instead of starting over.
//!
//! Level `k` of a side's hierarchy applies `k` drop steps (whole variables,
//! or single low bits for [`AbstractionHierarchy::DropBits`]), non-goal
//! variables first, so each level is coarser and cheaper than the last.
//! Each abstract search owns its projected space, so a frozen level's
//! relations are freed with it. An abstract
//! search whose next bucket passes the abstract node limit is frozen and the
//! next level starts. An exhausted search is exact for its abstraction, and
//! coarser levels can only give smaller values, so the side stops abstract
//! work.
//!
//! The side's heuristic is the maximum of the frozen perimeters and the
//! current search's perimeter. A perimeter at any pause point is admissible
//! and consistent (closed states get their abstract distance, all others the
//! smallest open cost), and so is the maximum, which keeps the bidirectional
//! termination bound valid. Blind heuristics are not installed.
//!
//! The expansion and time budget counts concrete and abstract expansions and
//! is checked before each of them.
//!
//! Simplifications against the full planner: abstractions are fixed variable
//! or bit drops instead of full merge-and-shrink or chosen patterns, and the step choice
//! and slices use node counts and expansion counts instead of time
//! estimates.

use std::time::Instant;

use sas_plus::VarId;

use crate::backend::Backend;
use crate::encoding::Frame;
use crate::model::abstraction::perimeter_of;
use crate::model::frontier::{Frontier, Strategy};
use crate::model::heuristic::Partition;
use crate::model::space::Space;
use crate::model::{Direction, Model};
use crate::{AbstractionHierarchy, Error, Solution, SymbaConfig};

/// Counters of one `SymBA*` run, for tests and tuning.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Stats {
    /// Informative (not blind) heuristics installed into concrete frontiers.
    pub installed: usize,
    /// Slices that resumed a paused abstract search.
    pub resumed: usize,
    /// Abstract searches frozen for passing the abstract node limit.
    pub frozen: usize,
    /// Expansions paid for, concrete and abstract (one per hook call and
    /// per abstract expansion).
    pub expansions: u64,
    /// The abstract part of [`Stats::expansions`].
    pub abstract_expansions: u64,
}

/// The expansion and time budget of a run.
struct Budget {
    /// Expansions left, `None` for no limit.
    expansions: Option<u64>,
    /// When the run must stop, `None` for no limit.
    deadline: Option<Instant>,
    /// Expansions paid for so far.
    spent: u64,
}

impl Budget {
    /// The budget of `config`, with the clock starting now.
    fn new(config: &SymbaConfig) -> Self {
        Self {
            expansions: config.max_expansions,
            deadline: config
                .time_limit
                .and_then(|t| Instant::now().checked_add(t)),
            spent: 0,
        }
    }

    /// Pays for one expansion.
    ///
    /// # Errors
    ///
    /// [`Error::BudgetExhausted`] when no expansion or time is left.
    fn charge(&mut self) -> Result<(), Error> {
        // The bidirectional driver fills in the best plan and the bound.
        let exhausted = Error::BudgetExhausted {
            best: None,
            lower_bound: 0,
        };
        let out_of_time = self.deadline.is_some_and(|d| Instant::now() >= d);
        if !out_of_time && self.expansions != Some(0) {
            self.spent += 1;
        }

        match &mut self.expansions {
            _ if out_of_time => Err(exhausted),
            Some(0) => Err(exhausted),
            Some(left) => {
                *left -= 1;
                Ok(())
            }
            None => Ok(()),
        }
    }
}

/// How one slice of abstract work ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    /// The slice was used up; the search resumes next time.
    Paused,
    /// The next bucket passed the abstract node limit; the search is frozen.
    TooHard,
    /// Open ran empty; the search is exact for its abstraction.
    Exhausted,
}

/// The abstraction hierarchy of one concrete side and its live abstract
/// search.
struct Hierarchy<'s, B: Backend> {
    /// Direction of the abstract searches: opposite to the concrete side.
    direction: Direction,
    /// Level the next fresh abstract search runs on.
    next_level: usize,
    /// The paused abstract search, if any.
    current: Option<Frontier<'s, B>>,
    /// Maximum of the perimeters of frozen searches; `None` before the
    /// first one.
    frozen: Option<Partition<B>>,
    /// Whether this side does no more abstract work.
    done: bool,
}

/// What a [`Hierarchy`] needs from the run: the model, the drop steps and
/// the parameters.
struct Levels<'s, B: Backend> {
    /// The model whose concrete space is abstracted.
    model: &'s Model<B>,
    /// Drop steps `(var, n)`: after the step, the `n` low bits of `var` are
    /// dropped. Level `k` applies the first `k` steps; the level that applies
    /// all of them (the trivial abstraction) is never built.
    steps: &'s [(VarId, usize)],
    /// The run's parameters.
    config: &'s SymbaConfig,
}

impl<B: Backend> Model<B> {
    /// `SymBA*` with the parameters of `config`.
    ///
    /// Returns an optimal plan in execution order, or `None` when the goal is
    /// unreachable, plus the run's counters.
    ///
    /// # Errors
    ///
    /// - [`Error::BudgetExhausted`] when the budget of `config` runs out.
    /// - [`Error::OutOfMemory`] when the node table fills up.
    pub(crate) fn symba(&self, config: &SymbaConfig) -> Result<(Option<Solution>, Stats), Error> {
        let b = &self.backend;
        let steps = self.drop_steps(config.hierarchy);
        let levels = Levels {
            model: self,
            steps: &steps,
            config,
        };
        let mut sides = [Direction::Backward, Direction::Forward].map(Hierarchy::new);
        let mut budget = Budget::new(config);
        let mut stats = Stats::default();

        let mut hook = |frontier: &mut Frontier<'_, B>| -> Result<(), Error> {
            budget.charge()?;
            if frontier.next_size() <= config.frontier_node_limit {
                return Ok(());
            }

            let side = &mut sides[usize::from(frontier.direction() == Direction::Backward)];
            side.work(&levels, frontier, &mut budget, &mut stats)
        };

        let side = |direction| {
            Frontier::new(
                b,
                &self.concrete,
                direction,
                Partition::zero(b),
                Strategy::Cheapest,
            )
        };
        let plan = self.bidirectional(
            side(Direction::Forward)?,
            side(Direction::Backward)?,
            &mut hook,
        )?;

        stats.expansions = budget.spent;

        Ok((plan, stats))
    }

    /// The variables in the order abstractions drop them: non-goal variables
    /// first, each group from the last variable id down.
    fn drop_order(&self) -> Vec<VarId> {
        let is_goal = |var: &VarId| self.goal_vars.binary_search(var).is_ok();
        let all = (0..self.encoding.num_vars()).rev();

        all.clone()
            .filter(|var| !is_goal(var))
            .chain(all.filter(is_goal))
            .collect()
    }

    /// The drop steps of `hierarchy` (see [`Levels::steps`]), in
    /// [`Model::drop_order`] and without variables of zero bits.
    ///
    /// Dropping variables takes one variable per step. Dropping bits
    /// merges values pairwise: round `r` drops the `r`-th lowest bit of every
    /// non-goal variable wide enough, then the same for the goal variables,
    /// so the hierarchy coarsens all variables evenly before any vanishes.
    pub(crate) fn drop_steps(&self, hierarchy: AbstractionHierarchy) -> Vec<(VarId, usize)> {
        let width = |var: VarId| self.encoding.diagram_vars(var, Frame::Current).count();
        let order: Vec<VarId> = self
            .drop_order()
            .into_iter()
            .filter(|&var| width(var) > 0)
            .collect();
        match hierarchy {
            AbstractionHierarchy::DropVariables => {
                order.iter().map(|&var| (var, width(var))).collect()
            }
            // Merge-and-shrink has no drop levels.
            AbstractionHierarchy::MergeAndShrink { .. } => Vec::new(),
            AbstractionHierarchy::DropBits => {
                let (goal, other): (Vec<VarId>, Vec<VarId>) = order
                    .iter()
                    .partition(|var| self.goal_vars.binary_search(var).is_ok());
                [other, goal]
                    .iter()
                    .flat_map(|vars| {
                        let rounds = vars.iter().map(|&v| width(v)).max().unwrap_or(0);
                        (1..=rounds).flat_map(move |round| {
                            vars.iter()
                                .filter(move |&&v| width(v) >= round)
                                .map(move |&v| (v, round))
                        })
                    })
                    .collect()
            }
        }
    }
}

impl<B: Backend> Levels<'_, B> {
    /// The projected space of `level`. The abstract search that runs on it
    /// owns it, so a frozen level's relations are freed with its search.
    ///
    /// # Errors
    ///
    /// Out of memory in the backend.
    fn space(&self, level: usize) -> Result<Space<B>, Error> {
        Ok(self
            .model
            .project_bits(&dropped_bits(&self.steps[..level]))?)
    }
}

/// The low bits dropped per variable after `steps`: each variable with its
/// largest step.
pub(crate) fn dropped_bits(steps: &[(VarId, usize)]) -> Vec<(VarId, usize)> {
    let mut dropped = std::collections::BTreeMap::new();
    for &(var, n) in steps {
        let entry = dropped.entry(var).or_insert(0);
        *entry = n.max(*entry);
    }

    dropped.into_iter().collect()
}

impl<'s, B: Backend> Hierarchy<'s, B> {
    /// An empty hierarchy whose abstract searches run in `direction`.
    fn new(direction: Direction) -> Self {
        Self {
            direction,
            next_level: 1,
            current: None,
            frozen: None,
            done: false,
        }
    }

    /// Runs one slice of abstract work and installs the resulting heuristic
    /// into the concrete `frontier`.
    ///
    /// # Errors
    ///
    /// [`Error::BudgetExhausted`] or [`Error::OutOfMemory`].
    fn work(
        &mut self,
        levels: &Levels<'s, B>,
        frontier: &mut Frontier<'_, B>,
        budget: &mut Budget,
        stats: &mut Stats,
    ) -> Result<(), Error> {
        if self.done {
            return Ok(());
        }

        if let AbstractionHierarchy::MergeAndShrink { node_limit } = levels.config.hierarchy {
            budget.charge()?;
            self.done = true;
            let b = levels.model.backend();
            let heuristic = levels
                .model
                .merge_and_shrink_towards(self.direction, node_limit)?;
            if !heuristic.is_blind(b) {
                frontier.set_heuristic(heuristic)?;
                stats.installed += 1;
            }

            return Ok(());
        }

        let Some(mut search) = self.resume_or_start(levels, stats)? else {
            self.done = true;
            return Ok(());
        };

        let before = budget.spent;
        let outcome = run_slice(&mut search, levels.config, budget);
        stats.abstract_expansions += budget.spent - before;
        let outcome = outcome?;
        let b = levels.model.backend();
        stats.frozen += usize::from(outcome == Outcome::TooHard);
        let heuristic = self.absorb(b, search, outcome)?;
        if heuristic.is_blind(b) {
            return Ok(());
        }

        frontier.set_heuristic(heuristic)?;
        stats.installed += 1;

        Ok(())
    }

    /// The paused abstract search, or a fresh one on the next level;
    /// `None` when no level is left.
    ///
    /// # Errors
    ///
    /// Out of memory in the backend.
    fn resume_or_start(
        &mut self,
        levels: &Levels<'s, B>,
        stats: &mut Stats,
    ) -> Result<Option<Frontier<'s, B>>, Error> {
        if let Some(search) = self.current.take() {
            stats.resumed += 1;
            return Ok(Some(search));
        }

        if self.next_level >= levels.steps.len() {
            return Ok(None);
        }

        let b = levels.model.backend();
        let space = levels.space(self.next_level)?;
        self.next_level += 1;
        let search = Frontier::new(
            b,
            space,
            self.direction,
            Partition::zero(b),
            Strategy::Cheapest,
        )?;

        Ok(Some(search))
    }

    /// Files the slice's `search` by its `outcome` (kept when paused, frozen
    /// otherwise) and returns the side's heuristic: the frozen maximum with
    /// the paused perimeter on top.
    ///
    /// # Errors
    ///
    /// Out of memory in the backend.
    fn absorb(
        &mut self,
        b: &B,
        search: Frontier<'s, B>,
        outcome: Outcome,
    ) -> Result<Partition<B>, Error> {
        let perimeter = perimeter_of(b, &search)?;
        let combined = match &self.frozen {
            Some(frozen) => frozen.max(b, &perimeter)?,
            None => perimeter,
        };

        match outcome {
            Outcome::Paused => self.current = Some(search),
            Outcome::TooHard => self.frozen = Some(combined.clone()),
            Outcome::Exhausted => {
                self.frozen = Some(combined.clone());
                self.done = true;
            }
        }

        Ok(combined)
    }
}

/// Expands `search` for at most one slice of `config` (at least one
/// expansion unless open is empty), and returns how it ended.
///
/// # Errors
///
/// [`Error::BudgetExhausted`] or [`Error::OutOfMemory`].
fn run_slice<B: Backend>(
    search: &mut Frontier<'_, B>,
    config: &SymbaConfig,
    budget: &mut Budget,
) -> Result<Outcome, Error> {
    let slice = config.abstract_slice.max(1);
    let mut expanded = 0;
    while expanded < slice {
        budget.charge()?;
        let Some((g, states)) = search.pop()? else {
            return Ok(Outcome::Exhausted);
        };

        search.expand(g, &states)?;
        expanded += 1;
        if search.next_size() > config.abstract_node_limit {
            return Ok(Outcome::TooHard);
        }
    }

    // A search that stops right at exhaustion is exact; say so.
    if search.is_exhausted() {
        return Ok(Outcome::Exhausted);
    }

    Ok(Outcome::Paused)
}

#[cfg(test)]
mod tests {
    use core::time::Duration;

    use super::*;
    use crate::Config;
    use crate::backend::Oxidd;
    use crate::backend::stop::Stop;

    /// Tiny tables and a random task with conditional effects.
    fn model(seed: u64) -> (sas_plus::Task, Model<Oxidd>) {
        let params = sas_plus::random::RandomTaskParams {
            max_domain: 5,
            max_conditions: 2,
            ..sas_plus::random::RandomTaskParams::default()
        };
        let task = sas_plus::random::random_task(seed, params);
        let config = Config {
            node_capacity: 1 << 12,
            cache_capacity: 1 << 8,
            ..Config::default()
        };
        let model = Model::new(&task, &config, &Stop::default()).unwrap();

        (task, model)
    }

    /// An abstract search paused after every expansion and resumed until
    /// exhaustion ends with the same perimeter as one uninterrupted run, and
    /// every intermediate perimeter is pointwise below the final one.
    #[test]
    fn sliced_abstract_search_equals_uninterrupted_run() {
        let config = SymbaConfig {
            abstract_node_limit: usize::MAX,
            abstract_slice: 1,
            ..SymbaConfig::default()
        };
        for seed in 0..16 {
            let (_, model) = model(seed);
            let b = model.backend();
            let space = model.project(&model.drop_order()[..1]).unwrap();
            for direction in [Direction::Forward, Direction::Backward] {
                let whole = model.perimeter(&space, direction, usize::MAX).unwrap();
                let mut search =
                    Frontier::new(b, &space, direction, Partition::zero(b), Strategy::Cheapest)
                        .unwrap();
                let mut budget = Budget::new(&config);
                let mut pauses = Vec::new();
                while run_slice(&mut search, &config, &mut budget).unwrap() == Outcome::Paused {
                    pauses.push(perimeter_of(b, &search).unwrap());
                }

                let last = perimeter_of(b, &search).unwrap();
                assert!(last.buckets() == whole.buckets(), "seed {seed}");
                for paused in pauses {
                    assert!(paused.max(b, &last).unwrap().buckets() == last.buckets());
                }
            }
        }
    }

    /// Small slices and a small abstract limit make `SymBA*` install,
    /// resume and freeze abstract searches on both hierarchies, and the
    /// plans still cost as much as bidirectional Dijkstra's.
    #[test]
    fn small_slices_resume_and_stay_optimal() {
        for hierarchy in [
            AbstractionHierarchy::DropVariables,
            AbstractionHierarchy::DropBits,
        ] {
            small_slices_on(hierarchy);
        }
    }

    /// [`small_slices_resume_and_stay_optimal`] on one hierarchy.
    fn small_slices_on(hierarchy: AbstractionHierarchy) {
        let config = SymbaConfig {
            frontier_node_limit: 1,
            abstract_node_limit: 8,
            abstract_slice: 2,
            hierarchy,
            ..SymbaConfig::default()
        };
        let mut installed = 0;
        let (mut resumed, mut frozen) = (0, 0);
        for seed in 0..16 {
            let (task, model) = model(seed);
            let (plan, stats) = model.symba(&config).unwrap();
            let (reference, _) = model
                .symba(&SymbaConfig {
                    frontier_node_limit: usize::MAX,
                    ..config
                })
                .unwrap();

            resumed += stats.resumed;
            frozen += stats.frozen;
            installed += stats.installed;
            assert_eq!(cost(&task, plan), cost(&task, reference), "seed {seed}");
        }

        assert!(installed > 0, "{hierarchy:?}");
        assert!(
            resumed > 0 && frozen > 0,
            "resumed {resumed}, frozen {frozen}"
        );
    }

    /// Merge-and-shrink perimeters are installed and keep plans optimal.
    #[test]
    fn merge_and_shrink_perimeters_install_and_stay_optimal() {
        let mut installed = 0;
        for seed in 0..16 {
            let (task, model) = model(seed);
            let config = SymbaConfig {
                frontier_node_limit: 1,
                hierarchy: AbstractionHierarchy::MergeAndShrink { node_limit: 16 },
                ..SymbaConfig::default()
            };
            let (plan, stats) = model.symba(&config).unwrap();
            let reference = model.bidirectional_dijkstra().unwrap();

            installed += stats.installed;
            assert_eq!(cost(&task, plan), cost(&task, reference), "seed {seed}");
        }

        assert!(installed > 0);
    }

    /// The budget stops a run at the deterministic extremes: no expansions,
    /// no time; an ample budget changes nothing.
    #[test]
    fn budget_stops_the_run() {
        let (task, model) = model(3);
        let base = SymbaConfig {
            frontier_node_limit: 1,
            abstract_slice: 1,
            ..SymbaConfig::default()
        };
        let starved = [
            SymbaConfig {
                max_expansions: Some(0),
                ..base
            },
            SymbaConfig {
                time_limit: Some(Duration::ZERO),
                ..base
            },
        ];
        for config in starved {
            let error = model.symba(&config).unwrap_err();
            assert!(matches!(error, Error::BudgetExhausted { best: None, .. }));
        }

        let ample = SymbaConfig {
            max_expansions: Some(u64::MAX),
            time_limit: Some(Duration::from_secs(3600)),
            ..base
        };
        let plan = |config| model.symba(&config).unwrap().0;
        assert_eq!(cost(&task, plan(ample)), cost(&task, plan(base)));
    }

    /// The cost of `solution`, checked against the validator.
    fn cost(task: &sas_plus::Task, solution: Option<Solution>) -> Option<u64> {
        solution.map(|s| {
            assert_eq!(task.validate_plan(&s.plan), Some(s.cost));
            s.cost
        })
    }

    /// Every budget cut-off reports a lower bound at most the optimum and,
    /// when it has one, a valid plan at least the optimum. Some cut-offs
    /// come after a first meeting, so a plan is reported.
    #[test]
    fn exhausted_budget_reports_best_plan_and_bound() {
        let mut with_plan = 0;
        for seed in 0..64 {
            let (task, model) = model(seed);
            let Some(optimum) = cost(&task, model.symba(&SymbaConfig::default()).unwrap().0) else {
                continue;
            };

            let plain = SymbaConfig {
                frontier_node_limit: usize::MAX,
                ..SymbaConfig::default()
            };
            let abstracting = SymbaConfig {
                frontier_node_limit: 1,
                abstract_node_limit: 8,
                abstract_slice: 2,
                ..SymbaConfig::default()
            };
            for (base, budget) in [plain, abstracting]
                .into_iter()
                .flat_map(|base| (0..40).map(move |budget| (base, budget)))
            {
                let config = SymbaConfig {
                    max_expansions: Some(budget),
                    ..base
                };
                let Err(Error::BudgetExhausted { best, lower_bound }) = model.symba(&config) else {
                    continue;
                };

                assert!(lower_bound <= optimum, "seed {seed}, budget {budget}");
                if let Some(best) = cost(&task, best) {
                    assert!(best >= optimum);
                    with_plan += 1;
                }
            }
        }

        assert!(with_plan > 0);
    }
}

#[cfg(test)]
mod tuning {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::Config;
    use crate::backend::Oxidd;
    use crate::backend::stop::Stop;

    /// The solvable fixtures, parsed.
    fn fixtures() -> Vec<(&'static str, sas_plus::Task)> {
        ["gripper-unit", "gripper-costs", "conditional-effects"]
            .into_iter()
            .map(|name| {
                let path = format!(
                    "{}/tests/fixtures/{name}/output.sas",
                    env!("CARGO_MANIFEST_DIR")
                );
                let text = std::fs::read_to_string(path).unwrap();
                (
                    name,
                    sas_plus::fdr::SasFile::parse(&text).unwrap().to_task(),
                )
            })
            .collect()
    }

    /// Random tasks large enough that frontiers outgrow small node limits:
    /// 14 variables with domains up to 4, 48 operators, costs 1 to 5, no
    /// conditional effects. The goal is replaced by 6 facts of the state a
    /// 60-step random walk from the initial state reaches, so the task is
    /// solvable and its goal is usually far away.
    pub(crate) fn large_task(seed: u64) -> sas_plus::Task {
        let params = sas_plus::random::RandomTaskParams {
            num_vars: 14,
            max_domain: 4,
            num_ops: 48,
            ..sas_plus::random::RandomTaskParams::default()
        };
        let mut task = sas_plus::random::random_task(seed, params);
        let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = move |n: usize| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            usize::try_from(rng % u64::try_from(n).unwrap()).unwrap()
        };

        let mut state = task.initial_state();
        for _ in 0..60 {
            let applicable: Vec<_> = task.applicable_operators(&state).collect();
            if applicable.is_empty() {
                break;
            }
            state = task.apply(applicable[next(applicable.len())], &state);
        }

        let mut vars: Vec<usize> = (0..task.variables.len()).collect();
        let goal: Vec<sas_plus::Fact> = (0..6)
            .map(|_| vars.remove(next(vars.len())))
            .map(|var| sas_plus::Fact::new(var, state.0[var]))
            .collect();
        task.goal = goal;

        task
    }

    /// A table big enough for [`large_task`] searches (about 100 MiB).
    fn large_config() -> Config {
        Config {
            node_capacity: 1 << 22,
            cache_capacity: 1 << 18,
            ..Config::default()
        }
    }

    /// Prints, per seed of [`large_task`], whether it is solvable, its
    /// optimal cost, the concrete expansions of bidirectional Dijkstra and
    /// the largest next bucket it saw, to pick benchmark tasks.
    #[test]
    #[ignore = "measurement, not a check"]
    fn survey_large_tasks() {
        for seed in 0..40 {
            let task = large_task(seed);
            let model = Model::<Oxidd>::new(&task, &large_config(), &Stop::default()).unwrap();
            let start = Instant::now();
            let plain = SymbaConfig {
                frontier_node_limit: usize::MAX,
                ..SymbaConfig::default()
            };
            let Ok((solution, stats)) = model.symba(&plain) else {
                eprintln!("seed {seed}: out of memory");
                continue;
            };
            eprintln!(
                "seed {seed}: cost {:?} expansions {} time {:?}",
                solution.map(|s| s.cost),
                stats.expansions,
                start.elapsed()
            );
        }
    }

    /// The unsolvable task of [`tune_large_defaults`]: the plain generator
    /// at seed 10 with 14 variables and 48 operators, whose state space must
    /// be exhausted.
    fn unsolvable_large_task() -> sas_plus::Task {
        sas_plus::random::random_task(
            10,
            sas_plus::random::RandomTaskParams {
                num_vars: 14,
                max_domain: 4,
                num_ops: 48,
                ..sas_plus::random::RandomTaskParams::default()
            },
        )
    }

    /// The configs [`tune_large_defaults`] compares: per frontier limit,
    /// merge-and-shrink perimeters at 1024 nodes, then both drop
    /// hierarchies for every abstract limit and slice.
    fn large_tuning_grid() -> Vec<SymbaConfig> {
        let mut configs = Vec::new();
        for frontier_node_limit in [256, 1024, 10_000, usize::MAX] {
            configs.push(SymbaConfig {
                frontier_node_limit,
                hierarchy: AbstractionHierarchy::MergeAndShrink { node_limit: 1024 },
                ..SymbaConfig::default()
            });
            for abstract_node_limit in [1024, 10_000] {
                for abstract_slice in [1, 8] {
                    for hierarchy in [
                        AbstractionHierarchy::DropVariables,
                        AbstractionHierarchy::DropBits,
                    ] {
                        configs.push(SymbaConfig {
                            frontier_node_limit,
                            abstract_node_limit,
                            abstract_slice,
                            hierarchy,
                            ..SymbaConfig::default()
                        });
                    }
                }
            }
        }

        configs
    }

    /// Grid search over `SymbaConfig` on the large tasks: six random-walk
    /// tasks ([`large_task`] seeds 0, 1, 2, 9, 12 and 35, the slowest of
    /// the survey) and one unsolvable task (the plain
    /// generator at seed 10, whose state space must be exhausted). Prints
    /// summed concrete and abstract expansions and best-of-3 wall time,
    /// each run on a freshly compiled model (compilation not timed), in
    /// total and per task.
    /// Run with `cargo test --release --lib tune_large -- --ignored
    /// --nocapture`; `docs/design.md` records the numbers.
    #[test]
    #[ignore = "measurement, not a check"]
    fn tune_large_defaults() {
        let tasks: Vec<_> = [0, 1, 2, 9, 12, 35]
            .into_iter()
            .map(large_task)
            .chain([unsolvable_large_task()])
            .collect();
        let configs = large_tuning_grid();

        for config in configs {
            let (mut concrete, mut abstract_work, mut time) = (0, 0, Duration::ZERO);
            let mut per_task = Vec::new();
            for task in &tasks {
                let mut best = Duration::MAX;
                let mut stats = Stats::default();
                for _ in 0..3 {
                    // A fresh manager per run: no warm operation cache.
                    let model =
                        Model::<Oxidd>::new(task, &large_config(), &Stop::default()).unwrap();
                    let start = Instant::now();
                    stats = model.symba(&config).unwrap().1;
                    best = best.min(start.elapsed());
                }
                concrete += stats.expansions - stats.abstract_expansions;
                abstract_work += stats.abstract_expansions;
                time += best;
                per_task.push(best.as_millis());
            }

            eprintln!(
                "frontier {} abstract {} slice {} {:?}: concrete {concrete} abstract {abstract_work} time {time:?} per task ms {per_task:?}",
                config.frontier_node_limit,
                config.abstract_node_limit,
                config.abstract_slice,
                config.hierarchy
            );
        }
    }

    /// Grid search over `SymbaConfig` on the fixtures: prints, per config,
    /// the summed concrete and abstract expansions and the summed best-of-7 wall time. Run with
    /// `cargo test --release --lib tuning -- --ignored --nocapture`; the
    /// numbers in `docs/design.md` come from it.
    #[test]
    #[ignore = "measurement, not a check"]
    fn tune_defaults_on_fixtures() {
        let models: Vec<_> = fixtures()
            .into_iter()
            .map(|(name, task)| {
                (
                    name,
                    Model::<Oxidd>::new(&task, &Config::for_task(&task), &Stop::default()).unwrap(),
                )
            })
            .collect();
        let limits = [16, 64, 256, 1024, 10_000];
        let hierarchies = [
            AbstractionHierarchy::DropVariables,
            AbstractionHierarchy::DropBits,
        ];
        for frontier_node_limit in limits {
            for abstract_node_limit in limits {
                for abstract_slice in [1, 8, usize::MAX] {
                    for hierarchy in hierarchies {
                        let config = SymbaConfig {
                            frontier_node_limit,
                            abstract_node_limit,
                            abstract_slice,
                            hierarchy,
                            ..SymbaConfig::default()
                        };
                        let (mut expansions, mut abstract_work, mut time) = (0, 0, Duration::ZERO);
                        for (_, model) in &models {
                            let mut best = Duration::MAX;
                            for _ in 0..7 {
                                let start = Instant::now();
                                model.symba(&config).unwrap();
                                best = best.min(start.elapsed());
                            }
                            let stats = model.symba(&config).unwrap().1;
                            expansions += stats.expansions - stats.abstract_expansions;
                            abstract_work += stats.abstract_expansions;
                            time += best;
                        }

                        eprintln!(
                            "frontier {frontier_node_limit} abstract {abstract_node_limit} slice {abstract_slice} {hierarchy:?}: concrete {expansions} abstract {abstract_work} time {time:?}"
                        );
                    }
                }
            }
        }
    }
}
