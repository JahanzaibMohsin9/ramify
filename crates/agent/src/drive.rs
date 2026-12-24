//! The app's own drive, with a cache that loses what was never flushed when the power goes.
//!
//! Cutting a virtual machine's power loses its memory, but its disk keeps every write that the kernel had handed over. A
//! real drive promises less. It answers a write once that is in its cache, and only a flush makes it lasting: when the
//! power goes, any of the writes since the last flush may be there, and any may not.
//!
//! So the directory that a scenario names lies on a drive of the agent's own: a file served over FUSE, a loop device on
//! top of it, and a plain ext4 on that. The loop device passes each flush of the kernel on. Nothing here knows of files,
//! and nothing is made up: what a power cut leaves is what the same kernel and file system leave on such a drive.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result, bail};
use fastrand::Rng;

const SIZE: u64 = 1 << 30;
/// What the drive writes whole or not at all, as drives of today do.
const BLOCK: usize = 4096;
/// What the cache holds. A write that finds it full has all of it written out first, as a drive may do at any time.
const CACHE_BLOCKS: usize = (32 << 20) / BLOCK;
/// An empty ext4, as only its blocks that are not all zeros, each after its number: see `scripts/empty-drive`.
const EMPTY: &[u8] = include_bytes!("empty-drive");

const KEPT_IN: &str = "/var/lib/ramify/drive";
const SERVED_AT: &str = "/run/ramify/drive";

type Block = Box<[u8; BLOCK]>;

/// What becomes of the writes in the cache when the power goes.
#[derive(Clone, Copy, Debug)]
pub struct Cut {
    /// How likely each block's write is to have been made lasting, in thousandths. In order: how much of the cache.
    pub keep: u32,
    /// Whether the drive wrote its cache out in the order in which it was filled.
    pub in_order: bool,
    pub seed: u64,
}

/// One content that a block has had since the last flush.
struct Version {
    order: u64,
    content: Block,
}

struct Cache {
    lasting: File,
    /// Every content since the last flush, by block, the oldest first.
    blocks: BTreeMap<u64, Vec<Version>>,
    versions: usize,
    written: u64,
    /// The power is gone: nothing is answered any more.
    dead: bool,
}

impl Cache {
    fn new(lasting: File) -> Self {
        Self { lasting, blocks: BTreeMap::new(), versions: 0, written: 0, dead: false }
    }

    fn read(&self, offset: u64, into: &mut [u8]) -> std::io::Result<()> {
        self.lasting.read_exact_at(into, offset)?;
        let end = offset + into.len() as u64;
        for (&index, versions) in self.blocks.range(offset / BLOCK as u64..end.div_ceil(BLOCK as u64)) {
            let (start, Some(newest)) = (index * BLOCK as u64, versions.last()) else { continue };
            let (from, to) = (start.max(offset), (start + BLOCK as u64).min(end));
            into[(from - offset) as usize..(to - offset) as usize]
                .copy_from_slice(&newest.content[(from - start) as usize..(to - start) as usize]);
        }
        Ok(())
    }

    fn write(&mut self, offset: u64, bytes: &[u8]) -> std::io::Result<()> {
        if offset + bytes.len() as u64 > SIZE {
            return Err(std::io::Error::from_raw_os_error(libc::ENOSPC));
        }
        if self.versions + bytes.len() / BLOCK > CACHE_BLOCKS {
            self.write_out(|versions| versions.last())?;
            self.forget();
        }
        self.written += 1;
        let mut done = 0;
        while done < bytes.len() {
            let at = offset + done as u64;
            let (index, within) = (at / BLOCK as u64, (at % BLOCK as u64) as usize);
            let length = (BLOCK - within).min(bytes.len() - done);
            let mut content: Block = Box::new([0; BLOCK]);
            if length < BLOCK {
                self.read(index * BLOCK as u64, &mut content[..])?;
            }
            content[within..within + length].copy_from_slice(&bytes[done..done + length]);
            self.blocks.entry(index).or_default().push(Version { order: self.written, content });
            self.versions += 1;
            done += length;
        }
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.write_out(|versions| versions.last())?;
        self.lasting.sync_data()?;
        self.forget();
        Ok(())
    }

    fn forget(&mut self) {
        self.blocks.clear();
        self.versions = 0;
    }

