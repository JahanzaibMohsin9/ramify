//! Which code did it?
//!
//! The step that made a failure certain is taken again many times from the point before it, with its fault a little
//! earlier or later each time. So all futures begin the same, meet the same fault, and some break and some do not. In
//! every member it is counted which functions of the program run, from the instant the fork is let go. A function whose
//! calls tell the futures that broke from the others is close to what went wrong.
//!
//! With thousands of functions, some will seem to tell them apart by chance alone. So the same is asked with the
//! outcomes shuffled, many times over: only what does better than nearly all of those is named.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use virtax::Client;

use crate::cluster::{GroupPoint, each, hex};
use crate::faults::{EndedByItself, Step};
use crate::journal::{Event, Journal};
use crate::judge;
use crate::member::Member;
use crate::scenario::Scenario;
use crate::walkback::{Tally, bar};

/// Where the program that counts is put in a machine.
const RECORDER: &str = "/ramify-trace";
const SHUFFLES: u32 = 400;

#[derive(Clone, Debug)]
pub struct Options {
    pub tries: u32,
    pub width: usize,
    pub spread: u64,
    pub program: Option<String>,
    pub most: usize,
}

/// How often a function was called, and when first, in microseconds since the fork was let go.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Calls {
    pub count: u64,
    pub first_us: u64,
}

/// One future: when its fault came, how it ended, and what ran in each member.
#[derive(Clone, Debug, Serialize)]
pub struct Seen {
    pub at: u64,
    pub broken: bool,
    pub words: String,
    /// By member, then by function. A member that lost its power has none: what was counted is gone with it.
    pub members: BTreeMap<u32, BTreeMap<String, Calls>>,
}

/// The step with its fault moved, spread evenly over the tries. All last equally long.
fn moved(step: &Step, number: u32, tries: u32, spread: u64) -> Step {
    let whole = 2 * spread * u64::from(number) / u64::from(tries.saturating_sub(1).max(1));
    Step { lasts: step.lasts + 2 * spread, at: step.at.saturating_sub(spread) + whole, fault: step.fault.clone() }
}

fn command(what: &str, program: &str) -> Vec<String> {
    [RECORDER, what, program].map(str::to_owned).to_vec()
}

async fn start(member: &Member, recorder: &[u8], program: &str) -> Result<()> {
    member.put(RECORDER, recorder).await?;
    let answer = member.exec(&command("start", program), Duration::from_secs(30)).await?;
    if answer.code != 0 {
        bail!("counting on member {}: {}", member.index, String::from_utf8_lossy(&answer.stderr).trim());
    }
    Ok(())
}

/// What was counted so far, with when it was read; nothing when nobody counts there any more.
async fn read(member: &Member, program: &str) -> Result<Option<(u64, BTreeMap<String, Calls>)>> {
    let answer = member.exec(&command("read", program), Duration::from_secs(20)).await?;
    if answer.code != 0 {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&answer.stdout);
    let mut lines = text.lines();
    let now = lines.next().and_then(|line| line.strip_prefix("now ")).context("the recorder does not say when")?;
    let now: u64 = now.parse()?;
    let mut calls = BTreeMap::new();
    for line in lines {
        let mut words = line.splitn(3, ' ');
        let (Some(count), Some(first), Some(name)) = (words.next(), words.next(), words.next()) else {
            bail!("the recorder says {line:?}");
        };
        calls.insert(name.to_owned(), Calls { count: count.parse()?, first_us: first.parse()? });
    }
    Ok(Some((now, calls)))
}

async fn one(
    scenario: &Scenario,
    from: &GroupPoint,
    step: &Step,
    number: u32,
    recorder: &[u8],
    program: &str,
) -> Result<Option<Seen>> {
    from.room().await?;
    let fork = from.fork(&format!("{}-where-{number}", scenario.name)).await?;
    let seen = async {
        // While the fork is still held: not one call is missed.
        each(&fork.members, |member| start(member, recorder, program))
            .await
            .into_iter()
            .collect::<Result<Vec<()>>>()?;
        let begun = each(&fork.members, |member| read(member, program)).await;
        let begun: Vec<u64> =
            begun.into_iter().map(|one| Ok(one?.context("nobody counts")?.0)).collect::<Result<_>>()?;
        fork.release().await?;
        judge::start_missing(scenario, &fork, &[]).await?;
        match step.run(scenario, &fork).await {
            Err(error) if error.downcast_ref::<EndedByItself>().is_some() => {}
            ran => ran?,
        }
        let read = each(&fork.members, |member| read(member, program)).await;
        let mut members = BTreeMap::new();
        for ((member, read), begun) in fork.members.iter().zip(read).zip(begun) {
            if let Some((_, mut calls)) = read? {
                for one in calls.values_mut() {
                    one.first_us = one.first_us.saturating_sub(begun) / 1000;
                }
                members.insert(member.index, calls);
            }
        }
        let verdict = judge::judge(scenario, &fork).await?;
        if verdict.unsure() {
            return Ok(None);
        }
        Ok(Some(Seen { at: step.at, broken: verdict.broken(), words: verdict.to_string(), members }))
    };
    let seen: Result<Option<Seen>> = seen.await;
    let removed = fork.remove().await;
    let seen = seen?;
    removed?;
    Ok(seen)
}

