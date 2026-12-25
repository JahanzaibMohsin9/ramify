//! A cluster of machines as one thing: made, captured at one instant, forked, and removed.
//!
//! Nothing is kept on the side. What belongs together is said by labels on the machines, points and networks
//! themselves, so any computer that reaches the Virtax cluster sees the same.

use std::collections::BTreeMap;
use std::future::{Future, IntoFuture};
use std::hash::{BuildHasher, RandomState};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use futures_util::future::join_all;
use ramify_wire::SERVICE;
use ramify_wire::agent::{Flow, PeersRequest, StatusAnswer};
use virtax::{
    Arrival, Bytes, Client, DiskId, DiskState, Health, MachineId, Member as NodeMember, Membership, Net, NetworkId,
    NodeName, Placement, PointId, PointState, RemoveDisks, Size, UsesService,
};

use crate::member::Member;

pub const UNIVERSE: &str = "ramify.universe";
pub const GROUP: &str = "ramify.group";
pub const MEMBER: &str = "ramify.member";
pub const MEMBERS: &str = "ramify.members";
/// On a disk: the image it holds.
pub const IMAGE: &str = "ramify.image";
/// How a group point was taken, when it is only a control.
pub const HOW: &str = "ramify.how";
/// On a member's point: the freeze it was asked for in. A snapshot that fails is taken again later by Virtax, when the
/// machine may run, or be frozen for something else.
pub const EPOCH: &str = "ramify.epoch";
/// On a universe: the group point it was forked from. On a group point: the universe it was taken of.
pub const PARENT: &str = "ramify.parent";

/// How long a cluster may stand still for a capture. Past it the agents let their machines go by themselves, and the
/// capture is thrown away.
const HOLD_AT_MOST: Duration = Duration::from_secs(20);
const TAKEN_WITHIN: Duration = Duration::from_secs(8);
/// How long Virtax has for any one thing it is asked. Its waits have no end of their own, and a machine that does not
/// stop must not hold up an exploration for ever.
const DONE_WITHIN: Duration = Duration::from_secs(300);
/// The same for an image, which comes from a registry.
const FETCHED_WITHIN: Duration = Duration::from_secs(900);

/// Waits for what Virtax was asked, for so long and no longer. What was asked may still come about later.
async fn within<T>(
    limit: Duration,
    what: &str,
    asked: impl IntoFuture<Output = Result<T, virtax::Error>>,
) -> Result<T> {
    match tokio::time::timeout(limit, asked.into_future()).await {
        Ok(answer) => Ok(answer?),
        Err(_) => bail!("{what} was not done within {limit:?}"),
    }
}

/// The same for something asked of a machine: when it is not done, what Virtax says of the machine is the only clue.
async fn within_on<T>(
    client: &Client,
    id: &MachineId,
    what: &str,
    asked: impl IntoFuture<Output = Result<T, virtax::Error>>,
) -> Result<T> {
    let Ok(answer) = tokio::time::timeout(DONE_WITHIN, asked.into_future()).await else {
        let now = match within(Duration::from_secs(10), "reading it", client.machine(id).get()).await {
            Ok(now) => format!("it is {}, wanted {}, waiting for {:?}", now.phase, now.wanted, now.waiting),
            Err(error) => format!("and what became of it is not known: {error:#}"),
        };
        bail!("{what} machine {id} was not done within {DONE_WITHIN:?}: {now}");
    };
    Ok(answer?)
}

#[must_use]
pub fn fresh_id() -> u64 {
    RandomState::new().hash_one(std::process::id())
}

/// Does one thing with each member at once, and waits for every one of them, whatever became of the others.
pub async fn each<'a, T, F>(members: &'a [Member], what: impl Fn(&'a Member) -> F) -> Vec<Result<T>>
where
    F: Future<Output = Result<T>>,
{
    join_all(members.iter().map(what)).await
}

fn all<T>(answers: Vec<Result<T>>) -> Result<Vec<T>> {
    answers.into_iter().collect()
}

/// A running cluster: the first one, or a fork.
#[derive(Clone, Debug)]
pub struct Cluster {
    pub universe: u64,
    pub parent: Option<u64>,
    pub network: NetworkId,
    pub members: Vec<Member>,
    client: Client,
}

/// A whole cluster at one instant: a Virtax point of each member.
#[derive(Clone, Debug)]
pub struct GroupPoint {
    pub id: u64,
    /// The universe it was taken of.
    pub of: u64,
    pub name: String,
    pub how: How,
    /// Each member's index and point.
    pub points: Vec<(u32, PointId)>,
    /// The freeze each member was captured in, where it is known.
    epochs: BTreeMap<u32, u64>,
    client: Client,
}

/// What was under way between members at the instant of a capture, by their own counts of packets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cut {
    /// Sent and not taken in: on the wire, or lost. Any network may lose a packet, so these do no harm.
    pub on_the_wire: u64,
    /// Taken in by one member though, by the other's snapshot, never sent. One is enough to make a capture worthless.
    pub impossible: u64,
    /// Certainly delivered more than once by the network below. That does no harm either.
    pub repeated: u64,
}

