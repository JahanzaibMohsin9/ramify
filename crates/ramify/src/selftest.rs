//! Shows that group points are consistent, on the Virtax cluster at hand.
//!
//! Every member streams records to every other over TCP connections that are never made again. The running cluster is
//! captured and forked, and in the fork every one of the same connections must carry on, with not one record lost,
//! repeated or changed. The controls capture the same cluster without Ramify's protocol, and must fail: a test that
//! cannot fail shows nothing. Virtax's own pause is another way to do it right, and is there to compare with.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use virtax::{Bytes, Client};

use crate::cluster::{Cluster, How, Spec, each, room};
use crate::member::Member;

/// The streaming app comes with the agent, so that the test needs no image of its own.
const MESH: &str = "/virtax/services/ramify/bin/ramify-mesh";

/// How long the streams of a fork have to carry on. TCP doubles its wait each time a packet is lost.
const PATIENT: Duration = Duration::from_secs(20);

/// What a member's streams stand at.
struct Report {
    broken: bool,
    last_gap_ms: u64,
    received: Vec<u64>,
}

async fn report(member: &Member) -> Result<Report> {
    let text = member.output(&[MESH, "report"], Duration::from_secs(5)).await?;
    let mut fields = text.split_whitespace().map(|field| field.parse::<u64>());
    let mut next = || fields.next().context("the report is cut short")?.context("the report is not numbers");
    let (broken, last_gap_ms) = (next()? != 0, next()?);
    let received = std::iter::from_fn(|| next().ok()).collect();
    Ok(Report { broken, last_gap_ms, received })
}

async fn reports(cluster: &Cluster) -> Result<Vec<Report>> {
    each(&cluster.members, report).await.into_iter().collect()
}

/// Whether every stream carries on for `during`: how many carried on, of how many, and the longest a member
/// last stood still.
async fn carries_on(cluster: &Cluster, during: Duration) -> Result<(usize, usize, u64)> {
    let before = reports(cluster).await?;
    tokio::time::sleep(during).await;
    let after = reports(cluster).await?;
    let (mut good, mut of, mut gap) = (0, 0, 0);
    for (before, after) in before.iter().zip(&after) {
        gap = gap.max(after.last_gap_ms);
        for (was, is) in before.received.iter().zip(&after.received) {
            of += 1;
            good += usize::from(is > was && !after.broken);
        }
    }
    Ok((good, of, gap))
}

/// How many members saw a record lost, repeated or changed, or a connection end.
async fn damaged(cluster: &Cluster) -> Result<usize> {
    Ok(reports(cluster).await?.iter().filter(|report| report.broken).count())
}

pub struct Options {
    pub members: u32,
    pub rounds: u32,
    pub how: How,
    /// Moves a member to another server while it runs, before each capture.
    pub moves: bool,
}

pub async fn run(client: &Client, options: &Options) -> Result<()> {
    let spec = Spec {
        image: "mirror.gcr.io/library/alpine:3.22".to_owned(),
        command: ["sleep", "infinity"].map(str::to_owned).to_vec(),
        members: options.members,
        cpus: 1,
        memory: Bytes::mib(256),
        name: "selftest".to_owned(),
    };
    let started = Instant::now();
    let cluster = Cluster::create(client, &spec).await?;
    println!("{} members in {:.1?}", options.members, started.elapsed());
    let done = rounds(client, &cluster, options).await;
    let removed = cluster.remove().await;
    let failed = done?;
    removed?;
    match (options.how, failed) {
        (How::Together, 0) => println!("PASS: every stream carried on in all {} forks", options.rounds),
        (How::Together, failed) => bail!("{failed} of {} forks broke", options.rounds),
        (How::Paused | How::PausedReady, failed) => {
            println!("PAUSED: {failed} of {} forks broke", options.rounds);
        }
        (_, 0) => bail!("the control passed: this test shows nothing"),
        (_, failed) => println!("CONTROL: {failed} of {} forks broke, as they should", options.rounds),
    }
    Ok(())
}

async fn rounds(client: &Client, cluster: &Cluster, options: &Options) -> Result<u32> {
    let members = options.members.to_string();
    let start = |member: &'_ Member| {
        let argv = [MESH, "run", &member.index.to_string(), &members].map(str::to_owned);
        let member = member.clone();
        async move { member.run("mesh", &argv).await }
    };
    each(&cluster.members, start).await.into_iter().collect::<Result<Vec<_>>>()?;
    let started = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if let Ok((good, of, _)) = carries_on(cluster, Duration::from_millis(300)).await
            && good == of
        {
            break;
        }
        if started.elapsed() > Duration::from_secs(20) {
            bail!("the streams never started");
        }
    }
    let mut failed = 0;
    for round in 1..=options.rounds {
        room(client).await?;
        if options.moves {
            let member = &cluster.members[(round - 1) as usize % cluster.members.len()];
            let started = Instant::now();
            cluster.move_away(member).await?;
            let took = started.elapsed();
            let (good, of, gap) = carries_on(cluster, Duration::from_secs(1)).await?;
            println!(
                "round {round:>2}: member {} moved to another server in {} ms, {good}/{of} streams carried on, gap {gap} ms",
                member.index,
                took.as_millis()
            );
            if good != of {
                bail!("a stream did not survive the move");
            }
        }
        let (point, timing) = cluster.capture(&format!("selftest-{round}"), options.how).await?;
        let forked = Instant::now();
        let fork = point.fork(&format!("selftest-fork-{round}")).await?;
        let checked = async {
            // With Virtax alone the agents froze nothing, so nothing is held.
            if matches!(options.how, How::Together | How::Apart) {
                fork.release().await?;
            }
            let took = forked.elapsed();
            let mut found = carries_on(&fork, Duration::from_secs(2)).await?;
            let mut damaged = damaged(&fork).await?;
            // A stream that only stands still may be waiting to send again. It is given ample time: slow is not broken.
            let started = Instant::now();
            while damaged == 0 && found.0 != found.1 && started.elapsed() < PATIENT {
                found = carries_on(&fork, Duration::from_secs(2)).await?;
                damaged = self::damaged(&fork).await?;
            }
            Ok::<_, anyhow::Error>((took, found, damaged))
        };
        let checked = checked.await;
        fork.remove().await?;
        point.remove().await?;
        let (took, (good, of, gap), damaged) = checked?;
        let original = carries_on(cluster, Duration::from_millis(300)).await?;
        let ms = |time: Duration| time.as_millis();
        println!(
            "round {round:>2}: {good:>2}/{of} streams carried on in the fork, {damaged} members saw damage, {}/{} in the original | packets never sent {}, \
             on the wire {}, repeated {} | held {} ms (froze {:.1}, accepted {}, taken {}, {} seen late), forked in {} ms, gap {gap} ms",
            original.0,
            original.1,
            timing.cut.impossible,
            timing.cut.on_the_wire,
            timing.cut.repeated,
            ms(timing.held),
            timing.froze.as_secs_f64() * 1e3,
            ms(timing.accepted),
            ms(timing.taken),
            timing.slow,
            ms(took),
        );
        if original.0 != original.1 {
            bail!("the original cluster did not survive being captured");
        }
        failed += u32::from(good != of);
    }
    Ok(failed)
}
