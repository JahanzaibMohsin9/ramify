//! The part of a capture or a fork that one server does: the one that a machine runs on has its tap and its monitor.
//! Whoever asks for the capture speaks with a part on each server, in the words below.
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::cut::{Cut, Place, Sent, Went};
use crate::fork::{self, Paths, Word};
use crate::host;
use crate::wire::Packet;

/// A machine to capture, as a part is told of it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Member {
    pub id: String,
    pub net: String,
    /// The addresses it is known by: in a fork the one that it had, and the one that Virtax carries.
    pub addresses: [Ipv4Addr; 2],
    /// Whether it runs on the part's own server.
    pub here: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Ask {
    /// What its clock says, to compare the servers' times.
    Clock,
    /// The address of the gateway, as this machine's tap has it.
    Gateway { id: String, net: String },
    /// To put the programs of a capture in place.
    Arm { number: u32, members: Vec<Member> },
    /// To mark from now on what goes to other servers: all are armed.
    Colours,
    /// What it has sent to other servers before the cut. All machines are captured.
    Sent,
    /// What was sent to it, and to say what was under way when all of that has come.
    Expects(Vec<Sent>),
    /// To take the programs of the capture away: all are done, or it is given up, and then everything goes that waits.
    Leave,
    /// To take part in a fork under this name, of machines that had these addresses.
    Load { name: String, had: Vec<Ipv4Addr>, gateway: Ipv4Addr },
    /// To look for the tap of machine `at`, which is about to run on one of the servers under this address.
    Meet { at: usize, id: String, net: String, is: Ipv4Addr },
    /// Another server has it.
    Elsewhere { at: usize },
    /// To say when it has its network, a machine that boots a system of its own.
    Settle { at: usize },
    /// To give it what was under way, for it is ready.
    Ready { at: usize, card: Option<[u8; 6]>, under_way: Vec<Packet> },
    /// To give this to the machine that it is for: it waited on another server.
    Pass(Packet),
    /// To let go of the fork's programs, which stay: it is up.
    Up,
    /// To remove the programs of a fork.
    Forget { name: String },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Told {
    Clock(u64),
    Gateway(Ipv4Addr),
    Armed,
    Colours,
    /// A machine was captured and goes on.
    Captured {
        at: usize,
    },
    Sent(Vec<Sent>),
    /// The capture is done here, with what was under way for the machines here.
    Kept {
        under_way: Vec<Packet>,
        went: Vec<Went>,
    },
    Loaded,
    Met {
        at: usize,
    },
    Settled {
        at: usize,
    },
    Pass(Packet),
    Open {
        at: usize,
    },
    Up {
        lost: u32,
    },
    Forgotten,
    Failed(String),
}

type Tell = Arc<dyn Fn(Told) + Send + Sync>;

/// Does what it is asked until nobody asks any more. Whatever is unfinished then is given up.
pub fn serve(asks: &Receiver<Ask>, tell: &Tell) {
    if let Err(error) = served(asks, tell) {
        tell(Told::Failed(format!("{error:#}")));
    }
}

fn served(asks: &Receiver<Ask>, tell: &Tell) -> Result<()> {
    let (mut capture, mut forking) = (None::<Cut>, None::<Forking>);
    while let Ok(ask) = asks.recv() {
        let no_capture = || anyhow!("there is no capture");
        let no_fork = || anyhow!("there is no fork");
        match ask {
            Ask::Clock => tell(Told::Clock(clock())),
            Ask::Gateway { id, net } => tell(Told::Gateway(host::gateway(&host::seat(&id, &net)?.tap)?)),
            Ask::Arm { number, members } => capture = Some(arm(number, &members, tell)?),
            Ask::Colours => {
                capture.as_ref().ok_or_else(no_capture)?.colours();
                tell(Told::Colours);
            }
            Ask::Sent => tell(Told::Sent(capture.as_ref().ok_or_else(no_capture)?.sent()?)),
            Ask::Expects(sent) => {
                let capture = capture.as_mut().ok_or_else(no_capture)?;
                capture.expects(sent);
                let (under_way, went) = capture.finish()?;
                tell(Told::Kept { under_way, went });
            }
            Ask::Leave => drop(capture.take()),
            Ask::Load { name, had, gateway } => {
                forking = Some(Forking::load(&name, &had, gateway, tell)?);
                tell(Told::Loaded);
            }
            Ask::Meet { at, id, net, is } => forking.as_mut().ok_or_else(no_fork)?.meet(at, id, net, is, tell)?,
            Ask::Elsewhere { at } => forking.as_ref().ok_or_else(no_fork)?.elsewhere(at)?,
            Ask::Settle { at } => {
                let (peers, tell) = (forking.as_ref().ok_or_else(no_fork)?.paths()?.peers(), Arc::clone(tell));
                std::thread::spawn(move || {
                    Paths::settles(&peers, at);
                    tell(Told::Settled { at });
                });
            }
            Ask::Ready { at, card, under_way } => {
                forking.as_ref().ok_or_else(no_fork)?.says.send(Word::Ready { at, card, under_way })?;
            }
            Ask::Pass(packet) => forking.as_ref().ok_or_else(no_fork)?.says.send(Word::Pass(packet))?,
            Ask::Up => {
                let lost = forking.take().ok_or_else(no_fork)?.up()?;
                tell(Told::Up { lost });
            }
            Ask::Forget { name } => {
                fork::forget(&name)?;
                tell(Told::Forgotten);
            }
        }
    }
    Ok(())
}

/// The kernel's clock, which its programs tell the time by.
#[must_use]
pub fn clock() -> u64 {
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: one structure, which outlives the call.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut now) };
    now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
}

