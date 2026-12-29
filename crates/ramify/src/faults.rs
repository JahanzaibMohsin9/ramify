//! What can go wrong, and making it go wrong.

use std::fmt;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use fastrand::Rng;
use ramify_wire::agent::{CutDriveRequest, Link};
use serde::{Deserialize, Serialize};

use crate::cluster::{Cluster, GroupPoint, How, each};
use crate::judge;
use crate::member::Member;
use crate::scenario::Scenario;

/// One fault, and how it is undone. Times are in milliseconds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Fault {
    /// A program is killed (SIGKILL), and started again.
    Kill { program: String, member: u32, down: u64 },
    /// A machine loses its power, and with it everything not flushed to disk.
    PowerCut {
        member: u32,
        down: u64,
        /// What the drive had not made lasting, and is there all the same. Without it, nothing of that is.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache: Option<Cache>,
    },
    /// A program stands still, as in a long garbage collection or on a starved host.
    Stall { program: String, member: u32, lasts: u64 },
    /// A member and the others hear nothing of each other.
    Isolate { member: u32, lasts: u64 },
    /// A member hears nothing, but is heard.
    Deafen { member: u32, lasts: u64 },
    /// Everything that reaches a member is late, out of order, and in part lost.
    Degrade { member: u32, delay: u32, jitter: u32, loss: u32, lasts: u64 },
    /// A member's wall clock jumps, and stays there: in every fork too, but not past a power cut.
    Clock { member: u32, by: i64 },
    /// A machine is moved to another server while it runs.
    Move { member: u32 },
}

/// What is kept of the writes in a drive's cache when the power goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cache {
    /// In thousandths.
    pub keep: u32,
    /// The writes that came first, and not any of them.
    #[serde(default)]
    pub in_order: bool,
    pub seed: u64,
}

/// A stretch of a future: how long it runs, and what goes wrong in it, and when.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Step {
    pub lasts: u64,
    pub at: u64,
    pub fault: Option<Fault>,
}

/// When a point is taken with the fault still in force.
pub const HOLDS: &str = "while the fault holds";

pub const KINDS: [&str; 7] = ["kill", "power", "stall", "isolate", "deafen", "degrade", "clock"];
/// Only when asked for, as it needs a second server.
pub const MOVE: &str = "move";
pub const ALL: [&str; 8] = ["kill", "power", "stall", "isolate", "deafen", "degrade", "clock", MOVE];

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Kill { program, member, down } => write!(f, "kill {program} on {member}, down {down} ms"),
            Self::PowerCut { member, down, cache } => {
                write!(f, "cut the power of {member}, off {down} ms")?;
                let Some(Cache { keep, in_order, .. }) = cache else { return Ok(()) };
                match (keep / 10, in_order) {
                    (0, _) => write!(f, ", its drive keeping only what was flushed"),
                    (part, true) => write!(f, ", its drive keeping the first {part}% of its cache"),
                    (part, false) => write!(f, ", its drive keeping {part}% of its cache, any of it"),
                }
            }
            Self::Stall { program, member, lasts } => write!(f, "stall {program} on {member} for {lasts} ms"),
            Self::Isolate { member, lasts } => write!(f, "isolate {member} for {lasts} ms"),
            Self::Deafen { member, lasts } => write!(f, "deafen {member} for {lasts} ms"),
            Self::Degrade { member, delay, jitter, loss, lasts } => {
                let loss = f64::from(*loss) / 10.0;
                write!(
                    f,
                    "degrade the network of {member} (+{delay} to {} ms, {loss}% lost) for {lasts} ms",
                    delay + jitter
                )
            }
            Self::Clock { member, by } => write!(f, "move the clock of {member} by {by} ms"),
            Self::Move { member } => write!(f, "move {member} to another server"),
        }
    }
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.fault {
            Some(fault) => write!(f, "at {} ms {fault}", self.at),
            None => write!(f, "run on for {} ms", self.lasts),
        }
    }
}

impl Cache {
    /// A third of the time nothing is kept; else a part, in the order written or not.
    fn draw(random: &mut Rng) -> Self {
        let keep = if random.u8(..3) == 0 { 0 } else { random.u32(50..=1000) / 10 * 10 };
        Self { keep, in_order: random.bool(), seed: random.u64(..1 << 48) }
    }
}

impl Step {
    #[must_use]
    pub fn quiet(lasts: u64) -> Self {
        Self { lasts, at: 0, fault: None }
    }

