//! One machine of a cluster, and the agent inside it.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use prost::Message;
use ramify_wire::SERVICE;
use ramify_wire::agent::*;
use tokio_stream::StreamExt;
use virtax::{Bytes, Client, MachineId};

#[derive(Clone, Debug)]
pub struct Member {
    pub index: u32,
    pub id: MachineId,
    client: Client,
}

impl Member {
    #[must_use]
    pub fn new(client: &Client, index: u32, id: MachineId) -> Self {
        Self { index, id, client: client.clone() }
    }

    /// One call to the agent. It goes through Virtax's own API, so it needs no network path into the machine: a
    /// closed gate or a partition never cuts the coordinator off.
    async fn call<A: Message + Default>(&self, method: &str, request: impl Message, within: Duration) -> Result<A> {
        let asked = async {
            let request = tokio_stream::once(request.encode_to_vec());
            let mut answer =
                self.client.machine(&self.id).call(SERVICE, format!("/ramify.Agent/{method}"), request).await?;
            match answer.next().await {
                Some(message) => Ok(A::decode(message?.as_slice())?),
                None => bail!("the agent ended the call without an answer"),
            }
        };
        let answer = tokio::time::timeout(within, asked).await;
        answer
            .unwrap_or_else(|_| Err(anyhow::anyhow!("no answer within {within:?}")))
            .with_context(|| format!("{method} on member {} ({})", self.index, self.id))
    }

    /// Waits until the agent serves: init starts it at the same time as the machine's own program.
    pub async fn agent_ready(&self) -> Result<StatusAnswer> {
        let started = tokio::time::Instant::now();
        loop {
            match self.status().await {
                Ok(status) => return Ok(status),
                Err(error) if started.elapsed() > Duration::from_secs(20) => {
                    return Err(error)
                        .context("the agent never came up; is the cluster set up with the ramify service?");
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    }

    pub async fn status(&self) -> Result<StatusAnswer> {
        self.call("Status", StatusRequest {}, Duration::from_secs(5)).await
    }

    pub async fn setup(&self) -> Result<Done> {
        self.call("Setup", SetupRequest { index: self.index }, Duration::from_secs(10)).await
    }

    pub async fn peers(&self, request: PeersRequest) -> Result<Done> {
        self.call("Peers", request, Duration::from_secs(10)).await
    }

    pub async fn freeze(&self, hold_at_most: Duration) -> Result<Frozen> {
        let hold_at_most_ms = hold_at_most.as_millis() as u32;
        self.call("Freeze", FreezeRequest { hold_at_most_ms }, Duration::from_secs(10)).await
    }

    pub async fn await_taken(&self, epoch: u64, within: Duration) -> Result<Taken> {
        let until = tokio::time::Instant::now() + within;
        loop {
            let left = until.saturating_duration_since(tokio::time::Instant::now());
            let request = AwaitTakenRequest { epoch, timeout_ms: left.as_millis() as u32 };
            match self.call("AwaitTaken", request, left + Duration::from_secs(5)).await {
                // Virtax refuses a call that comes just while the machine is paused for the snapshot itself.
                Err(error) if refused_for_now(&error) && !left.is_zero() => {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                answer => return answer,
            }
        }
    }

    pub async fn release(&self, epoch: u64) -> Result<Released> {
        self.call("Release", ReleaseRequest { epoch }, Duration::from_secs(10)).await
    }

    pub async fn set_links(&self, links: Vec<Link>) -> Result<Done> {
        self.call("SetLinks", SetLinksRequest { links }, Duration::from_secs(10)).await
    }

    /// Has what these members send wait at this one, and lets go what the others sent.
    pub async fn hold(&self, from: Vec<u32>) -> Result<Done> {
        self.call("Hold", HoldRequest { from }, Duration::from_secs(10)).await
    }

    pub async fn shift_clock(&self, by_ms: i64) -> Result<Done> {
        self.call("ShiftClock", ShiftClockRequest { by_ms }, Duration::from_secs(10)).await
    }

    /// Mounts the drive of the app's own, or does nothing when it is there.
    pub async fn drive(&self, path: &str) -> Result<Done> {
        self.call("Drive", DriveRequest { path: path.into() }, Duration::from_secs(20)).await
    }

    pub async fn cut_drive(&self, request: CutDriveRequest) -> Result<DriveCut> {
        self.call("CutDrive", request, Duration::from_secs(20)).await
    }

    pub async fn run(&self, name: &str, argv: &[String]) -> Result<Done> {
        let request = RunRequest { name: name.into(), argv: argv.to_vec(), env: Default::default() };
        self.call("Run", request, Duration::from_secs(10)).await
    }

    /// Signals a program, and waits for its end when that is what the signal is for.
    pub async fn signal(&self, name: &str, signal: i32) -> Result<Killed> {
        let wait = matches!(signal, 9 | 15);
        let request = KillRequest { name: name.into(), signal, wait, after_ms: 0 };
        self.call("Kill", request, Duration::from_secs(30)).await
    }

    /// Puts a file into the machine, made to be run.
    pub async fn put(&self, path: &str, bytes: &[u8]) -> Result<()> {
        let size = Bytes::new(bytes.len() as u64);
        let chunks: Vec<Vec<u8>> = bytes.chunks(256 << 10).map(<[u8]>::to_vec).collect();
        let files = self.client.machine(&self.id).fs();
        let written = files.write(path, tokio_stream::iter(chunks), Some(0o755), Some(size)).await;
        written.map(drop).with_context(|| format!("writing {path} on member {}", self.index))
    }

    pub async fn exec(&self, argv: &[String], within: Duration) -> Result<ExecAnswer> {
        let request = ExecRequest { argv: argv.to_vec(), timeout_ms: within.as_millis() as u32 };
        self.call("Exec", request, within + Duration::from_secs(5)).await
    }

    /// What a command wrote, when it ended well.
    pub async fn output(&self, argv: &[&str], within: Duration) -> Result<String> {
        let argv: Vec<String> = argv.iter().map(|&arg| arg.to_owned()).collect();
        let answer = self.exec(&argv, within).await?;
        if answer.timed_out || answer.code != 0 {
            let said = String::from_utf8_lossy(&answer.stderr);
            bail!("{argv:?} on member {} ended with {}: {}", self.index, answer.code, said.trim());
        }
        Ok(String::from_utf8_lossy(&answer.stdout).trim().to_owned())
    }
}

fn refused_for_now(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref::<virtax::Error>(), Some(virtax::Error::Conflict(_)))
}
