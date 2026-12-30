//! `ramify-tap`: runs as root on a server that the machines are on, and reaches the others from there.
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use clap::Parser;
use futures_util::StreamExt;
use futures_util::future::{join_all, try_join_all};
use ramify_tap::cut::{Sent, Went};
use ramify_tap::fork;
use ramify_tap::journal::{Journal, Machine};
use ramify_tap::part::{Ask, Member, Told};
use ramify_tap::wire::Packet;
use ramify_tap::workers::{self, Far, Workers};
use virtax::{Arrival, Client, Egress, Ended, Exec, Kind, Net, PointState, RemoveDisks, Typed, Written};

/// On all that a fork is made of: the fork.
const FORK: &str = "ramify.tap.fork";

/// How long a server may take for an answer.
const SOON: Duration = Duration::from_secs(20);

#[derive(Parser)]
#[command(version, about = "Captures and forks a network of Virtax machines from outside")]
struct Asked {
    /// Another server that has machines of the network, and the command that runs ramify-tap there, such as
    /// 'worker-1=ssh me@10.0.0.4 sudo ramify-tap'. Once for each; RAMIFY_TAP_WORKERS names them too, with ; between.
    #[arg(long = "worker", value_name = "NAME=COMMAND", global = true)]
    workers: Vec<Far>,
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Captures machines at one consistent cut while they run on.
    Capture {
        /// The machines' ids.
        #[arg(required = true, num_args = 2..)]
        machines: Vec<String>,
        /// Where what was under way is written.
        #[arg(long)]
        journal: PathBuf,
        /// Asks for each capture so many milliseconds after the one before. The cut is as consistent.
        #[arg(long, default_value_t = 0)]
        apart: u64,
        /// The net that joins them, as the machines call it; needed when they have more than one.
        #[arg(long)]
        net: Option<String>,
        /// Prints all numbers, for a program.
        #[arg(long)]
        json: bool,
        /// Only for comparison: captures them just so, without the cut.
        #[arg(long)]
        plain: bool,
    },
    /// Makes a fork of what was captured, under the same addresses.
    Fork {
        journal: PathBuf,
        /// Lets the fork reach outside, as the machines could. If not, it talks to nobody but itself: nothing in it
        /// knows that it is a fork.
        #[arg(long)]
        outside: bool,
        /// Runs each machine of the fork on another server than its original was on.
        #[arg(long)]
        elsewhere: bool,
        /// Only for comparison: does not give the fork what was under way.
        #[arg(long)]
        forget_under_way: bool,
    },
    /// Removes a fork.
    Remove { fork: String },
    /// Does this server's part for a ramify-tap on another one, which starts it.
    #[command(hide = true)]
    Part,
}

#[tokio::main]
async fn main() -> Result<()> {
    let Asked { workers: mut far, command } = Asked::parse();
    if matches!(command, Command::Part) {
        return tokio::task::block_in_place(workers::served);
    }
    let named = std::env::var("RAMIFY_TAP_WORKERS").unwrap_or_default();
    for one in named.split(';').filter(|one| !one.trim().is_empty()) {
        far.push(one.parse().context("reading RAMIFY_TAP_WORKERS")?);
    }
    let client = Client::from_env().await?;
    match command {
        Command::Capture { machines, journal, apart, net, json, plain } => {
            capture(&client, &far, &machines, &journal, &How { apart, net, json, plain }).await
        }
        Command::Fork { journal, outside, elsewhere, forget_under_way } => {
            let mut journal = Journal::read(&journal)?;
            if forget_under_way {
                journal.under_way.clear();
            }
            if elsewhere {
                let all = serving(&client).await?;
                for machine in &mut journal.machines {
                    let at = all.iter().position(|worker| *worker == machine.worker).unwrap_or_default();
                    machine.worker.clone_from(&all[(at + 1) % all.len()]);
                }
            }
            let name = format!("{:08x}", std::process::id() ^ value());
            println!("fork {name}");
            let mut workers = Workers::reach(journal.machines.iter().map(|machine| machine.worker.as_str()), &far)?;
            let Err(error) = fork_of(&client, &mut workers, &journal, &name, outside).await else { return Ok(()) };
            drop(workers);
            // Half a fork is none.
            Err(match remove(&client, &far, &name).await {
                Ok(()) => error.context("the fork did not come up, and is removed again"),
                Err(also) => error.context(format!("fork {name} did not come up, and part of it is left: {also:#}")),
            })
        }
        Command::Remove { fork } => remove(&client, &far, &fork).await,
        Command::Part => Ok(()),
    }
}

