//! Walking back from a finding: where on its path did the failure become certain?
//!
//! What a check sees at the end may have gone wrong long before, with nothing to show for it. So every group point on
//! the path is forked many times and left to run on with no further fault. The share of those futures that end broken
//! says how doomed the cluster already was there. The step before the share rises is the one that did it, if it rises by
//! more than chance explains, and it is taken again from the point before it, to measure how often it does so.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use virtax::Client;

use crate::cluster::{GroupPoint, hex};
use crate::faults;
use crate::faults::{EndedByItself, Fault, Hold, Step};
use crate::journal::{Event, Id, Journal};
use crate::judge;
use crate::scenario::Scenario;

#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub tries: u32,
    pub width: usize,
    /// How long a future runs on before it is judged.
    pub settle_ms: u64,
    /// How often at most the step that did it is taken again, to look closer; 0 for not at all.
    pub zoom: u32,
    /// The branch whose finding to walk back from: the run's first, unless given.
    pub branch: Option<u32>,
}

/// How a number of futures ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tally {
    pub broken: u32,
    pub kept: u32,
    pub unsure: u32,
}

impl Tally {
    #[must_use]
    pub fn told(&self) -> u32 {
        self.broken + self.kept
    }

    #[must_use]
    pub fn share(&self) -> f64 {
        if self.told() == 0 { 0.0 } else { f64::from(self.broken) / f64::from(self.told()) }
    }

    /// Where the true share lies with 95% confidence (Wilson's interval, which holds for few tries and for shares near
    /// 0 and 1).
    #[must_use]
    pub fn interval(&self) -> (f64, f64) {
        let n = f64::from(self.told());
        if n == 0.0 {
            return (0.0, 1.0);
        }
        let (z, share) = (1.96_f64, self.share());
        let middle = share + z * z / (2.0 * n);
        let spread = z * (share * (1.0 - share) / n + z * z / (4.0 * n * n)).sqrt();
        let whole = 1.0 + z * z / n;
        (((middle - spread) / whole).max(0.0), ((middle + spread) / whole).min(1.0))
    }

    /// Whether chance is a poor excuse for this share being the higher one: the intervals have nothing in common.
    #[must_use]
    pub fn surely_above(&self, other: &Self) -> bool {
        self.interval().0 > other.interval().1
    }
}

/// A future to try: a point, a fault that held when it was taken and is undone first, and what comes then.
#[derive(Clone, Debug)]
pub struct Future {
    pub from: GroupPoint,
    pub undo: Option<Fault>,
    /// What is held back during the first step.
    pub hold: Option<Hold>,
    pub steps: Vec<Step>,
}

/// Takes each future `tries` times, each time in a new fork, and judges it. The tries of all are mixed, so that a busy
/// or a quiet moment of the host falls on all alike.
pub async fn trials(scenario: &Arc<Scenario>, of: &[Future], tries: u32, width: usize) -> Result<Vec<Tally>> {
    let room = Arc::new(Semaphore::new(width.max(1)));
    let mut running = JoinSet::new();
    for number in 0..tries {
        for (at, future) in of.iter().enumerate() {
            let (room, scenario, future) = (Arc::clone(&room), Arc::clone(scenario), future.clone());
            running.spawn(async move {
                let _turn = room.acquire().await.map_err(|_| anyhow!("not tried"))?;
                // Without room now there will be none for the others either, and each would wait as long to learn it.
                future.from.room().await.inspect_err(|_| room.close())?;
                let fork = future.from.fork(&format!("{}-try-{at}-{number}", scenario.name)).await?;
                let judged = async {
                    fork.release().await?;
                    if let Some(fault) = &future.undo {
                        fault.undo(&scenario, &fork).await?;
                    }
                    // A point taken while a program was down.
                    judge::start_missing(&scenario, &fork, &[]).await?;
                    for (at, step) in future.steps.iter().enumerate() {
                        match step.run_holding(&scenario, &fork, future.hold.filter(|_| at == 0)).await {
                            // The judge finds it.
                            Err(error) if error.downcast_ref::<EndedByItself>().is_some() => break,
                            ran => ran?,
                        }
                    }
                    judge::judge(&scenario, &fork).await
                };
                let judged = judged.await;
                fork.remove().await?;
                anyhow::Ok((at, judged))
            });
        }
    }
    let mut tallies = vec![Tally::default(); of.len()];
    let mut failed = Ok(());
    while let Some(one) = running.join_next().await {
        match one.map_err(anyhow::Error::from).and_then(|one| one) {
            Ok((at, Ok(verdict))) if verdict.broken() => tallies[at].broken += 1,
            Ok((at, Ok(verdict))) if !verdict.unsure() => tallies[at].kept += 1,
            Ok((at, _)) => tallies[at].unsure += 1,
            // The first says why; those after it may only say that they were not tried.
            Err(error) => failed = failed.and(Err(error)),
        }
    }
    failed.map(|()| tallies)
}

