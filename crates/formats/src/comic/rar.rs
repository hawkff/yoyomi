//! RAR archives through rars. Entries of a plain archive decode on their own.
//! Solid entries, and every entry of a split archive, come from one
//! sequential pass (see `pass`): rars pushes the whole archive through
//! writers in order.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rars::volume_name::{self, VolumeNaming};
use rars::{ArchiveReadOptions, ErrorKind, ReadCancellation};
use yoyomi_core::{Cancel, Error, MAX_PAGE_BYTES, Result};

use super::pass::{Pass, Passes};
use super::{Entry, entry_name};

pub(super) struct Rar {
    volumes: Arc<[rars::Archive]>,
    /// The position of each member, by archive index, among the members a
    /// pass hands to its writers (RAR5 links get none).
    orders: Vec<usize>,
    /// Whether entries come from a pass rather than on their own.
    sequential: bool,
    /// Bytes one pass may decode. Pages barely compress, so a stream that
    /// decodes to a hundred times the size of its volumes, beyond 1 GiB, is
    /// junk built to burn CPU. Volumes count by their size on disk, not by
    /// the headers, which the archive could inflate.
    budget: u64,
    /// Cancels every pass and plain read when the book closes.
    closing: ReadCancellation,
    passes: Passes,
}

impl Rar {
    /// Opens a RAR archive and the volumes that follow it, or returns `None`
    /// when `path` holds no RAR signature.
    pub(super) fn open(path: &Path) -> Result<Option<(Rar, Vec<Entry>)>> {
        let first = match rars::ArchiveReader::read_path(path) {
            Err(error) if matches!(error.root_cause(), rars::Error::UnsupportedSignature) => return Ok(None),
            result => result.map_err(rar_error)?,
        };
        let mut size = fs::metadata(path)?.len();
        let naming = first.volume_naming();
        let mut volumes = vec![first];
        let mut last = path.to_path_buf();
        while volumes.last().is_some_and(|volume| volume.has_next_volume() != Some(false))
            && let Some(next) = next_volume(&last, naming).filter(|next| next.is_file())
        {
            size += fs::metadata(&next)?.len();
            volumes.push(rars::ArchiveReader::read_path(&next).map_err(rar_error)?);
            last = next;
        }
        let members = rars::volume_members(&volumes).map_err(rar_error)?;
        let mut orders = Vec::with_capacity(members.len());
        let mut entries = Vec::new();
        let mut order = 0;
        for (index, member) in members.iter().enumerate() {
            orders.push(order);
            if !member.meta.is_redirection {
                order += 1;
            }
            if !member.meta.is_directory && !member.meta.is_redirection {
                entries.push(Entry { name: entry_name(&member.meta.name_lossy()), index });
            }
        }
        let sequential = volumes.len() > 1 || volumes[0].is_solid();
        let rar = Rar {
            volumes: volumes.into(),
            orders,
            sequential,
            budget: (1 << 30).max(size.saturating_mul(100)),
            closing: ReadCancellation::new(),
            passes: Passes::default(),
        };
        Ok(Some((rar, entries)))
    }

    /// The bytes of entry `index`, at most `MAX_PAGE_BYTES` of them.
    pub(super) fn read(&self, index: usize, name: &str, cancel: &Cancel) -> Result<Vec<u8>> {
        if !self.sequential {
            return self.read_plain(index, cancel);
        }
        let start = || {
            let (volumes, budget, stop) = (self.volumes.clone(), self.budget, self.closing.child());
            let halt = stop.clone();
            Pass::start(
                "rar-pass",
                move || halt.cancel(),
                move |pass| {
                    let options = ArchiveReadOptions::new().with_max_total_output_bytes(budget).with_cancellation(&stop);
                    rars::extract_volumes_to_with_options(&volumes, options, |meta| {
                        if !pass.begin(entry_name(&meta.name_lossy())) {
                            return Err(rars::Error::Cancelled);
                        }
                        Ok(Box::new(pass.writer()) as Box<dyn Write>)
                    })
                    .map_err(rar_error)
                },
            )
        };
        self.passes.read((0, self.orders[index]), name, cancel, || self.closing.is_cancelled(), start)
    }