/// The servers that take machines, in the order of their names.
async fn serving(client: &Client) -> Result<Vec<String>> {
    use virtax::{Health, Member as NodeMember, Membership, Placement};
    let mut found: Vec<String> = client
        .nodes()
        .await?
        .members
        .into_iter()
        .filter_map(|node| match node {
            NodeMember::Worker(worker)
                if worker.membership == Membership::Serving
                    && worker.placement == Placement::Included
                    && worker.health == Health::Alive =>
            {
                Some(worker.name.to_string())
            }
            _ => None,
        })
        .collect();
    found.sort();
    if found.is_empty() {
        bail!("no server takes machines");
    }
    Ok(found)
}

fn value() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |now| now.subsec_nanos() ^ now.as_secs() as u32)
}

struct How {
    apart: u64,
    net: Option<String>,
    json: bool,
    plain: bool,
}

async fn capture(client: &Client, far: &[Far], ids: &[String], path: &Path, how: &How) -> Result<()> {
    let How { apart, plain, .. } = *how;
    let mut machines = Vec::new();
    for (at, id) in ids.iter().enumerate() {
        if ids[..at].contains(id) {
            bail!("machine {id} is named twice");
        }
        let machine = client.machine(id.as_str()).get().await?;
        let nets: Vec<&Net> =
            machine.shape.nets().filter(|net| how.net.as_ref().is_none_or(|name| *name == net.name)).collect();
        let [net] = nets[..] else {
            bail!("machine {id} has {} nets to choose from: name one with --net", nets.len());
        };
        // A machine of a fork is known by the address that the fork gave it back.
        let now: Ipv4Addr = net.address.as_ref().ok_or_else(|| anyhow!("machine {id} has no address"))?.parse()?;
        let address = machine.labels.get("ramify.tap.address").map(|address| address.parse()).transpose()?;
        machines.push(Machine {
            id: id.clone(),
            name: machine.name.clone(),
            point: String::new(),
            net: net.name.clone(),
            names: net.names.clone(),
            address: address.unwrap_or(now),
            address_now: now,
            own_system: matches!(machine.shape.kind, Kind::Efi),
            worker: machine.on.with_context(|| format!("machine {id} does not run"))?.to_string(),
        });
    }
    let mut workers = Workers::reach(machines.iter().map(|machine| machine.worker.as_str()), far)?;
    let ahead = if plain { None } else { Some(arm(&mut workers, &machines).await?) };
    // Whatever lay in the queues before the programs came is read within this time, and what was sent without a mark
    // has arrived.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let (fails, failed) = tokio::sync::watch::channel(false);
    let fails = &fails;
    let points = join_all(ids.iter().zip(0..).map(|(id, at)| {
        async move {
            tokio::time::sleep(Duration::from_millis(at * apart)).await;
            let point = client.machine(id.as_str()).capture().name("ramify-tap").await;
            // One that is not captured would keep the others waiting for what it sends.
            if point.is_err() {
                let _ = fails.send(true);
            }
            point.with_context(|| format!("capturing machine {id}"))
        }
    }));
    let within = Duration::from_millis(30_000 + apart * ids.len() as u64);
    let (points, went) = tokio::join!(points, async {
        match &ahead {
            Some(ahead) => finish(&mut workers, &machines, ahead, within, failed).await,
            None => Ok((Vec::new(), vec![Went::default(); machines.len()])),
        }
    });
    let taken: Vec<String> = points.iter().flatten().map(|point| point.id.to_string()).collect();
    let whole = async {
        // Why a capture failed says more than that the cut was not whole then.
        for point in points {
            point?;
        }
        let (under_way, went) = went?;
        for ((machine, point), went) in machines.iter_mut().zip(&taken).zip(&went) {
            machine.point.clone_from(point);
            if went.lost_on_its_way > 0 {
                eprintln!("{} segments for {} never came from another server", went.lost_on_its_way, machine.name);
            }
            if how.json {
                println!("{} {point} {}", machine.address, serde_json::to_string(went)?);
            } else {
                println!(
                    "{:<12} {:<15} captured {:>6.1} ms after the first, stood still {:>5.1} ms: {:>4} packets under way kept, {:>4} from the future held",
                    machine.name,
                    machine.address,
                    went.stopped_after_us as f64 / 1000.0,
                    went.stood_still_us as f64 / 1000.0,
                    went.under_way,
                    went.from_behind
                );
            }
        }
        // The programs stay as long: a machine is slow for a while after its capture, and they mind its queues.
        for point in &taken {
            kept(client, point).await?;
        }
        workers.ask_all(|_| Ask::Leave)?;
        let part = workers.on(&machines[0].worker)?;
        workers.ask(part, Ask::Gateway { id: machines[0].id.clone(), net: machines[0].net.clone() })?;
        let (_, Told::Gateway(gateway)) = workers.next(SOON).await? else { bail!("a server did not name the gateway") };
        Journal { gateway, machines, under_way }.write(path)
    }
    .await;
    if whole.is_err() {
        // A part of a cut is worth nothing.
        for point in &taken {
            if let Err(error) = client.point(point.as_str()).remove().await {
                eprintln!("point {point} is left: {error}");
            }
        }
    }
    whole
}

