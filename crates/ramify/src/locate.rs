//! Which code did it?
//!
//! The step that made a failure certain is taken again many times from the point before it, with its fault a little
//! earlier or later each time. So all futures begin the same, meet the same fault, and some break and some do not. In
//! every member it is counted which functions of the program run, from the instant the fork is let go. A function whose
//! calls tell the futures that broke from the others is close to what went wrong.
//!
//! Two things are asked of them. How often did it run? And, when the fault struck, had it run since the last call of
//! another one? What a crash breaks is mostly a matter of the second: something was written, and what belongs to it was
//! not yet.
//!
//! With thousands of functions, some will seem to tell the futures apart by chance alone. So the same is asked with the
//! outcomes shuffled, many times over: only what does better than nearly all of those is named.
//!
//! Counting costs time at every call, and a few hundred small functions make nearly all of the calls. They are found
//! first, in futures of their own, and left alone.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use virtax::Client;

use crate::cluster::{Cluster, GroupPoint, each, hex};
use crate::faults::{EndedByItself, Step};
use crate::journal::{Event, Journal};
use crate::judge;
use crate::member::Member;
use crate::scenario::Scenario;
use crate::walkback::{Tally, bar};

/// Where the program that counts is put in a machine.
const RECORDER: &str = "/ramify-trace";
const SKIPPED: &str = "/ramify-trace.skip";
const SHUFFLES: u32 = 400;
/// Futures are kept as bits of one number.
const TRIES_AT_MOST: u32 = 128;

#[derive(Clone, Debug)]
pub struct Options {
    pub tries: u32,
    pub width: usize,
    pub spread: u64,
    /// How long a future runs before the fault may come, so that what led to it is seen too.
    pub lead: u64,
    /// A function that is called more often than this in a second is left alone.
    pub busy: u64,
    pub program: Option<String>,
    pub most: usize,
}

/// How often a function was called, and when first and last, in microseconds since the fork was let go.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Calls {
    pub count: u64,
    pub first_us: u64,
    pub last_us: u64,
}

type Counted = BTreeMap<String, Calls>;
/// When each function was called, in microseconds since the fork was let go.
type Log = BTreeMap<String, Vec<u64>>;
/// The callers of each function when it was last called, the nearest first.
type Callers = BTreeMap<String, Vec<String>>;
/// Two functions by what they have in common: the member, how often the one had run at least since the last call of the
/// other, and the futures in which it had, as bits.
type Pairs<'a> = BTreeMap<(u32, usize, u128), Vec<(&'a str, &'a str)>>;

/// One future: when its fault came, how it ended, and what ran in each member.
#[derive(Clone, Debug, Serialize)]
pub struct Seen {
    pub at: u64,
    pub broken: bool,
    pub words: String,
    /// By member, then by function. A member that lost its power has none: what was counted is gone with it.
    pub members: BTreeMap<u32, Counted>,
    /// Every call until the fault struck.
    pub struck: BTreeMap<u32, Log>,
    pub callers: BTreeMap<u32, Callers>,
}

/// The step with its fault moved, spread evenly over the tries, and never before `lead`. All last equally long.
fn moved(step: &Step, number: u32, tries: u32, spread: u64, lead: u64) -> Step {
    let whole = 2 * spread * u64::from(number) / u64::from(tries.saturating_sub(1).max(1));
    let first = step.at.saturating_sub(spread).max(lead);
    let later = (first + 2 * spread).saturating_sub(step.at);
    Step { lasts: step.lasts + later, at: first + whole, fault: step.fault.clone() }
}

fn command(what: &str, program: &str) -> Vec<String> {
    [RECORDER, what, program].map(str::to_owned).to_vec()
}

