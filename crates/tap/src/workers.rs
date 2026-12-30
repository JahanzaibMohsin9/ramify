//! The servers that take part, as whoever asks for a capture or a fork reaches them: one in this process, the others by
//! a command each, such as `ssh`, that runs `ramify-tap part` there and carries its words.
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::part::{self, Ask, Told};

/// A server that is not this one: its name in the cluster, and the command that runs `ramify-tap` there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Far {
    pub worker: String,
    pub command: Vec<String>,
}

impl std::str::FromStr for Far {
    type Err = anyhow::Error;

    /// Reads `worker-1=ssh me@10.0.0.4 sudo ramify-tap`.
    fn from_str(said: &str) -> Result<Self> {
        let (worker, command) = said.split_once('=').context("say it as NAME=COMMAND")?;
        let command: Vec<String> = command.split_whitespace().map(str::to_owned).collect();
        if worker.trim().is_empty() || command.is_empty() {
            bail!("say it as NAME=COMMAND");
        }
        Ok(Self { worker: worker.trim().to_owned(), command })
    }
}

struct Part {
    worker: String,
    asks: std::sync::mpsc::Sender<Ask>,
    child: Option<Child>,
}

pub struct Workers {
    parts: Vec<Part>,
    hears: UnboundedReceiver<(usize, Told)>,
}

