//! Which fault did it?
//!
//! A future that broke had several faults in it, and the last one before the break is easily blamed for what another
//! did. So the whole future is taken again, many times, and each time every fault is kept or left out by the toss of a
//! coin; the next future does the opposite. Each fault is then in half of the futures, and whether the others are there
//! has nothing to do with it, so every future says something of every fault. A fault matters when the futures with it
//! break more often than those without it, by more than chance explains. At the end, those that matter are tried alone.
//!
//! The faults come at the same times throughout, and no group point is taken on the way, so this also shows whether
//! Ramify's own captures had a part in it.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use fastrand::Rng;
use virtax::Client;

use crate::cluster::{GroupPoint, hex};
use crate::faults::Step;
use crate::journal::{Event, Id, Journal, Line};
use crate::scenario::Scenario;
use crate::walkback::{Future, Tally, bar, trials};

#[derive(Clone, Debug)]
pub struct Options {
    /// How many futures are taken to compare the faults. Half as many again try those that matter alone.
    pub futures: u32,
    pub width: usize,
    /// The point on the finding's path to start from, by the beginning of its id: the first, unless given.
    pub from: Option<String>,
    /// The branch whose finding it is: the run's first, unless given.
    pub branch: Option<u32>,
    pub seed: u64,
}

/// Which faults stay in each of so many futures: a coin for each fault, and then the opposite of it all.
fn coins(random: &mut Rng, faults: usize, futures: u32) -> Vec<Vec<bool>> {
    let mut all = Vec::new();
    for _ in 0..futures.div_ceil(2) {
        let stay: Vec<bool> = (0..faults).map(|_| random.bool()).collect();
        let opposite = stay.iter().map(|stays| !stays).collect();
        all.extend([stay, opposite]);
    }
    all
}

/// The steps from a point on the path to the end of a finding, and that point: the first, unless `start` names another.
fn future_of(lines: &[Line], branch: Option<u32>, start: Option<&str>) -> Result<(Id, Vec<Step>)> {
    let (path, _) = Journal::finding(lines, branch)?;
    let mut at = *path.last().context("the finding has no path")?;
    let mut steps = Vec::new();
    while !start.is_some_and(|start| hex(at.0).starts_with(start)) {
        let Some((parent, step)) = lines.iter().find_map(|line| match &line.event {
            Event::Point { id, parent, step, .. } if *id == at => Some((*parent, step.clone())),
            _ => None,
        }) else {
            if let Some(start) = start {
                bail!("no point on the finding's path begins with {start}");
            }
            break;
        };
        steps.push(step);
        at = parent;
    }
    steps.reverse();
    if steps.iter().all(|step| step.fault.is_none()) {
        bail!("there is no fault on the way to the finding from there");
    }
    Ok((at, steps))
}

/// The tallies of the futures for which `of` is true, together.
fn together(tallies: &[Tally], of: impl Fn(usize) -> bool) -> Tally {
    let mut sum = Tally::default();
    for (_, one) in tallies.iter().enumerate().filter(|(at, _)| of(*at)) {
        sum.broken += one.broken;
        sum.kept += one.kept;
        sum.unsure += one.unsure;
    }
    sum
}

pub async fn blame(client: &Client, scenario: Scenario, run: &Path, options: Options) -> Result<()> {
    let journal = Journal::open(run)?;
    let (from, steps) = future_of(&Journal::read(run)?, options.branch, options.from.as_deref())?;
    let from = GroupPoint::find(client, from.0).await.context("the point to start from is gone")?;
    let faulty: Vec<usize> = (0..steps.len()).filter(|&at| steps[at].fault.is_some()).collect();
    let faults: Vec<String> = faulty.iter().map(|&at| steps[at].to_string()).collect();
    let future = |stay: &[bool]| {
        let mut steps = steps.clone();
        for (&at, _) in faulty.iter().zip(stay).filter(|(_, stays)| !**stays) {
            steps[at] = Step::quiet(steps[at].lasts);
        }
        Future { from: from.clone(), undo: None, hold: None, steps }
    };
    let say = |way: String, tally: &Tally| {
        println!("  {}  {way}", bar(tally));
        let Tally { broken, kept, unsure } = *tally;
        journal.write(Event::Blamed { way, tries: broken + kept + unsure, broken, unsure })
    };
    let scenario = Arc::new(scenario);

    let coins = coins(&mut Rng::with_seed(options.seed), faults.len(), options.futures);
    println!(
        "taking {} s of the future again from {}, {} times, each with a random half of its {} faults",
        steps.iter().map(|step| step.lasts).sum::<u64>() / 1000,
        hex(from.id),
        coins.len(),
        faults.len()
    );
    let futures: Vec<Future> = coins.iter().map(|stay| future(stay)).collect();
    let tallies = trials(&scenario, &futures, 1, options.width).await?;
    let mut matter = vec![false; faults.len()];
    for (at, fault) in faults.iter().enumerate() {
        let with = together(&tallies, |one| coins[one][at]);
        let without = together(&tallies, |one| !coins[one][at]);
        say(format!("with: {fault}"), &with)?;
        say(format!("without: {fault}"), &without)?;
        matter[at] = with.surely_above(&without);
    }
    let guilty: Vec<&str> = faults.iter().zip(&matter).filter(|(_, matters)| **matters).map(|(it, _)| &**it).collect();
    if guilty.is_empty() {
        println!(
            "{} of these futures broke, and they do not show that any one fault matters: take more, or start later",
            together(&tallies, |_| true).broken
        );
    } else {
        let guilty = guilty.join(" | ");
        println!("what matters: {guilty}");
        let others: Vec<bool> = matter.iter().map(|matters| !matters).collect();
        let ends = [future(&matter), future(&others)];
        let ends = trials(&scenario, &ends, options.futures.div_ceil(4), options.width).await?;
        say(format!("only: {guilty}"), &ends[0])?;
        say("everything but that".to_owned(), &ends[1])?;
        if ends[0].surely_above(&ends[1]) {
            println!("and it is enough, with nothing else going wrong");
        }
    }
    crate::report::write(run)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_fault_is_in_half_of_the_futures() {
        let coins = coins(&mut Rng::with_seed(1), 10, 63);
        assert_eq!(coins.len(), 64);
        for fault in 0..10 {
            assert_eq!(coins.iter().filter(|stay| stay[fault]).count(), 32);
        }
    }

    /// One of ten faults is guilty, and does it in four of ten futures. Only that one may be blamed.
    #[test]
    fn the_guilty_fault_is_told_from_the_others() {
        let mut random = Rng::with_seed(7);
        let (mut found, mut wronged) = (0, 0);
        for _ in 0..100 {
            let coins = coins(&mut random, 10, 64);
            let tallies: Vec<Tally> = coins
                .iter()
                .map(|stay| {
                    let broken = u32::from(stay[3] && random.u8(..10) < 4);
                    Tally { broken, kept: 1 - broken, unsure: 0 }
                })
                .collect();
            for fault in 0..10 {
                let with = together(&tallies, |one| coins[one][fault]);
                let without = together(&tallies, |one| !coins[one][fault]);
                match (with.surely_above(&without), fault) {
                    (true, 3) => found += 1,
                    (true, _) => wronged += 1,
                    _ => {}
                }
            }
        }
        assert!(found > 90, "the guilty one was found {found} times of 100");
        assert!(wronged < 10, "innocent ones were blamed {wronged} times of 900");
    }
}
