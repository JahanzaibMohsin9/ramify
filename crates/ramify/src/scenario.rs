//! What is tested: a cluster, its programs, and what must always be true of it. Read from a TOML file.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use ramify_wire::overlay_address;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use virtax::{Bytes, Client};

use crate::cluster::{Cluster, GroupPoint, How, Spec, each};
use crate::judge;
use crate::member::Member;

/// What the name of a scenario's first group point has in it.
pub const ROOT: &str = "-root-";

const READY_WITHIN: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    pub name: String,
    pub image: String,
    pub members: u32,
    #[serde(default = "one")]
    pub cpus: u32,
    #[serde(default = "memory")]
    pub memory_mib: u64,
    /// Files put into every member: the path there, and the path here, from the scenario's own directory.
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    /// A directory that lies on a drive of its own in every member. When the power goes, that drive may lose, in any
    /// combination, what was written since its last flush, as real ones do. Without it, a power cut loses only what the
    /// kernel had not written.
    pub drive: Option<String>,
    pub programs: Vec<Program>,
    pub checks: Vec<Check>,
    /// A command that ends with 0 on a member once the cluster is of use to it. Asked over and over before the warm-up.
    #[serde(default)]
    pub ready: Vec<String>,
    /// How long the programs run on, once ready, before the first group point.
    #[serde(default = "warm_up")]
    pub warm_up_ms: u64,
    /// Names the scenario and the content of every file of it.
    #[serde(skip)]
    pub digest: String,
    #[serde(skip)]
    contents: BTreeMap<String, Vec<u8>>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Program {
    pub name: String,
    pub argv: Vec<String>,
    /// The work given to the cluster: ended before the checks, and never a fault's target.
    #[serde(default)]
    pub load: bool,
}

/// A command that says whether a promise was kept: 0 for yes, 1 for no, anything else for "cannot tell".
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Check {
    pub name: String,
    pub argv: Vec<String>,
    /// The member it runs on; on every one when not given.
    pub on: Option<u32>,
    /// How long it may take. After that, nobody can tell.
    #[serde(default = "check_seconds")]
    pub seconds: u64,
}

fn check_seconds() -> u64 {
    40
}
fn one() -> u32 {
    1
}
fn memory() -> u64 {
    512
}
fn warm_up() -> u64 {
    3000
}

