//! Which messages did it?
//!
//! The walk back names the step that made a failure certain. Here that step is taken again many times from the point
//! before it, each time with what one member sends to another held back around the fault, and then let go. Nothing is
//! lost, so the network does nothing that a slow one would not. When the failure stays away with one of these streams
//! held, it takes what that stream carried at that moment. When it comes with each of them held, it was made within one
//! member.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use virtax::Client;

use crate::cluster::{GroupPoint, hex};
use crate::faults::{Hold, Step};
use crate::journal::{Event, Journal, Verdict};
use crate::scenario::Scenario;
use crate::walkback::{Future, Tally, bar, trials};

#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub tries: u32,
    pub width: usize,
    pub settle_ms: u64,
    pub around: u64,
}

/// Every way between two members.
fn ways(members: u32) -> impl Iterator<Item = (u32, u32)> {
    (1..=members).flat_map(move |from| (1..=members).filter(move |to| *to != from).map(move |to| (from, to)))
}

fn verdict(plain: &Tally, held: &Tally) -> Verdict {
    match (plain.surely_above(held), held.surely_above(plain)) {
        (true, _) => Verdict::Less,
        (_, true) => Verdict::More,
        _ => Verdict::Same,
    }
}

/// What the streams that matter come to. One is taken by the failure only when it never came without it; when it still
/// came at times, there is another way to it.
fn findings(less: &[(String, Tally)], around: u64) -> Vec<String> {
    let (taken, helped): (Vec<_>, Vec<_>) = less.iter().partition(|(_, held)| held.broken == 0);
    let names =
        |ways: &[&(String, Tally)]| ways.iter().map(|(way, _)| format!("from {way}")).collect::<Vec<_>>().join(" and ");
    let mut lines = Vec::new();
    if !taken.is_empty() {
        lines.push(format!("it takes what went {} within {around} ms of it", names(&taken)));
    }
    if !helped.is_empty() {
        let also = if taken.is_empty() { "" } else { " also" };
        lines.push(format!("it{also} comes less often, but still comes, without what went {}", names(&helped)));
    }
    lines
}

pub async fn why(client: &Client, scenario: Scenario, run: &Path, options: Options) -> Result<()> {
    let journal = Journal::open(run)?;
    let lines = Journal::read(run)?;
    let turn = lines.iter().rev().find_map(|line| match &line.event {
        Event::Again { from, step, .. } => Some((*from, step.clone())),
        _ => None,
    });
    let (id, step) = turn.context("this run has no step that did it yet: use `ramify walkback` first")?;
    let from = GroupPoint::find(client, id.0).await.context("the point before that step is gone")?;
    println!("taking it again from {}: {step}", hex(id.0));
    let members = scenario.members;
    let held = ways(members).map(|(from, to)| Some(Hold { from, to, around: options.around }));
    let held: Vec<Option<Hold>> = std::iter::once(None).chain(held).collect();
    let steps = vec![step.clone(), Step::quiet(options.settle_ms)];
    let future = |hold: &Option<Hold>| Future { from: from.clone(), undo: None, hold: *hold, steps: steps.clone() };
    let futures: Vec<Future> = held.iter().map(future).collect();
    let tallies = trials(&Arc::new(scenario), &futures, options.tries, options.width).await?;

    let plain = tallies[0];
    let mut less = Vec::new();
    for (hold, tally) in held.iter().zip(&tallies) {
        let (sender, receiver) = hold.map_or((0, 0), |hold| (hold.from, hold.to));
        let verdict = verdict(&plain, tally);
        let what = match hold {
            None => "nothing held back".to_owned(),
            Some(Hold { from, to, .. }) => format!("held back: {from} to {to}"),
        };
        let mark = match verdict {
            Verdict::Less => "   <- without it, less often",
            Verdict::More => "   <- without it, more often",
            Verdict::Same => "",
        };
        println!("  {}  {what}{mark}", bar(tally));
        if verdict == Verdict::Less {
            less.push((format!("{sender} to {receiver}"), *tally));
        }
        let Tally { broken, unsure, .. } = *tally;
        let (around_ms, tries, step) = (options.around, options.tries, step.clone());
        journal.write(Event::Held { from: id, step, sender, receiver, around_ms, tries, broken, unsure, verdict })?;
    }
    if plain.broken == 0 {
        println!("it did not break again with nothing held back, so this says nothing: give more with --tries");
    } else if !less.is_empty() {
        for line in findings(&less, options.around) {
            println!("{line}");
        }
    } else if tallies.iter().all(|tally| tally.interval().0 > 0.5) {
        println!("it breaks whichever messages are held back: it was made within one member");
    } else {
        println!("{} tries do not show that any of these messages matter: give more with --tries", options.tries);
    }
    crate::report::write(run)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_way_between_two_members_is_tried_once() {
        assert_eq!(ways(3).collect::<Vec<_>>(), [(1, 2), (1, 3), (2, 1), (2, 3), (3, 1), (3, 2)]);
        assert_eq!(ways(1).count(), 0);
    }

    #[test]
    fn a_failure_that_still_comes_does_not_take_those_messages() {
        let way = |name: &str, broken| (name.to_owned(), Tally { broken, kept: 24 - broken, unsure: 0 });
        assert_eq!(findings(&[way("3 to 2", 0)], 150), ["it takes what went from 3 to 2 within 150 ms of it"]);
        let both = findings(&[way("1 to 2", 8), way("3 to 2", 0), way("2 to 3", 7)], 150);
        assert_eq!(both[0], "it takes what went from 3 to 2 within 150 ms of it");
        assert_eq!(both[1], "it also comes less often, but still comes, without what went from 1 to 2 and from 2 to 3");
    }

    #[test]
    fn only_a_clear_difference_counts() {
        let tally = |broken, kept| Tally { broken, kept, unsure: 0 };
        assert_eq!(verdict(&tally(12, 12), &tally(0, 24)), Verdict::Less);
        assert_eq!(verdict(&tally(12, 12), &tally(24, 0)), Verdict::More);
        assert_eq!(verdict(&tally(12, 12), &tally(8, 16)), Verdict::Same);
        // The same few tries as nothing at all.
        assert_eq!(verdict(&tally(2, 22), &tally(0, 24)), Verdict::Same);
    }
}
