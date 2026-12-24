//! The agent of Ramify: a Virtax guest service that runs inside every machine of a cluster.

mod app;
mod drive;
mod overlay;
mod snapshot;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};
use ramify_wire::agent::agent_server::{Agent, AgentServer};
use ramify_wire::agent::*;
use ramify_wire::init::guest_server::{Guest, GuestServer};
use ramify_wire::init::{ConfigureAnswer, ConfigureRequest, HookAnswer, HookRequest};
use tokio::net::UnixListener;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::{Request, Response, Status};

use app::App;
use drive::{Cut, Drive};
use overlay::{Overlay, Rule};

/// A freeze that has not been released.
struct Hold {
    epoch: u64,
    since: Instant,
    watch: snapshot::Watch,
    taken: Option<Duration>,
    /// How often the machine had been started from a point when it was frozen.
    sequence: u64,
}

struct Inner {
    app: App,
    overlay: Option<Arc<Overlay>>,
    drive: Option<Arc<Drive>>,
    hold: Option<Hold>,
    epoch: u64,
    /// The last freeze that ran out before it was released.
    ran_out: Option<u64>,
    /// How far the wall clock was moved from the host's, in milliseconds.
    clock_off: i64,
}

#[derive(Clone)]
struct Service(Arc<Mutex<Inner>>);

type Answer<T> = Result<Response<T>, Status>;

fn failed(error: anyhow::Error) -> Status {
    Status::internal(format!("{error:#}"))
}

impl Inner {
    fn overlay(&self) -> anyhow::Result<&Arc<Overlay>> {
        self.overlay.as_ref().ok_or_else(|| anyhow!("the machine has not joined a cluster: ask Setup first"))
    }

    fn flows(&self) -> Vec<Flow> {
        let flows = self.overlay.as_ref().map(|overlay| overlay.flows()).unwrap_or_default();
        let flow = |(peer, flow): (u32, overlay::Flow)| Flow {
            peer,
            sent: flow.sent,
            arrived: flow.arrived,
            latest: flow.latest,
            life: flow.life,
        };
        flows.into_iter().map(flow).collect()
    }

    /// Lets the machine go: the gate first, so that the app never runs without its network.
    ///
    /// Virtax sets a machine's clock to the host's whenever it resumes or restores it, so a clock that was moved has
    /// to be moved again, here and in every fork. The app stands still until then, and never sees the right time.
    fn let_go(&mut self, mut hold: Option<Hold>) -> anyhow::Result<()> {
        if let Some(hold) = &mut hold
            && self.clock_off != 0
            && (snapshot::sequence() != hold.sequence || hold.taken.is_some() || hold.watch.resumed()?)
        {
            move_clock(self.clock_off)?;
        }
        if let Some(overlay) = &self.overlay {
            overlay.open();
        }
        self.app.thaw()
    }
}

/// Moves the wall clock, relative to where it stands.
fn move_clock(by_ms: i64) -> anyhow::Result<()> {
    // SAFETY: both calls get a timespec of their own.
    let answer = unsafe {
        let mut now: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_REALTIME, &mut now);
        let to = i128::from(now.tv_sec) * 1_000_000_000 + i128::from(now.tv_nsec) + i128::from(by_ms) * 1_000_000;
        now.tv_sec = to.div_euclid(1_000_000_000) as _;
        now.tv_nsec = to.rem_euclid(1_000_000_000) as libc::c_long;
        libc::clock_settime(libc::CLOCK_REALTIME, &now)
    };
    if answer != 0 {
        return Err(std::io::Error::last_os_error()).context("setting the clock");
    }
    Ok(())
}