/// Has a member count, and answers which functions its kernel cannot watch.
async fn start(member: &Member, tool: &Tool) -> Result<Vec<String>> {
    member.put(RECORDER, &tool.recorder).await?;
    member.put(SKIPPED, tool.skipped.iter().map(|name| format!("{name}\n")).collect::<String>().as_bytes()).await?;
    let mut argv = command("start", &tool.program);
    argv.push(SKIPPED.to_owned());
    // The first time it has to find out what the kernel cannot watch.
    let answer = member.exec(&argv, Duration::from_secs(90)).await?;
    if answer.code != 0 {
        bail!("counting on member {}: {}", member.index, String::from_utf8_lossy(&answer.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&answer.stdout).lines().map(str::to_owned).collect())
}

/// What was counted so far, with when it was read; nothing when nobody counts there any more.
async fn read(member: &Member, program: &str) -> Result<Option<(u64, Counted)>> {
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
        let mut words = line.splitn(4, ' ');
        let (Some(count), Some(first), Some(last), Some(name)) =
            (words.next(), words.next(), words.next(), words.next())
        else {
            bail!("the recorder says {line:?}");
        };
        let (count, first_us, last_us) = (count.parse()?, first.parse()?, last.parse()?);
        // A program can hold several builds of one function.
        calls
            .entry(name.to_owned())
            .and_modify(|all: &mut Calls| {
                all.count += count;
                all.first_us = all.first_us.min(first_us);
                all.last_us = all.last_us.max(last_us);
            })
            .or_insert(Calls { count, first_us, last_us });
    }
    Ok(Some((now, calls)))
}

/// Every call so far; nothing when nobody counts there any more.
async fn log(member: &Member, program: &str, begun: u64) -> Result<Option<(Log, Callers)>> {
    let answer = member.exec(&command("log", program), Duration::from_secs(20)).await?;
    if answer.code != 0 {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&answer.stdout);
    let mut names: HashMap<&str, &str> = HashMap::new();
    let mut calls = Log::new();
    let mut callers = Callers::new();
    for line in text.lines() {
        if let Some((number, name)) = line.strip_prefix("f ").and_then(|line| line.split_once(' ')) {
            names.insert(number, name);
        } else if let Some((number, by)) = line.strip_prefix("l ").and_then(|line| line.split_once(' ')) {
            let name = names.get(number).context("the recorder names no such function")?;
            callers
                .insert((*name).to_owned(), by.split('\t').filter(|one| !one.is_empty()).map(str::to_owned).collect());
        } else if let Some(lost) = line.strip_prefix("lost ") {
            if lost != "0" {
                bail!("member {} made {lost} calls too many to keep: give a lower --busy", member.index);
            }
        } else if let Some((at, number)) = line.split_once(' ').filter(|(word, _)| *word != "now") {
            let name = names.get(number).context("the recorder names no such function")?;
            let at: u64 = at.parse()?;
            calls.entry((*name).to_owned()).or_default().push(at.saturating_sub(begun) / 1000);
        }
    }
    Ok(Some((calls, callers)))
}

/// The calls of every member. One that nobody counts in any more is not there.
async fn logs(cluster: &Cluster, program: &str, begun: &[u64]) -> Result<BTreeMap<u32, (Log, Callers)>> {
    let asked = cluster.members.iter().zip(begun).map(|(member, begun)| log(member, program, *begun));
    let mut all = BTreeMap::new();
    for (member, log) in cluster.members.iter().zip(futures_util::future::join_all(asked).await) {
        if let Some(log) = log? {
            all.insert(member.index, log);
        }
    }
    Ok(all)
}

/// What is put into every machine, and what it is to leave alone.
#[derive(Clone, Debug)]
struct Tool {
    recorder: Vec<u8>,
    program: String,
    skipped: BTreeSet<String>,
}

/// What every member has counted, in time since `begun`. One that nobody counts in any more is not there.
async fn counted(cluster: &Cluster, program: &str, begun: &[u64]) -> Result<BTreeMap<u32, Counted>> {
    let mut all = BTreeMap::new();
    let read = each(&cluster.members, |member| read(member, program)).await;
    for ((member, read), begun) in cluster.members.iter().zip(read).zip(begun) {
        // A machine without power does not answer.
        if let Ok(Some((_, mut calls))) = read {
            for one in calls.values_mut() {
                one.first_us = one.first_us.saturating_sub(*begun) / 1000;
                one.last_us = one.last_us.saturating_sub(*begun) / 1000;
            }
            all.insert(member.index, calls);
        }
    }
    Ok(all)
}

