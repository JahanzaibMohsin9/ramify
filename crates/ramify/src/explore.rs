//! The explorer: a tree of futures, grown from one group point.
//!
//! A branch forks a point of the tree, runs a few steps with a fault in most of them, takes a group point after each,
//! and is judged at its end. The end of a branch that is well becomes a place to branch from again, so that faults
//! add up along a path. The points of a branch that is broken are kept, for [`crate::walkback`].

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use clap::ValueEnum;
use fastrand::Rng;
use tokio::task::JoinSet;
use virtax::Client;

use crate::cluster::{Cluster, GroupPoint, How, POOL_KEPT_FREE, pool_free};
use crate::faults::{EndedByItself, Step};
use crate::journal::{Event, Id, Journal, Outcome};
use crate::judge::{self, Verdict};
use crate::scenario::Scenario;

/// Virtax keeps a machine's memory in at most 64 layers, one for each point on its path. The root and a walk's own
/// captures need some.
const DEEPEST: u32 = 48;

/// The points of so many findings are kept, to walk back from. A bug that shows often would fill the pool with them.
const WALKABLE: u32 = 3;

const PATIENT: Duration = Duration::from_secs(60);

/// Where branches start.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Start {
    /// At the end of any earlier branch that is well.
    Tree,
    /// Always at the first group point. For comparison.
    Root,
    /// At a cluster booted for it alone, and no group point is ever taken: as without Ramify. For comparison.
    Scratch,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub start: Start,
    pub branches: u32,
    /// How many branches run at once.
    pub width: usize,
    /// How many steps a branch has.
    pub steps: u32,
    pub step_ms: u64,
    /// The kinds of fault to draw from.
    pub kinds: Vec<String>,
    pub seed: u64,
    /// How many points to branch from are kept at most.
    pub keep: usize,
    /// Stops after so many findings; 0 for never.
    pub findings: u32,
}

struct Node {
    point: GroupPoint,
    depth: u32,
    /// Branches that started here.
    branches: u32,
    /// Branches that are starting here now: it must not be removed.
    starting: u32,
}

struct Tree {
    root: u64,
    /// The points that can be branched from.
    open: BTreeMap<u64, Node>,
    random: Rng,
    left: u32,
    next: u32,
    findings: u32,
}

struct Shared {
    client: Client,
    scenario: Scenario,
    options: Options,
    journal: Journal,
    tree: Mutex<Tree>,
    stop: AtomicBool,
}

/// What a branch is to do. Drawn at once and in order, so that a seed always gives the same plans.
struct Plan {
    branch: u32,
    from: GroupPoint,
    depth: u32,
    steps: Vec<Step>,
}

impl Tree {
    /// Closes the point that has been branched from most, unless none can be spared.
    fn give_up(&mut self) -> Option<GroupPoint> {
        let idle = self.open.iter().filter(|(id, node)| **id != self.root && node.starting == 0);
        let id = idle.max_by_key(|(_, node)| node.branches).map(|(&id, _)| id)?;
        self.open.remove(&id).map(|node| node.point)
    }
}

