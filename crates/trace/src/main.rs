//! ramify-trace: which functions of a program are called?
//!
//!   ramify-trace list PROGRAM                    every function that would be watched
//!   ramify-trace watch PROGRAM SECONDS [MOST]    counts for a while, and says "calls first-at-ms function" of each that
//!                                                was called; MOST leaves out what is called more often than that a
//!                                                second in a first look
//!   ramify-trace start PROGRAM [SKIP]            counts from now on, and comes back once it does; again is no harm.
//!                                                SKIP is a file with the functions to leave alone, one a line
//!   ramify-trace read PROGRAM                    what that has counted: "now NS", then "calls first-ns last-ns function"
//!   ramify-trace log PROGRAM                     every call in the order they came: "now NS", "lost COUNT", then
//!                                                for each that was called "f NUMBER function" and, with the
//!                                                callers of its last call, "l NUMBER caller<tab>its caller...", then
//!                                                "NS NUMBER" for each call
//!
//! It takes root, x86-64, and a kernel of 6.6 or newer.

#[cfg(target_os = "linux")]
mod count;
mod symbols;

use anyhow::Result;

#[cfg(target_os = "linux")]
fn watch(program: &str, seconds: &str, most: Option<&str>) -> Result<()> {
    use std::time::{Duration, Instant};
    let path = std::path::Path::new(program);
    let all = symbols::program(&std::fs::read(path)?)?.functions;
    let mut functions: Vec<_> = all.into_iter().filter(|one| one.own).collect();
    if let Some(most) = most {
        let most: u64 = most.parse()?;
        let first = count::Counter::attach(path, &functions)?;
        std::thread::sleep(Duration::from_secs(1));
        let calls = first.read()?;
        drop(first);
        let before = functions.len();
        let mut calls = calls.iter();
        functions.retain(|_| calls.next().is_none_or(|calls| calls.count <= most));
        eprintln!("left out {} functions that are called more than {most} times a second", before - functions.len());
    }
    let started = Instant::now();
    let counter = count::Counter::attach(path, &functions)?;
    eprintln!("watching {} functions, attached within {:?}", functions.len(), started.elapsed());
    std::thread::sleep(Duration::from_secs_f64(seconds.parse()?));
    let calls = counter.read()?;
    let start = calls.iter().filter(|calls| calls.count > 0).map(|calls| calls.first_ns).min().unwrap_or(0);
    for (function, calls) in functions.iter().zip(&calls).filter(|(_, calls)| calls.count > 0) {
        println!("{} {} {}", calls.count, calls.first_ns.saturating_sub(start) / 1_000_000, function.name);
    }
    Ok(())
}

/// Where the one that counts for a program is asked.
#[cfg(target_os = "linux")]
fn socket(program: &str) -> std::path::PathBuf {
    let name: String = program.chars().map(|one| if one.is_ascii_alphanumeric() { one } else { '-' }).collect();
    std::path::Path::new("/run").join(format!("ramify-trace{name}"))
}