impl Scenario {
    pub fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut scenario: Self = toml::from_str(&text).with_context(|| format!("in {}", path.display()))?;
        if scenario.programs.iter().all(|program| program.load) {
            bail!("{} has no program to test", path.display());
        }
        let mut digest = Sha256::new();
        digest.update(&text);
        for (to, from) in &scenario.files {
            let from = path.parent().unwrap_or(Path::new(".")).join(from);
            let bytes = std::fs::read(&from).with_context(|| format!("reading {}", from.display()))?;
            digest.update(&bytes);
            scenario.contents.insert(to.clone(), bytes);
        }
        scenario.digest = digest.finalize().iter().take(6).map(|byte| format!("{byte:02x}")).collect();
        Ok(scenario)
    }

    pub fn targets(&self) -> impl Iterator<Item = &Program> {
        self.programs.iter().filter(|program| !program.load)
    }

    #[must_use]
    pub fn program(&self, name: &str) -> Option<&Program> {
        self.programs.iter().find(|program| program.name == name)
    }

    /// A command as it is for one member. `{index}` and `{ip}` are the member's own; `{each:...}` is written once for
    /// every member, with commas between.
    #[must_use]
    pub fn command(&self, argv: &[String], index: u32) -> Vec<String> {
        argv.iter().map(|arg| fill(arg, index, self.members)).collect()
    }

    /// The group point every exploration of this scenario starts from: the one there is, or a new one.
    pub async fn root(&self, client: &Client) -> Result<GroupPoint> {
        let name = format!("{}{ROOT}{}", self.name, self.digest);
        if let Some(root) = GroupPoint::list(client).await?.into_iter().find(|point| point.name == name) {
            return Ok(root);
        }
        let cluster = self.boot(client).await?;
        let root = self.first(&cluster, &name).await;
        cluster.remove().await?;
        root
    }

    /// A new cluster of this scenario, booted from nothing and warmed up.
    pub async fn boot(&self, client: &Client) -> Result<Cluster> {
        let spec = Spec {
            image: self.image.clone(),
            command: ["sleep", "infinity"].map(str::to_owned).to_vec(),
            members: self.members,
            cpus: self.cpus,
            memory: Bytes::mib(self.memory_mib),
            name: self.name.clone(),
        };
        let cluster = Cluster::create(client, &spec).await?;
        if let Err(error) = self.warm(&cluster).await {
            cluster.remove().await?;
            return Err(error);
        }
        Ok(cluster)
    }

    async fn warm(&self, cluster: &Cluster) -> Result<()> {
        if let Some(path) = &self.drive {
            each(&cluster.members, |member| member.drive(path)).await.into_iter().collect::<Result<Vec<_>>>()?;
        }
        for (path, bytes) in &self.contents {
            each(&cluster.members, |member| member.put(path, bytes)).await.into_iter().collect::<Result<Vec<_>>>()?;
        }
        judge::start_missing(self, cluster, &[]).await?;
        let ready = each(&cluster.members, |member| self.wait_ready(member)).await;
        ready.into_iter().collect::<Result<Vec<()>>>()?;
        tokio::time::sleep(Duration::from_millis(self.warm_up_ms)).await;
        Ok(())
    }

    async fn wait_ready(&self, member: &Member) -> Result<()> {
        if self.ready.is_empty() {
            return Ok(());
        }
        let started = Instant::now();
        loop {
            let answer = member.exec(&self.command(&self.ready, member.index), READY_WITHIN).await?;
            if !answer.timed_out && answer.code == 0 {
                return Ok(());
            }
            let gone = judge::Verdict(judge::ended_on(self, member).await?);
            if gone.broken() {
                bail!("the scenario did not start: {gone}");
            }
            if started.elapsed() > READY_WITHIN {
                let says = String::from_utf8_lossy(&answer.stdout).trim().to_owned();
                bail!("member {} was not ready within {READY_WITHIN:?}: {says}", member.index);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn first(&self, cluster: &Cluster, name: &str) -> Result<GroupPoint> {
        // A root that is broken already would make every branch a finding.
        let (point, _) = cluster.capture(name, How::Together).await?;
        let verdict = judge::judge(self, cluster).await?;
        if verdict.broken() || verdict.unsure() {
            point.remove().await?;
            bail!("the scenario is not well after {} ms without any fault: {verdict}", self.warm_up_ms);
        }
        point.kept().await?;
        Ok(point)
    }
}

fn fill(arg: &str, index: u32, members: u32) -> String {
    let own = |text: &str, index: u32| {
        text.replace("{index}", &index.to_string()).replace("{ip}", &overlay_address(index).to_string())
    };
    let (mut out, mut rest) = (String::new(), arg);
    while let Some(at) = rest.find("{each:") {
        out.push_str(&own(&rest[..at], index));
        let inside = &rest[at + "{each:".len()..];
        // The end is the brace that closes no {index} or {ip} within.
        let mut depth = 0;
        let end = inside.char_indices().find(|&(_, letter)| match letter {
            '{' => {
                depth += 1;
                false
            }
            '}' if depth == 0 => true,
            '}' => {
                depth -= 1;
                false
            }
            _ => false,
        });
        let Some((end, _)) = end else { break };
        let every: Vec<String> = (1..=members).map(|member| own(&inside[..end], member)).collect();
        out.push_str(&every.join(","));
        rest = &inside[end + 1..];
    }
    out.push_str(&own(rest, index));
    out
}

#[cfg(test)]
mod tests {
    use super::{Scenario, fill};

    #[test]
    fn every_scenario_here_can_be_read() {
        let mut names = std::collections::BTreeSet::new();
        for file in glob("../../targets") {
            // Not `Scenario::read`: the programs that a scenario puts in its machines are built apart.
            let scenario: Scenario =
                toml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap_or_else(|e| panic!("{file:?}: {e}"));
            assert!(scenario.targets().next().is_some(), "{file:?} has nothing to test");
            assert!(!scenario.checks.is_empty(), "{file:?} promises nothing");
            assert!(names.insert(scenario.name.clone()), "{file:?} has the name of another: {}", scenario.name);
        }
        assert!(names.len() >= 9, "only {names:?}");
    }

    fn glob(targets: &str) -> Vec<std::path::PathBuf> {
        let folders = std::fs::read_dir(targets).unwrap().map(|entry| entry.unwrap().path());
        let files = folders.filter(|path| path.is_dir()).flat_map(|folder| std::fs::read_dir(folder).unwrap());
        files.map(|entry| entry.unwrap().path()).filter(|path| path.extension().is_some_and(|e| e == "toml")).collect()
    }

    #[test]
    fn a_command_is_filled_in_for_its_member() {
        assert_eq!(fill("http://{ip}:1/{index}", 2, 3), "http://10.200.0.2:1/2");
        assert_eq!(fill("{each:m{index}=http://{ip}:2}", 1, 2), "m1=http://10.200.0.1:2,m2=http://10.200.0.2:2");
        assert_eq!(fill("a{index},{each:{index}},{index}", 3, 2), "a3,1,2,3");
        assert_eq!(fill("no {braces} of ours", 1, 1), "no {braces} of ours");
        assert_eq!(fill("{each:never closed", 1, 1), "{each:never closed");
    }
}