    /// A step drawn at random: one in five is quiet, so that a future also has time to go wrong by itself.
    pub fn draw(random: &mut Rng, scenario: &Scenario, kinds: &[String], lasts: u64) -> Self {
        if kinds.is_empty() || random.u8(..5) == 0 {
            return Self::quiet(lasts);
        }
        let member = random.u32(1..=scenario.members);
        let targets: Vec<&str> = scenario.targets().map(|program| program.name.as_str()).collect();
        let program = targets[random.usize(..targets.len())].to_owned();
        let at = random.u64(..=lasts / 2);
        // Undone within the step, so that every group point is of a cluster whose machines all run.
        let most = (lasts - at).max(2);
        let while_ = random.u64(most / 10..most);
        let fault = match kinds[random.usize(..kinds.len())].as_str() {
            "kill" => Fault::Kill { program, member, down: while_ / 2 },
            "power" => {
                let cache = scenario.drive.is_some().then(|| Cache::draw(random));
                Fault::PowerCut { member, down: while_ / 4, cache }
            }
            "stall" => Fault::Stall { program, member, lasts: while_ },
            "isolate" => Fault::Isolate { member, lasts: while_ },
            "deafen" => Fault::Deafen { member, lasts: while_ },
            "degrade" => Fault::Degrade {
                member,
                delay: random.u32(..200),
                jitter: random.u32(1..200),
                loss: random.u32(..200),
                lasts: while_,
            },
            MOVE => Fault::Move { member },
            _ => Fault::Clock { member, by: random.i64(-60_000..60_000) },
        };
        Self { lasts, at, fault: Some(fault) }
    }

    /// Runs it on a cluster. When it returns the fault is undone, and the cluster has run for as long as the step says.
    pub async fn run(&self, scenario: &Scenario, cluster: &Cluster) -> Result<()> {
        self.run_holding(scenario, cluster, None).await
    }

    /// The same, with what one member sends to another held back around the fault, or throughout when there is none.
    pub async fn run_holding(&self, scenario: &Scenario, cluster: &Cluster, hold: Option<Hold>) -> Result<()> {
        let until = tokio::time::Instant::now() + Duration::from_millis(self.lasts);
        if let Some(fault) = &self.fault {
            let around = hold.map_or(0, |hold| hold.around);
            pass(self.at.saturating_sub(around)).await;
            begin(cluster, hold).await?;
            pass(self.at.min(around)).await;
            fault.strike(scenario, cluster).await?;
            let more = around.min(fault.lasts());
            pass(more).await;
            // What was held at a machine that has lost its power is lost with it.
            let gone = |hold: &Hold| matches!(fault, Fault::PowerCut { member, .. } if *member == hold.to);
            end(cluster, hold.filter(|hold| !gone(hold))).await?;
            pass(fault.lasts() - more).await;
            fault.undo(scenario, cluster).await?;
            tokio::time::sleep_until(until).await;
        } else {
            begin(cluster, hold).await?;
            tokio::time::sleep_until(until).await;
            end(cluster, hold).await?;
        }
        Ok(())
    }

    /// Runs it as [`Self::run`] does, and looks at the cluster at the instant of the fault: once it has struck, or just
    /// before when the power goes, which leaves nothing to look at. Answers what was seen; nothing without a fault.
    pub async fn run_seen<T>(
        &self,
        scenario: &Scenario,
        cluster: &Cluster,
        look: impl Future<Output = Result<T>>,
    ) -> Result<Option<T>> {
        let until = tokio::time::Instant::now() + Duration::from_millis(self.lasts);
        let mut seen = None;
        if let Some(fault) = &self.fault {
            pass(self.at).await;
            let struck = if matches!(fault, Fault::PowerCut { .. }) {
                seen = Some(look.await?);
                fault.strike(scenario, cluster).await?;
                tokio::time::Instant::now()
            } else {
                fault.strike(scenario, cluster).await?;
                let struck = tokio::time::Instant::now();
                seen = Some(look.await?);
                struck
            };
            tokio::time::sleep_until(struck + Duration::from_millis(fault.lasts())).await;
            fault.undo(scenario, cluster).await?;
        }
        tokio::time::sleep_until(until).await;
        Ok(seen)
    }

    /// Runs it as [`Self::run`] does, and takes a group point before the fault, while it holds, once it is undone, and
    /// at the end. What that takes is not counted as the cluster's time.
    pub async fn run_captured(
        &self,
        scenario: &Scenario,
        cluster: &Cluster,
        name: &str,
        points: &mut Vec<(&'static str, GroupPoint)>,
    ) -> Result<()> {
        if let Some(fault) = &self.fault {
            pass(self.at).await;
            capture(cluster, name, "just before the fault", points).await?;
            fault.strike(scenario, cluster).await?;
            // A machine without power has nothing to capture.
            if !matches!(fault, Fault::PowerCut { .. } | Fault::Clock { .. } | Fault::Move { .. }) {
                capture(cluster, name, HOLDS, points).await?;
            }
            pass(fault.lasts()).await;
            fault.undo(scenario, cluster).await?;
            capture(cluster, name, "just after the fault", points).await?;
            pass(self.lasts.saturating_sub(self.at + fault.lasts())).await;
        } else {
            pass(self.lasts).await;
        }
        capture(cluster, name, "at the end of the step", points).await
    }
}

/// Messages of one member to another that are held back for a while, and then arrive after all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hold {
    pub from: u32,
    pub to: u32,
    /// For how long before the fault and after it, in milliseconds.
    pub around: u64,
}