impl Cut {
    /// Reckoned from each member's life and counts.
    fn of(flows: &BTreeMap<u32, (u64, Vec<Flow>)>) -> Self {
        let mut cut = Self::default();
        for (receiver, (_, theirs)) in flows {
            for flow in theirs {
                let sender = flows.get(&flow.peer);
                if sender.is_some_and(|(life, _)| *life != flow.life) {
                    // From before the sender lost its power, and its counts with it.
                    continue;
                }
                let sender = sender.and_then(|(_, back)| back.iter().find(|back| back.peer == *receiver));
                let sent = sender.map_or(0, |back| back.sent);
                cut.on_the_wire += sent.saturating_sub(flow.arrived);
                cut.impossible += flow.latest.saturating_sub(sent);
                cut.repeated += flow.arrived.saturating_sub(flow.latest);
            }
        }
        cut
    }
}

/// How a capture went.
#[derive(Clone, Debug, Default)]
pub struct Timing {
    /// From the first freeze asked for until the last member ran on.
    pub total: Duration,
    /// The longest any member's app stood still.
    pub held: Duration,
    /// The longest a member took to freeze.
    pub froze: Duration,
    /// The longest Virtax took to accept a capture.
    pub accepted: Duration,
    /// The longest from a member's freeze until its snapshot was taken.
    pub taken: Duration,
    /// Members whose snapshot was noticed only by its point being ready.
    pub slow: usize,
    pub cut: Cut,
    /// The freeze each member was captured in.
    epochs: BTreeMap<u32, u64>,
}

/// How the members of a cluster are captured. All but the first are controls, to show what it is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum How {
    /// At one instant: none is captured before all are frozen, and none is let go before all are captured.
    Together,
    /// Each frozen, captured and let go just as carefully, but one after another.
    Apart,
    /// With Virtax alone: every capture asked for at the same moment, and nothing frozen.
    Plain,
    /// With Virtax's own pause: pause all, ask for every capture, resume all once the captures are accepted.
    Paused,
    /// The same, but resumed only once every point is ready.
    PausedReady,
}

#[derive(Clone, Debug)]
pub struct Spec {
    pub image: String,
    /// What runs in place of the image's own command; empty for that.
    pub command: Vec<String>,
    pub members: u32,
    pub cpus: u32,
    pub memory: Bytes,
    pub name: String,
}

impl Cluster {
    /// Makes a cluster of equal machines, joined by the overlay.
    pub async fn create(client: &Client, spec: &Spec) -> Result<Self> {
        if !(1..=254).contains(&spec.members) {
            bail!("a cluster has 1 to 254 members");
        }
        let universe = fresh_id();
        let made = async {
            let image = image_disk(client, &spec.image).await?;
            let network = network(client, universe, &spec.name).await?;
            let workers = workers(client).await?;
            let machines = join_all((1..=spec.members).map(|index| {
                let (image, network, worker) = (&image, &network, place(&workers, universe, index));
                async move {
                    let disk = within(DONE_WITHIN, "copying the image", client.disk(image).copy().wait()).await?;
                    let size = Size::new(spec.cpus, spec.memory);
                    let mut machine = client.machines().create_oci(&disk.id, size);
                    // Without arguments of its own, a command is given those that the image has for another.
                    machine = match spec.command.as_slice() {
                        [] => machine,
                        [program] => machine.command(["env"]).args([program]),
                        [program, args @ ..] => machine.command([program]).args(args),
                    };
                    if let Some(worker) = worker {
                        machine = machine.on(worker.clone());
                    }
                    let machine = machine
                        .name(format!("{}-{index}", spec.name))
                        .label(UNIVERSE, hex(universe))
                        .label(MEMBER, index.to_string())
                        .service(UsesService::new(SERVICE))
                        .net(Net::new("main", network));
                    running(client, index, within(DONE_WITHIN, "making a machine", machine.wait()).await?)
                }
            }));
            let members = all(machines.await)?;
            let cluster = Self { universe, parent: None, network, members, client: client.clone() };
            all(each(&cluster.members, Member::agent_ready).await)?;
            all(each(&cluster.members, Member::setup).await)?;
            cluster.introduce().await?;
            Ok(cluster)
        };
        cleaned(client, universe, made.await).await
    }

