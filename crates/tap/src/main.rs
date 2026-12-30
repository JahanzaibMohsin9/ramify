//! `ramify-tap`: runs as root on the server that the machines are on.
use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use clap::Parser;
use futures_util::StreamExt;
use futures_util::future::{join_all, try_join_all};
use ramify_tap::cut::{Cut, Went};
use ramify_tap::journal::{Journal, Machine};
use ramify_tap::{fork, host};
use virtax::{Arrival, Client, Egress, Ended, Exec, Kind, Net, PointState, RemoveDisks, Typed, Written};

/// On all that a fork is made of: the fork.
const FORK: &str = "ramify.tap.fork";

#[derive(Parser)]
#[command(version, about = "Captures and forks a network of Virtax machines from outside")]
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
        /// Only for comparison: does not give the fork what was under way.
        #[arg(long)]
        forget_under_way: bool,
    },
    /// Removes a fork.
    Remove { fork: String },
}

#[tokio::main]
async fn main() -> Result<()> {
    let client = Client::from_env().await?;
    match Command::parse() {
        Command::Capture { machines, journal, apart, net, json, plain } => {
            capture(&client, &machines, &journal, &How { apart, net, json, plain }).await
        }
        Command::Fork { journal, outside, forget_under_way } => {
            let mut journal = Journal::read(&journal)?;
            if forget_under_way {
                journal.under_way.clear();
            }
            let name = format!("{:08x}", std::process::id() ^ value());
            println!("fork {name}");
            let Err(error) = fork_of(&client, &journal, &name, outside).await else { return Ok(()) };
            // Half a fork is none.
            Err(match remove(&client, &name).await {
                Ok(()) => error.context("the fork did not come up, and is removed again"),
                Err(also) => error.context(format!("fork {name} did not come up, and part of it is left: {also:#}")),
            })
        }
        Command::Remove { fork } => remove(&client, &fork).await,
    }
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

async fn capture(client: &Client, ids: &[String], path: &Path, how: &How) -> Result<()> {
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
        let address = machine.labels.get("ramify.tap.address").cloned().or(net.address.clone());
        machines.push(Machine {
            id: id.clone(),
            name: machine.name.clone(),
            point: String::new(),
            net: net.name.clone(),
            names: net.names.clone(),
            address: address.ok_or_else(|| anyhow!("machine {id} has no address"))?.parse()?,
            own_system: matches!(machine.shape.kind, Kind::Efi),
        });
    }
    let seats = machines.iter().map(|machine| host::seat(&machine.id, &machine.net)).collect::<Result<Vec<_>>>()?;
    let cut = if plain { None } else { Some(Cut::arm(&seats)?) };
    // Whatever lay in the queues before the programs came is read within this time.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let ends = cut.as_ref().map(Cut::ends);
    let points = join_all(ids.iter().zip(0..).map(|(id, at)| {
        let ends = ends.clone();
        async move {
            tokio::time::sleep(Duration::from_millis(at * apart)).await;
            let point = client.machine(id.as_str()).capture().name("ramify-tap").await;
            // One that is not captured would keep the others waiting for what it sends.
            if let (Err(_), Some(ends)) = (&point, &ends) {
                ends.store(true, Relaxed);
            }
            point.with_context(|| format!("capturing machine {id}"))
        }
    }));
    let within = Duration::from_millis(30_000 + apart * ids.len() as u64);
    let finish = cut.map(|cut| tokio::task::spawn_blocking(move || cut.finish(within)));
    let points = points.await;
    let taken: Vec<String> = points.iter().flatten().map(|point| point.id.to_string()).collect();
    let whole = async {
        let went = match finish {
            Some(finish) => finish.await?,
            None => Ok((Vec::new(), vec![Went::default(); ids.len()])),
        };
        // Why a capture failed says more than that the cut was not whole then.
        for point in points {
            point?;
        }
        let (under_way, went) = went?;
        for ((machine, point), went) in machines.iter_mut().zip(&taken).zip(&went) {
            machine.point.clone_from(point);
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
        for point in &taken {
            kept(client, point).await?;
        }
        Journal { gateway: host::gateway(&seats[0].tap)?, machines, under_way }.write(path)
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

/// Waits until Virtax has the whole point: the machine runs on long before that.
async fn kept(client: &Client, point: &str) -> Result<()> {
    let point = tokio::time::timeout(Duration::from_secs(120), client.point(point).ready()).await;
    match point.context("a point is not kept after two minutes")??.state {
        PointState::Failed { why } => bail!("a point could not be kept: {why}"),
        _ => Ok(()),
    }
}

async fn fork_of(client: &Client, journal: &Journal, name: &str, outside: bool) -> Result<()> {
    let begun = Instant::now();
    let had: Vec<Ipv4Addr> = journal.machines.iter().map(|machine| machine.address).collect();
    let mut paths = fork::Paths::load(name)?;
    paths.tell(&had, journal.gateway)?;
    let paths = Arc::new(Mutex::new(paths));
    let network = client.networks().create().name(format!("fork-{name}")).label(FORK, name).await?.id;
    let made = try_join_all(journal.machines.iter().map(|machine| {
        let network = &network;
        async move {
            let disk = client.point(machine.point.as_str()).boot_disk().await?;
            anyhow::Ok((machine, disk.id, network))
        }
    }))
    .await?;
    let until = Instant::now() + Duration::from_secs(60);
    let asked = try_join_all(made.into_iter().enumerate().map(|(at, (machine, disk, network))| {
        let (paths, called) = (Arc::clone(&paths), machine.net.clone());
        let mut net = Net::new(&machine.net, network);
        net.names.clone_from(&machine.names);
        if !outside {
            net = net.egress(Egress::Nothing);
        }
        async move {
            let made = client
                .machines()
                .create_from_point(machine.point.as_str(), &disk)
                .name(format!("{}-{name}", machine.name))
                .label(FORK, name)
                .label("ramify.tap.address", machine.address.to_string())
                .net(net)
                .await?;
            let is = made.shape.nets().find_map(|net| net.address.clone());
            let is: Ipv4Addr = is.ok_or_else(|| anyhow!("machine {} has no address", made.id))?.parse()?;
            let id = made.id.to_string();
            // At once, for it may speak at once.
            tokio::task::spawn_blocking(move || {
                let (tap, index) = fork::tap_of(&id, &called, until)?;
                paths.lock().map_err(|_| anyhow!("another machine's programs failed"))?.meet(at, &tap, index, is)?;
                anyhow::Ok((id, is, index))
            })
            .await?
        }
    }))
    .await?;
    let mut paths =
        Arc::into_inner(paths).and_then(|paths| paths.into_inner().ok()).context("the programs are in use")?;
    let taps: Vec<u32> = asked.iter().map(|(_, _, tap)| *tap).collect();
    let cards =
        journal.machines.iter().zip(&asked).map(|(machine, (_, is, _))| (!machine.own_system).then(|| fork::card(*is)));
    let waiting = paths.waiting(&taps, cards.collect())?;
    let mut under_way = vec![VecDeque::new(); taps.len()];
    for packet in &journal.under_way {
        under_way[packet.to as usize].push_back(packet.clone());
    }
    let given: Vec<usize> = under_way.iter().map(VecDeque::len).collect();
    let (says, ready) = std::sync::mpsc::channel();
    let paths = &paths;
    let serve = tokio::task::spawn_blocking(move || waiting.serve(&ready, under_way));
    let dressed = try_join_all(journal.machines.iter().zip(&asked).zip(0..).map(|((machine, (id, is, _)), at)| {
        let says = says.clone();
        async move {
            running(client, id).await?;
            if machine.own_system {
                paths.settles(at).await;
            } else {
                dress(client, id, machine.address, *is).await.with_context(|| format!("machine {id}"))?;
            }
            says.send(at)?;
            anyhow::Ok(begun.elapsed())
        }
    }))
    .await;
    drop(says);
    let waited = serve.await?;
    let dressed = dressed?;
    waited?;
    for (at, (id, _, _)) in asked.iter().enumerate() {
        println!(
            "{:<12} {:<15} {id} ready after {:.2} s, got {:>4} packets that were under way",
            journal.machines[at].name,
            had[at],
            dressed[at].as_secs_f64(),
            given[at]
        );
    }
    match paths.lost(taps.len())? {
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

/// Gives a machine that Virtax's init looks after its old address back, with a small program that stays there for ten seconds.
async fn dress(client: &Client, id: &str, had: Ipv4Addr, has: Ipv4Addr) -> Result<()> {
    let program = std::env::current_exe()?.with_file_name("ramify-dress");
    let program = std::fs::read(&program).with_context(|| format!("reading {}", program.display()))?;
    let machine = client.machine(id);
    let written = futures_util::stream::iter(program.chunks(32 << 10).map(<[u8]>::to_vec).collect::<Vec<_>>());
    let place = "/.ramify-dress";
    machine.fs().user("root").write(place, written, Some(0o700), None).await.context("writing the program")?;
    let exec = Exec::new([place, &had.to_string(), &has.to_string(), "10"]).user("root");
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

async fn remove(client: &Client, name: &str) -> Result<()> {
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
    fork::forget(name)
}