async fn begin(cluster: &Cluster, hold: Option<Hold>) -> Result<()> {
    if let Some(hold) = hold {
        member(cluster, hold.to)?.hold(vec![hold.from]).await?;
    }
    Ok(())
}

async fn end(cluster: &Cluster, hold: Option<Hold>) -> Result<()> {
    if let Some(hold) = hold {
        member(cluster, hold.to)?.hold(Vec::new()).await?;
    }
    Ok(())
}

async fn capture(
    cluster: &Cluster,
    name: &str,
    when: &'static str,
    points: &mut Vec<(&'static str, GroupPoint)>,
) -> Result<()> {
    let (point, _) = cluster.capture(&format!("{name}-{}", points.len() + 1), How::Together).await?;
    points.push((when, point));
    Ok(())
}

async fn pass(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

fn member(cluster: &Cluster, index: u32) -> Result<&Member> {
    cluster.member(index).ok_or_else(|| anyhow!("there is no member {index}"))
}

impl Fault {
    /// How long it holds before it is undone.
    fn lasts(&self) -> u64 {
        match self {
            Self::Kill { down, .. } | Self::PowerCut { down, .. } => *down,
            Self::Stall { lasts, .. } | Self::Isolate { lasts, .. } => *lasts,
            Self::Deafen { lasts, .. } | Self::Degrade { lasts, .. } => *lasts,
            Self::Clock { .. } | Self::Move { .. } => 0,
        }
    }

    async fn strike(&self, scenario: &Scenario, cluster: &Cluster) -> Result<()> {
        let cut = |from| Link { from, cut: true, ..Link::default() };
        match self {
            Self::Kill { program, member: index, .. } => {
                if scenario.program(program).is_none() {
                    bail!("there is no program {program}");
                }
                let member = member(cluster, *index)?;
                must_run(member.signal(program, 9).await?.was_running, program, member)?;
            }
            Self::PowerCut { member: index, cache, .. } => {
                let member = member(cluster, *index)?;
                if let Some(Cache { keep, in_order, seed }) = *cache {
                    member.cut_drive(CutDriveRequest { keep, in_order, seed }).await?;
                }
                cluster.power_off(member).await?;
            }
            Self::Stall { program, member: index, .. } => {
                let member = member(cluster, *index)?;
                must_run(member.signal(program, 19).await?.was_running, program, member)?;
            }
            Self::Isolate { member: index, .. } => {
                let links = |member: &Member| match member.index == *index {
                    true => members(cluster).filter(|other| other != index).map(cut).collect(),
                    false => vec![cut(*index)],
                };
                set_links(cluster, links).await?;
            }
            Self::Deafen { member: index, .. } => {
                member(cluster, *index)?.set_links(members(cluster).map(cut).collect()).await?;
            }
            Self::Degrade { member: index, delay, jitter, loss, .. } => {
                let bad = |from| Link { from, delay_ms: *delay, jitter_ms: *jitter, loss: *loss, ..Link::default() };
                member(cluster, *index)?.set_links(members(cluster).map(bad).collect()).await?;
            }
            Self::Clock { member: index, by } => {
                member(cluster, *index)?.shift_clock(*by).await?;
            }
            Self::Move { member: index } => cluster.move_away(member(cluster, *index)?).await?,
        }
        Ok(())
    }

    pub(crate) async fn undo(&self, scenario: &Scenario, cluster: &Cluster) -> Result<()> {
        match self {
            Self::Kill { member, .. } => judge::start_missing(scenario, cluster, &[*member]).await?,
            Self::PowerCut { member: index, .. } => {
                cluster.power_on(member(cluster, *index)?).await?;
                judge::start_missing(scenario, cluster, &[*index]).await?;
            }
            Self::Stall { program, member: index, .. } => {
                member(cluster, *index)?.signal(program, 18).await?;
            }
            Self::Isolate { .. } => set_links(cluster, |_| Vec::new()).await?,
            Self::Deafen { member: index, .. } | Self::Degrade { member: index, .. } => {
                member(cluster, *index)?.set_links(Vec::new()).await?;
            }
            Self::Clock { .. } | Self::Move { .. } => {}
        }
        Ok(())
    }
}

fn members(cluster: &Cluster) -> impl Iterator<Item = u32> {
    cluster.members.iter().map(|member| member.index)
}

async fn set_links(cluster: &Cluster, links: impl Fn(&Member) -> Vec<Link>) -> Result<()> {
    each(&cluster.members, |member| member.set_links(links(member))).await.into_iter().collect::<Result<Vec<_>>>()?;
    Ok(())
}

/// A program that has ended before the fault came is the finding itself: see [`judge::ended`].
#[derive(Debug)]
pub struct EndedByItself;
impl fmt::Display for EndedByItself {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a program had ended by itself before the fault came")
    }
}
impl std::error::Error for EndedByItself {}

fn must_run(was_running: bool, program: &str, member: &Member) -> Result<()> {
    if !was_running {
        return Err(anyhow::Error::new(EndedByItself).context(format!("{program} on member {}", member.index)));
    }
    Ok(())
}