    /// Tells every member where the others are.
    pub(crate) async fn introduce(&self) -> Result<()> {
        let addresses = each(&self.members, |member| async {
            let machine = within(DONE_WITHIN, "reading a machine", self.client.machine(&member.id).get()).await?;
            let address = machine.shape.nets().find_map(|net| net.address.clone());
            let address = address.ok_or_else(|| anyhow!("machine {} has no address", member.id))?;
            Ok(ramify_wire::agent::Member { index: member.index, address })
        });
        let members = all(addresses.await)?;
        let request = PeersRequest { members, universe: self.universe };
        all(each(&self.members, |member| member.peers(request.clone())).await)?;
        Ok(())
    }

    /// Captures the whole cluster at one instant, and lets it run on.
    ///
    /// The order is what makes it consistent. Every member is frozen before any is captured, and none is let go before
    /// all are captured. So no member's snapshot can hold something that another member has yet to send.
    pub async fn capture(&self, name: &str, how: How) -> Result<(GroupPoint, Timing)> {
        let group = fresh_id();
        let started = Instant::now();
        let taken = match how {
            How::Together => self.capture_together(name, group).await,
            How::Apart => self.capture_apart(name, group).await,
            How::Plain => self.capture_plain(name, group).await,
            How::Paused | How::PausedReady => self.capture_paused(name, group, how).await,
        };
        let point = |points, epochs| GroupPoint {
            id: group,
            of: self.universe,
            name: name.to_owned(),
            how,
            points,
            epochs,
            client: self.client.clone(),
        };
        match taken {
            Ok((points, mut timing)) => {
                timing.total = started.elapsed();
                let epochs = std::mem::take(&mut timing.epochs);
                Ok((point(points, epochs), timing))
            }
            Err(error) => {
                // A part of a group point is worth nothing, and would only be mistaken for one.
                let left = GroupPoint::find(&self.client, group).await;
                if let Ok(left) = left
                    && let Err(also) = left.remove().await
                {
                    return Err(error.context(format!("and part of it is left behind: {also:#}")));
                }
                Err(error.context("the cluster was not captured"))
            }
        }
    }

    async fn capture_together(&self, name: &str, group: u64) -> Result<(Vec<(u32, PointId)>, Timing)> {
        let frozen = each(&self.members, |member| member.freeze(HOLD_AT_MOST)).await;
        let epochs: Vec<Option<u64>> = frozen.iter().map(|one| one.as_ref().ok().map(|frozen| frozen.epoch)).collect();
        let captured = async {
            let froze = all(frozen)?.iter().map(|frozen| frozen.froze_in_us).max().unwrap_or(0);
            let held: Vec<(&Member, u64)> = self.members.iter().zip(epochs.iter().copied().flatten()).collect();
            // Every one is waited for, even when one fails: a capture still under way must not meet a running app.
            let points = join_all(
                held.iter().map(|&(member, epoch)| self.capture_one(name, group, member, epoch, How::Together)),
            );
            let points = all(points.await)?;
            let (points, mut timing) = put_together(points);
            timing.froze = Duration::from_micros(froze);
            Ok((points, timing))
        };
        let captured: Result<_> = captured.await;
        // Whatever happened, everyone who was frozen is let go.
        let released = join_all(self.members.iter().zip(&epochs).filter_map(|(member, epoch)| {
            let epoch = (*epoch)?;
            Some(member.release(epoch))
        }));
        let released = all(released.await);
        let (points, mut timing) = captured?;
        timing.held = longest_hold(&released?)?;
        if timing.cut.impossible > 0 {
            bail!("{} packets were taken in that were never sent", timing.cut.impossible);
        }
        Ok((points, timing))
    }

    async fn capture_apart(&self, name: &str, group: u64) -> Result<(Vec<(u32, PointId)>, Timing)> {
        let mut done = Vec::new();
        for member in &self.members {
            let frozen = member.freeze(HOLD_AT_MOST).await?;
            let captured = self.capture_one(name, group, member, frozen.epoch, How::Apart).await;
            let released = member.release(frozen.epoch).await;
            done.push((captured?, released?));
        }
        let (points, released): (Vec<_>, Vec<_>) = done.into_iter().unzip();
        let (points, mut timing) = put_together(points);
        timing.held = longest_hold(&released)?;
        Ok((points, timing))
    }

