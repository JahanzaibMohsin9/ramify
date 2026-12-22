//! ctlcheck runs a Virtax control node, gives a cluster of them work, and says afterwards whether they kept their
//! promises.
//!
//!   ctlcheck node INDEX ADDRESSES           become a control node: writes its configuration and runs virtax-control
//!   ctlcheck load INDEX ADDRESS WRITERS     make, change and remove networks through one node until ended
//!   ctlcheck compact PAUSE_MS               have this member's node snapshot its state and purge its log, over and over
//!   ctlcheck same ADDRESSES                 do all nodes hold the same?
//!   ctlcheck kept ADDRESS                   is everything the node acknowledged to this member's load still so?
//!   ctlcheck follows ADDRESSES [SECONDS]    does every node that is up come to a new change?
//!   ctlcheck leader ADDRESS                 which member leads?
//!   ctlcheck said                           has the node itself said that its state is not what it should be?
//!
//! It exits with 0 when the promise was kept, 1 when it was broken, and 2 when it could not tell.

mod note;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::File;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio_stream::StreamExt;
use tonic::Request;
use tonic::transport::{Channel, Endpoint};
use virtax::{Api, ApiKey, Client};
use virtax_client::api::network::ListRequest;
use virtax_client::api::network::network_client::NetworkClient;
use virtax_client::api::proof::METADATA;
use virtax_machine::proto::Network;

use note::{Journal, Known, Word};

const CONTROL: &str = "/opt/virtax-control";
const CONFIG: &str = "/etc/virtax-control.toml";
const KEY: &str = "/data/check-key";
const NOTE: &str = "/data/check-note";
const LOG: &str = "/var/log/ramify/control.log";
/// How long the nodes may take to settle before a check gives up.
const PATIENT: Duration = Duration::from_secs(25);
/// A node that comes back after a power cut takes up to 8 s here, on a busy host.
const FOLLOWS_WITHIN: Duration = Duration::from_secs(30);
const ANSWERED_WITHIN: Duration = Duration::from_secs(3);
/// Between two changes of a writer, so that many clusters share a host without starving each other.
const PAUSE: Duration = Duration::from_millis(20);
/// How many networks a writer keeps at a time.
const HELD: usize = 12;
/// The label the load changes.
const VALUE: &str = "value";

enum Answer {
    Kept(String),
    Broken(String),
    Unsure(String),
}

fn configuration(index: usize, addresses: &[&str]) -> Result<String> {
    let own = addresses.get(index.wrapping_sub(1)).context("there is no such member")?;
    let mut controls = String::new();
    for (at, address) in addresses.iter().enumerate() {
        write!(controls, "{{ name = \"ctl-{}\", at = \"{address}\" }}, ", at + 1)?;
    }
    Ok(format!(
        "[common]\ncontrols = [{controls}]\nkek = \"kek\"\nnode_key = \"node-key\"\n\n[own]\nname = \"ctl-{index}\"\n\
         at = \"{own}\"\nlisten = \"{own}\"\nkeep = \"/data/control\"\n"
    ))
}

/// Asks the running cluster for a key of its operator, and keeps it.
fn key() -> Result<String> {
    if let Ok(key) = std::fs::read_to_string(KEY)
        && !key.is_empty()
    {
        return Ok(key);
    }
    let made = Command::new(CONTROL).args(["--config", CONFIG, "key", "--name", "check"]).output()?;
    if !made.status.success() {
        bail!("no key yet: {}", String::from_utf8_lossy(&made.stderr).trim());
    }
    let key = String::from_utf8(made.stdout)?.trim().to_owned();
    std::fs::write(format!("{KEY}.new"), &key)?;
    // A power cut must not take it away again.
    File::open(format!("{KEY}.new"))?.sync_all()?;
    std::fs::rename(format!("{KEY}.new"), KEY)?;
    File::open("/data")?.sync_all()?;
    Ok(key)
}

/// As [`key`], asking again while no node leads.
async fn key_until(until: Instant) -> Result<String> {
    loop {
        match key() {
            Err(error) if Instant::now() > until => return Err(error),
            Err(_) => tokio::time::sleep(Duration::from_millis(300)).await,
            key => return key,
        }
    }
}