/// The step after which the share of failures rose most: the index of the point it leads to. Whether it rose by more
/// than chance explains is another question: see [`Tally::surely_above`].
fn turning(tallies: &[Tally]) -> Option<usize> {
    let rise = |at: &usize| tallies[*at].share() - tallies[at - 1].share();
    let most = (1..tallies.len()).max_by(|a, b| rise(a).total_cmp(&rise(b)))?;
    (rise(&most) > 0.0).then_some(most)
}

pub async fn walk(client: &Client, scenario: Scenario, run: &Path, options: Options) -> Result<()> {
    let journal = Journal::open(run)?;
    let lines = Journal::read(run)?;
    let (path, words) = Journal::finding(&lines, options.branch)?;
    let step_to = |id: Id| {
        lines.iter().find_map(|line| match &line.event {
            Event::Point { id: of, step, .. } if *of == id => Some(step.clone()),
            _ => None,
        })
    };
    println!("walking back from: {words}");
    let mut points = Vec::new();
    for id in &path {
        let point = GroupPoint::find(client, id.0).await.context("a point of the finding is gone")?;
        points.push(Future { from: point, undo: None, hold: None, steps: vec![Step::quiet(options.settle_ms)] });
    }
    let scenario = Arc::new(scenario);
    let tallies = trials(&scenario, &points, options.tries, options.width).await?;
    for (id, tally) in path.iter().zip(&tallies) {
        let step = step_to(*id).filter(|_| *id != path[0]);
        let step = step.map_or("the last point known to be well".to_owned(), |step| step.to_string());
        println!("  {}  {}  after: {step}", hex(id.0), bar(tally));
        let Tally { broken, unsure, .. } = *tally;
        journal.write(Event::Walked { id: *id, tries: options.tries, broken, unsure })?;
    }
    let Some(turn) = turning(&tallies) else {
        println!("no point on the path fails by itself: what broke it lies after the last one");
        return Ok(());
    };
    let step = step_to(path[turn]).context("the journal has no step to that point")?;
    let sure = tallies[turn].surely_above(&tallies[turn - 1]);
    if sure {
        println!("it turned with: {step}");
    } else {
        println!("the share rose most with: {step}");
        println!("  but {} tries do not tell that from chance: give more with --tries", options.tries);
    }
    let before = &points[turn - 1].from;
    let again = Future { from: before.clone(), undo: None, hold: None, steps: vec![step.clone()] };
    let again = trials(&scenario, &[again], options.tries, options.width).await?[0];
    println!("  taken again:       {}  from {}", bar(&again), hex(path[turn - 1].0));
    journal.write(Event::Again {
        from: path[turn - 1],
        to: path[turn],
        step: step.clone(),
        tries: options.tries,
        broken: again.broken,
        unsure: again.unsure,
        sure,
    })?;
    if options.zoom > 0 {
        zoom(&scenario, before, &step, options, &journal).await?;
    }
    crate::report::write(run)?;
    println!("open the cluster just before: ramify fork {}", hex(path[turn - 1].0));
    println!("open the cluster just after:  ramify fork {}", hex(path[turn].0));
    Ok(())
}