/// Counts until it is ended, and tells whoever connects.
#[cfg(target_os = "linux")]
fn serve(program: &str, skip: Option<&str>) -> Result<()> {
    use std::io::{BufRead, BufReader, Write};
    let path = std::path::Path::new(program);
    let whole = symbols::program(&std::fs::read(path)?)?;
    let all = &whole.functions;
    let mut functions = all.clone();
    let skip = skip.map(std::fs::read_to_string).transpose()?.unwrap_or_default();
    let skip: std::collections::HashSet<&str> = skip.lines().collect();
    functions.retain(|one| one.own && !skip.contains(one.name.as_str()));
    let counter = count::Counter::attach(path, &functions)?;
    let socket = socket(program);
    let _ = std::fs::remove_file(&socket);
    // Whoever sees the socket can take it that everything is counted.
    for asked in std::os::unix::net::UnixListener::bind(&socket)?.incoming() {
        let mut asked = asked?;
        let mut what = String::new();
        let _ = BufReader::new(&asked).read_line(&mut what);
        let mut text = format!("now {}\n", count::now());
        if what == "left\n" {
            text.clear();
            for number in &counter.left {
                text += &format!("{}\n", functions[*number].name);
            }
            let _ = asked.write_all(text.as_bytes());
            continue;
        }
        if what == "log\n" {
            let (log, lost) = counter.log()?;
            let calls = counter.read()?;
            text += &format!("lost {lost}\n");
            let called: std::collections::BTreeSet<u64> = log.iter().map(|call| call[1]).collect();
            for number in called {
                text += &format!("f {number} {}\n", functions[number as usize].name);
                let callers = counter.callers(&calls[number as usize], &functions[number as usize], &whole);
                // A caller goes on after the call, which may be its last instruction.
                let callers = callers.iter().filter_map(|on| symbols::at(all, on.saturating_sub(1)));
                let callers: Vec<&str> = callers.filter(|one| one.own).map(|one| one.name.as_str()).collect();
                text += &format!("l {number} {}\n", callers.join("\t"));
            }
            for [at, number] in log {
                text += &format!("{at} {number}\n");
            }
            let _ = asked.write_all(text.as_bytes());
            continue;
        }
        for (function, calls) in functions.iter().zip(counter.read()?).filter(|(_, calls)| calls.count > 0) {
            text += &format!("{} {} {} {}\n", calls.count, calls.first_ns, calls.last_ns, function.name);
        }
        let _ = asked.write_all(text.as_bytes());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn read(program: &str, what: &str) -> Result<String> {
    let mut text = String::new();
    let mut stream = std::os::unix::net::UnixStream::connect(socket(program))?;
    std::io::Write::write_all(&mut stream, format!("{what}\n").as_bytes())?;
    std::io::Read::read_to_string(&mut stream, &mut text)?;
    Ok(text)
}

#[cfg(target_os = "linux")]
fn start(program: &str, skip: Option<&str>) -> Result<()> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    if read(program, "counts").is_ok() {
        return tell_left(program);
    }
    let log = std::fs::File::create("/run/ramify-trace.log")?;
    let mut serving = Command::new(std::env::current_exe()?);
    serving.args(["serve", program]).args(skip).stdin(Stdio::null()).stdout(Stdio::null()).stderr(log).process_group(0);
    let mut serving = serving.spawn()?;
    let started = Instant::now();
    while read(program, "counts").is_err() {
        if serving.try_wait()?.is_some() || started.elapsed() > Duration::from_secs(20) {
            anyhow::bail!("it does not count: {}", std::fs::read_to_string("/run/ramify-trace.log")?.trim());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    tell_left(program)
}

/// Prints which functions the kernel cannot watch.
#[cfg(target_os = "linux")]
fn tell_left(program: &str) -> Result<()> {
    print!("{}", read(program, "left")?);
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["list", program] => {
            let all = symbols::program(&std::fs::read(program)?)?.functions;
            for one in all.iter().filter(|one| one.own) {
                println!("{:#x} {}", one.offset, one.name);
            }
            Ok(())
        }
        #[cfg(target_os = "linux")]
        ["watch", program, seconds] => watch(program, seconds, None),
        #[cfg(target_os = "linux")]
        ["watch", program, seconds, most] => watch(program, seconds, Some(most)),
        #[cfg(target_os = "linux")]
        ["start", program] => start(program, None),
        #[cfg(target_os = "linux")]
        ["start", program, skip] => start(program, Some(skip)),
        #[cfg(target_os = "linux")]
        ["serve", program] => serve(program, None),
        #[cfg(target_os = "linux")]
        ["serve", program, skip] => serve(program, Some(skip)),
        #[cfg(target_os = "linux")]
        ["read", program] => {
            print!("{}", read(program, "counts")?);
            Ok(())
        }
        #[cfg(target_os = "linux")]
        ["log", program] => {
            print!("{}", read(program, "log")?);
            Ok(())
        }
        _ => anyhow::bail!("see the head of its source for how to use it"),
    }
}
