//! Where a program's functions begin in its file. A Go program carries the table for that even when it is stripped, as
//! its own runtime needs it; any other has it while its symbols are there.

use anyhow::{Context, Result, bail};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Function {
    pub name: String,
    /// Its first instruction, as an offset into the file.
    pub offset: u64,
    /// The same, where it is in memory. A program may be put anywhere: then it is counted from its beginning.
    pub address: u64,
    /// It belongs to the program or to what it is built from, and not to its language.
    pub own: bool,
}

/// What can be told of a program from its file.
pub struct Program {
    /// Every function, by address.
    pub functions: Vec<Function>,
    /// Each function leaves word of where its caller's own frame is, so that all callers can be told, not only one.
    pub framed: bool,
    /// It is put anywhere in memory.
    pub moves: bool,
}

struct Section {
    name: u32,
    kind: u32,
    address: u64,
    offset: u64,
    size: u64,
    link: u32,
}

fn bytes<const N: usize>(of: &[u8], at: u64) -> Result<[u8; N]> {
    let at = usize::try_from(at)?;
    let end = at.checked_add(N).context("an offset is out of range")?;
    Ok(of.get(at..end).context("the file ends too early")?.try_into()?)
}
fn u16_at(of: &[u8], at: u64) -> Result<u16> {
    Ok(u16::from_le_bytes(bytes(of, at)?))
}
fn u32_at(of: &[u8], at: u64) -> Result<u32> {
    Ok(u32::from_le_bytes(bytes(of, at)?))
}
fn u64_at(of: &[u8], at: u64) -> Result<u64> {
    Ok(u64::from_le_bytes(bytes(of, at)?))
}
fn text_at(of: &[u8], at: u64) -> Result<String> {
    let rest = of.get(usize::try_from(at)?..).context("a name is out of range")?;
    let end = rest.iter().position(|byte| *byte == 0).context("a name has no end")?;
    Ok(String::from_utf8_lossy(&rest[..end]).into_owned())
}
fn part(of: &[u8], offset: u64, size: u64) -> Result<&[u8]> {
    let end = offset.checked_add(size).context("a section is out of range")?;
    of.get(usize::try_from(offset)?..usize::try_from(end)?).context("a section is out of range")
}

pub fn program(file: &[u8]) -> Result<Program> {
    if file.get(..6) != Some(b"\x7fELF\x02\x01") {
        bail!("not a 64-bit little-endian ELF program");
    }
    let (at, count, names) = (u64_at(file, 40)?, u16_at(file, 60)?, u16_at(file, 62)?);
    let section = |number: u64| -> Result<Section> {
        let at = at + 64 * number;
        Ok(Section {
            name: u32_at(file, at)?,
            kind: u32_at(file, at + 4)?,
            address: u64_at(file, at + 16)?,
            offset: u64_at(file, at + 24)?,
            size: u64_at(file, at + 32)?,
            link: u32_at(file, at + 40)?,
        })
    };
    let sections: Vec<Section> = (0..count.into()).map(section).collect::<Result<_>>()?;
    let names = sections.get(usize::from(names)).context("the sections have no names")?.offset;
    let named = |name: &str| {
        sections.iter().find(|one| text_at(file, names + u64::from(one.name)).is_ok_and(|found| found == name))
    };
    let go = named(".gopclntab");
    let mut found = if let Some(table) = go {
        let text = named(".text").context("the program has no .text")?.address;
        of_go(part(file, table.offset, table.size)?, text)?
    } else if let Some(symbols) = sections.iter().find(|one| one.kind == 2) {
        let names = sections.get(symbols.link as usize).context("the symbols have no names")?.offset;
        of_symbols(file, part(file, symbols.offset, symbols.size)?, names)?
    } else {
        bail!("the program is stripped, and is none of Go's: its functions cannot be told apart");
    };
    let (segments, segment_count) = (u64_at(file, 32)?, u16_at(file, 56)?);
    let mut loaded = Vec::new();
    for number in 0..u64::from(segment_count) {
        let at = segments + 56 * number;
        // Loaded, and to be run.
        if u32_at(file, at)? == 1 && u32_at(file, at + 4)? & 1 == 1 {
            loaded.push((u64_at(file, at + 16)?, u64_at(file, at + 8)?, u64_at(file, at + 32)?));
        }
    }
    found.sort_by_key(|(address, _)| *address);
    found.dedup_by_key(|(address, _)| *address);
    let to_offset = |(address, name): (u64, String)| {
        let (start, offset, _) = loaded.iter().find(|(start, _, size)| (*start..start + size).contains(&address))?;
        // As it is in the source, without the mark that tells two builds of it apart.
        let name = if go.is_some() { name } else { format!("{:#}", rustc_demangle::demangle(&name)) };
        let own = if go.is_some() { is_not_of_go(&name) } else { is_not_of_rust(&name) };
        Some(Function { name, offset: address - start + offset, address, own })
    };
    let functions = found.into_iter().filter_map(to_offset).collect();
    Ok(Program { functions, framed: go.is_some(), moves: u16_at(file, 16)? != 2 })
}