/// Puts the programs in place on all servers, and then lets the machines mark what they send to other servers. Gives
/// how far each server's clock is ahead of the first one's.
async fn arm(workers: &mut Workers, machines: &[Machine]) -> Result<Vec<i64>> {
    let ahead = workers.clocks().await?;
    let number = value();
    let on = machines.iter().map(|machine| workers.on(&machine.worker)).collect::<Result<Vec<_>>>()?;
    workers.ask_all(|part| Ask::Arm {
        number,
        members: machines
            .iter()
            .zip(&on)
            .map(|(machine, on)| Member {
                id: machine.id.clone(),
                net: machine.net.clone(),
                addresses: [machine.address, machine.address_now],
                here: *on == part,
            })
            .collect(),
    })?;
    workers.each(SOON, |told| matches!(told, Told::Armed).then_some(())).await?;
    if workers.count() > 1 {
        workers.ask_all(|_| Ask::Colours)?;
        workers.each(SOON, |told| matches!(told, Told::Colours).then_some(())).await?;
    }
    Ok(ahead)
}

/// Waits until every machine is captured and everything that was sent before has come, and gives what was under way.
/// When one cannot be captured, everything that waits goes on its way at once.
async fn finish(
    workers: &mut Workers,
    machines: &[Machine],
    ahead: &[i64],
    within: Duration,
    mut failed: tokio::sync::watch::Receiver<bool>,
) -> Result<(Vec<Packet>, Vec<Went>)> {
    let done = async {
        for _ in machines {
            let told = tokio::select! {
                told = workers.next(within) => told?,
                _ = failed.wait_for(|failed| *failed) => bail!("not every machine was captured"),
            };
            let (_, Told::Captured { .. }) = told else { bail!("not the word that was waited for: {told:?}") };
        }
        workers.ask_all(|_| Ask::Sent)?;
        let sent = |told| if let Told::Sent(sent) = told { Some(sent) } else { None };
        let sent: Vec<Sent> = workers.each(SOON, sent).await?.into_iter().flatten().collect();
        workers.ask_all(|_| Ask::Expects(sent.clone()))?;
        let kept = |told| if let Told::Kept { under_way, went } = told { Some((under_way, went)) } else { None };
        let mut parts = workers.each(SOON, kept).await?;
        let mut all = Vec::new();
        for (at, machine) in machines.iter().enumerate() {
            let on = workers.on(&machine.worker)?;
            let mut went = std::mem::take(parts[on].1.get_mut(at).context("a server knows less machines")?);
            went.stopped_at = went.stopped_at.saturating_add_signed(-ahead[on]);
            all.push(went);
        }
        let first = all.iter().map(|went| went.stopped_at).min().unwrap_or_default();
        for went in &mut all {
            went.stopped_after_us = (went.stopped_at - first) / 1000;
        }
        Ok((parts.into_iter().flat_map(|(under_way, _)| under_way).collect(), all))
    }
    .await;
    if done.is_err() {
        let _ = workers.ask_all(|_| Ask::Leave);
    }
    done
}

