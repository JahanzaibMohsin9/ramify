use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use clap::{Parser, Subcommand};
use futures_util::future::join_all;
use ramify::cluster::{self, Cluster, GroupPoint, How, Spec, hex, remove_universe};
use ramify::faults::Step;
use ramify::journal::Journal;
use ramify::judge::{self, Finding};
use ramify::scenario::{ROOT, Scenario};
use ramify::{blame, explore, faults, locate, report, selftest, walkback, why};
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
        /// How long it may take
        #[arg(long, default_value_t = 60)]
        seconds: u64,
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
    /// Break something in a cluster by hand, as an exploration does. Takes one step as a run's journal has it, such as
    /// '{"lasts":1500,"at":0,"fault":{"kind":"kill","program":"etcd","member":3,"down":81}}'
    Strike { scenario: PathBuf, cluster: String, step: String },
    /// Did a cluster keep its promises? Ends the load in it and asks every check, as an exploration does at its end
    Check { scenario: PathBuf, cluster: String },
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
        /// The kinds of fault to draw from. There is also "move", which moves a machine to another server while it
        /// runs, and is not among them unless it is named
        #[arg(long, value_delimiter = ',', value_parser = faults::ALL, default_values = faults::KINDS)]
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
        /// The branch whose finding to walk back from [default: the first that was found]
        #[arg(long)]
        branch: Option<u32>,
    },
    /// Which fault did it? Takes a finding's future again many times, each with a random half of its faults
    Blame {
        scenario: PathBuf,
        /// The run's directory
        run: PathBuf,
        /// How many futures to compare the faults with; half as many again try those that matter alone
        #[arg(long, default_value_t = 64)]
        futures: u32,
        #[arg(long, default_value_t = 4)]
        width: usize,
        /// The point on the finding's path to start from [default: the first]
        #[arg(long)]
        from: Option<String>,
        /// The branch whose finding it is [default: the first that was found]
        #[arg(long)]
        branch: Option<u32>,
        #[arg(long, default_value_t = 1)]
        seed: u64,
    },
    /// Which messages did it? Takes the step that did it again, each time with what one member sends to another held back
    Why {
        scenario: PathBuf,
        /// The run's directory, after a walkback
        run: PathBuf,
        /// How often the step is taken again for each of the ways between two members
        #[arg(long, default_value_t = 24)]
        tries: u32,
        #[arg(long, default_value_t = 4)]
        width: usize,
        #[arg(long, default_value_t = 1000)]
        settle_ms: u64,
        /// How long before the fault and after it the messages are held back, in milliseconds
        #[arg(long, default_value_t = 150)]
        around: u64,
    },
    /// Which code did it? Takes the step that did it again at slightly other moments, counts which functions run in
    /// every member, and names those that tell the futures that broke from those that did not
    Where {
        scenario: PathBuf,
        /// The run's directory, after a walkback
        run: PathBuf,
        /// How often the step is taken again
        #[arg(long, default_value_t = 40)]
        tries: u32,
        #[arg(long, default_value_t = 4)]
        width: usize,
        /// By how much the fault comes earlier or later at most, in milliseconds
        #[arg(long, default_value_t = 300)]
        spread: u64,
        /// How long a future runs before the fault may come, in milliseconds
        #[arg(long, default_value_t = 500)]
        lead: u64,
        /// Functions that are called more often than this in a second are left alone: counting them slows the system
        #[arg(long, default_value_t = 100)]
        busy: u64,
        /// The program's file in the machines [default: what the scenario's tested programs start]
        #[arg(long)]
        program: Option<String>,
        /// How many functions to name at most
        #[arg(long, default_value_t = 25)]
        most: usize,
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
    /// Remove every fork and every group point, but for the points that scenarios start from. Whatever else uses this
    /// Virtax cluster through Ramify at the moment is cut off
    Clean {
        /// Those too, the clusters that were not forked, and the images that were fetched
        #[arg(long)]
        all: bool,
    },
    /// Freeze a cluster and leave: its agents must let it go by themselves. For testing them
    #[command(hide = true)]
    Freeze { cluster: String },
    /// Move the wall clock of one member. For testing that it stays moved
    #[command(hide = true)]
    ShiftClock {
        cluster: String,
        member: u32,
        #[arg(allow_hyphen_values = true)]
        by_ms: i64,
    },
    /// Remove what captures that were cut short left behind
    Prune,
    /// Move a member to another server while it runs
    Move { cluster: String, member: u32 },
    /// Show that group points are consistent here
    Selftest {
        #[arg(long, default_value_t = 3)]
        members: u32,
        #[arg(long, default_value_t = 5)]
        rounds: u32,
        /// Capture without the protocol instead, which must fail: "apart" does it member by member, "plain" with
        /// Virtax alone, all at the same moment. Two more use Virtax's pause, to compare with: "paused" pauses every
        /// machine, asks for every capture and resumes them, which fails now and then on a busy server;
        /// "paused-ready" resumes them only once every point is ready
        #[arg(long, value_parser = ["apart", "plain", "paused", "paused-ready"])]
        control: Option<String>,
        /// Move a member to another server while it runs, before each capture
        #[arg(long)]
        moves: bool,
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
        Do::Exec { cluster: of, member, seconds, argv } => {
            use std::io::Write;
            let cluster = find_cluster(&client, &of).await?;
            let member = cluster.member(member).ok_or_else(|| anyhow!("no member {member}"))?;
            let answer = member.exec(&argv, Duration::from_secs(seconds)).await?;
            std::io::stdout().write_all(&answer.stdout)?;
            std::io::stderr().write_all(&answer.stderr)?;
            if answer.code != 0 {
                bail!("it ended with {}", answer.code);
            }
        }
        Do::Point { cluster: of, name } => {
            let (point, timing) = find_cluster(&client, &of).await?.capture(&name, How::Together).await?;
            point.kept().await?;
            GroupPoint::find(&client, point.id).await?.verify().await?;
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
        Do::Walkback { scenario, run, tries, width, settle_ms, zoom, branch } => {
            let options = walkback::Options { tries, width, settle_ms, zoom, branch };
            walkback::walk(&client, Scenario::read(&scenario)?, &run, options).await?;
        }
        Do::Why { scenario, run, tries, width, settle_ms, around } => {
            let options = why::Options { tries, width, settle_ms, around };
            why::why(&client, Scenario::read(&scenario)?, &run, options).await?;
        }
        Do::Blame { scenario, run, futures, width, from, branch, seed } => {
            let options = blame::Options { futures, width, from, branch, seed };
            blame::blame(&client, Scenario::read(&scenario)?, &run, options).await?;
        }
        Do::Where { scenario, run, tries, width, spread, lead, busy, program, most } => {
            let options = locate::Options { tries, width, spread, lead, busy, program, most };
            locate::locate(&client, Scenario::read(&scenario)?, &run, options).await?;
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
        Do::Strike { scenario, cluster, step } => {
            let step: Step = serde_json::from_str(&step)?;
            step.run(&Scenario::read(&scenario)?, &find_cluster(&client, &cluster).await?).await?;
        }
        Do::Check { scenario, cluster } => {
            let (scenario, cluster) = (Scenario::read(&scenario)?, find_cluster(&client, &cluster).await?);
            // A point can be from while a fault held, with a program ended.
            judge::start_missing(&scenario, &cluster, &[]).await?;
            let verdict = judge::judge(&scenario, &cluster).await?;
            for Finding { check, member, says, words } in &verdict.0 {
                println!("{says:<6}  {check} (member {member}): {words}");
            }
            if verdict.broken() || verdict.unsure() {
                bail!("not every promise was seen to be kept");
            }
        }
        Do::ShiftClock { cluster: of, member, by_ms } => {
            let cluster = find_cluster(&client, &of).await?;
            let member = cluster.member(member).ok_or_else(|| anyhow!("no member {member}"))?;
            member.shift_clock(by_ms).await?;
        }
        Do::Move { cluster: of, member } => {
            let cluster = find_cluster(&client, &of).await?;
            let member = cluster.member(member).ok_or_else(|| anyhow!("no member {member}"))?;
            cluster.move_away(member).await?;
        }
        Do::Prune => println!("{} removed", GroupPoint::prune(&client).await?),
        Do::Selftest { members, rounds, control, moves } => {
            let how = match control.as_deref() {
                None => How::Together,
                Some("apart") => How::Apart,
                Some("paused") => How::Paused,
                Some("paused-ready") => How::PausedReady,
                Some(_) => How::Plain,
            };
            selftest::run(&client, &selftest::Options { members, rounds, how, moves }).await?;
        }
    }
    Ok(())
}