impl Workers {
    /// Reaches these servers. One that no command is known for is this one.
    pub fn reach<'a>(workers: impl IntoIterator<Item = &'a str>, far: &[Far]) -> Result<Self> {
        let (tells, hears) = unbounded_channel();
        let mut parts: Vec<Part> = Vec::new();
        for worker in workers {
            if parts.iter().any(|part| part.worker == worker) {
                continue;
            }
            let at = parts.len();
            let (asks, child) = match far.iter().find(|far| far.worker == worker) {
                Some(far) => {
                    let (asks, child) = away(at, far, &tells).with_context(|| format!("reaching {worker}"))?;
                    (asks, Some(child))
                }
                None if parts.iter().any(|part| part.child.is_none()) => bail!(
                    "machines are on {worker} too: say how ramify-tap runs there, as --worker '{worker}=ssh ... ramify-tap'"
                ),
                None => (here(at, &tells), None),
            };
            parts.push(Part { worker: worker.to_owned(), asks, child });
        }
        Ok(Self { parts, hears })
    }

    #[must_use]
    pub fn count(&self) -> usize {
        self.parts.len()
    }

    /// Which part is on this server.
    pub fn on(&self, worker: &str) -> Result<usize> {
        self.parts.iter().position(|part| part.worker == worker).with_context(|| format!("{worker} takes no part"))
    }

    pub fn ask(&self, part: usize, ask: Ask) -> Result<()> {
        let part = &self.parts[part];
        part.asks.send(ask).map_err(|_| anyhow!("{} is gone", part.worker))
    }

    /// Asks all of them.
    pub fn ask_all(&self, ask: impl Fn(usize) -> Ask) -> Result<()> {
        (0..self.parts.len()).try_for_each(|part| self.ask(part, ask(part)))
    }

    /// The next word of one of them. What failed there fails here.
    pub async fn next(&mut self, within: Duration) -> Result<(usize, Told)> {
        let said = tokio::time::timeout(within, self.hears.recv()).await;
        match said.context("a server does not answer")?.context("no server is left")? {
            (part, Told::Failed(why)) => bail!("{}: {why}", self.parts[part].worker),
            said => Ok(said),
        }
    }

    /// Waits until each has given one answer that `is` takes.
    pub async fn each<T>(&mut self, within: Duration, is: impl Fn(Told) -> Option<T>) -> Result<Vec<T>> {
        let mut said: Vec<Option<T>> = self.parts.iter().map(|_| None).collect();
        while said.iter().any(Option::is_none) {
            let (part, told) = self.next(within).await?;
            let short = format!("{told:.60?}");
            said[part] = Some(is(told).with_context(|| format!("not the answer that was asked for: {short}"))?);
        }
        Ok(said.into_iter().flatten().collect())
    }

    /// How far each server's clock is ahead of the first one's, in nanoseconds.
    pub async fn clocks(&mut self) -> Result<Vec<i64>> {
        let mut ahead = Vec::new();
        for part in 0..self.parts.len() {
            let mut best = (u64::MAX, 0);
            for _ in 0..5 {
                let before = part::clock();
                self.ask(part, Ask::Clock)?;
                let (_, Told::Clock(there)) = self.next(Duration::from_secs(10)).await? else {
                    bail!("a server did not say what time it is");
                };
                let after = part::clock();
                best = best.min((after - before, there as i64 - (before + (after - before) / 2) as i64));
            }
            ahead.push(best.1);
        }
        let first = ahead.first().copied().unwrap_or_default();
        Ok(ahead.into_iter().map(|ahead| ahead - first).collect())
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        for part in self.parts.drain(..) {
            // It ends when nobody asks any more, and lets everything go before.
            drop(part.asks);
            let Some(mut child) = part.child else { continue };
            let until = Instant::now() + Duration::from_secs(10);
            while matches!(child.try_wait(), Ok(None)) {
                if Instant::now() > until {
                    // Its line is dead. The part over there notices that by itself.
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

fn here(at: usize, tells: &UnboundedSender<(usize, Told)>) -> std::sync::mpsc::Sender<Ask> {
    let ((asks, hears), tells) = (std::sync::mpsc::channel(), tells.clone());
    let tell: Arc<dyn Fn(Told) + Send + Sync> = Arc::new(move |told| {
        let _ = tells.send((at, told));
    });
    std::thread::spawn(move || part::serve(&hears, &tell));
    asks
}

fn away(at: usize, far: &Far, tells: &UnboundedSender<(usize, Told)>) -> Result<(std::sync::mpsc::Sender<Ask>, Child)> {
    let mut child = Command::new(&far.command[0])
        .args(&far.command[1..])
        .arg("part")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("running {}", far.command[0]))?;
    let mut into = child.stdin.take().context("it has no input")?;
    let from = BufReader::new(child.stdout.take().context("it has no output")?);
    let (asks, hears) = std::sync::mpsc::channel::<Ask>();
    std::thread::spawn(move || {
        while let Ok(ask) = hears.recv() {
            let Ok(mut line) = serde_json::to_vec(&ask) else { return };
            line.push(b'\n');
            if into.write_all(&line).is_err() {
                return;
            }
        }
    });
    let tells = tells.clone();
    std::thread::spawn(move || {
        for line in from.lines() {
            let told = line.map_err(anyhow::Error::from).and_then(|line| Ok(serde_json::from_str(&line)?));
            let told = told.unwrap_or_else(|error| Told::Failed(format!("its words are not understood: {error}")));
            if tells.send((at, told)).is_err() {
                return;
            }
        }
        let _ = tells.send((at, Told::Failed("it has ended".into())));
    });
    Ok((asks, child))
}

/// Serves whoever started this process with `ramify-tap part`, over its input and output.
pub fn served() -> Result<()> {
    let (asks, hears) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { return };
            match serde_json::from_str(&line) {
                Ok(ask) => {
                    if asks.send(ask).is_err() {
                        return;
                    }
                }
                Err(error) => return eprintln!("a word that is not understood: {error}"),
            }
        }
    });
    let tell: Arc<dyn Fn(Told) + Send + Sync> = Arc::new(|told| {
        let Ok(mut line) = serde_json::to_vec(&told) else { return };
        line.push(b'\n');
        let mut out = std::io::stdout().lock();
        // Nobody listens any more: the input has ended too, and that ends it all.
        let _ = out.write_all(&line).and_then(|()| out.flush());
    });
    part::serve(&hears, &tell);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_is_said_as_a_name_and_a_command() {
        let far: Far = "worker-1=ssh me@10.0.0.4 sudo ramify-tap".parse().unwrap();
        assert_eq!(far.worker, "worker-1");
        assert_eq!(far.command, ["ssh", "me@10.0.0.4", "sudo", "ramify-tap"]);
        assert!(
            "worker-1".parse::<Far>().is_err() && "worker-1=".parse::<Far>().is_err() && "=ssh".parse::<Far>().is_err()
        );
    }
}
