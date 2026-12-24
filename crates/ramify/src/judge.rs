//! Whether a cluster has kept its promises.

use std::fmt;
use std::time::Duration;

use anyhow::Result;
use serde::Serialize;

use crate::cluster::{Cluster, each};
use crate::member::Member;
use crate::scenario::Scenario;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Says {
    Kept,
    Broken,
    /// The check could not tell. Never counted as either.
    Unsure,
}

impl fmt::Display for Says {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(match self {
            Self::Kept => "kept",
            Self::Broken => "BROKEN",
            Self::Unsure => "unsure",
        })
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Finding {
    pub check: String,
    pub member: u32,
    pub says: Says,
    pub words: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Verdict(pub Vec<Finding>);

impl Verdict {
    #[must_use]
    pub fn broken(&self) -> bool {
        self.0.iter().any(|one| one.says == Says::Broken)
    }

    #[must_use]
    pub fn unsure(&self) -> bool {
        !self.broken() && self.0.iter().any(|one| one.says == Says::Unsure)
    }

    /// The findings that matter most: what is broken, or else what is unsure, or else all.
    fn telling(&self) -> impl Iterator<Item = &Finding> {
        let worst = match (self.broken(), self.unsure()) {
            (true, _) => Says::Broken,
            (_, true) => Says::Unsure,
            _ => Says::Kept,
        };
        self.0.iter().filter(move |one| one.says == worst)
    }
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (at, one) in self.telling().enumerate() {
            let and = if at == 0 { "" } else { "; " };
            write!(f, "{and}{} (member {}): {}", one.check, one.member, one.words)?;
        }
        Ok(())
    }
}

/// Every program that should run and does not. Ramify starts again whatever it ends, so these ended by themselves:
/// a promise broken that no check has to ask about. Of a load, which is not the system, it says so only with 1, as a check.
pub async fn ended(scenario: &Scenario, cluster: &Cluster) -> Result<Verdict> {
    let ended = each(&cluster.members, |member| ended_on(scenario, member)).await;
    Ok(Verdict(ended.into_iter().collect::<Result<Vec<_>>>()?.concat()))
}

/// The same, of one member.
pub async fn ended_on(scenario: &Scenario, member: &Member) -> Result<Vec<Finding>> {
    let status = member.status().await?;
    let mut found = Vec::new();
    for program in &scenario.programs {
        let now = status.programs.iter().find(|one| one.name == program.name);
        if now.is_some_and(|now| now.running) {
            continue;
        }
        let how = now.and_then(|now| now.code).map_or("without a trace".to_owned(), |code| format!("with {code}"));
        let log = format!("/var/log/ramify/{}.log", program.name);
        let log = member.output(&["tail", "-c", "600", &log], Duration::from_secs(5)).await.unwrap_or_default();
        found.push(Finding {
            check: format!("{} runs", program.name),
            member: member.index,
            says: if program.load && now.and_then(|now| now.code) != Some(1) { Says::Unsure } else { Says::Broken },
            words: format!("it ended by itself {how}: {log}"),
        });
    }
    Ok(found)
}

/// Starts every program that does not run, on these members, or on all when none is named.
pub async fn start_missing(scenario: &Scenario, cluster: &Cluster, on: &[u32]) -> Result<()> {
    let started = each(&cluster.members, |member| async move {
        if !on.is_empty() && !on.contains(&member.index) {
            return Ok(());
        }
        if let Some(path) = &scenario.drive {
            member.drive(path).await?;
        }
        let status = member.status().await?;
        for program in &scenario.programs {
            if !status.programs.iter().any(|now| now.name == program.name && now.running) {
                member.run(&program.name, &scenario.command(&program.argv, member.index)).await?;
            }
        }
        Ok(())
    });
    started.await.into_iter().collect()
}

/// How a check ended that said nothing. One that was killed mostly ran out of memory, and took the system's with it.
fn silent(timed_out: bool, code: i32, seconds: u64) -> String {
    match code {
        _ if timed_out => format!("the check had not ended after {seconds} s"),
        137 => "the check was killed, which mostly means that the machine had no memory left".to_owned(),
        code => format!("the check said nothing, and ended with {code}"),
    }
}

/// Ends the load, and asks every check. The cluster is of no more use afterwards.
pub async fn judge(scenario: &Scenario, cluster: &Cluster) -> Result<Verdict> {
    let gone = ended(scenario, cluster).await?;
    if gone.broken() {
        return Ok(gone);
    }
    let quiet = each(&cluster.members, |member| async move {
        for program in scenario.programs.iter().filter(|program| program.load) {
            member.signal(&program.name, 9).await?;
        }
        Ok(())
    });
    quiet.await.into_iter().collect::<Result<Vec<()>>>()?;
    let mut verdict = Verdict::default();
    for check in &scenario.checks {
        let asked = each(&cluster.members, |member| async move {
            if check.on.is_some_and(|on| on != member.index) {
                return Ok(None);
            }
            let argv = scenario.command(&check.argv, member.index);
            let answer = member.exec(&argv, Duration::from_secs(check.seconds)).await?;
            let says = match (answer.timed_out, answer.code) {
                (false, 0) => Says::Kept,
                (false, 1) => Says::Broken,
                _ => Says::Unsure,
            };
            let mut words = String::from_utf8_lossy(&answer.stdout).trim().to_owned();
            if words.is_empty() {
                words = String::from_utf8_lossy(&answer.stderr).trim().to_owned();
            }
            if words.is_empty() && says != Says::Kept {
                words = silent(answer.timed_out, answer.code, check.seconds);
            }
            Ok(Some(Finding { check: check.name.clone(), member: member.index, says, words }))
        });
        for finding in asked.await {
            verdict.0.extend(finding?);
        }
        if verdict.broken() {
            return Ok(verdict);
        }
    }
    // One that ended while the checks went on left them unsure at best. The load, which we ended, is never broken here.
    let gone = ended(scenario, cluster).await?.0.into_iter();
    verdict.0.extend(gone.filter(|one| one.says == Says::Broken));
    Ok(verdict)
}
