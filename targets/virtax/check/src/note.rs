//! What the load asked for and what was acknowledged, kept on disk so that it outlives a power cut.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::Result;
use tokio::sync::watch;

pub enum Word {
    Made(String),
    Setting(String, u64),
    Set(String, u64),
    Removing(String),
    Removed(String),
}

/// What must be true of a network now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Known {
    /// It is there, with one of these values: more than one when a change went unanswered.
    There(Vec<u64>),
    Gone,
    Unsure,
}

#[derive(Default)]
struct Pending {
    text: String,
    /// How many times the text was taken to be written, counting the one it is taken for next.
    turn: u64,
}

pub struct Journal {
    pending: Arc<Mutex<Pending>>,
    written: watch::Receiver<u64>,
}

impl Journal {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let mut file: File = OpenOptions::new().create(true).append(true).open(path)?;
        // An earlier life may have ended in the middle of a line.
        file.write_all(b"\n")?;
        let pending = Arc::new(Mutex::new(Pending { text: String::new(), turn: 1 }));
        let (tell, written) = watch::channel(0);
        let taken = Arc::clone(&pending);
        std::thread::spawn(move || {
            loop {
                let (text, turn) = {
                    let mut pending = taken.lock().unwrap_or_else(PoisonError::into_inner);
                    pending.turn += 1;
                    (std::mem::take(&mut pending.text), pending.turn - 1)
                };
                if !text.is_empty() && file.write_all(text.as_bytes()).and_then(|()| file.sync_data()).is_err() {
                    // Nothing it would be told after this can be relied on.
                    std::process::exit(2);
                }
                if tell.send(turn).is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        Ok(Self { pending, written })
    }

    /// Notes it, and answers which writing it goes with.
    pub fn note(&self, word: Word) -> u64 {
        let line = match word {
            Word::Made(id) => format!("made {id}\n"),
            Word::Setting(id, value) => format!("setting {id} {value}\n"),
            Word::Set(id, value) => format!("set {id} {value}\n"),
            Word::Removing(id) => format!("removing {id}\n"),
            Word::Removed(id) => format!("removed {id}\n"),
        };
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        pending.text.push_str(&line);
        pending.turn
    }

    /// Notes it, and waits until it is on the disk.
    pub async fn noted(&self, word: Word) {
        let turn = self.note(word);
        let _ = self.written.clone().wait_for(|written| *written >= turn).await;
    }
}

pub fn read(path: impl AsRef<Path>) -> Result<BTreeMap<String, Known>> {
    Ok(understood(&std::fs::read_to_string(path)?))
}

fn understood(text: &str) -> BTreeMap<String, Known> {
    let mut known: BTreeMap<String, Known> = BTreeMap::new();
    // A last line without its end was cut short, and may have lost part of a number.
    let whole = text.rfind('\n').map_or("", |end| &text[..end]);
    for line in whole.lines() {
        let words: Vec<&str> = line.split(' ').collect();
        let (id, now) = match words[..] {
            ["made", id] => (id, Known::There(vec![0])),
            ["setting", id, value] => {
                let Ok(value) = value.parse() else { continue };
                let mut values = match known.get(id) {
                    Some(Known::There(values)) => values.clone(),
                    // The word that it was made is lost.
                    _ => continue,
                };
                values.push(value);
                (id, Known::There(values))
            }
            ["set", id, value] => {
                let Ok(value) = value.parse() else { continue };
                (id, Known::There(vec![value]))
            }
            ["removing", id] => (id, Known::Unsure),
            ["removed", id] => (id, Known::Gone),
            _ => continue,
        };
        known.insert(id.to_owned(), now);
    }
    known
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_was_acknowledged_is_certain() {
        let known = understood(
            "made a\nmade b\nsetting b 1\nset b 1\nsetting b 2\nmade c\nremoving c\nmade d\nremoving d\nremoved d\nmade e",
        );
        let there = |values: &[u64]| Some(Known::There(values.to_vec()));
        assert_eq!(known.get("a").cloned(), there(&[0]));
        assert_eq!(known.get("b").cloned(), there(&[1, 2]), "the second change went unanswered");
        assert_eq!(known.get("c"), Some(&Known::Unsure));
        assert_eq!(known.get("d"), Some(&Known::Gone));
        assert_eq!(known.get("e"), None, "a line without its end");
    }

    #[tokio::test]
    async fn what_is_noted_is_on_the_disk() -> Result<()> {
        let path = std::env::temp_dir().join(format!("ctlcheck-{}", std::process::id()));
        let journal = Journal::open(&path)?;
        journal.note(Word::Made("a".to_owned()));
        journal.noted(Word::Removing("a".to_owned())).await;
        let known = read(&path)?;
        std::fs::remove_file(&path)?;
        assert_eq!(known.get("a"), Some(&Known::Unsure));
        Ok(())
    }
}