impl Service {
    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lets the machine go once its hold runs out, should the coordinator be gone. The same code wakes up inside
    /// every fork, where it must do nothing: a fork is held until someone releases it.
    fn let_go_after(&self, epoch: u64, most: Duration, sequence: u64) {
        let service = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(most).await;
            // The guest module counts a fork a moment after its processors start, so it is asked twice.
            for _ in 0..2 {
                if snapshot::sequence() != sequence {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            let mut inner = service.inner();
            if inner.hold.as_ref().is_some_and(|hold| hold.epoch == epoch) {
                eprintln!("nobody released freeze {epoch} within {most:?}: letting the machine go");
                let hold = inner.hold.take();
                inner.ran_out = Some(epoch);
                if let Err(error) = inner.let_go(hold) {
                    eprintln!("the machine could not be let go: {error:#}");
                }
            }
        });
    }
}

#[tonic::async_trait]
impl Agent for Service {
    async fn setup(&self, request: Request<SetupRequest>) -> Answer<Done> {
        let index = request.into_inner().index;
        if !(1..=254).contains(&index) {
            return Err(Status::invalid_argument("a member's index is 1 to 254"));
        }
        let mut inner = self.inner();
        match &inner.overlay {
            Some(overlay) if overlay.index == index => {}
            Some(overlay) => {
                return Err(Status::failed_precondition(format!("the machine is member {} already", overlay.index)));
            }
            None => inner.overlay = Some(Overlay::start(index).map_err(failed)?),
        }
        Ok(Response::new(Done {}))
    }

    async fn peers(&self, request: Request<PeersRequest>) -> Answer<Done> {
        let request = request.into_inner();
        let mut members = Vec::with_capacity(request.members.len());
        for member in request.members {
            let address = member.address.parse();
            members.push((member.index, address.map_err(|_| Status::invalid_argument("not an IPv4 address"))?));
        }
        self.inner().overlay().map_err(failed)?.set_peers(request.universe, members);
        Ok(Response::new(Done {}))
    }

