//! What an exploration did, one JSON object a line, for the report and for walking back later.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::faults::Step;

/// A group point's id, written as people see it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Id(pub u64);

impl Serialize for Id {
    fn serialize<S: serde::Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        to.serialize_str(&crate::cluster::hex(self.0))
    }
}
impl<'de> Deserialize<'de> for Id {
    fn deserialize<D: serde::Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        let text = String::deserialize(from)?;
        u64::from_str_radix(&text, 16).map(Self).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Kept,
    Broken,
    Unsure,
    /// Ramify or Virtax failed, not the system under test.
    Failed,
}

/// What holding messages back did to the share of broken futures.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Less,
    More,
    Same,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Started {
        scenario: String,
        digest: String,
        root: Id,
        seed: u64,
        width: usize,
        kinds: Vec<String>,
        #[serde(default)]
        start: String,
    },
    /// A group point was taken at the end of a step.
    Point {
        branch: u32,
        id: Id,
        parent: Id,
        step: Step,
        held_ms: u64,
        on_the_wire: u64,
        #[serde(default)]
        repeated: u64,
    },
    Branch {
        branch: u32,
        from: Id,
        outcome: Outcome,
        words: String,
        took_ms: u64,
    },
    /// A promise was broken: the points that lead to it, from the last one known to be well.
    Finding {
        branch: u32,
        path: Vec<Id>,
        words: String,
    },
    /// How often futures that start here, with no further fault, end broken.
    Walked {
        id: Id,
        tries: u32,
        broken: u32,
        unsure: u32,
    },
    /// A group point taken within a step that was taken again to look closer: when in the step it was.
    Near {
        id: Id,
        when: String,
    },
    /// How often the step that leads to `to` breaks it when taken again.
    Again {
        from: Id,
        to: Id,
        step: Step,
        tries: u32,
        broken: u32,
        unsure: u32,
        /// Whether the share of broken futures rose by more than chance could explain.
        #[serde(default = "yes")]
        sure: bool,
    },
    /// How often the whole future of the finding ends broken when it is taken again in this way.
    Blamed {
        way: String,
        tries: u32,
        broken: u32,
        unsure: u32,
    },
    /// How often the step that did it still does, with what one member sends to another held back around the fault; with
    /// nothing held when `sender` and `receiver` are 0.
    Held {
        from: Id,
        step: Step,
        sender: u32,
        receiver: u32,
        around_ms: u64,
        tries: u32,
        broken: u32,
        unsure: u32,
        /// Whether that is more, or less, than with nothing held, by more than chance could explain.
        verdict: Verdict,
    },
    Ended {
        branches: u32,
        findings: u32,
        took_ms: u64,
    },
}

fn yes() -> bool {
    true
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Line {
    /// Milliseconds since 1970.
    pub at: u64,
    #[serde(flatten)]
    pub event: Event,
}

pub struct Journal {
    pub directory: PathBuf,
    file: Mutex<File>,
}

const FILE: &str = "events.jsonl";

impl Journal {
    /// A new one, in a directory of its own.
    pub fn create(under: &Path, name: &str) -> Result<Self> {
        let directory = under.join(format!("{name}-{}", now() / 1000));
        std::fs::create_dir_all(&directory)?;
        Self::open(&directory)
    }

    /// Goes on with the one in a directory.
    pub fn open(directory: &Path) -> Result<Self> {
        let path = directory.join(FILE);
        let file = OpenOptions::new().create(true).append(true).open(&path);
        let file = file.with_context(|| format!("opening {}", path.display()))?;
        Ok(Self { directory: directory.to_owned(), file: Mutex::new(file) })
    }

    pub fn write(&self, event: Event) -> Result<()> {
        let mut line = serde_json::to_vec(&Line { at: now(), event })?;
        line.push(b'\n');
        self.file.lock().unwrap_or_else(PoisonError::into_inner).write_all(&line).context("writing the journal")
    }

    pub fn read(directory: &Path) -> Result<Vec<Line>> {
        let path = directory.join(FILE);
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        text.lines().map(|line| serde_json::from_str(line).with_context(|| format!("in {line}"))).collect()
    }

    /// The points that lead to a finding, and its words: of the run's first finding, unless `of` names its branch.
    pub fn finding(lines: &[Line], of: Option<u32>) -> Result<(Vec<Id>, String)> {
        let found = lines.iter().find_map(|line| match &line.event {
            Event::Finding { branch, path, words } if of.is_none_or(|of| of == *branch) => {
                Some((path.clone(), words.clone()))
            }
            _ => None,
        });
        found.with_context(|| match of {
            Some(branch) => format!("branch {branch} of this run has no finding"),
            None => "the run has no finding".to_owned(),
        })
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::faults::Fault;

    #[test]
    fn an_event_reads_back_as_it_was_written() -> Result<()> {
        let fault = Some(Fault::Kill { program: "etcd".into(), member: 2, down: 70 });
        let step = Step { lasts: 1500, at: 12, fault };
        let event = Event::Point {
            branch: 3,
            id: Id(u64::MAX),
            parent: Id(1),
            step,
            held_ms: 100,
            on_the_wire: 0,
            repeated: 0,
        };
        let text = serde_json::to_string(&Line { at: 5, event })?;
        let back: Line = serde_json::from_str(&text)?;
        assert_eq!(serde_json::to_string(&back)?, text);
        assert!(text.contains(r#""id":"ffffffffffffffff""#), "{text}");
        Ok(())
    }

    #[test]
    fn a_finding_is_the_first_unless_its_branch_is_named() -> Result<()> {
        let found = |branch| Event::Finding { branch, path: vec![Id(branch.into())], words: format!("of {branch}") };
        let lines = [18, 40].map(|branch| Line { at: 0, event: found(branch) });
        assert_eq!(Journal::finding(&lines, None)?.1, "of 18");
        assert_eq!(Journal::finding(&lines, Some(40))?, (vec![Id(40)], "of 40".to_owned()));
        assert!(Journal::finding(&lines, Some(7)).is_err());
        assert!(Journal::finding(&[], None).is_err());
        Ok(())
    }
}