    async fn capture_paused(&self, name: &str, group: u64, how: How) -> Result<(Vec<(u32, PointId)>, Timing)> {
        let started = Instant::now();
        let captured = async {
            let paused = each(&self.members, |member| async {
                let pause = self.client.machine(&member.id).pause().wait();
                within_on(&self.client, &member.id, "pausing", pause).await.map(drop)
            });
            all(paused.await)?;
            let points = each(&self.members, |member| async move {
                let point = self.point_of(name, group, member, how, None).await?;
                if how == How::PausedReady {
                    kept(&self.client, &point).await?;
                }
                Ok((member.index, point))
            });
            all(points.await)
        };
        let captured = captured.await;
        let accepted = started.elapsed();
        // Whatever happened, everyone runs again.
        let resumed = each(&self.members, |member| async {
            let resume = self.client.machine(&member.id).resume().wait();
            within_on(&self.client, &member.id, "resuming", resume).await.map(drop)
        });
        let resumed = all(resumed.await);
        let (points, held) = (captured?, started.elapsed());
        resumed?;
        all(join_all(points.iter().map(|(_, point)| kept(&self.client, point))).await)?;
        Ok((points, Timing { held, accepted, ..Timing::default() }))
    }

    async fn capture_plain(&self, name: &str, group: u64) -> Result<(Vec<(u32, PointId)>, Timing)> {
        let points = each(&self.members, |member| async move {
            let point = self.point_of(name, group, member, How::Plain, None).await?;
            kept(&self.client, &point).await?;
            Ok((member.index, point))
        });
        Ok((all(points.await)?, Timing::default()))
    }

    async fn point_of(&self, name: &str, group: u64, member: &Member, how: How, epoch: Option<u64>) -> Result<PointId> {
        let capture = self.client.machine(&member.id).capture().name(format!("{name}-{}", member.index));
        let point = capture
            .label(GROUP, hex(group))
            .label(PARENT, hex(self.universe))
            .label(MEMBER, member.index.to_string())
            .label(MEMBERS, self.members.len().to_string());
        let point = match epoch {
            Some(epoch) => point.label(EPOCH, epoch.to_string()),
            None => point,
        };
        let point = match how {
            How::Together => point,
            How::Apart => point.label(HOW, "apart"),
            How::Plain | How::Paused | How::PausedReady => point.label(HOW, "plain"),
        };
        let point = within(DONE_WITHIN, "accepting a capture", point).await;
        let point = point.with_context(|| format!("capturing member {}", member.index))?;
        Ok(point.id)
    }

    /// Captures one frozen member, and waits until its snapshot is taken: not until it is kept, which goes on behind.
    async fn capture_one(&self, name: &str, group: u64, member: &Member, epoch: u64, how: How) -> Result<Captured> {
        let asked = Instant::now();
        let point = self.point_of(name, group, member, how, Some(epoch)).await?;
        let accepted = asked.elapsed();
        let taken = member.await_taken(epoch, TAKEN_WITHIN).await?;
        if !taken.taken {
            // Not seen from inside. A point that is ready was certainly taken.
            kept(&self.client, &point).await?;
        }
        let after = taken.taken.then(|| Duration::from_micros(taken.after_us));
        Ok(Captured { index: member.index, epoch, point, accepted, taken: after, flows: (taken.life, taken.flows) })
    }

    /// Moves a member to another server while it runs.
    pub async fn move_away(&self, member: &Member) -> Result<()> {
        let machine = self.client.machine(&member.id);
        let from = within(DONE_WITHIN, "reading a machine", machine.get()).await?.on;
        let to = workers(&self.client).await?.into_iter().find(|worker| Some(worker) != from.as_ref());
        let to = to.ok_or_else(|| anyhow!("a move needs a second server"))?;
        // Virtax calls a move off when a disk is not let go of in time. The machine then runs on where it was.
        let mut arrival = within_on(&self.client, &member.id, "moving", machine.move_().to(to.clone()).wait()).await?;
        for _ in 0..2 {
            if matches!(arrival, Arrival::CalledOff { .. }) {
                arrival = within_on(&self.client, &member.id, "moving", machine.move_().to(to.clone()).wait()).await?;
            }
        }
        running(&self.client, member.index, arrival).map(drop)
    }

    /// Cuts a member's power: what its programs had not flushed to disk is gone, as on a real machine.
    pub async fn power_off(&self, member: &Member) -> Result<()> {
        let stop = self.client.machine(&member.id).stop().force().wait();
        within_on(&self.client, &member.id, "stopping", stop).await?;
        Ok(())
    }

    /// Gives a member its power back. Its programs are to be started again after.
    pub async fn power_on(&self, member: &Member) -> Result<()> {
        let start = self.client.machine(&member.id).start().wait();
        within_on(&self.client, &member.id, "starting", start).await?;
        member.agent_ready().await?;
        member.setup().await?;
        self.introduce().await
    }

