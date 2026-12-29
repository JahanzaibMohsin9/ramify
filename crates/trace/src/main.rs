//! ramify-trace: which functions of a program are called?
//!
//!   ramify-trace list PROGRAM                    every function that would be watched
//!   ramify-trace watch PROGRAM SECONDS [MOST]    counts for a while, and says "calls first-at-ms function" of each that
//!                                                was called; MOST leaves out what is called more often than that a
//!                                                second in a first look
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
    let all = symbols::functions(&std::fs::read(path)?)?;
    let mut functions: Vec<_> = all.into_iter().filter(|one| symbols::is_of_the_program(&one.name)).collect();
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

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["list", program] => {
            let all = symbols::functions(&std::fs::read(program)?)?;
            for one in all.iter().filter(|one| symbols::is_of_the_program(&one.name)) {
                println!("{:#x} {}", one.offset, one.name);
            }
            Ok(())
        }
        #[cfg(target_os = "linux")]
        ["watch", program, seconds] => watch(program, seconds, None),
        #[cfg(target_os = "linux")]
        ["watch", program, seconds, most] => watch(program, seconds, Some(most)),
        _ => anyhow::bail!("see the head of its source for how to use it"),
    }
}
