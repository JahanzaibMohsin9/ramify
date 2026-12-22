//! A run as one HTML file, which needs nothing else to be read.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::journal::Journal;

const PAGE: &str = include_str!("report.html");
const HERE: &str = "/*EVENTS*/[]";

pub fn write(run: &Path) -> Result<PathBuf> {
    let lines = Journal::read(run)?;
    // What programs wrote ends up in here, so nothing in it may end the script.
    let events = serde_json::to_string(&lines)?.replace('<', "\\u003c");
    let path = run.join("report.html");
    std::fs::write(&path, PAGE.replacen(HERE, &events, 1)).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_page_has_one_place_for_the_events() {
        assert_eq!(super::PAGE.matches(super::HERE).count(), 1);
    }
}