    /// Writes the chosen content of each block, neighbours together, and answers how many blocks that were.
    fn write_out<'a>(&'a self, mut choose: impl FnMut(&'a [Version]) -> Option<&'a Version>) -> std::io::Result<usize> {
        let (mut run, mut from, mut blocks) = (Vec::new(), 0, 0);
        for (&index, versions) in &self.blocks {
            let Some(version) = choose(versions) else { continue };
            if from + (run.len() / BLOCK) as u64 != index || run.len() >= 1 << 20 {
                self.lasting.write_all_at(&run, from * BLOCK as u64)?;
                run.clear();
                from = index;
            }
            run.extend_from_slice(&version.content[..]);
            blocks += 1;
        }
        self.lasting.write_all_at(&run, from * BLOCK as u64)?;
        Ok(blocks)
    }

    /// The power goes. Answers how many blocks the cache held, and of how many a content since the flush is kept.
    fn cut(&mut self, cut: Cut) -> std::io::Result<(usize, usize)> {
        let mut random = Rng::with_seed(cut.seed);
        let held = self.blocks.len();
        let orders = || self.blocks.values().flatten().map(|version| version.order);
        let (first, last) = (orders().min().unwrap_or(0), orders().max().unwrap_or(0));
        let kept = if cut.in_order {
            // The writes up to one of them, and none after.
            let many = (last + 1 - first) * u64::from(cut.keep.min(1000)) / 1000;
            self.write_out(|versions| versions.iter().rev().find(|version| version.order < first + many))?
        } else {
            self.write_out(|versions| {
                (random.u32(..1000) < cut.keep).then(|| &versions[random.usize(..versions.len())])
            })?
        };
        self.lasting.sync_data()?;
        self.dead = true;
        self.forget();
        Ok((held, kept))
    }
}

/// The drive, mounted where the app has its data.
pub struct Drive {
    pub path: PathBuf,
    cache: Arc<Mutex<Cache>>,
}

impl Drive {
    /// Mounts the machine's drive at `path`. It is made, and empty, when the machine never had one; else it has what the
    /// last power cut left.
    pub fn mount(path: &Path) -> Result<Self> {
        let lasting = open_or_format(Path::new(KEPT_IN))?;
        let cache = Arc::new(Mutex::new(Cache::new(lasting)));
        fs::create_dir_all(SERVED_AT)?;
        fs::create_dir_all(path)?;
        let fuse = OpenOptions::new().read(true).write(true).open("/dev/fuse").context("/dev/fuse")?;
        let options = format!("fd={},rootmode=40000,user_id=0,group_id=0", fuse.as_raw_fd());
        mount(c"ramify", Path::new(SERVED_AT), c"fuse", &options)?;
        let served = Arc::clone(&cache);
        std::thread::Builder::new().name("drive".into()).spawn(move || {
            if let Err(error) = serve(&fuse, &served) {
                eprintln!("the drive is gone: {error:#}");
            }
        })?;
        let device = attach(&Path::new(SERVED_AT).join("drive"))?;
        // Nothing is written that nobody asked for: the tables are zeros already.
        mount(&device, path, c"ext4", "noinit_itable").context("the app's drive")?;
        Ok(Self { path: path.to_owned(), cache })
    }

    /// The power goes. Afterwards the drive answers nothing, and the machine is to be stopped.
    pub fn cut(&self, cut: Cut) -> Result<(usize, usize)> {
        // The kernel writes out what nobody asked it to flush whenever it likes, and in any order.
        let mut random = Rng::with_seed(!cut.seed);
        write_back_some(&self.path, cut.keep, &mut random, &mut 2000);
        lock(&self.cache).cut(cut).context("the drive's last writes")
    }
}

fn lock(cache: &Mutex<Cache>) -> MutexGuard<'_, Cache> {
    cache.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Has the kernel write some pages of some files to the drive, as it does by itself when they have been changed for a
/// while. It is no flush, and what has not been changed is not written.
fn write_back_some(under: &Path, share: u32, random: &mut Rng, left: &mut u32) {
    let Ok(entries) = fs::read_dir(under) else { return };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            write_back_some(&entry.path(), share, random, left);
        } else if kind.is_file() && random.u32(..1000) < share {
            let Ok(file) = File::open(entry.path()) else { continue };
            let pages = file.metadata().map_or(0, |of| of.len()).div_ceil(BLOCK as u64);
            for _ in 0..pages.min(8) {
                if *left == 0 {
                    return;
                }
                *left -= 1;
                let (from, many) = (random.u64(..pages), 1 << random.u32(..8));
                let all =
                    libc::SYNC_FILE_RANGE_WAIT_BEFORE | libc::SYNC_FILE_RANGE_WRITE | libc::SYNC_FILE_RANGE_WAIT_AFTER;
                // SAFETY: the file is open. What fails here is only a page that stays unwritten.
                unsafe {
                    libc::sync_file_range(file.as_raw_fd(), (from * BLOCK as u64) as i64, many * BLOCK as i64, all);
                }
            }
        }
    }
}