impl Shared {
    /// Waits until the pool has room for a branch, giving up points to branch from while it has not.
    async fn room(&self) -> Result<()> {
        let started = Instant::now();
        while pool_free(&self.client).await? < POOL_KEPT_FREE {
            let spare = self.tree().give_up();
            match spare {
                Some(point) => point.remove().await?,
                None if started.elapsed() > PATIENT => {
                    bail!(
                        "the storage pool is nearly full, and nothing of this exploration can be spared: remove group \
                         points that are no longer needed, with `ramify rm`, or all of them with `ramify clean`"
                    );
                }
                None => {}
            }
            // Room is given back some time after what held it is gone.
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        Ok(())
    }

    fn tree(&self) -> MutexGuard<'_, Tree> {
        self.tree.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn plan(&self) -> Option<Plan> {
        let mut tree = self.tree();
        let enough = self.options.findings > 0 && tree.findings >= self.options.findings;
        if tree.left == 0 || enough || self.stop.load(Ordering::Relaxed) {
            return None;
        }
        // The fewer branches a point has had, the likelier it is chosen: wide at first, and then deep.
        let deep = DEEPEST.saturating_sub(self.options.steps);
        let weights: Vec<(u64, f64)> = tree
            .open
            .iter()
            .filter(|(_, node)| node.depth <= deep)
            .map(|(&id, node)| (id, 1.0 / f64::from(1 + node.branches)))
            .collect();
        let mut at = tree.random.f64() * weights.iter().map(|(_, weight)| weight).sum::<f64>();
        let chosen = weights.iter().find(|(_, weight)| {
            at -= weight;
            at <= 0.0
        });
        let id = chosen.map_or(tree.root, |(id, _)| *id);
        let steps = (0..self.options.steps)
            .map(|_| Step::draw(&mut tree.random, &self.scenario, &self.options.kinds, self.options.step_ms))
            .collect();
        tree.left -= 1;
        tree.next += 1;
        let branch = tree.next;
        let node = tree.open.get_mut(&id)?;
        node.branches += 1;
        node.starting += 1;
        Some(Plan { branch, from: node.point.clone(), depth: node.depth, steps })
    }

    /// Runs one branch to its verdict, and leaves the tree as that asks for.
    async fn branch(&self, plan: Plan) -> Result<()> {
        let started = Instant::now();
        let mut points = Vec::new();
        let name = format!("{}-{}", self.scenario.name, plan.branch);
        let scratch = self.options.start == Start::Scratch;
        let fork = if scratch { self.scenario.boot(&self.client).await } else { plan.from.fork(&name).await };
        let ran = match fork {
            Ok(fork) => {
                let ran = self.run(&plan, &fork, &mut points).await;
                match (ran, fork.remove().await) {
                    // A finding is worth more than a tidy end.
                    (Ok(verdict), Err(left)) if verdict.broken() => {
                        eprintln!("branch {} is broken, and was not removed: {left:#}", plan.branch);
                        Ok(verdict)
                    }
                    (ran, removed) => ran.and_then(|verdict| removed.map(|()| verdict)),
                }
            }
            Err(error) => Err(error),
        };
        if let Some(node) = self.tree().open.get_mut(&plan.from.id) {
            node.starting -= 1;
        }
        let (outcome, words) = match &ran {
            Ok(verdict) if verdict.broken() => (Outcome::Broken, verdict.to_string()),
            Ok(verdict) if verdict.unsure() => (Outcome::Unsure, verdict.to_string()),
            Ok(verdict) => (Outcome::Kept, verdict.to_string()),
            Err(error) => (Outcome::Failed, format!("{error:#}")),
        };
        let took_ms = started.elapsed().as_millis() as u64;
        self.say(&plan, outcome, &words, took_ms);
        let from = Id(plan.from.id);
        self.journal.write(Event::Branch { branch: plan.branch, from, outcome, words: words.clone(), took_ms })?;
        let mut unneeded = Vec::new();
        match outcome {
            Outcome::Broken => {
                let path = std::iter::once(from).chain(points.iter().map(|point| Id(point.id))).collect();
                self.journal.write(Event::Finding { branch: plan.branch, path, words })?;
                let mut tree = self.tree();
                tree.findings += 1;
                if tree.findings > WALKABLE {
                    unneeded = points;
                } else if let Some(node) = tree.open.get_mut(&plan.from.id) {
                    // Never removed from now on: a walk back starts at it.
                    node.starting += 1;
                }
            }
            Outcome::Kept => {
                let last = if self.options.start == Start::Tree { points.pop() } else { None };
                unneeded = points;
                let depth = plan.depth + self.options.steps;
                let mut tree = self.tree();
                if let Some(point) = last {
                    tree.open.insert(point.id, Node { point, depth, branches: 0, starting: 0 });
                }
                while tree.open.len() > self.options.keep.max(1) {
                    let Some(point) = tree.give_up() else { break };
                    unneeded.push(point);
                }
            }
            Outcome::Unsure | Outcome::Failed => unneeded = points,
        }
        for point in unneeded {
            point.remove().await?;
        }
        Ok(())
    }

    async fn run(&self, plan: &Plan, fork: &Cluster, points: &mut Vec<GroupPoint>) -> Result<Verdict> {
        let scratch = self.options.start == Start::Scratch;
        if !scratch {
            fork.release().await?;
        }
        let mut parent = Id(plan.from.id);
        for (at, step) in plan.steps.iter().enumerate() {
            match step.run(&self.scenario, fork).await {
                Err(error) if error.downcast_ref::<EndedByItself>().is_some() => {}
                ran => ran?,
            }
            if scratch {
                continue;
            }
            let name = format!("{}-{}-{}", self.scenario.name, plan.branch, at + 1);
            let (point, timing) = fork.capture(&name, How::Together).await?;
            let id = Id(point.id);
            points.push(point);
            self.journal.write(Event::Point {
                branch: plan.branch,
                id,
                parent,
                step: step.clone(),
                held_ms: timing.held.as_millis() as u64,
                on_the_wire: timing.cut.on_the_wire,
                repeated: timing.cut.repeated,
            })?;
            parent = id;
            let ended = judge::ended(&self.scenario, fork).await?;
            if ended.broken() {
                return Ok(ended);
            }
        }
        judge::judge(&self.scenario, fork).await
    }

    fn say(&self, plan: &Plan, outcome: Outcome, words: &str, took_ms: u64) {
        let mark = match outcome {
            Outcome::Kept => "ok     ",
            Outcome::Broken => "BROKEN ",
            Outcome::Unsure => "unsure ",
            Outcome::Failed => "failed ",
        };
        let steps: Vec<String> = plan.steps.iter().map(ToString::to_string).collect();
        let seconds = took_ms as f64 / 1000.0;
        println!("{mark} branch {:>3}  depth {:>2}  {seconds:>4.1} s  {}", plan.branch, plan.depth, steps.join(" | "));
        if outcome != Outcome::Kept {
            println!("        {words}");
        }
    }
}

/// Waits for Ctrl-C, or for a polite kill.
async fn asked_to_stop() -> std::io::Result<()> {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        interrupted = tokio::signal::ctrl_c() => interrupted,
        _ = term.recv() => Ok(()),
    }
}