/// Waits until Virtax has the whole point: the machine runs on long before that.
async fn kept(client: &Client, point: &str) -> Result<()> {
    let point = tokio::time::timeout(Duration::from_secs(120), client.point(point).ready()).await;
    match point.context("a point is not kept after two minutes")??.state {
        PointState::Failed { why } => bail!("a point could not be kept: {why}"),
        _ => Ok(()),
    }
}

async fn fork_of(client: &Client, workers: &mut Workers, journal: &Journal, name: &str, outside: bool) -> Result<()> {
    let begun = Instant::now();
    let had: Vec<Ipv4Addr> = journal.machines.iter().map(|machine| machine.address).collect();
    workers.ask_all(|_| Ask::Load { name: name.to_owned(), had: had.clone(), gateway: journal.gateway })?;
    workers.each(SOON, |told| matches!(told, Told::Loaded).then_some(())).await?;
    let network = client.networks().create().name(format!("fork-{name}")).label(FORK, name).await?.id;
    let made = try_join_all(journal.machines.iter().map(|machine| async move {
        let disk = client.point(machine.point.as_str()).boot_disk().await?;
        anyhow::Ok((machine, disk.id))
    }))
    .await?;
    let made = try_join_all(made.into_iter().enumerate().map(|(at, (machine, disk))| {
        let mut net = Net::new(&machine.net, &network);
        net.names.clone_from(&machine.names);
        if !outside {
            net = net.egress(Egress::Nothing);
        }
        let workers = &*workers;
        async move {
            let made = client
                .machines()
                .create_from_point(machine.point.as_str(), &disk)
                .name(format!("{}-{name}", machine.name))
                .label(FORK, name)
                .label("ramify.tap.address", machine.address.to_string())
                .on(machine.worker.as_str())
                .net(net)
                .await?;
            let is = made.shape.nets().find_map(|net| net.address.clone());
            let is: Ipv4Addr = is.ok_or_else(|| anyhow!("machine {} has no address", made.id))?.parse()?;
            let id = made.id.to_string();
            // At once, for it may speak at once.
            workers.ask_all(|_| Ask::Meet { at, id: id.clone(), net: machine.net.clone(), is })?;
            anyhow::Ok((id, is))
        }
    }))
    .await?;
    let on = journal.machines.iter().map(|machine| workers.on(&machine.worker)).collect::<Result<Vec<_>>>()?;
    let mut under_way = vec![Vec::new(); made.len()];
    for packet in &journal.under_way {
        under_way[packet.to as usize].push(packet.clone());
    }
    let given: Vec<usize> = under_way.iter().map(Vec::len).collect();
    let (mut opened, mut met) = (vec![None; made.len()], 0);
    let mut dressed: futures_util::stream::FuturesUnordered<_> = journal
        .machines
        .iter()
        .zip(&made)
        .enumerate()
        .map(|(at, (machine, (id, is)))| async move {
            running(client, id).await?;
            if !machine.own_system {
                dress(client, id, machine.address, *is).await.with_context(|| format!("machine {id}"))?;
            }
            anyhow::Ok(at)
        })
        .collect();
    while met < made.len() || opened.iter().any(Option::is_none) {
        let ready = tokio::select! {
            Some(at) = dressed.next() => {
                let at = at?;
                if journal.machines[at].own_system {
                    workers.ask(on[at], Ask::Settle { at })?;
                    continue;
                }
                at
            }
            told = workers.next(Duration::from_secs(60)) => match told?.1 {
                Told::Met { at } => {
                    met += 1;
                    for part in (0..workers.count()).filter(|part| *part != on[at]) {
                        workers.ask(part, Ask::Elsewhere { at })?;
                    }
                    continue;
                }
                Told::Pass(packet) => {
                    let to = *on.get(packet.to as usize).context("a packet for a machine that is not there")?;
                    workers.ask(to, Ask::Pass(packet))?;
                    continue;
                }
                Told::Open { at } => {
                    opened[at] = Some(begun.elapsed());
                    continue;
                }
                Told::Settled { at } => at,
                other => bail!("not the word that was waited for: {other:?}"),
            },
        };
        let card = (!journal.machines[ready].own_system).then(|| fork::card(made[ready].1));
        workers.ask(on[ready], Ask::Ready { at: ready, card, under_way: std::mem::take(&mut under_way[ready]) })?;
    }
    drop(dressed);
    workers.ask_all(|_| Ask::Up)?;
    let lost = |told| if let Told::Up { lost } = told { Some(lost) } else { None };
    let lost: u32 = workers.each(SOON, lost).await?.into_iter().sum();
    for (at, (id, _)) in made.iter().enumerate() {
        println!(
            "{:<12} {:<15} {id} ready after {:.2} s, got {:>4} packets that were under way{}",
            journal.machines[at].name,
            had[at],
            opened[at].unwrap_or_default().as_secs_f64(),
            given[at],
            if workers.count() > 1 { format!(", on {}", journal.machines[at].worker) } else { String::new() }
        );
    }
    match lost {
        0 => Ok(()),
        lost => bail!("{lost} packets found no room while the fork came up"),
    }
}