fn open_or_format(at: &Path) -> Result<File> {
    if at.exists() {
        return OpenOptions::new().read(true).write(true).open(at).context("the drive's file");
    }
    if let Some(folder) = at.parent() {
        fs::create_dir_all(folder)?;
    }
    // Under another name until it is whole, or a power cut now would leave half a file system behind.
    let new = at.with_extension("new");
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&new)?;
    file.set_len(SIZE)?;
    for one in EMPTY.as_chunks::<{ 4 + BLOCK }>().0 {
        let (index, content) = one.split_at(4);
        let index = u32::from_le_bytes(index.try_into()?);
        file.write_all_at(content, u64::from(index) * BLOCK as u64)?;
    }
    file.sync_all()?;
    fs::rename(&new, at)?;
    if let Some(folder) = at.parent() {
        File::open(folder)?.sync_all()?;
    }
    Ok(file)
}

fn mount(what: &CStr, at: &Path, kind: &CStr, options: &str) -> Result<()> {
    let (to, options) = (CString::new(at.as_os_str().as_bytes())?, CString::new(options)?);
    // SAFETY: every string is terminated and lives through the call.
    let answer = unsafe { libc::mount(what.as_ptr(), to.as_ptr(), kind.as_ptr(), 0, options.as_ptr().cast()) };
    if answer != 0 {
        let error = std::io::Error::last_os_error();
        return Err(error).with_context(|| format!("mounting {what:?} at {}", at.display()));
    }
    Ok(())
}

/// Puts a loop device on a file, and answers the device's path.
fn attach(file: &Path) -> Result<CString> {
    const LOOP_CTL_GET_FREE: u64 = 0x4C82;
    const LOOP_SET_FD: u64 = 0x4C00;
    let file = OpenOptions::new().read(true).write(true).open(file).context("the served drive")?;
    let control = OpenOptions::new().read(true).write(true).open("/dev/loop-control").context("/dev/loop-control")?;
    // SAFETY: the calls take plain numbers, and both files are open.
    unsafe {
        let free = libc::ioctl(control.as_raw_fd(), LOOP_CTL_GET_FREE as _);
        if free < 0 {
            return Err(std::io::Error::last_os_error()).context("a free loop device");
        }
        let path = format!("/dev/loop{free}");
        let device = OpenOptions::new().read(true).write(true).open(&path).context("the loop device")?;
        if libc::ioctl(device.as_raw_fd(), LOOP_SET_FD as _, file.as_raw_fd()) != 0 {
            return Err(std::io::Error::last_os_error()).context("setting up the loop device");
        }
        Ok(CString::new(path)?)
    }
}

/// The one file's number. The directory it is in has 1.
const DRIVE: u64 = 2;
const MOST: usize = 1 << 20;

/// One request of the kernel, after the header.
struct Request<'a> {
    kind: u32,
    unique: u64,
    node: u64,
    body: &'a [u8],
}

impl Request<'_> {
    fn u32(&self, at: usize) -> u32 {
        self.body.get(at..at + 4).map_or(0, |bytes| u32::from_le_bytes(bytes.try_into().unwrap_or_default()))
    }
    fn u64(&self, at: usize) -> u64 {
        u64::from(self.u32(at)) | u64::from(self.u32(at + 4)) << 32
    }
}