    fn read_plain(&self, index: usize, cancel: &Cancel) -> Result<Vec<u8>> {
        cancel.check()?;
        let options = ArchiveReadOptions::new().with_max_member_output_bytes(MAX_PAGE_BYTES as u64).with_cancellation(&self.closing);
        // shortcut: rars decodes a member whole, so a plain RAR read cannot
        // stop inside one; the request is checked before and after. A page
        // decodes in milliseconds; bridge `cancel` to `closing` if not.
        let data = self.volumes[0].read_member_at_with_options(index, options).map_err(rar_error)?;
        cancel.check()?;
        data.ok_or_else(|| Error::Format(format!("RAR entry {index} is missing")))
    }

    /// Stops every decode without waiting for one.
    pub(super) fn close(&self) {
        self.closing.cancel();
        self.passes.close();
    }
}

impl Drop for Rar {
    fn drop(&mut self) {
        self.close();
    }
}

fn rar_error(error: rars::Error) -> Error {
    match error.root_cause() {
        rars::Error::TotalOutputLimitExceeded { limit, .. } => Error::Limit(format!("RAR archive expands past {} MiB", limit >> 20)),
        _ if error.kind() == ErrorKind::Cancelled => Error::Cancelled,
        _ if error.kind() == ErrorKind::ResourceLimit => Error::Limit(error.to_string()),
        _ => Error::Format(error.to_string()),
    }
}

