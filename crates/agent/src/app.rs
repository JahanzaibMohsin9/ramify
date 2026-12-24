//! The app's programs: started, signalled, and frozen together. Each has a cgroup of its own within the app's, so that a
//! signal reaches all of it: a server behind a shell, or one of many processes, too.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

const HOME: &str = "/run/ramify";
const LOGS: &str = "/var/log/ramify";

/// What a program ended with: its exit code, or 128 and the signal that ended it, as a shell has it.
pub fn code(status: ExitStatus) -> i32 {
    status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

pub struct App {
    group: PathBuf,
    programs: BTreeMap<String, Child>,
}

impl App {
    pub fn new() -> Result<Self> {
        let tree = Path::new(HOME).join("cgroup");
        fs::create_dir_all(&tree)?;
        fs::create_dir_all(LOGS)?;
        if !tree.join("cgroup.procs").exists() {
            let at = std::ffi::CString::new(tree.as_os_str().as_encoded_bytes())?;
            // SAFETY: every string is terminated and lives through the call; cgroup2 takes no data.
            let answer =
                unsafe { libc::mount(c"none".as_ptr(), at.as_ptr(), c"cgroup2".as_ptr(), 0, std::ptr::null()) };
            if answer != 0 {
                return Err(std::io::Error::last_os_error()).context("mounting the cgroup tree");
            }
        }
        let group = tree.join("ramify-app");
        fs::create_dir_all(&group)?;
        let app = Self { group, programs: BTreeMap::new() };
        // An agent that died while it held the app left it frozen, and nobody else knows of that freeze.
        app.thaw()?;
        Ok(app)
    }

    /// Stops every program of the app where it is. When it returns, none of them runs.
    pub fn freeze(&self) -> Result<()> {
        self.turn("1", "frozen 1")
    }

    pub fn thaw(&self) -> Result<()> {
        self.turn("0", "frozen 0")
    }

    fn turn(&self, to: &str, until: &str) -> Result<()> {
        fs::write(self.group.join("cgroup.freeze"), to).context("the app's freezer")?;
        let events = self.group.join("cgroup.events");
        let started = Instant::now();
        while !fs::read_to_string(&events)?.lines().any(|line| line == until) {
            if started.elapsed() > Duration::from_secs(5) {
                bail!("the app did not get to \"{until}\" within 5 s: {}", self.waiting().join(", "));
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        Ok(())
    }

    /// The app's threads that wait in the kernel, which no freeze can interrupt, and what for.
    fn waiting(&self) -> Vec<String> {
        let groups = self.programs.keys().map(|name| self.group_of(name));
        let threads: String = groups.flat_map(|group| fs::read_to_string(group.join("cgroup.procs"))).collect();
        let of = |process: &str| fs::read_dir(format!("/proc/{process}/task")).into_iter().flatten().flatten();
        let mut found = Vec::new();
        for thread in threads.lines().flat_map(of) {
            let read = |what: &str| fs::read_to_string(thread.path().join(what)).unwrap_or_default();
            // The state follows the name, which is in brackets and may hold anything.
            if read("stat").rsplit(") ").next().is_some_and(|rest| rest.starts_with('D')) {
                found.push(format!("{} in {}", read("comm").trim(), read("wchan")));
            }
        }
        found
    }

    /// The mark before the name keeps it clear of the kernel's own files there.
    fn group_of(&self, name: &str) -> PathBuf {
        self.group.join(format!("app-{name}"))
    }

    pub fn run(&mut self, name: &str, argv: &[String], env: impl IntoIterator<Item = (String, String)>) -> Result<()> {
        let [program, args @ ..] = argv else { bail!("no program to run") };
        if name.is_empty() || name.contains(['/', '\0']) {
            bail!("{name:?} cannot name a program");
        }
        if let Some(child) = self.programs.get_mut(name)
            && child.try_wait()?.is_none()
        {
            bail!("{name} runs already");
        }
        let log: File =
            OpenOptions::new().create(true).append(true).open(Path::new(LOGS).join(format!("{name}.log")))?;
        let group = self.group_of(name);
        fs::create_dir_all(&group)?;
        let procs = std::ffi::CString::new(group.join("cgroup.procs").as_os_str().as_encoded_bytes())?;
        let mut command = Command::new(program);
        command.args(args).envs(env).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
        // SAFETY: only async-signal-safe calls run between fork and exec. The program joins its group itself,
        // before it runs, so nothing of it is ever outside the freezer.
        unsafe {
            command.pre_exec(move || {
                let fd = libc::open(procs.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
                if fd < 0 || libc::write(fd, c"0".as_ptr().cast(), 1) != 1 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::close(fd);
                libc::setsid();
                Ok(())
            });
        }
        let child = command.spawn().with_context(|| format!("starting {program}"))?;
        self.programs.insert(name.to_owned(), child);
        Ok(())
    }

    /// Signals every process of a program, and answers the pid of its first when that was running.
    pub fn signal(&mut self, name: &str, signal: i32) -> Result<Option<i32>> {
        let group = self.group_of(name);
        let Some(child) = self.programs.get_mut(name) else { bail!("no program is named {name}") };
        if child.try_wait()?.is_some() {
            return Ok(None);
        }
        let pid = child.id() as i32;
        if signal == libc::SIGKILL {
            fs::write(group.join("cgroup.kill"), "1").with_context(|| format!("killing {name}"))?;
            return Ok(Some(pid));
        }
        // One that was started while the others were signalled is found by looking again.
        let mut reached = BTreeSet::new();
        loop {
            let processes = fs::read_to_string(group.join("cgroup.procs"))?;
            let new: Vec<i32> =
                processes.lines().flat_map(str::parse).filter(|process| reached.insert(*process)).collect();
            if new.is_empty() {
                return Ok(Some(pid));
            }
            for process in new {
                // SAFETY: plain system call. One that has ended since it was listed is no loss.
                if unsafe { libc::kill(process, signal) } != 0 {
                    let error = std::io::Error::last_os_error();
                    if error.raw_os_error() != Some(libc::ESRCH) {
                        return Err(error).with_context(|| format!("signalling {name}"));
                    }
                }
            }
        }
    }

    /// Whether nothing of a program runs any more.
    pub fn ended(&mut self, name: &str) -> Result<bool> {
        let events = self.group_of(name).join("cgroup.events");
        Ok(match self.programs.get_mut(name) {
            Some(child) => {
                child.try_wait()?.is_some() && fs::read_to_string(events)?.lines().any(|line| line == "populated 0")
            }
            None => true,
        })
    }

    /// Each program: its name, its pid, and its exit code once it has ended (128 and the signal, when one ended it).
    pub fn programs(&mut self) -> Vec<(String, i32, Option<i32>)> {
        let of = |(name, child): (&String, &mut Child)| {
            let ended = child.try_wait().ok().flatten();
            (name.clone(), child.id() as i32, ended.map(code))
        };
        self.programs.iter_mut().map(of).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn states(app: &App) -> Vec<String> {
        let processes = fs::read_to_string(app.group_of("many").join("cgroup.procs")).unwrap();
        let state = |process: &str| {
            let stat = fs::read_to_string(format!("/proc/{process}/stat")).unwrap();
            stat.rsplit(") ").next().unwrap()[..1].to_owned()
        };
        processes.lines().map(state).collect()
    }

    fn until(what: &str, mut holds: impl FnMut() -> bool) {
        let started = Instant::now();
        while !holds() {
            assert!(started.elapsed() < Duration::from_secs(5), "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    #[ignore = "needs root, for a cgroup"]
    fn a_signal_reaches_every_process_of_a_program() {
        let mut app = App::new().unwrap();
        let argv = ["/bin/sh", "-c", "sleep 60 & setsid sleep 60 & wait"].map(str::to_owned);
        app.run("many", &argv, []).unwrap();
        until("three processes run", || states(&app) == ["S", "S", "S"]);

        app.signal("many", libc::SIGSTOP).unwrap().unwrap();
        until("all three are stopped", || states(&app) == ["T", "T", "T"]);
        app.freeze().unwrap();
        app.thaw().unwrap();
        app.signal("many", libc::SIGCONT).unwrap().unwrap();
        until("all three run on", || states(&app) == ["S", "S", "S"]);

        assert!(!app.ended("many").unwrap());
        app.signal("many", libc::SIGKILL).unwrap().unwrap();
        until("nothing of it is left", || app.ended("many").unwrap());
        assert!(states(&app).is_empty());
        app.run("many", &argv, []).unwrap();
        app.signal("many", libc::SIGKILL).unwrap().unwrap();
        until("nor of the next", || app.ended("many").unwrap());
    }
}