/// Answers the kernel's calls for a directory with one file in it, the drive (see linux/fuse.h). One at a time, so that a
/// flush is over before anything after it begins.
fn serve(fuse: &File, all: &Mutex<Cache>) -> Result<()> {
    const PR_SET_IO_FLUSHER: i32 = 57;
    // When memory is short, the kernel may make whoever asks for some wait until changed pages are written to a drive.
    // This thread is the drive, and would wait for itself.
    // SAFETY: the call takes plain numbers.
    if unsafe { libc::prctl(PR_SET_IO_FLUSHER, 1, 0, 0, 0) } != 0 {
        return Err(std::io::Error::last_os_error()).context("telling the kernel that this is a drive");
    }
    let mut buffer = vec![0u8; MOST + 4096];
    loop {
        let length = match (&mut &*fuse).read(&mut buffer) {
            Ok(length) => length,
            Err(error) if matches!(error.raw_os_error(), Some(libc::EINTR | libc::EAGAIN | libc::ENOENT)) => continue,
            Err(error) if error.raw_os_error() == Some(libc::ENODEV) => bail!("it was unmounted"),
            Err(error) => return Err(error).context("reading a request"),
        };
        if length < 40 {
            bail!("a request of {length} bytes");
        }
        let whole = Request { kind: 0, unique: 0, node: 0, body: &buffer[..length] };
        let request =
            Request { kind: whole.u32(4), unique: whole.u64(8), node: whole.u64(16), body: &buffer[40..length] };
        let answer = {
            let mut cache = lock(all);
            // Not even an error: whoever waits for the drive waits until the machine is gone, as with no power.
            while cache.dead {
                drop(cache);
                std::thread::park();
                cache = lock(all);
            }
            answer(&request, &mut cache)
        };
        let Some(answer) = answer else { continue };
        let (error, body) = match answer {
            Ok(body) => (0, body),
            Err(error) => (-error, Vec::new()),
        };
        let mut out = Vec::with_capacity(16 + body.len());
        out.extend_from_slice(&(16 + body.len() as u32).to_le_bytes());
        out.extend_from_slice(&error.to_le_bytes());
        out.extend_from_slice(&request.unique.to_le_bytes());
        out.extend_from_slice(&body);
        match (&*fuse).write_all(&out) {
            // The call was given up meanwhile.
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => {}
            written => written.context("answering a request")?,
        }
    }
}

/// Nothing, for the calls that take no answer.
fn answer(request: &Request, cache: &mut Cache) -> Option<Result<Vec<u8>, i32>> {
    let failed = |error: std::io::Error| error.raw_os_error().unwrap_or(libc::EIO);
    Some(match request.kind {
        // FORGET, INTERRUPT, BATCH_FORGET
        2 | 36 | 42 => return None,
        // LOOKUP
        1 if request.node == 1 && request.body == b"drive\0" => {
            let mut out = words(&[DRIVE, 0, u64::MAX >> 32, u64::MAX >> 32, 0]);
            out.extend(attributes(DRIVE));
            Ok(out)
        }
        1 => Err(libc::ENOENT),
        // GETATTR, SETATTR
        3 | 4 => {
            let mut out = words(&[u64::MAX >> 32, 0]);
            out.extend(attributes(request.node));
            Ok(out)
        }
        // OPEN and OPENDIR: 1 is for no cache of the kernel's on top of it.
        14 | 27 => Ok(words(&[0, 1])),
        15 => {
            let offset = request.u64(8).min(SIZE);
            let mut out = vec![0; u64::from(request.u32(16)).min(SIZE - offset) as usize];
            cache.read(offset, &mut out).map(|()| out).map_err(failed)
        }
        16 => match request.body.get(40..40 + request.u32(16) as usize) {
            Some(bytes) => {
                let written = cache.write(request.u64(8), bytes);
                written.map(|()| words(&[bytes.len() as u64])).map_err(failed)
            }
            None => Err(libc::EINVAL),
        },
        // FSYNC: a flush of the loop device.
        20 => cache.flush().map(|()| Vec::new()).map_err(failed),
        // STATFS
        17 => Ok(vec![0; 80]),
        // RELEASE, FLUSH (a file is closed, which is no flush of a drive), RELEASEDIR, ACCESS, DESTROY
        18 | 25 | 29 | 34 | 38 => Ok(Vec::new()),
        26 => Ok(begin(request)),
        _ => Err(libc::ENOSYS),
    })
}