/// A fork in which it is counted from its first instant, and when that was in every member.
async fn counting(scenario: &Scenario, fork: &Cluster, tool: &Tool) -> Result<(Vec<u64>, Vec<String>)> {
    // While the fork is still held: not one call is missed.
    let left = each(&fork.members, |member| start(member, tool)).await.into_iter().collect::<Result<Vec<_>>>()?;
    let begun = each(&fork.members, |member| read(member, &tool.program)).await;
    let begun = begun.into_iter().map(|one| Ok(one?.context("nobody counts")?.0)).collect::<Result<_>>()?;
    fork.release().await?;
    judge::start_missing(scenario, fork, &[]).await?;
    Ok((begun, left.concat()))
}

/// Lets futures run with no fault until no function is called too often, and leaves those that are out each time: with
/// less to count more gets done, and others become busy.
async fn quieten(scenario: &Scenario, from: &GroupPoint, tool: &mut Tool, busy: u64) -> Result<()> {
    const LOOKS_MS: u64 = 1500;
    for round in 1..=8 {
        from.room().await?;
        let fork = from.fork(&format!("{}-where-look-{round}", scenario.name)).await?;
        let looked = async {
            let (begun, left) = counting(scenario, &fork, tool).await?;
            tokio::time::sleep(Duration::from_millis(LOOKS_MS)).await;
            Ok((counted(&fork, &tool.program, &begun).await?, left))
        };
        let looked: Result<(BTreeMap<u32, Counted>, Vec<String>)> = looked.await;
        let removed = fork.remove().await;
        let (looked, left) = looked?;
        removed?;
        let most = looked.values().map(|calls| calls.values().map(|one| one.count).sum::<u64>()).max().unwrap_or(0);
        println!(
            "  {} calls a second counted, with {} functions left alone",
            most * 1000 / LOOKS_MS,
            tool.skipped.len()
        );
        if round == 1 && !left.is_empty() {
            let left: BTreeSet<&String> = left.iter().collect();
            println!(
                "  the kernel cannot watch {} of the functions, such as {}",
                left.len(),
                short(left.first().map_or("", |one| one))
            );
        }
        // Then they need not be found again every time.
        tool.skipped.extend(left);
        let before = tool.skipped.len();
        let too_many = looked.values().flatten().filter(|(_, calls)| calls.count * 1000 > busy * LOOKS_MS);
        tool.skipped.extend(too_many.map(|(name, _)| name.clone()));
        if tool.skipped.len() == before {
            break;
        }
    }
    Ok(())
}