    /// Lets every member of a fork run.
    pub async fn release(&self) -> Result<()> {
        all(each(&self.members, |member| member.release(0)).await)?;
        Ok(())
    }

    pub async fn remove(&self) -> Result<()> {
        remove_universe(&self.client, self.universe).await
    }

    #[must_use]
    pub fn member(&self, index: u32) -> Option<&Member> {
        self.members.iter().find(|member| member.index == index)
    }

    /// Every cluster there is.
    pub async fn list(client: &Client) -> Result<Vec<Self>> {
        let mut members: BTreeMap<u64, Vec<Member>> = BTreeMap::new();
        for machine in within(DONE_WITHIN, "listing machines", client.machines().list()).await? {
            let (universe, index) = (label(&machine.labels, UNIVERSE), machine.labels.get(MEMBER));
            if let (Some(universe), Some(Ok(index))) = (universe, index.map(|index| index.parse())) {
                members.entry(universe).or_default().push(Member::new(client, index, machine.id));
            }
        }
        let mut clusters = Vec::new();
        for network in within(DONE_WITHIN, "listing networks", client.networks().list()).await? {
            let Some(universe) = label(&network.labels, UNIVERSE) else { continue };
            let mut members = members.remove(&universe).unwrap_or_default();
            members.sort_by_key(|member| member.index);
            let parent = label(&network.labels, PARENT);
            clusters.push(Self { universe, parent, network: network.id, members, client: client.clone() });
        }
        Ok(clusters)
    }
}

/// One member's part of a capture.
struct Captured {
    index: u32,
    epoch: u64,
    point: PointId,
    accepted: Duration,
    /// How long after the freeze the agent saw the snapshot taken, when it did.
    taken: Option<Duration>,
    /// The agent's life, and its counts.
    flows: (u64, Vec<Flow>),
}

fn put_together(captured: Vec<Captured>) -> (Vec<(u32, PointId)>, Timing) {
    let flows = captured.iter().map(|one| (one.index, one.flows.clone())).collect();
    let timing = Timing {
        accepted: captured.iter().map(|one| one.accepted).max().unwrap_or_default(),
        taken: captured.iter().filter_map(|one| one.taken).max().unwrap_or_default(),
        cut: Cut::of(&flows),
        epochs: captured.iter().map(|one| (one.index, one.epoch)).collect(),
        slow: captured.iter().filter(|one| one.taken.is_none()).count(),
        ..Timing::default()
    };
    (captured.into_iter().map(|one| (one.index, one.point)).collect(), timing)
}

fn longest_hold(released: &[ramify_wire::agent::Released]) -> Result<Duration> {
    if released.iter().any(|one| !one.held_throughout) {
        bail!("a member's hold ran out before all were captured");
    }
    Ok(Duration::from_micros(released.iter().map(|one| one.held_us).max().unwrap_or(0)))
}

impl GroupPoint {
    /// Starts a whole cluster from this point. It stands still, its network closed, until [`Cluster::release`]: what
    /// is to be different in this future is arranged before then.
    pub async fn fork(&self, name: &str) -> Result<Cluster> {
        let universe = fresh_id();
        let made = async {
            let network = network_of(&self.client, universe, name, Some(self.id)).await?;
            let workers = workers(&self.client).await?;
            let machines = join_all(self.points.iter().map(|(index, point)| {
                let (network, worker) = (&network, place(&workers, universe, *index));
                async move {
                    let disk = within(DONE_WITHIN, "a disk from a point", self.client.point(point).boot_disk()).await?;
                    let mut machine = self.client.machines().create_from_point(point, &disk.id);
                    if let Some(worker) = worker {
                        machine = machine.on(worker.clone());
                    }
                    let machine = machine
                        .name(format!("{name}-{index}"))
                        .label(UNIVERSE, hex(universe))
                        .label(MEMBER, index.to_string())
                        .net(Net::new("main", network));
                    match within(DONE_WITHIN, "making a machine from a point", machine.wait()).await {
                        Ok(arrival) => running(&self.client, *index, arrival),
                        Err(error) => {
                            // No machine has the disk, so removing the universe would not find it.
                            let _ = within(DONE_WITHIN, "removing a disk", self.client.disk(&disk.id).remove()).await;
                            Err(error)
                        }
                    }
                }
            }));
            let members = all(machines.await)?;
            let parent = Some(self.id);
            let cluster = Cluster { universe, parent, network, members, client: self.client.clone() };
            let found = all(each(&cluster.members, Member::agent_ready).await)?;
            // Asked of the fork, still held: this is what the snapshots truly have, whatever was seen when they
            // were taken.
            if self.how == How::Together {
                let epoch = |index| self.epochs.get(&index).copied();
                let loose = |now: &&StatusAnswer| !now.held || epoch(now.index).is_some_and(|epoch| epoch != now.epoch);
                if let Some(loose) = found.iter().find(loose) {
                    bail!(
                        "group point {} is not consistent: member {} ran on before it was taken",
                        hex(self.id),
                        loose.index
                    );
                }
                let flows = found.into_iter().map(|member| (member.index, (member.life, member.flows))).collect();
                let cut = Cut::of(&flows);
                if cut.impossible > 0 {
                    bail!("group point {} is not consistent: {} packets never sent", hex(self.id), cut.impossible);
                }
            }
            cluster.introduce().await?;
            Ok(cluster)
        };
        cleaned(&self.client, universe, made.await).await
    }

