use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use clap::{Parser, Subcommand};
use futures_util::future::join_all;
use ramify::cluster::{self, Cluster, GroupPoint, How, Spec, hex, remove_universe};
use ramify::journal::Journal;
use ramify::scenario::{ROOT, Scenario};
use ramify::{explore, faults, report, selftest, walkback};
use virtax::{Bytes, Client};

/// Fork a whole running cluster of Virtax machines, connections and all.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Do,
}

#[derive(Subcommand)]
enum Do {
    /// Make a cluster of machines from an image
    Up {
        image: String,
        #[arg(long, default_value_t = 3)]
        members: u32,
        #[arg(long, default_value_t = 1)]
        cpus: u32,
        /// Memory of each member, in MiB
        #[arg(long, default_value_t = 256)]
        memory: u64,
        #[arg(long, default_value = "ramify")]
        name: String,
        /// What each member runs in place of the image's own command
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Start a program on a member, as a part of the app: frozen, captured and forked with it
    Run {
        cluster: String,
        member: u32,
        name: String,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// Run a command on a member to its end, outside the app
    Exec {
        cluster: String,
        member: u32,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// Capture a whole cluster at one instant
    Point {
        cluster: String,
        #[arg(long, default_value = "point")]
        name: String,
    },
    /// Start a whole cluster from a group point
    Fork {
        point: String,
        #[arg(long, default_value = "fork")]
        name: String,
    },
    /// Fork many futures of a system, break something different in each, and check what it promises
    Explore {
        /// The scenario's TOML file
        scenario: PathBuf,
        #[arg(long, default_value_t = 40)]
        branches: u32,
        /// Branches at a time
        #[arg(long, default_value_t = 4)]
        width: usize,
        /// Steps of a branch, each with a group point at its end
        #[arg(long, default_value_t = 3)]
        steps: u32,
        #[arg(long, default_value_t = 1500)]
        step_ms: u64,
        /// The kinds of fault to draw from
        #[arg(long, value_delimiter = ',', value_parser = faults::KINDS, default_values = faults::KINDS)]
        faults: Vec<String>,
        /// Draws the same plans again. What the futures do with them still differs
        #[arg(long)]
        seed: Option<u64>,
        /// Points to branch from kept at most
        #[arg(long, default_value_t = 12)]
        keep: usize,
        /// Stop after so many findings, 0 for never
        #[arg(long, default_value_t = 1)]
        findings: u32,
        /// Where branches start
        #[arg(long, value_enum, default_value = "tree")]
        start: explore::Start,
        /// Where runs are written
        #[arg(long, default_value = "runs")]
        runs: PathBuf,
    },
    /// Find where on the path to a finding it became certain
    Walkback {
        scenario: PathBuf,
        /// The run's directory
        run: PathBuf,
        /// Futures of each point
        #[arg(long, default_value_t = 10)]
        tries: u32,
        #[arg(long, default_value_t = 4)]
        width: usize,
        #[arg(long, default_value_t = 1000)]
        settle_ms: u64,
        /// Take the step that did it again, up to so many times, with group points within it
        #[arg(long, default_value_t = 0)]
        zoom: u32,
    },
    /// Write a run as a page to look at
    Report { run: PathBuf },
    /// List clusters and group points
    Ls,
    /// Remove clusters and group points
    Rm {
        #[arg(required = true)]
        ids: Vec<String>,
    },
    /// Remove every fork and every group point, but for the points that scenarios start from
    Clean {
        /// Those too, the clusters that were not forked, and the images that were fetched
        #[arg(long)]
        all: bool,
    },
    /// Freeze a cluster and leave: its agents must let it go by themselves. For testing them
    #[command(hide = true)]
    Freeze { cluster: String },
    /// Remove what captures that were cut short left behind
    Prune,
    /// Show that group points are consistent here
    Selftest {
        #[arg(long, default_value_t = 3)]
        members: u32,
        #[arg(long, default_value_t = 5)]
        rounds: u32,
        /// Capture without the protocol instead, which must fail: "apart" does it member by member, "plain" with
        /// Virtax alone, all at the same moment
        #[arg(long, value_parser = ["apart", "plain"])]
        control: Option<String>,
    },
}

/// The one whose id begins so.
fn pick<T>(all: Vec<T>, id: impl Fn(&T) -> u64, begins: &str, what: &str) -> Result<T> {
    let mut found = all.into_iter().filter(|one| hex(id(one)).starts_with(begins));
    match (found.next(), found.next()) {
        (Some(one), None) => Ok(one),
        (Some(_), Some(_)) => Err(anyhow!("more than one {what} begins with {begins}")),
        (None, _) => Err(anyhow!("no {what} begins with {begins}")),
    }
}

async fn find_cluster(client: &Client, begins: &str) -> Result<Cluster> {
    pick(Cluster::list(client).await?, |cluster| cluster.universe, begins, "cluster")
}

async fn find_point(client: &Client, begins: &str) -> Result<GroupPoint> {
    pick(GroupPoint::list(client).await?, |point| point.id, begins, "group point")
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Do::Report { run } = &cli.command {
        println!("{}", report::write(run)?.display());
        return Ok(());
    }
    let client = Client::from_env().await?;
    match cli.command {
        Do::Up { image, members, cpus, memory, name, command } => {
            let spec = Spec { image, command, members, cpus, memory: Bytes::mib(memory), name };
            println!("{}", hex(Cluster::create(&client, &spec).await?.universe));
        }
        Do::Run { cluster: of, member, name, argv } => {
            let cluster = find_cluster(&client, &of).await?;
            let member = cluster.member(member).ok_or_else(|| anyhow!("no member {member}"))?;
            member.run(&name, &argv).await?;
        }
        Do::Exec { cluster: of, member, argv } => {
            use std::io::Write;
            let cluster = find_cluster(&client, &of).await?;
            let member = cluster.member(member).ok_or_else(|| anyhow!("no member {member}"))?;
            let answer = member.exec(&argv, Duration::from_secs(60)).await?;
            std::io::stdout().write_all(&answer.stdout)?;
            std::io::stderr().write_all(&answer.stderr)?;
            if answer.code != 0 {
                bail!("it ended with {}", answer.code);
            }
        }
        Do::Point { cluster: of, name } => {
            let (point, timing) = find_cluster(&client, &of).await?.capture(&name, How::Together).await?;
            point.kept().await?;
            eprintln!("the cluster stood still for {} ms", timing.held.as_millis());
            println!("{}", hex(point.id));
        }
        Do::Fork { point: of, name } => {
            let fork = find_point(&client, &of).await?.fork(&name).await?;
            fork.release().await?;
            println!("{}", hex(fork.universe));
        }
        Do::Explore { scenario, branches, width, steps, step_ms, faults, seed, keep, findings, start, runs } => {
            let scenario = Scenario::read(&scenario)?;
            let journal = Journal::create(&runs, &scenario.name)?;
            let seed = seed.unwrap_or_else(|| cluster::fresh_id() % 1_000_000);
            let options =
                explore::Options { start, branches, width, steps, step_ms, kinds: faults, seed, keep, findings };
            let (run, _) = explore::explore(&client, scenario, options, journal).await?;
            println!("the journal is in {}", run.display());
        }
        Do::Walkback { scenario, run, tries, width, settle_ms, zoom } => {
            let options = walkback::Options { tries, width, settle_ms, zoom };
            walkback::walk(&client, Scenario::read(&scenario)?, &run, options).await?;
        }
        Do::Report { .. } => {}
        Do::Ls => {
            for cluster in Cluster::list(&client).await? {
                let from =
                    cluster.parent.map_or("made new".to_owned(), |parent| format!("forked from {}", hex(parent)));
                println!("cluster {}  {} members  {from}", hex(cluster.universe), cluster.members.len());
            }
            for point in GroupPoint::list(&client).await? {
                let (id, of) = (hex(point.id), hex(point.of));
                println!("point   {id}  {} members  taken of {of}  {}", point.points.len(), point.name);
            }
        }
        Do::Rm { ids } => {
            for id in ids {
                if let Ok(point) = find_point(&client, &id).await {
                    point.remove().await?;
                } else {
                    remove_universe(&client, find_cluster(&client, &id).await?.universe).await?;
                }
            }
        }
        Do::Clean { all } => {
            GroupPoint::prune(&client).await?;
            let mut clusters = Cluster::list(&client).await?;
            clusters.retain(|cluster| all || cluster.parent.is_some());
            let mut points = GroupPoint::list(&client).await?;
            points.retain(|point| all || !point.name.contains(ROOT));
            // All at once: a fork may not stop before the points have given up their room in the pool.
            let (clusters_gone, points_gone) = tokio::join!(
                join_all(clusters.iter().map(Cluster::remove)),
                join_all(points.iter().map(GroupPoint::remove)),
            );
            clusters_gone.into_iter().chain(points_gone).collect::<Result<Vec<()>>>()?;
            if all {
                cluster::forget_images(&client).await?;
            }
            println!("{} clusters and {} group points removed", clusters.len(), points.len());
        }
        Do::Freeze { cluster: of } => {
            for member in &find_cluster(&client, &of).await?.members {
                member.freeze(Duration::from_secs(10)).await?;
            }
        }
        Do::Prune => println!("{} removed", GroupPoint::prune(&client).await?),
        Do::Selftest { members, rounds, control } => {
            let how = match control.as_deref() {
                None => How::Together,
                Some("apart") => How::Apart,
                Some(_) => How::Plain,
            };
            selftest::run(&client, &selftest::Options { members, rounds, how }).await?;
        }
    }
    Ok(())
}