    async fn freeze(&self, request: Request<FreezeRequest>) -> Answer<Frozen> {
        let most = Duration::from_millis(request.into_inner().hold_at_most_ms.clamp(1_000, 600_000).into());
        let service = self.clone();
        // Freezing polls, and may take a while with a busy app: not on the thread that serves calls.
        let frozen = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let mut inner = service.inner();
            if let Some(hold) = &inner.hold {
                return Err(anyhow!("freeze {} holds the machine already", hold.epoch));
            }
            let since = Instant::now();
            let overlay = Arc::clone(inner.overlay()?);
            let (watch, sequence) = (snapshot::Watch::from_now()?, snapshot::sequence());
            if let Err(error) = inner.app.freeze() {
                inner.let_go(None).context("undoing a freeze that failed")?;
                return Err(error);
            }
            overlay.close();
            inner.epoch += 1;
            let epoch = inner.epoch;
            inner.hold = Some(Hold { epoch, since, watch, taken: None, sequence });
            Ok((epoch, since.elapsed()))
        });
        let (epoch, took) = frozen.await.map_err(|error| failed(error.into()))?.map_err(failed)?;
        self.let_go_after(epoch, most, snapshot::sequence());
        Ok(Response::new(Frozen { epoch, froze_in_us: took.as_micros() as u64 }))
    }

    async fn await_taken(&self, request: Request<AwaitTakenRequest>) -> Answer<Taken> {
        let request = request.into_inner();
        let until = Instant::now() + Duration::from_millis(request.timeout_ms.into());
        loop {
            {
                let mut inner = self.inner();
                let life = inner.overlay().map_err(failed)?.life;
                let hold = inner.hold.as_mut().filter(|hold| hold.epoch == request.epoch);
                let hold = hold.ok_or_else(|| Status::failed_precondition("that freeze is over"))?;
                if hold.taken.is_none() && hold.watch.resumed().map_err(failed)? {
                    hold.taken = Some(hold.since.elapsed());
                }
                if let Some(after) = hold.taken {
                    let after_us = after.as_micros() as u64;
                    return Ok(Response::new(Taken { taken: true, after_us, flows: inner.flows(), life }));
                }
                if Instant::now() >= until {
                    return Ok(Response::new(Taken { taken: false, after_us: 0, flows: inner.flows(), life }));
                }
            }
            tokio::time::sleep(Duration::from_micros(500)).await;
        }
    }

    async fn release(&self, request: Request<ReleaseRequest>) -> Answer<Released> {
        let epoch = request.into_inner().epoch;
        let mut inner = self.inner();
        if epoch != 0 && inner.ran_out == Some(epoch) {
            return Ok(Response::new(Released { held_throughout: false, held_us: 0 }));
        }
        let Some(hold) = inner.hold.take() else {
            return Err(Status::failed_precondition("nothing holds the machine"));
        };
        if epoch != 0 && hold.epoch != epoch {
            let holds = hold.epoch;
            inner.hold = Some(hold);
            return Err(Status::failed_precondition(format!("freeze {holds} holds the machine, not {epoch}")));
        }
        let since = hold.since;
        inner.let_go(Some(hold)).map_err(failed)?;
        Ok(Response::new(Released { held_throughout: true, held_us: since.elapsed().as_micros() as u64 }))
    }

    async fn hold(&self, request: Request<HoldRequest>) -> Answer<Done> {
        self.inner().overlay().map_err(failed)?.hold(request.into_inner().from);
        Ok(Response::new(Done {}))
    }

    async fn set_links(&self, request: Request<SetLinksRequest>) -> Answer<Done> {
        let rule = |link: Link| {
            let rule = Rule {
                cut: link.cut,
                delay: Duration::from_millis(link.delay_ms.into()),
                jitter: Duration::from_millis(link.jitter_ms.into()),
                loss: link.loss,
                duplicate: link.duplicate,
            };
            (link.from, rule)
        };
        let rules: HashMap<u32, Rule> = request.into_inner().links.into_iter().map(rule).collect();
        self.inner().overlay().map_err(failed)?.set_rules(rules);
        Ok(Response::new(Done {}))
    }

    async fn shift_clock(&self, request: Request<ShiftClockRequest>) -> Answer<Done> {
        let by = request.into_inner().by_ms;
        let mut inner = self.inner();
        move_clock(by).map_err(failed)?;
        inner.clock_off += by;
        Ok(Response::new(Done {}))
    }

    async fn drive(&self, request: Request<DriveRequest>) -> Answer<Done> {
        let path = std::path::PathBuf::from(request.into_inner().path);
        if !path.is_absolute() || path.parent().is_none() {
            return Err(Status::invalid_argument("a drive is mounted at an absolute path, and not at the root"));
        }
        let service = self.clone();
        let mounted = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let mut inner = service.inner();
            match &inner.drive {
                Some(drive) if drive.path == path => {}
                Some(drive) => return Err(anyhow!("the drive is mounted at {} already", drive.path.display())),
                None => inner.drive = Some(Arc::new(Drive::mount(&path)?)),
            }
            Ok(())
        });
        mounted.await.map_err(|error| failed(error.into()))?.map_err(failed)?;
        Ok(Response::new(Done {}))
    }

    async fn cut_drive(&self, request: Request<CutDriveRequest>) -> Answer<DriveCut> {
        let CutDriveRequest { keep, in_order, seed } = request.into_inner();
        let drive = self.inner().drive.clone();
        let drive = drive.ok_or_else(|| Status::failed_precondition("the machine has no drive of the app's own"))?;
        let cut = tokio::task::spawn_blocking(move || drive.cut(Cut { keep, in_order, seed }));
        let (held, kept) = cut.await.map_err(|error| failed(error.into()))?.map_err(failed)?;
        Ok(Response::new(DriveCut { held: held as u64, kept: kept as u64 }))
    }

    async fn run(&self, request: Request<RunRequest>) -> Answer<Done> {
        let request = request.into_inner();
        let mut inner = self.inner();
        // It would freeze before it has started, with whoever starts it waiting for it, and nobody left to let it go.
        if inner.hold.is_some() {
            return Err(Status::failed_precondition("the machine is held: nothing can be started in it now"));
        }
        inner.app.run(&request.name, &request.argv, request.env).map_err(failed)?;
        Ok(Response::new(Done {}))
    }

    async fn kill(&self, request: Request<KillRequest>) -> Answer<Killed> {
        let request = request.into_inner();
        tokio::time::sleep(Duration::from_millis(request.after_ms.into())).await;
        let was_running = self.inner().app.signal(&request.name, request.signal).map_err(failed)?.is_some();
        let until = Instant::now() + Duration::from_secs(20);
        while request.wait && !self.inner().app.ended(&request.name).map_err(failed)? {
            if Instant::now() > until {
                return Err(Status::deadline_exceeded(format!("{} did not end within 20 s", request.name)));
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        Ok(Response::new(Killed { was_running }))
    }

    async fn exec(&self, request: Request<ExecRequest>) -> Answer<ExecAnswer> {
        let request = request.into_inner();
        let [program, args @ ..] = request.argv.as_slice() else {
            return Err(Status::invalid_argument("no command to run"));
        };
        let mut command = tokio::process::Command::new(program);
        command.args(args).stdin(std::process::Stdio::null()).kill_on_drop(true);
        match tokio::time::timeout(Duration::from_millis(request.timeout_ms.max(1).into()), command.output()).await {
            Err(_) => Ok(Response::new(ExecAnswer { code: -1, timed_out: true, ..ExecAnswer::default() })),
            Ok(Err(error)) => Err(failed(anyhow::Error::from(error).context(format!("running {program}")))),
            Ok(Ok(output)) => Ok(Response::new(ExecAnswer {
                code: output.status.code().unwrap_or(-1),
                stdout: output.stdout,
                stderr: output.stderr,
                timed_out: false,
            })),
        }
    }

    async fn status(&self, _: Request<StatusRequest>) -> Answer<StatusAnswer> {
        use std::sync::atomic::Ordering::Relaxed;
        let mut inner = self.inner();
        let programs = inner.app.programs().into_iter();
        let programs = programs.map(|(name, pid, code)| Program { name, running: code.is_none(), pid, code }).collect();
        let mut answer = StatusAnswer {
            held: inner.hold.is_some(),
            epoch: inner.epoch,
            programs,
            sequence: snapshot::sequence(),
            flows: inner.flows(),
            ..StatusAnswer::default()
        };
        if let Some(overlay) = &inner.overlay {
            answer.index = overlay.index;
            answer.life = overlay.life;
            answer.universe = overlay.universe();
            answer.sent = overlay.counts.sent.load(Relaxed);
            answer.delivered = overlay.counts.delivered.load(Relaxed);
            answer.dropped = overlay.counts.dropped.load(Relaxed);
            answer.waiting = overlay.waiting() as u64;
        }
        Ok(Response::new(answer))
    }
}

#[tonic::async_trait]
impl Guest for Service {
    async fn configure(&self, request: Request<ConfigureRequest>) -> Answer<ConfigureAnswer> {
        println!("configured for machine {}", request.into_inner().machine);
        Ok(Response::new(ConfigureAnswer { configured: true }))
    }

    async fn hook(&self, request: Request<HookRequest>) -> Answer<HookAnswer> {
        println!("told {}", request.into_inner().moment().as_str_name());
        Ok(Response::new(HookAnswer { done: true }))
    }
}

#[tokio::main(worker_threads = 2)]
async fn main() -> anyhow::Result<()> {
    let socket = std::env::args().next_back().context("init gives the socket's path as the last argument")?;
    match std::fs::remove_file(&socket) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    let inner =
        Inner { app: App::new()?, overlay: None, drive: None, hold: None, epoch: 0, ran_out: None, clock_off: 0 };
    let service = Service(Arc::new(Mutex::new(inner)));
    let listener = UnixListener::bind(&socket)?;
    println!("the agent serves on {socket}");
    tonic::transport::Server::builder()
        .add_service(GuestServer::new(service.clone()))
        .add_service(AgentServer::new(service))
        .serve_with_incoming(UnixListenerStream::new(listener))
        .await?;
    Ok(())
}