    /// Waits until the pool has room for a fork: see [`room`].
    pub async fn room(&self) -> Result<()> {
        room(&self.client).await
    }

    /// Waits until all of it is in the pool.
    pub async fn kept(&self) -> Result<()> {
        all(join_all(self.points.iter().map(|(_, point)| kept(&self.client, point))).await)?;
        Ok(())
    }

    /// Makes sure that it is what it should be, which only its snapshots themselves can say: starts a fork, whose
    /// members are asked, and removes it.
    pub async fn verify(&self) -> Result<()> {
        self.fork(&format!("{}-verify", self.name)).await?.remove().await
    }

    pub async fn find(client: &Client, id: u64) -> Result<Self> {
        let found = Self::gather(
            client,
            within(DONE_WITHIN, "listing points", client.points().list().label(GROUP, hex(id))).await?,
        );
        found.into_iter().next().map(|(point, _)| point).ok_or_else(|| anyhow!("no group point {}", hex(id)))
    }

    /// Every whole group point there is.
    pub async fn list(client: &Client) -> Result<Vec<Self>> {
        let whole = |(point, members): (Self, usize)| (point.points.len() == members).then_some(point);
        Ok(Self::gather(client, within(DONE_WITHIN, "listing points", client.points().list()).await?)
            .into_iter()
            .filter_map(whole)
            .collect())
    }

    /// Removes the parts of group points whose capture was cut short, and says how many there were.
    pub async fn prune(client: &Client) -> Result<usize> {
        let found =
            Self::gather(client, within(DONE_WITHIN, "listing points", client.points().list()).await?).into_iter();
        let parts: Vec<Self> =
            found.filter(|(point, members)| point.points.len() != *members).map(|(part, _)| part).collect();
        for part in &parts {
            part.remove().await?;
        }
        Ok(parts.len())
    }

    /// Points put together by their labels, each with how many members it should have.
    fn gather(client: &Client, points: Vec<virtax::Point>) -> Vec<(Self, usize)> {
        let mut groups: BTreeMap<u64, (Self, usize)> = BTreeMap::new();
        for point in points {
            let labels = &point.labels;
            let index = labels.get(MEMBER).and_then(|index| index.parse::<u32>().ok());
            let (Some(id), Some(of), Some(index)) = (label(labels, GROUP), label(labels, PARENT), index) else {
                continue;
            };
            let members = labels.get(MEMBERS).and_then(|members| members.parse().ok()).unwrap_or(0);
            let name = point.name.rsplit_once('-').map_or(point.name.as_str(), |(name, _)| name).to_owned();
            let how = match labels.get(HOW).map(String::as_str) {
                None => How::Together,
                Some("apart") => How::Apart,
                Some(_) => How::Plain,
            };
            let epoch = labels.get(EPOCH).and_then(|epoch| epoch.parse().ok());
            let (points, epochs) = (Vec::new(), BTreeMap::new());
            let empty = Self { id, of, name, how, points, epochs, client: client.clone() };
            let group = &mut groups.entry(id).or_insert((empty, members)).0;
            group.points.push((index, point.id));
            group.epochs.extend(epoch.map(|epoch| (index, epoch)));
        }
        for (group, _) in groups.values_mut() {
            group.points.sort_by_key(|(index, _)| *index);
        }
        groups.into_values().collect()
    }

    pub async fn remove(&self) -> Result<()> {
        let one = |point| async move {
            // One still being kept cannot be removed yet; one that failed can.
            let _ = within(DONE_WITHIN, "keeping a point", self.client.point(point).ready()).await;
            within(DONE_WITHIN, "removing a point", self.client.point(point).remove()).await.map(drop)
        };
        all(join_all(self.points.iter().map(|(_, point)| one(point))).await)?;
        Ok(())
    }
}