/// Explores, and answers where the journal is and how many findings it has.
pub async fn explore(
    client: &Client,
    scenario: Scenario,
    options: Options,
    journal: Journal,
) -> Result<(std::path::PathBuf, u32)> {
    let started = Instant::now();
    let root = scenario.root(client).await?;
    println!("exploring {} from {} with seed {}", scenario.name, crate::cluster::hex(root.id), options.seed);
    journal.write(Event::Started {
        scenario: scenario.name.clone(),
        digest: scenario.digest.clone(),
        root: Id(root.id),
        seed: options.seed,
        width: options.width,
        kinds: options.kinds.clone(),
        start: format!("{:?}", options.start).to_lowercase(),
    })?;
    let tree = Tree {
        root: root.id,
        open: BTreeMap::from([(root.id, Node { point: root, depth: 0, branches: 0, starting: 0 })]),
        random: Rng::with_seed(options.seed),
        left: options.branches,
        next: 0,
        findings: 0,
    };
    let width = options.width.max(1);
    let shared =
        Shared { client: client.clone(), scenario, options, journal, tree: Mutex::new(tree), stop: false.into() };
    let shared = Arc::new(shared);
    let stopping = Arc::clone(&shared);
    let interrupted = tokio::spawn(async move {
        if asked_to_stop().await.is_ok() {
            eprintln!("stopping, once the branches under way are done and removed");
            stopping.stop.store(true, Ordering::Relaxed);
        }
    });
    let mut running = JoinSet::new();
    for _ in 0..width {
        let shared = Arc::clone(&shared);
        running.spawn(async move {
            loop {
                shared.room().await?;
                let Some(plan) = shared.plan() else { return anyhow::Ok(()) };
                shared.branch(plan).await?;
            }
        });
    }
    let mut ended = Ok(());
    while let Some(one) = running.join_next().await {
        let one = one.map_err(anyhow::Error::from).and_then(|one| one);
        if one.is_err() {
            // The others finish what they are at, so that nothing of theirs is left behind.
            shared.stop.store(true, Ordering::Relaxed);
            ended = ended.and(one);
        }
    }
    interrupted.abort();
    // What is left to branch from is of use to nobody, but for the root and what a finding goes back to.
    let (branches, findings, leaves) = {
        let mut tree = shared.tree();
        let root = tree.root;
        let open = std::mem::take(&mut tree.open).into_iter();
        let leaves: Vec<GroupPoint> =
            open.filter(|(id, node)| *id != root && node.starting == 0).map(|(_, node)| node.point).collect();
        (tree.next, tree.findings, leaves)
    };
    for leaf in leaves {
        leaf.remove().await?;
    }
    ended?;
    let took_ms = started.elapsed().as_millis() as u64;
    shared.journal.write(Event::Ended { branches, findings, took_ms })?;
    crate::report::write(&shared.journal.directory)?;
    println!("{branches} branches, {findings} findings, {:.0} s", started.elapsed().as_secs_f64());
    Ok((shared.journal.directory.clone(), findings))
}