async fn one(scenario: &Scenario, from: &GroupPoint, step: &Step, number: u32, tool: &Tool) -> Result<Option<Seen>> {
    from.room().await?;
    let fork = from.fork(&format!("{}-where-{number}", scenario.name)).await?;
    let seen = async {
        let (begun, _) = counting(scenario, &fork, tool).await?;
        let look = logs(&fork, &tool.program, &begun);
        let seen = match step.run_seen(scenario, &fork, look).await {
            Err(error) if error.downcast_ref::<EndedByItself>().is_some() => None,
            ran => ran?,
        };
        let members = counted(&fork, &tool.program, &begun).await?;
        let verdict = judge::judge(scenario, &fork).await?;
        if verdict.unsure() {
            return Ok(None);
        }
        let (mut struck, mut callers) = (BTreeMap::new(), BTreeMap::new());
        for (member, (log, by)) in seen.unwrap_or_default() {
            struck.insert(member, log);
            callers.insert(member, by);
        }
        let words = verdict.to_string();
        Ok(Some(Seen { at: step.at, broken: verdict.broken(), words, members, struck, callers }))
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

/// Functions that had run since the last call of others when the fault struck, in the futures that broke more than in
/// the rest. All of `since` and all of `last` come to the same answer in every future.
#[derive(Clone, Debug, Serialize)]
pub struct Order {
    pub member: u32,
    pub bits: f64,
    pub chance: f64,
    /// How often it had run since then, at least. One call is often part of the other, which calls it itself: a second
    /// one is then what counts.
    pub times: usize,
    pub broken: (u32, u32),
    pub kept: (u32, u32),
    pub since: Vec<String>,
    pub last: Vec<String>,
    /// Who mostly called the first of `since` then, in the futures that broke: the nearest first.
    pub called_by: Vec<String>,
}

/// What is learnt, in bits, from splitting `all` futures, `bad` of them broken, into two parts, one with `part` futures
/// of which `bad_part` broke.
fn split(all: u32, bad: u32, part: u32, bad_part: u32) -> f64 {
    let unsure = |bad: u32, of: u32| {
        let share = |x: f64| if x <= 0.0 { 0.0 } else { -x * x.log2() };
        if of == 0 { 0.0 } else { share(f64::from(bad) / f64::from(of)) + share(1.0 - f64::from(bad) / f64::from(of)) }
    };
    let (rest, bad_rest) = (all - part, bad - bad_part);
    let after = f64::from(part) * unsure(bad_part, part) + f64::from(rest) * unsure(bad_rest, rest);
    unsure(bad, all) - after / f64::from(all)
}

pub fn orders(seen: &[Seen]) -> Vec<Order> {
    let all = seen.len() as u32;
    let bit = |at: usize| 1u128 << at;
    let broken: u128 = seen.iter().enumerate().filter(|(_, one)| one.broken).map(|(at, _)| bit(at)).sum();
    let bad = broken.count_ones();
    // By member, by how often at least, and by the futures in which the one had run so often since the last call of the
    // other.
    let mut pairs = Pairs::new();
    let members: BTreeSet<u32> = seen.iter().flat_map(|one| one.struck.keys().copied()).collect();
    for member in members {
        if seen.iter().any(|one| !one.struck.contains_key(&member)) {
            continue;
        }
        let mut calls: BTreeMap<&str, Vec<&[u64]>> = BTreeMap::new();
        for (at, one) in seen.iter().enumerate() {
            for (name, times) in &one.struck[&member] {
                calls.entry(name).or_insert_with(|| vec![&[]; seen.len()])[at] = times;
            }
        }
        for (b, b_calls) in &calls {
            let last: Vec<u64> = b_calls.iter().map(|times| times.last().copied().unwrap_or(0)).collect();
            for (a, a_calls) in calls.iter().filter(|(a, _)| *a != b) {
                let (mut once, mut twice) = (0, 0);
                for (at, (times, last)) in a_calls.iter().zip(&last).enumerate() {
                    let since = times.len() - times.partition_point(|time| time <= last);
                    once |= if since >= 1 { bit(at) } else { 0 };
                    twice |= if since >= 2 { bit(at) } else { 0 };
                }
                for (times, since) in [(1, once), (2, twice)] {
                    if since != 0 && since.count_ones() != all && (times == 1 || twice != once) {
                        pairs.entry((member, times, since)).or_default().push((a, b));
                    }
                }
            }
        }
    }
    let gain = |since: u128, broken: u128| split(all, bad, since.count_ones(), (since & broken).count_ones());
    let mut random = fastrand::Rng::with_seed(1);
    let mut shuffled: Vec<usize> = (0..seen.len()).collect();
    let mut by_chance: Vec<f64> = (0..SHUFFLES)
        .map(|_| {
            random.shuffle(&mut shuffled);
            let broken: u128 = shuffled.iter().take(bad as usize).map(|at| bit(*at)).sum();
            pairs.keys().map(|(_, _, since)| gain(*since, broken)).fold(0.0, f64::max)
        })
        .collect();
    by_chance.sort_by(f64::total_cmp);
    let mut found = Vec::new();
    for ((member, times, since), pairs) in &pairs {
        let bits = gain(*since, broken);
        let as_good = by_chance.len() - by_chance.partition_point(|chance| *chance < bits - 1e-9);
        let chance = as_good as f64 / f64::from(SHUFFLES);
        let (with, without) = ((since & broken).count_ones(), (since & !broken).count_ones());
        // Said of the broken ones; the other way round is the pair the other way round.
        if chance > 0.05 || with * (all - bad) <= without * bad {
            continue;
        }
        let names = |which: fn(&(&str, &str)) -> String| pairs.iter().map(which).collect::<BTreeSet<_>>();
        found.push(Order {
            member: *member,
            bits,
            chance,
            times: *times,
            broken: (with, bad),
            kept: (without, all - bad),
            since: names(|pair| pair.0.to_owned()).into_iter().collect(),
            last: names(|pair| pair.1.to_owned()).into_iter().collect(),
            called_by: Vec::new(),
        });
    }
    for one in &mut found {
        let mut ways: BTreeMap<&Vec<String>, usize> = BTreeMap::new();
        for future in seen.iter().filter(|future| future.broken) {
            if let Some(by) = future.callers.get(&one.member).and_then(|callers| callers.get(&one.since[0])) {
                *ways.entry(by).or_default() += 1;
            }
        }
        one.called_by = ways.into_iter().max_by_key(|(_, often)| *often).map(|(by, _)| by.clone()).unwrap_or_default();
    }
    // Of those that do as well, first the ones that say the least: they are the most exact.
    found.sort_by(|a, b| {
        b.bits.total_cmp(&a.bits).then((a.since.len() * a.last.len()).cmp(&(b.since.len() * b.last.len())))
    });
    found
}

/// A name without the types that a function was built for, which can be longer than all the rest. Only the outermost
/// `<A as B>` at the beginning says whose it is, and stays.
fn short(name: &str) -> String {
    let mut all = String::new();
    let (mut depth, mut before) = (0u32, ' ');
    for letter in name.chars() {
        let of_a_name = before.is_alphanumeric() || before == '_' || before == ':';
        match letter {
            '<' if depth > 0 || of_a_name => depth += 1,
            '>' if depth > 0 && before != '-' => depth -= 1,
            _ if depth == 0 => all.push(letter),
            _ => {}
        }
        before = letter;
    }
    all.replace("::::", "::").trim_end_matches("::").to_owned()
}

fn few(names: &[String]) -> String {
    let more = if names.len() > 4 { format!(" and {} more", names.len() - 4) } else { String::new() };
    names.iter().take(4).map(|name| short(name)).collect::<Vec<_>>().join("\n                     ") + &more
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
    if options.tries > TRIES_AT_MOST {
        bail!("at most {TRIES_AT_MOST} tries");
    }
    println!("taking it again from {}: {step}", hex(id.0));
    println!("  with the fault at other moments within {} ms, counting the functions of {program}", 2 * options.spread);

    let mut tool = Tool { recorder, program, skipped: BTreeSet::new() };
    quieten(&scenario, &from, &mut tool, options.busy).await?;
    let room = Arc::new(Semaphore::new(options.width.max(1)));
    let (scenario, tool) = (Arc::new(scenario), Arc::new(tool));
    let mut running = JoinSet::new();
    for number in 0..options.tries {
        let (room, scenario, tool) = (room.clone(), scenario.clone(), tool.clone());
        let (from, step) = (from.clone(), moved(&step, number, options.tries, options.spread, options.lead));
        running.spawn(async move {
            let _turn = room.acquire().await.map_err(|_| anyhow!("not tried"))?;
            one(&scenario, &from, &step, number, &tool).await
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
    let ordered = orders(&seen);
    std::fs::write(run.join("orders.json"), serde_json::to_vec_pretty(&ordered)?)?;
    if ordered.is_empty() {
        println!("no order of calls at the fault tells them apart better than chance would");
    } else {
        println!(
            "when the fault struck, {} orders of calls tell them apart better than chance would; the first 10:",
            ordered.len()
        );
    }
    for one in ordered.iter().take(10) {
        let often = if one.times == 1 { "had run:       " } else { "had run twice: " };
        let (broken, kept) = (one.broken, one.kept);
        println!(
            "  {:.2} bits  member {}  in {} of {} broken, {} of {} others",
            one.bits, one.member, broken.0, broken.1, kept.0, kept.1
        );
        println!("      {often} {}", few(&one.since));
        for by in one.called_by.iter().take(10) {
            println!("        called by    {}", short(by));
        }
        println!("      since the last {}", few(&one.last));
    }
    let found = suspects(&seen);
    std::fs::write(run.join("suspects.json"), serde_json::to_vec_pretty(&found)?)?;
    if found.is_empty() {
        println!("by how often it ran, no function tells them apart better than chance would");
        return Ok(());
    }
    println!(
        "by how often they ran, {} functions tell them apart better than chance would; the first {}:",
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
            one.bits,
            one.member,
            one.calls,
            one.broken.1,
            one.kept.1,
            one.first_ms,
            short(&one.function)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn future(number: u64, broken: bool, guilty: u64) -> Seen {
        let calls = |count| Calls { count, first_us: 5000, last_us: 5000 };
        let mut functions: BTreeMap<String, Calls> =
            (0..200).map(|name| (format!("noise{name}"), calls((number * 7919 + name * 104_729) % 13))).collect();
        functions.insert("everywhere".into(), calls(3));
        functions.insert("guilty".into(), calls(guilty));
        Seen {
            at: number,
            broken,
            words: String::new(),
            members: BTreeMap::from([(1, functions)]),
            struck: BTreeMap::new(),
            callers: BTreeMap::new(),
        }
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
    fn what_was_written_without_what_belongs_to_it_is_named() {
        let mut random = fastrand::Rng::with_seed(3);
        let one = |at: u64| {
            let calls = |at| vec![at];
            let (saved, written) = (random.u64(1..1000), random.u64(1..1000));
            let mut functions: Log = (0..40).map(|name| (format!("noise{name}"), calls(random.u64(1..1000)))).collect();
            functions.insert("save".into(), calls(saved));
            functions.insert("write".into(), calls(written));
            let struck = BTreeMap::from([(2, functions)]);
            Seen {
                at,
                broken: written > saved,
                words: String::new(),
                members: BTreeMap::new(),
                struck,
                callers: BTreeMap::new(),
            }
        };
        let seen: Vec<Seen> = (0..40).map(one).collect();
        let found = orders(&seen);
        assert_eq!(
            (found[0].since.as_slice(), found[0].last.as_slice()),
            (&["write".to_owned()][..], &["save".to_owned()][..])
        );
        assert_eq!((found[0].broken.0, found[0].kept.0), (found[0].broken.1, 0));
    }

    #[test]
    fn names_are_shown_without_the_types_they_were_built_for() {
        let name = "<virtax::Raft<A<B>, C> as proto::Replica>::learn::<D>::{closure#0}";
        assert_eq!(short(name), "<virtax::Raft as proto::Replica>::learn::{closure#0}");
        assert_eq!(short("a::b::<fn(C) -> D<E>>"), "a::b");
        assert_eq!(short("go.etcd.io/bbolt.(*DB).Begin"), "go.etcd.io/bbolt.(*DB).Begin");
    }

    #[test]
    fn a_call_from_within_the_other_is_not_taken_for_one_after_it() {
        let mut random = fastrand::Rng::with_seed(5);
        // "commit" always calls "write" itself. What breaks it is one more "write", by itself.
        let one = |at: u64| {
            let (commit, broken) = (random.u64(100..1000), random.bool());
            let write = if broken { vec![commit + 1, commit + 30] } else { vec![commit + 1] };
            let struck = Log::from([("commit".to_owned(), vec![commit]), ("write".to_owned(), write)]);
            Seen {
                at,
                broken,
                words: String::new(),
                members: BTreeMap::new(),
                struck: BTreeMap::from([(1, struck)]),
                callers: BTreeMap::new(),
            }
        };
        let found = orders(&(0..40).map(one).collect::<Vec<_>>());
        assert_eq!((found[0].times, found[0].since[0].as_str(), found[0].last[0].as_str()), (2, "write", "commit"));
        assert_eq!((found[0].broken.0, found[0].kept.0), (found[0].broken.1, 0));
    }

    #[test]
    fn the_fault_moves_and_the_length_stays() {
        let step = Step { lasts: 1500, at: 194, fault: None };
        let all: Vec<Step> = (0..5).map(|n| moved(&step, n, 5, 300, 0)).collect();
        assert_eq!(all.iter().map(|one| one.at).collect::<Vec<_>>(), [0, 150, 300, 450, 600]);
        assert!(all.iter().all(|one| one.lasts == 1906));
        let late: Vec<u64> = (0..5).map(|n| moved(&step, n, 5, 300, 500).at).collect();
        assert_eq!(late, [500, 650, 800, 950, 1100]);
    }
}