/// Nothing is forked while less of the storage pool than this is free. Virtax keeps the last of it for new disks, and
/// then machines wait for room even to stop, which is what would give room back.
pub const POOL_KEPT_FREE: f64 = 0.3;

/// Waits until the pool has room for a fork. Room is given back some time after what held it is gone.
pub async fn room(client: &Client) -> Result<()> {
    let started = Instant::now();
    while pool_free(client).await? < POOL_KEPT_FREE {
        if started.elapsed() > Duration::from_secs(120) {
            bail!(
                "the storage pool is nearly full: remove group points that are no longer needed (`ramify clean --all`)"
            );
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Ok(())
}

/// The servers that take machines, in the order of their names.
async fn workers(client: &Client) -> Result<Vec<NodeName>> {
    let nodes = within(DONE_WITHIN, "listing the servers", client.nodes()).await?;
    let mut found: Vec<NodeName> = nodes
        .members
        .into_iter()
        .filter_map(|node| match node {
            NodeMember::Worker(worker)
                if worker.membership == Membership::Serving
                    && worker.placement == Placement::Included
                    && worker.health == Health::Alive =>
            {
                Some(worker.name)
            }
            _ => None,
        })
        .collect();
    found.sort();
    Ok(found)
}

/// Where a member goes, when there is a choice: neighbours to different servers, so that what they say to each other
/// crosses a real network. Each fork begins at another server, so that members also wake up where they never were.
fn place(workers: &[NodeName], universe: u64, index: u32) -> Option<&NodeName> {
    let count = workers.len() as u64;
    (count > 1).then(|| &workers[((universe % count + u64::from(index)) % count) as usize])
}

/// Waits until a point is in the pool.
async fn kept(client: &Client, point: &PointId) -> Result<()> {
    match within(DONE_WITHIN, "keeping a point", client.point(point).ready()).await?.state {
        PointState::Failed { why } => bail!("point {point} could not be kept: {why}"),
        _ => Ok(()),
    }
}

fn running(client: &Client, index: u32, arrival: Arrival) -> Result<Member> {
    match arrival {
        Arrival::Arrived(machine) => Ok(Member::new(client, index, machine.id)),
        Arrival::CalledOff { doing, why, .. } => bail!("member {index}: {doing} was called off: {why}"),
        Arrival::Overtaken(machine) => {
            bail!(
                "member {index} was asked for something else meanwhile: it is {}, {:?}",
                machine.phase,
                machine.waiting
            )
        }
    }
}

async fn network(client: &Client, universe: u64, name: &str) -> Result<NetworkId> {
    network_of(client, universe, name, None).await
}

async fn network_of(client: &Client, universe: u64, name: &str, parent: Option<u64>) -> Result<NetworkId> {
    let mut network = client.networks().create().name(name).label(UNIVERSE, hex(universe));
    if let Some(parent) = parent {
        network = network.label(PARENT, hex(parent));
    }
    Ok(within(DONE_WITHIN, "making a network", network).await?.id)
}

/// Gives back what was made, or removes what was made of it before it failed.
async fn cleaned<T>(client: &Client, universe: u64, made: Result<T>) -> Result<T> {
    let Err(error) = made else { return made };
    match remove_universe(client, universe).await {
        Ok(()) => Err(error),
        Err(also) => Err(error.context(format!("and universe {} is left behind: {also:#}", hex(universe)))),
    }
}

/// Removes everything of a universe: its machines with their disks, then its network.
pub async fn remove_universe(client: &Client, universe: u64) -> Result<()> {
    let of = hex(universe);
    let machines = within(DONE_WITHIN, "listing machines", client.machines().list().label(UNIVERSE, &of)).await?;
    let removed = join_all(machines.iter().map(|machine| async {
        within_on(client, &machine.id, "stopping", client.machine(&machine.id).stop().force().wait()).await?;
        let gone = client.machine(&machine.id).remove().disks(RemoveDisks::All);
        within_on(client, &machine.id, "removing", gone).await?;
        anyhow::Ok(())
    }));
    all(removed.await)?;
    for disk in within(DONE_WITHIN, "listing disks", client.disks().list().label(UNIVERSE, &of)).await? {
        within(DONE_WITHIN, "removing a disk", client.disk(&disk.id).remove()).await?;
    }
    for network in within(DONE_WITHIN, "listing networks", client.networks().list().label(UNIVERSE, &of)).await? {
        within(DONE_WITHIN, "removing a network", client.network(&network.id).remove()).await?;
    }
    Ok(())
}

/// The disk of an image, which clusters get copies of: the one there is, or a new one. It is kept, as registries only
/// give out so many images an hour.
async fn image_disk(client: &Client, image: &str) -> Result<DiskId> {
    // One at a time, so that clusters made at once share one.
    static FETCHING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _alone = FETCHING.lock().await;
    for disk in within(DONE_WITHIN, "listing disks", client.disks().list().label(IMAGE, image)).await? {
        if matches!(disk.state, DiskState::Ready) {
            return Ok(disk.id);
        }
    }
    let disk = client.disks().from_image(image).name("ramify-image").label(IMAGE, image).wait();
    let disk = within(FETCHED_WITHIN, "fetching it", disk).await;
    Ok(disk.with_context(|| format!("fetching {image}"))?.id)
}

/// Forgets the images that were fetched: the next cluster gets them anew.
pub async fn forget_images(client: &Client) -> Result<()> {
    for disk in within(DONE_WITHIN, "listing disks", client.disks().list())
        .await?
        .into_iter()
        .filter(|disk| disk.labels.contains_key(IMAGE))
    {
        within(DONE_WITHIN, "removing a disk", client.disk(&disk.id).remove()).await?;
    }
    Ok(())
}

/// The share of the storage pool that is free, of what Virtax lets disks that exist already grow into: it keeps a part
/// for what is new, which in a small pool is most of it. When this runs out machines stand still, and cannot even be
/// stopped, until something is removed.
pub async fn pool_free(client: &Client) -> Result<f64> {
    let pool = within(DONE_WITHIN, "reading the storage pool", client.pool()).await?;
    let (size, used) =
        pool.volumes.iter().fold((0, 0), |(size, used), volume| (size + volume.size.get(), used + volume.used.get()));
    let usable = size.saturating_sub(pool.reserve.get());
    let free = usable.saturating_sub(used);
    Ok(if usable == 0 { 0.0 } else { free as f64 / usable as f64 })
}

#[must_use]
pub fn hex(id: u64) -> String {
    format!("{id:016x}")
}

fn label(labels: &BTreeMap<String, String>, key: &str) -> Option<u64> {
    u64::from_str_radix(labels.get(key)?, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every member is in its life 7.
    fn flows(of: &[(u32, u32, u64, u64)]) -> BTreeMap<u32, (u64, Vec<Flow>)> {
        let mut flows: BTreeMap<u32, (u64, Vec<Flow>)> = BTreeMap::new();
        for &(member, peer, sent, arrived) in of {
            flows.entry(member).or_insert((7, Vec::new())).1.push(Flow {
                peer,
                sent,
                arrived,
                latest: arrived,
                life: 7,
            });
        }
        flows
    }

    #[tokio::test]
    async fn what_is_never_done_is_not_waited_for_for_ever() {
        let never = std::future::pending::<Result<(), virtax::Error>>();
        let error = within(Duration::from_millis(20), "stopping", never).await.unwrap_err();
        assert_eq!(error.to_string(), "stopping was not done within 20ms");
        let done = within(Duration::from_secs(5), "stopping", async { Ok::<_, virtax::Error>(7) }).await;
        assert_eq!(done.unwrap(), 7);
    }

    #[test]
    fn a_packet_on_the_wire_is_fine_and_one_never_sent_is_not() {
        let cut = Cut::of(&flows(&[(1, 2, 10, 7), (2, 1, 7, 8)]));
        assert_eq!(cut, Cut { on_the_wire: 2, ..Cut::default() });
        let cut = Cut::of(&flows(&[(1, 2, 10, 9), (2, 1, 7, 10)]));
        assert_eq!(cut, Cut { impossible: 2, ..Cut::default() });
    }

    #[test]
    fn a_packet_the_network_repeats_is_not_one_never_sent() {
        let mut flows = flows(&[(1, 2, 10, 0), (2, 1, 0, 0)]);
        flows.insert(2, (7, vec![Flow { peer: 1, sent: 0, arrived: 13, latest: 10, life: 7 }]));
        assert_eq!(Cut::of(&flows), Cut { repeated: 3, ..Cut::default() });
    }

    #[test]
    fn what_came_before_a_member_lost_its_power_is_not_held_against_it() {
        let mut flows = flows(&[(1, 2, 10, 500), (2, 1, 3, 10)]);
        assert_eq!(Cut::of(&flows).impossible, 497);
        flows.entry(2).and_modify(|(life, _)| *life = 8);
        assert_eq!(Cut::of(&flows).impossible, 0);
    }

    #[test]
    fn a_packet_from_a_member_that_says_nothing_of_it_was_never_sent() {
        assert_eq!(Cut::of(&flows(&[(1, 2, 0, 1)])).impossible, 1);
        assert_eq!(Cut::of(&BTreeMap::new()), Cut::default());
    }
}