/// How well one number per future tells the broken ones from the others, in bits: what is learnt from asking whether it
/// is at least some limit. Also that limit, and whether the broken ones are those at or above it.
fn told_apart(sorted: &[(u64, usize)], broken: &[bool]) -> (f64, u64, bool) {
    fn unsure(of: f64, all: f64) -> f64 {
        let part = |x: f64| if x <= 0.0 { 0.0 } else { -(x / all) * (x / all).log2() };
        if all <= 0.0 { 0.0 } else { part(of) + part(all - of) }
    }
    let all = sorted.len() as f64;
    let bad = broken.iter().filter(|one| **one).count() as f64;
    let before = unsure(bad, all);
    let mut best = (0.0, 0, true);
    let (mut below, mut bad_below) = (0.0, 0.0);
    for pair in sorted.windows(2) {
        below += 1.0;
        bad_below += f64::from(u8::from(broken[pair[0].1]));
        if pair[0].0 == pair[1].0 {
            continue;
        }
        let (above, bad_above) = (all - below, bad - bad_below);
        let gain = before - below / all * unsure(bad_below, below) - above / all * unsure(bad_above, above);
        if gain > best.0 {
            best = (gain, pair[1].0, bad_above / above > bad_below / below);
        }
    }
    best
}

/// A function that tells the futures that broke from the others.
#[derive(Clone, Debug, Serialize)]
pub struct Suspect {
    pub member: u32,
    pub function: String,
    pub bits: f64,
    /// How often shuffled outcomes had any function that did as well.
    pub chance: f64,
    /// It broke with at least so many calls, or with fewer.
    pub calls: u64,
    pub at_least: bool,
    /// Of the futures that broke, and of the others, how many had at least that many calls.
    pub broken: (usize, usize),
    pub kept: (usize, usize),
    /// When it was first called, in the middle one of the futures that called it.
    pub first_ms: u64,
}

pub fn suspects(seen: &[Seen]) -> Vec<Suspect> {
    let broken: Vec<bool> = seen.iter().map(|one| one.broken).collect();
    let bad = broken.iter().filter(|one| **one).count();
    let mut functions: BTreeMap<(u32, &str), Vec<Calls>> = BTreeMap::new();
    for (at, one) in seen.iter().enumerate() {
        for (member, calls) in &one.members {
            // Only a member that was counted in every future can be compared.
            if seen.iter().any(|other| !other.members.contains_key(member)) {
                continue;
            }
            for (name, calls) in calls {
                functions.entry((*member, name)).or_insert_with(|| vec![Calls::default(); seen.len()])[at] = *calls;
            }
        }
    }
    let sorted = |calls: &Vec<Calls>| {
        let mut sorted: Vec<(u64, usize)> = calls.iter().enumerate().map(|(at, one)| (one.count, at)).collect();
        sorted.sort_unstable();
        sorted
    };
    let columns: Vec<Vec<(u64, usize)>> = functions.values().map(sorted).collect();
    let mut random = fastrand::Rng::with_seed(1);
    let mut shuffled = broken.clone();
    let mut by_chance: Vec<f64> = (0..SHUFFLES)
        .map(|_| {
            random.shuffle(&mut shuffled);
            columns.iter().map(|column| told_apart(column, &shuffled).0).fold(0.0, f64::max)
        })
        .collect();
    by_chance.sort_by(f64::total_cmp);
    let mut found = Vec::new();
    for (((member, name), calls), column) in functions.iter().zip(&columns) {
        let (bits, limit, at_least) = told_apart(column, &broken);
        let as_good = by_chance.len() - by_chance.partition_point(|chance| *chance < bits - 1e-9);
        let chance = as_good as f64 / f64::from(SHUFFLES);
        if bits <= 0.0 || chance > 0.05 {
            continue;
        }
        let with =
            |which: bool| calls.iter().zip(&broken).filter(|(one, b)| **b == which && one.count >= limit).count();
        let mut first: Vec<u64> = calls.iter().filter(|one| one.count > 0).map(|one| one.first_us / 1000).collect();
        first.sort_unstable();
        found.push(Suspect {
            member: *member,
            function: (*name).to_owned(),
            bits,
            chance,
            calls: limit,
            at_least,
            broken: (with(true), bad),
            kept: (with(false), seen.len() - bad),
            first_ms: first.get(first.len() / 2).copied().unwrap_or(0),
        });
    }
    found.sort_by(|a, b| b.bits.total_cmp(&a.bits).then(a.first_ms.cmp(&b.first_ms)));
    found
}