fn arm(number: u32, members: &[Member], tell: &Tell) -> Result<Cut> {
    let places = members
        .iter()
        .map(|member| {
            let seat = member.here.then(|| host::seat(&member.id, &member.net)).transpose()?;
            Ok(Place { addresses: member.addresses, seat })
        })
        .collect::<Result<Vec<_>>>()?;
    let says = Arc::clone(tell);
    let cut = Cut::arm(number, &places, move |at| says(Told::Captured { at }))?;
    tell(Told::Armed);
    Ok(cut)
}

struct Forking {
    paths: Arc<Mutex<Paths>>,
    says: Sender<Word>,
    elsewhere: HashMap<usize, Arc<AtomicBool>>,
    serving: std::thread::JoinHandle<Result<()>>,
    machines: usize,
}

impl Forking {
    fn load(name: &str, had: &[Ipv4Addr], gateway: Ipv4Addr, tell: &Tell) -> Result<Self> {
        let mut paths = Paths::load(name)?;
        paths.tell(had, gateway)?;
        let waiting = paths.waiting()?;
        let (says, hears) = channel();
        let (tell, machines) = (Arc::clone(tell), had.len());
        let serving = std::thread::spawn(move || {
            let served = waiting.serve(machines, &hears, &|word| {
                match word {
                    Word::Open { at } => tell(Told::Open { at }),
                    Word::Pass(packet) => tell(Told::Pass(packet)),
                    other => bail!("{other:?} is not for others"),
                }
                Ok(())
            });
            if let Err(error) = &served {
                tell(Told::Failed(format!("{error:#}")));
            }
            served
        });
        Ok(Self { paths: Arc::new(Mutex::new(paths)), says, elsewhere: HashMap::new(), serving, machines })
    }

    fn paths(&self) -> Result<std::sync::MutexGuard<'_, Paths>> {
        self.paths.lock().map_err(|_| anyhow!("the programs of another machine failed"))
    }

    fn meet(&mut self, at: usize, id: String, net: String, is: Ipv4Addr, tell: &Tell) -> Result<()> {
        self.paths()?.is(at, is)?;
        let elsewhere = Arc::new(AtomicBool::new(false));
        self.elsewhere.insert(at, Arc::clone(&elsewhere));
        let (paths, says, tell) = (Arc::clone(&self.paths), self.says.clone(), Arc::clone(tell));
        std::thread::spawn(move || {
            let met = (|| {
                let until = Instant::now() + Duration::from_secs(60);
                let Some((tap, index)) = fork::tap_of(&id, &net, &elsewhere, until)? else { return Ok(()) };
                paths.lock().map_err(|_| anyhow!("the programs of another machine failed"))?.meet(at, &tap, index)?;
                says.send(Word::Here { at, tap: index })?;
                tell(Told::Met { at });
                anyhow::Ok(())
            })();
            if let Err(error) = met {
                tell(Told::Failed(format!("machine {id}: {error:#}")));
            }
        });
        Ok(())
    }

    fn elsewhere(&self, at: usize) -> Result<()> {
        if let Some(elsewhere) = self.elsewhere.get(&at) {
            elsewhere.store(true, SeqCst);
        }
        self.paths()?.elsewhere(at);
        self.says.send(Word::Elsewhere { at })?;
        Ok(())
    }

    /// Ends when nothing waits here any more, and says how many packets found no room.
    fn up(self) -> Result<u32> {
        self.says.send(Word::End)?;
        self.serving.join().map_err(|_| anyhow!("what kept the packets fell over"))??;
        self.paths.lock().map_err(|_| anyhow!("the programs of a machine failed"))?.lost(self.machines)
    }
}