/// The volume after `path`: in part naming `name.part1.cbr` is followed by
/// `name.part2.cbr`, and in old naming `name.cbr` by `name.r00`, then
/// `name.r01`, with `name.r99` carrying into `name.s00`. rars names parts
/// only with a `.rar` extension, so the part number is counted here.
fn next_volume(path: &Path, naming: VolumeNaming) -> Option<PathBuf> {
    if naming == VolumeNaming::Old {
        // Any name rars does not read as `.rNN`, such as `.cbr`, starts the set.
        let index = volume_name::parse(path).filter(|name| name.naming == VolumeNaming::Old).and_then(|name| name.index).unwrap_or(0);
        return volume_name::old_style(path, index + 1);
    }
    let (stem, ext) = path.file_name()?.to_str()?.rsplit_once('.')?;
    let head = stem.trim_end_matches(|c: char| c.is_ascii_digit());
    let digits = &stem[head.len()..];
    let number = digits.parse::<u64>().ok()? + 1;
    Some(path.with_file_name(format!("{head}{number:0width$}.{ext}", width = digits.len())))
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::{Duration, Instant};

    use super::super::tests::{assert_cancel_unblocks, fixture};
    use super::*;

    fn open(name: &str) -> (Rar, Vec<Entry>) {
        Rar::open(&fixture(name)).unwrap().unwrap()
    }

    fn read(rar: &Rar, entry: &Entry) -> Result<Vec<u8>> {
        rar.read(entry.index, &entry.name, &Cancel::new())
    }

    fn current_pass(rar: &Rar) -> Arc<Pass> {
        rar.passes.current.lock().clone().unwrap().1
    }

    /// Every entry's bytes, read in order by a separate archive.
    fn reference(name: &str) -> Vec<Vec<u8>> {
        let (rar, entries) = open(name);
        entries.iter().map(|entry| read(&rar, entry).unwrap()).collect()
    }

    #[test]
    fn solid_fixtures_have_solid_entries() {
        for name in ["solid.cbr", "solid-bmp.cbr"] {
            let (rar, entries) = open(name);
            let members = rars::volume_members(&rar.volumes).unwrap();
            assert_eq!(entries.len(), 3, "{name}");
            assert!(rar.sequential && members[entries[1].index].is_solid(), "{name} needs solid files after the first");
        }
    }

    #[test]
    fn a_pass_continues_forward_and_starts_over_backward() {
        let (rar, entries) = open("solid-bmp.cbr");
        let want = reference("solid-bmp.cbr");
        assert_eq!(read(&rar, &entries[1]).unwrap(), want[1]);
        let pass = current_pass(&rar);
        // A cancelled request leaves the pass where it was.
        let cancel = Cancel::new();
        cancel.cancel();
        assert!(rar.read(entries[2].index, &entries[2].name, &cancel).unwrap_err().is_cancelled());
        assert_eq!(read(&rar, &entries[2]).unwrap(), want[2]);
        assert!(Arc::ptr_eq(&pass, &current_pass(&rar)), "a later page continues the pass");
        assert_eq!(read(&rar, &entries[0]).unwrap(), want[0]);
        assert!(!Arc::ptr_eq(&pass, &current_pass(&rar)), "an earlier page starts over");
    }

    #[test]
    fn requests_cancelled_mid_decode_leave_the_pass_usable() {
        let (rar, entries) = open("solid-bmp.cbr");
        let want = reference("solid-bmp.cbr");
        for delay in [0, 1, 2, 5] {
            let cancel = Cancel::new();
            let stopper = cancel.clone();
            let stop = thread::spawn(move || {
                thread::sleep(Duration::from_micros(delay));
                stopper.cancel();
            });
            match rar.read(entries[2].index, &entries[2].name, &cancel) {
                Ok(data) => assert_eq!(data, want[2]),
                Err(error) => assert!(error.is_cancelled(), "{error}"),
            }
            stop.join().unwrap();
            for i in [1, 2] {
                assert_eq!(read(&rar, &entries[i]).unwrap(), want[i], "page {i} after a stop at {delay} µs");
            }
        }
    }

    #[test]
    fn a_pass_stops_at_its_budget() {
        let (mut rar, entries) = open("solid.cbr");
        let size: usize = entries.iter().map(|entry| read(&rar, entry).unwrap().len()).sum();
        // One pass may decode every file before a page until the budget runs out.
        rar.budget = size as u64;
        assert!(read(&rar, &entries[2]).is_ok());
        rar.budget = size as u64 - 1;
        let error = read(&rar, &entries[2]).unwrap_err();
        assert!(error.to_string().contains("expands past"), "{error}");
    }

    #[test]
    fn close_does_not_wait_for_the_decoder() {
        let (rar, entries) = open("solid.cbr");
        read(&rar, &entries[1]).unwrap();
        let pass = current_pass(&rar);
        let rar = Arc::new(rar);
        let request = rar.passes.requests.lock(); // a request in the middle of a decode
        let closer = rar.clone();
        let closed = thread::spawn(move || closer.close());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !closed.is_finished() {
            assert!(Instant::now() < deadline, "close waited for the decoder");
            thread::sleep(Duration::from_millis(1));
        }
        drop(request);
        while !pass.state.lock().ended {
            assert!(Instant::now() < deadline, "the pass kept running after close");
            thread::sleep(Duration::from_millis(1));
        }
        assert!(read(&rar, &entries[2]).unwrap_err().is_cancelled());
    }

    #[test]
    fn split_volumes_open_from_the_first_part() {
        let (rar, entries) = open("split.part1.rar");
        assert_eq!(rar.volumes.len(), 3);
        assert!(rar.sequential);
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["a.bin", "b.bin", "c.bin"]);
        for entry in &entries {
            assert!(!read(&rar, entry).unwrap().is_empty(), "{}", entry.name);
        }
        let size: u64 = (1..=3).map(|n| fs::metadata(fixture(&format!("split.part{n}.rar"))).unwrap().len()).sum();
        assert_eq!(rar.budget, (1 << 30).max(100 * size));
    }

    #[test]
    fn volume_names_count_up() {
        use VolumeNaming::{Old, Part};
        let next = |name: &str, naming| next_volume(Path::new(name), naming).unwrap().to_str().unwrap().to_owned();
        assert_eq!(next("dir/split.part1.rar", Part), "dir/split.part2.rar");
        assert_eq!(next("book.part09.cbr", Part), "book.part10.cbr");
        assert_eq!(next("Batman 01.rar", Old), "Batman 01.r00");
        assert_eq!(next("Batman 01.cbr", Old), "Batman 01.r00");
        assert_eq!(next("BOOK.RAR", Old), "BOOK.R00");
        assert_eq!(next("odd.part01.rar", Old), "odd.part01.r00");
        assert_eq!(next("book.r09", Old), "book.r10");
        assert_eq!(next("book.r99", Old), "book.s00");
        assert_eq!(next("BOOK.S41", Old), "BOOK.S42");
        assert_eq!(next("book.s99", Old), "book.t00");
        assert_eq!(next_volume(Path::new("book.z99"), Old), None);
        assert_eq!(next_volume(Path::new("book.rar"), Part), None);
    }

    /// A RAR 1.5 volume holding one stored file, its main header without the
    /// new numbering flag.
    fn old_volume(first: bool, name: &str, data: &[u8]) -> Vec<u8> {
        let header_crc = |header: &mut [u8]| {
            let crc = rars::crc32::crc32(&header[2..]) as u16;
            header[..2].copy_from_slice(&crc.to_le_bytes());
        };
        let mut main = vec![0, 0, 0x73];
        main.extend_from_slice(&(if first { 0x0101u16 } else { 0x0001 }).to_le_bytes()); // volume, first volume
        main.extend_from_slice(&13u16.to_le_bytes());
        main.extend_from_slice(&[0; 6]);
        header_crc(&mut main);
        let mut file = vec![0, 0, 0x74];
        file.extend_from_slice(&0x8000u16.to_le_bytes()); // long block
        file.extend_from_slice(&(32 + name.len() as u16).to_le_bytes());
        file.extend_from_slice(&(data.len() as u32).to_le_bytes()); // packed
        file.extend_from_slice(&(data.len() as u32).to_le_bytes()); // unpacked
        file.push(0); // DOS
        file.extend_from_slice(&rars::crc32::crc32(data).to_le_bytes());
        file.extend_from_slice(&0u32.to_le_bytes()); // time
        file.extend_from_slice(&[15, 0x30]); // version 1.5, stored
        file.extend_from_slice(&(name.len() as u16).to_le_bytes());
        file.extend_from_slice(&0x20u32.to_le_bytes()); // archive attribute
        file.extend_from_slice(name.as_bytes());
        header_crc(&mut file);
        [&b"Rar!\x1a\x07\x00"[..], &main, &file, data].concat()
    }

    #[test]
    fn old_numbered_volumes_open_in_order() {
        // Past `.r99` the letter carries; upper case names, as RAR writes
        // them for `BOOK.RAR`, keep their case.
        for set in [["book.r99", "book.s00", "book.s01"], ["BOOK.RAR", "BOOK.R00", "BOOK.R01"]] {
            let dir = tempfile::tempdir().unwrap();
            for (i, (volume, entry)) in set.into_iter().zip(["a.bin", "b.bin", "c.bin"]).enumerate() {
                fs::write(dir.path().join(volume), old_volume(i == 0, entry, entry.as_bytes())).unwrap();
            }
            let (rar, entries) = Rar::open(&dir.path().join(set[0])).unwrap().unwrap();
            assert_eq!(rar.volumes.len(), 3, "{set:?}");
            for (entry, name) in entries.iter().zip(["a.bin", "b.bin", "c.bin"]) {
                assert_eq!(entry.name, name);
                assert_eq!(read(&rar, entry).unwrap(), name.as_bytes());
            }
            assert_eq!(entries.len(), 3);
        }
    }

    #[test]
    fn cancelled_requests_do_not_wait_for_another_decode() {
        let (rar, entries) = open("solid.cbr");
        let rar = Arc::new(rar);
        let decode = rar.passes.requests.lock(); // another page in the middle of a slow decode
        let (reader, entry) = (rar.clone(), entries[1].clone());
        assert_cancel_unblocks(move |cancel| reader.read(entry.index, &entry.name, cancel));
        drop(decode);
        assert!(read(&rar, &entries[1]).is_ok());
    }

    #[test]
    fn other_files_are_not_rar() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        fs::write(&path, "plain text").unwrap();
        assert!(Rar::open(&path).unwrap().is_none());
    }
}