pub async fn locate(client: &Client, scenario: Scenario, run: &Path, options: Options) -> Result<()> {
    let lines = Journal::read(run)?;
    let turn = lines.iter().rev().find_map(|line| match &line.event {
        Event::Again { from, step, .. } => Some((*from, step.clone())),
        _ => None,
    });
    let (id, step) = turn.context("this run has no step that did it yet: use `ramify walkback` first")?;
    let from = GroupPoint::find(client, id.0).await.context("the point before that step is gone")?;
    let program = match &options.program {
        Some(program) => program.clone(),
        None => scenario.targets().find_map(|one| one.argv.first()).context("no program to look into")?.clone(),
    };
    let beside = std::env::current_exe()?.with_file_name("ramify-trace");
    let recorder = std::fs::read(&beside).with_context(|| format!("reading {}", beside.display()))?;
    println!("taking it again from {}: {step}", hex(id.0));
    println!("  with the fault up to {} ms earlier or later, counting the functions of {program}", options.spread);

    let room = Arc::new(Semaphore::new(options.width.max(1)));
    let (scenario, recorder, program) = (Arc::new(scenario), Arc::new(recorder), Arc::new(program));
    let mut running = JoinSet::new();
    for number in 0..options.tries {
        let (room, scenario, recorder, program) = (room.clone(), scenario.clone(), recorder.clone(), program.clone());
        let (from, step) = (from.clone(), moved(&step, number, options.tries, options.spread));
        running.spawn(async move {
            let _turn = room.acquire().await.map_err(|_| anyhow!("not tried"))?;
            one(&scenario, &from, &step, number, &recorder, &program).await
        });
    }
    let (mut seen, mut unsure) = (Vec::new(), 0);
    while let Some(one) = running.join_next().await {
        match one? {
            Ok(Some(one)) => seen.push(one),
            Ok(None) => unsure += 1,
            Err(error) => {
                eprintln!("a try failed: {error:#}");
                unsure += 1;
            }
        }
    }
    seen.sort_by_key(|one| one.at);
    std::fs::write(run.join("where.json"), serde_json::to_vec(&seen)?)?;
    let broken = seen.iter().filter(|one| one.broken).count() as u32;
    println!("  {}", bar(&Tally { broken, kept: seen.len() as u32 - broken, unsure }));
    let when = |which: bool| {
        let at: Vec<String> = seen.iter().filter(|one| one.broken == which).map(|one| one.at.to_string()).collect();
        at.join(" ")
    };
    println!("  broke with the fault at: {}\n  did not at:              {} ms", when(true), when(false));
    if broken < 4 || (seen.len() as u32 - broken) < 4 {
        println!("there are too few of one kind to compare: give another --spread, or more with --tries");
        return Ok(());
    }
    let found = suspects(&seen);
    std::fs::write(run.join("suspects.json"), serde_json::to_vec_pretty(&found)?)?;
    if found.is_empty() {
        println!("no function tells them apart better than chance would");
        return Ok(());
    }
    println!(
        "{} functions tell them apart better than chance would; the first {}:",
        found.len(),
        options.most.min(found.len())
    );
    for one in found.iter().take(options.most) {
        let sign = if one.at_least { ">=" } else { "< " };
        // As the broken ones have it.
        let (b, k) = if one.at_least {
            (one.broken.0, one.kept.0)
        } else {
            (one.broken.1 - one.broken.0, one.kept.1 - one.kept.0)
        };
        println!(
            "  {:.2} bits  member {}  {sign} {:<5} calls in {b:>2} of {} broken, {k:>2} of {} others  first {:>5} ms  {}",
            one.bits, one.member, one.calls, one.broken.1, one.kept.1, one.first_ms, one.function
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn future(number: u64, broken: bool, guilty: u64) -> Seen {
        let calls = |count| Calls { count, first_us: 5000 };
        let mut functions: BTreeMap<String, Calls> =
            (0..200).map(|name| (format!("noise{name}"), calls((number * 7919 + name * 104_729) % 13))).collect();
        functions.insert("everywhere".into(), calls(3));
        functions.insert("guilty".into(), calls(guilty));
        Seen { at: number, broken, words: String::new(), members: BTreeMap::from([(1, functions)]) }
    }

    #[test]
    fn what_ran_only_where_it_broke_is_named_first() {
        let seen: Vec<Seen> = (0..30).map(|n| future(n, n % 3 == 0, u64::from(n % 3 == 0) * 2)).collect();
        let found = suspects(&seen);
        assert_eq!(found[0].function, "guilty");
        assert_eq!((found[0].broken, found[0].kept, found[0].at_least), ((10, 10), (0, 20), true));
        assert!(found[0].chance < 0.01 && found.iter().all(|one| one.function != "everywhere"));
    }

    #[test]
    fn chance_alone_names_nothing() {
        let mut random = fastrand::Rng::with_seed(7);
        let seen: Vec<Seen> = (0..30).map(|n| future(n, random.bool(), 1)).collect();
        assert!(suspects(&seen).is_empty());
    }

    #[test]
    fn the_fault_moves_and_the_length_stays() {
        let step = Step { lasts: 1500, at: 194, fault: None };
        let all: Vec<Step> = (0..5).map(|n| moved(&step, n, 5, 300)).collect();
        assert_eq!(all.iter().map(|one| one.at).collect::<Vec<_>>(), [0, 150, 300, 450, 600]);
        assert!(all.iter().all(|one| one.lasts == 2100));
    }
}