fn of_symbols(file: &[u8], symbols: &[u8], names: u64) -> Result<Vec<(u64, String)>> {
    let mut found = Vec::new();
    for symbol in symbols.as_chunks::<24>().0 {
        let (address, size) = (u64_at(symbol, 8)?, u64_at(symbol, 16)?);
        // A function that is defined here.
        if symbol[4] & 0xf == 2 && u16_at(symbol, 6)? != 0 && size > 0 {
            found.push((address, text_at(file, names + u64::from(u32_at(symbol, 0)?))?));
        }
    }
    Ok(found)
}

/// Go's table of functions. Its form changed with Go 1.18 and has kept its layout since.
fn of_go(table: &[u8], text: u64) -> Result<Vec<(u64, String)>> {
    let word = |number: u64| u64_at(table, 8 + 8 * number);
    let (magic, count) = (u32_at(table, 0)?, word(0)?);
    let mut found = Vec::new();
    match magic {
        0xffff_fffa => {
            let (names, functions) = (word(2)?, word(6)?);
            for number in 0..count {
                let entry = functions + 16 * number;
                let about = functions + u64_at(table, entry + 8)?;
                found.push((u64_at(table, entry)?, text_at(table, names + u64::from(u32_at(table, about + 8)?))?));
            }
        }
        0xffff_fff0 | 0xffff_fff1 => {
            let (start, names, functions) = (word(2)?, word(3)?, word(7)?);
            let start = if start == 0 { text } else { start };
            for number in 0..count {
                let entry = functions + 8 * number;
                let about = functions + u64::from(u32_at(table, entry + 4)?);
                let name = text_at(table, names + u64::from(u32_at(table, about + 4)?))?;
                found.push((start + u64::from(u32_at(table, entry)?), name));
            }
        }
        other => bail!("this form of Go's function table is not known: {other:#x}"),
    }
    Ok(found)
}

/// The function that the code at an address belongs to.
#[must_use]
pub fn at(functions: &[Function], address: u64) -> Option<&Function> {
    let after = functions.partition_point(|one| one.address <= address);
    functions[..after].last()
}

/// Whether a function of a Go program belongs to it or to what it is built from, and not to Go: those are called all the
/// time, by everything.
fn is_not_of_go(name: &str) -> bool {
    // Made by Go's compiler, to compare values: "type:." since Go 1.20, "type.." before.
    if name.starts_with("type:") || name.starts_with("type..") || name.starts_with("go:") {
        return false;
    }
    let package = name.split_once('/').map_or_else(|| name.split('.').next().unwrap_or(name), |(first, _)| first);
    name.starts_with("main.") || (name.contains('/') && package.contains('.'))
}

/// The same for a program that is not Go's, with the name as it is in the source.
fn is_not_of_rust(name: &str) -> bool {
    let from = name.trim_start_matches(['<', '&', '*', '[', '(']);
    let from = from.trim_start_matches("dyn ").trim_start_matches("mut ").trim_start_matches("const ");
    let own = !["core", "alloc", "std"].iter().any(|one| from.strip_prefix(one).is_some_and(|on| on.starts_with("::")));
    own && !name.starts_with('_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_language_is_not_the_program() {
        assert!(is_not_of_go("main.main"));
        assert!(is_not_of_go("go.etcd.io/etcd/server/v3/mvcc.(*store).Hash"));
        assert!(!is_not_of_go("runtime.mallocgc"));
        assert!(!is_not_of_go("encoding/json.Marshal"));
        assert!(!is_not_of_go("type:.eq.go.uber.org/zap.Field"));
        assert!(!is_not_of_go("type..eq.go.uber.org/zap.Field"));
    }

    #[test]
    fn nor_is_it_in_rust() {
        for own in ["virtax_cluster::state::Keeper::receive", "<virtax::Replica as proto::Replica>::learn", "main"] {
            assert!(is_not_of_rust(own), "{own}");
        }
        let language =
            ["core::ptr::drop_glue::<virtax::A>", "<alloc::vec::Vec<virtax::A> as core::ops::Drop>::drop", "_start"];
        for one in language.into_iter().chain(["<&mut core::fmt::Formatter as core::fmt::Write>::write_str"]) {
            assert!(!is_not_of_rust(one), "{one}");
        }
    }

    #[test]
    fn code_belongs_to_the_function_that_began_last() {
        let function = |name: &str, at| Function { name: name.into(), offset: at, address: at, own: true };
        let all = [function("a", 10), function("b", 20)];
        let name = |address| at(&all, address).map(|one| one.name.as_str());
        assert_eq!(
            (name(9), name(10), name(19), name(20), name(99)),
            (None, Some("a"), Some("a"), Some("b"), Some("b"))
        );
    }

    #[test]
    fn what_is_no_program_is_refused() {
        assert!(program(b"#!/bin/sh\n").is_err());
        assert!(program(b"\x7fELF\x02\x01").is_err());
    }
}