/// A try at the step, with a group point at each moment that matters in it, and whether it broke.
type Marked = (Vec<(&'static str, GroupPoint)>, bool);

async fn marked(scenario: &Scenario, from: &GroupPoint, step: &Step, number: u32) -> Result<Marked> {
    let name = format!("{}-zoom-{number}", scenario.name);
    let fork = from.fork(&name).await?;
    let mut points = Vec::new();
    let broken = async {
        fork.release().await?;
        step.run_captured(scenario, &fork, &name, &mut points).await?;
        Ok::<_, anyhow::Error>(judge::judge(scenario, &fork).await?.broken())
    };
    let broken = broken.await;
    fork.remove().await?;
    // A try that failed is not one that broke. Its points go like those of the others.
    if let Err(error) = &broken {
        eprintln!("a closer look failed: {error:#}");
    }
    Ok((points, broken.unwrap_or(false)))
}

/// Takes the step again until it breaks once more, now with group points around each thing that happens in it, and
/// walks back through those.
async fn zoom(
    scenario: &Arc<Scenario>,
    from: &GroupPoint,
    step: &Step,
    options: Options,
    journal: &Journal,
) -> Result<()> {
    println!("looking closer: taking that step again, with group points within it, until it breaks");
    let mut running = JoinSet::new();
    let (mut next, mut found) = (0, None);
    loop {
        while found.is_none() && next < options.zoom && running.len() < options.width.max(1) {
            next += 1;
            let (scenario, from, step, number) = (Arc::clone(scenario), from.clone(), step.clone(), next);
            running.spawn(async move { marked(&scenario, &from, &step, number).await });
        }
        let Some(one) = running.join_next().await else { break };
        let (points, broken) = one??;
        if broken && found.is_none() {
            found = Some(points);
            continue;
        }
        for (_, point) in points {
            point.remove().await?;
        }
    }
    let Some(near) = found else {
        println!("  it did not break again in {next} tries");
        return Ok(());
    };
    println!("  it broke in one of {next} tries");
    let quiet = vec![Step::quiet(options.settle_ms)];
    let future = |(when, point): &(&'static str, GroupPoint)| {
        let undo = step.fault.clone().filter(|_| *when == faults::HOLDS);
        Future { from: point.clone(), undo, hold: None, steps: quiet.clone() }
    };
    let points: Vec<Future> = near.iter().map(future).collect();
    let tallies = trials(scenario, &points, options.tries, options.width).await?;
    for ((when, point), tally) in near.iter().zip(&tallies) {
        println!("  {}  {}  {when}", hex(point.id), bar(tally));
        let Tally { broken, unsure, .. } = *tally;
        journal.write(Event::Near { id: Id(point.id), when: (*when).to_owned() })?;
        journal.write(Event::Walked { id: Id(point.id), tries: options.tries, broken, unsure })?;
    }
    Ok(())
}

pub fn bar(tally: &Tally) -> String {
    let (low, high) = tally.interval();
    let full = (tally.share() * 20.0).round() as usize;
    let unsure = if tally.unsure > 0 { format!(", {} unsure", tally.unsure) } else { String::new() };
    format!(
        "{}{} {:>2} of {:>2} broken ({:.0} to {:.0}%{unsure})",
        "#".repeat(full),
        ".".repeat(20 - full),
        tally.broken,
        tally.told(),
        low * 100.0,
        high * 100.0
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tally(broken: u32, kept: u32) -> Tally {
        Tally { broken, kept, unsure: 0 }
    }

    #[test]
    fn the_interval_is_wilsons() {
        let (low, high) = tally(8, 36).interval();
        assert!((low - 0.0950).abs() < 0.001 && (high - 0.3198).abs() < 0.005, "{low} {high}");
        let (low, high) = tally(0, 10).interval();
        assert!(low == 0.0 && (high - 0.2775).abs() < 0.001, "{low} {high}");
        assert_eq!(tally(0, 0).interval(), (0.0, 1.0));
    }

    #[test]
    fn it_turned_where_the_share_rose_most() {
        assert_eq!(turning(&[tally(0, 9), tally(1, 8), tally(9, 0), tally(9, 0)]), Some(2));
        assert_eq!(turning(&[tally(0, 9), tally(0, 9)]), None);
        assert_eq!(turning(&[tally(3, 0)]), None);
    }

    #[test]
    fn a_small_rise_is_not_taken_for_a_turn() {
        assert!(!tally(1, 11).surely_above(&tally(0, 12)));
        assert!(!tally(4, 8).surely_above(&tally(0, 12)));
        assert!(tally(12, 0).surely_above(&tally(0, 12)));
    }
}