async fn running(client: &Client, id: &str) -> Result<()> {
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        let machine = client.machine(id).get().await?;
        if machine.phase.to_string() == "running" {
            return Ok(());
        }
        if Instant::now() > until {
            bail!("machine {id} is {} after a minute", machine.phase);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Gives a machine that Virtax's init looks after its old address back, with a small program that is gone after.
async fn dress(client: &Client, id: &str, had: Ipv4Addr, has: Ipv4Addr) -> Result<()> {
    let program = std::env::current_exe()?.with_file_name("ramify-dress");
    let program = std::fs::read(&program).with_context(|| format!("reading {}", program.display()))?;
    let machine = client.machine(id);
    let written = futures_util::stream::iter(program.chunks(32 << 10).map(<[u8]>::to_vec).collect::<Vec<_>>());
    let place = "/.ramify-dress";
    machine.fs().user("root").write(place, written, Some(0o700), None).await.context("writing the program")?;
    let exec = Exec::new([place, &had.to_string(), &has.to_string()]).user("root");
    let said = machine.exec(exec, futures_util::stream::iter([Typed::End])).await?;
    let done = ended(said).await;
    machine.fs().user("root").remove(place, false).await.context("removing the program")?;
    done
}

/// Waits for a command to end, and for it to end well.
async fn ended(mut said: impl futures_util::Stream<Item = Result<Written, virtax::Error>> + Unpin) -> Result<()> {
    let mut errors = String::new();
    while let Some(written) = said.next().await {
        match written? {
            Written::Errors(bytes) | Written::Output(bytes) => errors += &String::from_utf8_lossy(&bytes),
            Written::Exited(Ended::Code(0)) => return Ok(()),
            Written::Exited(ended) => bail!("giving it its old address ended with {ended:?}: {errors}"),
            _ => {}
        }
    }
    bail!("giving it its old address ended without a word: {errors}")
}

async fn remove(client: &Client, far: &[Far], name: &str) -> Result<()> {
    let machines = client.machines().list().label(FORK, name).await?;
    try_join_all(machines.iter().map(|machine| async {
        let machine = client.machine(&machine.id);
        match machine.stop().force().wait().await? {
            Arrival::Arrived(_) => {}
            other => bail!("a machine did not stop: {other:?}"),
        }
        machine.remove().disks(RemoveDisks::All).await?;
        Ok(())
    }))
    .await?;
    for network in client.networks().list().label(FORK, name).await? {
        client.network(&network.id).remove().await?;
    }
    let here = |worker: &String| !far.iter().any(|far| far.worker == *worker);
    if serving(client).await?.iter().any(here) {
        fork::forget(name)?;
    }
    if !far.is_empty() {
        let mut workers = Workers::reach(far.iter().map(|far| far.worker.as_str()), far)?;
        workers.ask_all(|_| Ask::Forget { name: name.to_owned() })?;
        workers.each(SOON, |told| matches!(told, Told::Forgotten).then_some(())).await?;
    }
    Ok(())
}