async fn connect(address: &str, key: &str) -> Result<Client> {
    let api: Api = address.parse()?;
    Ok(Client::connect(&api, key.parse::<ApiKey>()?).await?)
}

/// One node, asked directly. Virtax's own client starts with the node it is given, but soon finds the leader and asks
/// that one from then on, so it cannot tell what a certain node holds.
struct Node {
    address: String,
    client: NetworkClient<Channel>,
    key: String,
}

type Held = BTreeMap<String, Network>;

impl Node {
    fn new(address: &str, key: &str) -> Result<Self> {
        let channel =
            Endpoint::from_shared(format!("http://{address}:7400"))?.connect_timeout(ANSWERED_WITHIN).connect_lazy();
        Ok(Self { address: address.to_owned(), client: NetworkClient::new(channel), key: key.to_owned() })
    }

    /// The networks this node holds, by id. A follower may be behind the leader, and says so nowhere.
    async fn held(&self) -> Result<Held> {
        let mut request = Request::new(ListRequest::default());
        request.metadata_mut().insert(METADATA, format!("Bearer {}", self.key).parse()?);
        let answer = tokio::time::timeout(ANSWERED_WITHIN, self.client.clone().list(request)).await??;
        Ok(answer.into_inner().networks.into_iter().map(|one| (one.id.clone(), one)).collect())
    }