/// INIT: large writes, and up to 32 calls under way.
fn begin(request: &Request) -> Vec<u8> {
    const ASYNC_READ: u32 = 1;
    const BIG_WRITES: u32 = 1 << 5;
    const ASYNC_DIRECT: u32 = 1 << 15;
    const MAX_PAGES: u32 = 1 << 22;
    let flags = request.u32(12) & (ASYNC_READ | BIG_WRITES | ASYNC_DIRECT | MAX_PAGES);
    let mut out = Vec::with_capacity(64);
    for word in [7, request.u32(4).min(36), request.u32(8), flags, 32 | 24 << 16, MOST as u32, 1, (MOST / BLOCK) as u32]
    {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.resize(64, 0);
    out
}

fn words(of: &[u64]) -> Vec<u8> {
    of.iter().flat_map(|word| word.to_le_bytes()).collect()
}

fn attributes(node: u64) -> Vec<u8> {
    let (mode, size) = if node == DRIVE { (libc::S_IFREG | 0o600, SIZE) } else { (libc::S_IFDIR | 0o700, 0) };
    let mut out = words(&[node, size, size / 512, 0, 0, 0]);
    for word in [0, 0, 0, mode, 1, 0, 0, 0, BLOCK as u32, 0] {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cache on a file of its own, which has no name any more.
    fn cache(name: &str) -> Cache {
        let at = std::env::temp_dir().join(format!("ramify-{}-{name}", std::process::id()));
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&at).unwrap();
        fs::remove_file(&at).unwrap();
        file.set_len(SIZE).unwrap();
        Cache::new(file)
    }

    fn block(cache: &Cache, index: usize) -> u8 {
        let mut content = [0; BLOCK];
        cache.read((index * BLOCK) as u64, &mut content).unwrap();
        assert!(content.iter().all(|&byte| byte == content[0]), "block {index} is torn");
        content[0]
    }

    #[test]
    fn a_read_sees_what_was_written_last() {
        let mut cache = cache("read");
        cache.write(4096, &[1; 3 * BLOCK]).unwrap();
        cache.write(8192 + 512, &[2; 512]).unwrap();
        let mut content = vec![0; 5 * BLOCK];
        cache.read(0, &mut content).unwrap();
        let mut want = [vec![0; BLOCK], vec![1; 3 * BLOCK], vec![0; BLOCK]].concat();
        want[8192 + 512..8192 + 1024].fill(2);
        assert_eq!(content, want);
        // Also from the middle of one block to the middle of another, and once it is lasting.
        cache.flush().unwrap();
        let mut part = vec![0; 5000];
        cache.read(8000, &mut part).unwrap();
        assert_eq!(part, want[8000..13000]);
        assert!(cache.write(SIZE - 512, &[0; 1024]).is_err());
    }

    #[test]
    fn a_cut_never_takes_what_was_flushed() {
        for seed in 0..50 {
            for in_order in [false, true] {
                let mut cache = cache(&format!("cut-{seed}-{in_order}"));
                for index in 0..64 {
                    cache.write(index * BLOCK as u64, &[1; BLOCK]).unwrap();
                }
                cache.flush().unwrap();
                for content in [2, 3] {
                    for index in 0..32 {
                        cache.write(index * BLOCK as u64, &[content; BLOCK]).unwrap();
                    }
                }
                let (held, kept) = cache.cut(Cut { keep: 500, in_order, seed }).unwrap();
                let now: Vec<u8> = (0..64).map(|index| block(&cache, index)).collect();
                assert_eq!((held, kept), (32, now.iter().filter(|&&content| content > 1).count()));
                assert!(now[..32].iter().all(|content| (1..=3).contains(content)));
                assert!(now[32..].iter().all(|&content| content == 1), "seed {seed}: {now:?}");
                if in_order {
                    assert!(now[..32].iter().all(|&content| content == 2), "half of the writes: {now:?}");
                }
            }
        }
    }

    #[test]
    fn a_cut_keeps_as_much_as_it_is_told() {
        for (keep, in_order, want) in [(0, false, 1), (0, true, 1), (1000, true, 3)] {
            let mut cache = cache(&format!("keep-{keep}-{in_order}"));
            cache.write(0, &[1; 8 * BLOCK]).unwrap();
            cache.flush().unwrap();
            cache.write(0, &[2; 8 * BLOCK]).unwrap();
            cache.write(0, &[3; 8 * BLOCK]).unwrap();
            cache.cut(Cut { keep, in_order, seed: 1 }).unwrap();
            assert!((0..8).all(|index| block(&cache, index) == want));
        }
    }

    #[test]
    fn a_full_cache_forgets_nothing() {
        let mut cache = cache("full");
        for index in 0..CACHE_BLOCKS + 10 {
            cache.write((index * BLOCK) as u64, &[(index % 250) as u8; BLOCK]).unwrap();
        }
        assert!(cache.versions <= CACHE_BLOCKS);
        assert!((0..CACHE_BLOCKS + 10).step_by(97).all(|index| block(&cache, index) == (index % 250) as u8));
    }

    #[test]
    fn the_empty_drive_is_an_ext4_of_its_size() {
        let of = |at: usize| u32::from_le_bytes(EMPTY[4 + 1024 + at..][..4].try_into().unwrap());
        assert_eq!(EMPTY.len() % (4 + BLOCK), 0);
        assert_eq!(EMPTY[..4], [0; 4], "the first block has the superblock");
        assert_eq!(u64::from(of(4)) * BLOCK as u64, SIZE);
        assert_eq!(of(56) & 0xffff, 0xef53);
    }
}