    /// What this node holds once it has come to `mark`: then it has applied every change agreed before the mark was.
    async fn held_at(&self, mark: &str, until: Instant) -> Result<Held> {
        loop {
            let why = match self.held().await {
                Ok(held) if held.contains_key(mark) => return Ok(held),
                Ok(_) => "it has not come to the mark".to_owned(),
                Err(error) => format!("{error:#}"),
            };
            if Instant::now() > until {
                bail!("{}: {why}", self.address);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// Makes a network, and returns its id: a mark in the order of all changes.
async fn mark(client: &Client, until: Instant) -> Result<String> {
    loop {
        let made = client.networks().create().name("mark").into_future();
        let why = match tokio::time::timeout(ANSWERED_WITHIN, made).await {
            Ok(Ok(mark)) => return Ok(mark.id.to_string()),
            Ok(Err(error)) => format!("a mark could not be made: {error}"),
            Err(_) => "a mark was not answered".to_owned(),
        };
        if Instant::now() > until {
            bail!(why);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// One writer. It asks for one change at a time, and never touches a network again whose last change went unanswered:
/// that change may still come, much later, and the cluster is right to let it.
async fn write(client: Client, journal: Arc<Journal>, own: String) {
    let mut mine: Vec<(String, u64)> = Vec::new();
    for count in 0..u64::MAX {
        tokio::time::sleep(PAUSE).await;
        if mine.len() < HELD {
            let name = format!("{own}-{count}");
            let made = client.networks().create().name(&name).label(VALUE, "0").into_future();
            if let Ok(Ok(network)) = tokio::time::timeout(ANSWERED_WITHIN, made).await {
                let id = network.id.to_string();
                journal.note(Word::Made(id.clone()));
                mine.push((id, 0));
            }
            continue;
        }
        let at = fastrand::usize(..mine.len());
        let (id, value) = mine.swap_remove(at);
        let network = client.network(id.as_str());
        // What is about to be asked is on the disk before it is asked, or a power cut could make the note claim that
        // something is there which this load itself removed.
        if fastrand::u8(..4) == 0 {
            journal.noted(Word::Removing(id.clone())).await;
            if let Ok(Ok(_)) = tokio::time::timeout(ANSWERED_WITHIN, network.remove()).await {
                journal.note(Word::Removed(id));
            }
        } else {
            let value = value + 1;
            journal.noted(Word::Setting(id.clone(), value)).await;
            let set = network.update().label(VALUE, value.to_string()).into_future();
            if let Ok(Ok(_)) = tokio::time::timeout(ANSWERED_WITHIN, set).await {
                journal.note(Word::Set(id.clone(), value));
                mine.push((id, value));
            }
        }
    }
}

async fn load(index: &str, address: &str, writers: usize) -> Result<Answer> {
    let key = loop {
        match key() {
            Ok(key) => break key,
            Err(error) => eprintln!("{error:#}"),
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    };
    let journal = Arc::new(Journal::open(NOTE)?);
    let life = fastrand::u32(..);
    let mut running = tokio::task::JoinSet::new();
    for writer in 0..writers {
        let client = connect(address, &key).await?;
        running.spawn(write(client, Arc::clone(&journal), format!("m{index}-{life:08x}-{writer}")));
    }
    running.join_next().await;
    bail!("a writer ended")
}

fn compact(pause: Duration) -> ! {
    loop {
        std::thread::sleep(pause);
        // It fails while the node is down, which is no concern of this program.
        let _ = Command::new(CONTROL).args(["--config", CONFIG, "compact"]).output();
    }
}

/// Agreement. A mark is made, and when a node has come to it, all must hold the same. A change left over from the load
/// may still land between two readings, so nodes that differ are marked and read again a few times: what differs for good
/// does so every time.
async fn same(addresses: &[&str]) -> Result<Answer> {
    let until = Instant::now() + PATIENT;
    let key = key_until(until).await?;
    let nodes = addresses.iter().map(|address| Node::new(address, &key)).collect::<Result<Vec<_>>>()?;
    let client = connect(addresses.first().context("no address is given")?, &key).await?;
    let mut last = String::new();
    for _ in 0..5 {
        let mark = mark(&client, until).await?;
        let mut all = Vec::new();
        for node in &nodes {
            all.push(node.held_at(&mark, until).await?);
        }
        let Some(other) = (1..all.len()).find(|&at| all[at] != all[0]) else {
            return Ok(Answer::Kept(format!("all nodes hold the same {} networks", all[0].len())));
        };
        let (one, two) = (&all[0], &all[other]);
        let ids: BTreeSet<&String> = one.keys().chain(two.keys()).filter(|id| one.get(*id) != two.get(*id)).collect();
        let first = ids.first().map(|id| {
            let says = |held: &Held| held.get(*id).map_or("nothing".to_owned(), |one| format!("{:?}", one.labels));
            format!("{id}: {} has {}, {} has {}", addresses[0], says(one), addresses[other], says(two))
        });
        last = format!("nodes differ in {} networks, such as {}", ids.len(), first.unwrap_or_default());
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(Answer::Broken(last))
}

/// Progress. Nothing goes wrong any more, so a node that answers must come to a new change soon. One that never does is
/// no copy of the state any longer, though everybody counts on it.
async fn follows(addresses: &[&str], within: Duration) -> Result<Answer> {
    let started = Instant::now();
    let key = key_until(started + PATIENT).await?;
    let mark =
        mark(&connect(addresses.first().context("no address is given")?, &key).await?, started + PATIENT).await?;
    let made = Instant::now();
    let mut behind: Vec<Node> = addresses.iter().map(|address| Node::new(address, &key)).collect::<Result<_>>()?;
    let (mut answers, mut slowest) = (BTreeMap::new(), Duration::ZERO);
    while !behind.is_empty() && made.elapsed() < within {
        let mut still = Vec::new();
        for node in behind {
            match node.held().await {
                Ok(held) if held.contains_key(&mark) => slowest = made.elapsed(),
                Ok(held) => {
                    answers.insert(node.address.clone(), held.len());
                    still.push(node);
                }
                Err(_) => {
                    answers.remove(&node.address);
                    still.push(node);
                }
            }
        }
        behind = still;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let Some(node) = behind.first() else {
        return Ok(Answer::Kept(format!("every node came to a new change within {} ms", slowest.as_millis())));
    };
    let (address, seconds) = (&node.address, within.as_secs());
    Ok(match answers.get(address) {
        Some(_) => {
            Answer::Broken(format!("{address} answers, but has not come to a change that was agreed {seconds} s ago"))
        }
        None => Answer::Unsure(format!("{address} does not answer")),
    })
}

async fn leader(address: &str) -> Result<Answer> {
    let mut leaders = connect(address, &key()?).await?.leadership().await?;
    let leader = tokio::time::timeout(ANSWERED_WITHIN, leaders.next()).await?.context("no node leads")??;
    Ok(Answer::Kept(leader.name.to_string().trim_start_matches("ctl-").to_owned()))
}

/// Durability, of one node. The note is read before the mark is made, so all that it says was acknowledged is older than
/// the mark, and a node that has come to the mark must have it.
async fn kept(address: &str) -> Result<Answer> {
    let known = note::read(NOTE).context("nothing is noted here")?;
    let until = Instant::now() + PATIENT;
    let key = key_until(until).await?;
    let mark = mark(&connect(address, &key).await?, until).await?;
    let held: BTreeMap<String, Option<u64>> = Node::new(address, &key)?
        .held_at(&mark, until)
        .await?
        .into_iter()
        .map(|(id, one)| (id, one.labels.get(VALUE).and_then(|value| value.parse().ok())))
        .collect();
    let (mut told, mut wrong) = (0, Vec::new());
    for (id, known) in &known {
        match (known, held.get(id)) {
            (Known::Unsure, _) => continue,
            (Known::Gone, Some(_)) => wrong.push(format!("{id} was removed, and is there")),
            (Known::There(values), None) => wrong.push(format!("{id} is gone; it should have {values:?}")),
            (Known::There(values), Some(value)) if !value.is_some_and(|value| values.contains(&value)) => {
                wrong.push(format!("{id} has {value:?}; it should have {values:?}"));
            }
            _ => {}
        }
        told += 1;
    }
    Ok(match (wrong.first(), told) {
        (Some(first), _) => {
            Answer::Broken(format!("{} of {told} acknowledged networks are not as acknowledged: {first}", wrong.len()))
        }
        (None, 0) => Answer::Unsure("nothing was acknowledged, so there is nothing to check".to_owned()),
        _ => Answer::Kept(format!("all {told} acknowledged networks are as they should be")),
    })
}

/// What a node writes when it finds itself wrong: Virtax compares its state with a second copy, and with its store.
const CONFESSIONS: [&str; 3] = ["apply is not the same on two runs", "the store differs from the state", "panicked at"];

fn said() -> Answer {
    let Ok(log) = std::fs::read(LOG) else { return Answer::Unsure(format!("there is no {LOG}")) };
    let log = String::from_utf8_lossy(&log);
    match log.lines().find(|line| CONFESSIONS.iter().any(|words| line.contains(words))) {
        Some(line) => Answer::Broken(line.chars().take(600).collect()),
        None => Answer::Kept("the node found nothing wrong with itself".to_owned()),
    }
}

async fn answer(args: &[&str]) -> Result<Answer> {
    match args {
        ["node", index, addresses] => {
            let addresses: Vec<&str> = addresses.split(',').collect();
            std::fs::create_dir_all("/data")?;
            std::fs::write(CONFIG, configuration(index.parse()?, &addresses)?)?;
            // Becomes the node, so that a fault that names the program strikes the node itself.
            Err(Command::new(CONTROL).args(["--config", CONFIG]).exec().into())
        }
        ["load", index, address, writers] => load(index, address, writers.parse()?).await,
        ["compact", pause] => compact(Duration::from_millis(pause.parse()?)),
        ["same", addresses] => same(&addresses.split(',').collect::<Vec<_>>()).await,
        ["kept", address] => kept(address).await,
        ["follows", addresses] => follows(&addresses.split(',').collect::<Vec<_>>(), FOLLOWS_WITHIN).await,
        ["follows", addresses, seconds] => {
            follows(&addresses.split(',').collect::<Vec<_>>(), Duration::from_secs(seconds.parse()?)).await
        }
        ["leader", address] => leader(address).await,
        ["said"] => Ok(said()),
        _ => bail!("see the top of ctlcheck's source for what it takes"),
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let answer = answer(&args).await.unwrap_or_else(|error| Answer::Unsure(format!("{error:#}")));
    let (code, words) = match answer {
        Answer::Kept(words) => (0, words),
        Answer::Broken(words) => (1, words),
        Answer::Unsure(words) => (2, words),
    };
    println!("{words}");
    std::process::exit(code);
}
