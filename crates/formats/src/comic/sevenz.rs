//! 7z archives through sevenz-rust2. Each compression block decodes in one
//! forward pass (see `pass`), so turning to the next page of a solid block
//! continues where the last page ended. A plain archive gives every file a
//! block of its own.

use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sevenz_rust2::{Archive, BlockDecoder, Password};
use yoyomi_core::{Cancel, Error, Result};

use super::pass::{Pass, Passes};
use super::{Entry, entry_name};

pub(super) const SIGNATURE: &[u8] = b"7z\xbc\xaf\x27\x1c";

/// The most memory the header, and each dictionary of a block, may take.
/// The dictionary shrinks to the block's size, so only a block past
/// 256 MiB compressed with a larger dictionary goes over.
const MEMORY_LIMIT_KB: usize = 256 << 10;

pub(super) struct SevenZ {
    path: PathBuf,
    archive: Arc<Archive>,
    /// The block of each archive file and its position among the block's
    /// files, which is the order a pass hands them over in.
    places: Vec<Option<(usize, usize)>>,
    /// Bytes one pass may decode, as for RAR: a hundred times the archive's
    /// size on disk, or 1 GiB for small archives.
    budget: u64,
    closed: Cancel,
    passes: Passes,
}

impl SevenZ {
    /// Reads the archive's header, or returns `None` when `path` holds no 7z
    /// signature.
    pub(super) fn open(path: &Path) -> Result<Option<(SevenZ, Vec<Entry>)>> {
        let mut file = BufReader::new(File::open(path)?);
        let mut signature = Vec::with_capacity(SIGNATURE.len());
        file.by_ref().take(SIGNATURE.len() as u64).read_to_end(&mut signature)?;
        if signature != SIGNATURE {
            return Ok(None);
        }
        let archive = Archive::read_with_memory_limit(&mut file, &Password::empty(), MEMORY_LIMIT_KB).map_err(sevenz_error)?;
        let map = &archive.stream_map;
        let mut places = Vec::with_capacity(archive.files.len());
        let mut entries = Vec::new();
        for (index, file) in archive.files.iter().enumerate() {
            let block = map.file_block_index.get(index).copied().flatten();
            places.push(block.and_then(|block| Some((block, index.checked_sub(*map.block_first_file_index.get(block)?)?))));
            if file.has_stream && !file.is_directory && !file.is_anti_item {
                entries.push(Entry { name: entry_name(file.name()), index });
            }
        }
        let size = fs::metadata(path)?.len();
        let sevenz = SevenZ {
            path: path.to_path_buf(),
            archive: Arc::new(archive),
            places,
            budget: (1 << 30).max(size.saturating_mul(100)),
            closed: Cancel::new(),
            passes: Passes::default(),
        };
        Ok(Some((sevenz, entries)))
    }

    /// The bytes of file `index`, at most `MAX_PAGE_BYTES` of them.
    pub(super) fn read(&self, index: usize, name: &str, cancel: &Cancel) -> Result<Vec<u8>> {
        let (block, order) = self.places[index].ok_or_else(|| Error::Format(format!("7z entry {name} has no data")))?;
        let start = || {
            let (path, archive, budget) = (self.path.clone(), self.archive.clone(), self.budget);
            Pass::start("7z-pass", || {}, move |pass| decode_block(pass, &path, &archive, block, budget))
        };
        self.passes.read((block, order), name, cancel, || self.closed.is_cancelled(), start)
    }

    /// Stops every decode without waiting for one.
    pub(super) fn close(&self) {
        self.closed.cancel();
        self.passes.close();
    }
}

impl Drop for SevenZ {
    fn drop(&mut self) {
        self.close();
    }
}

/// Hands every file of `block` to `pass`, failing past `budget` bytes.
fn decode_block(pass: &Arc<Pass>, path: &Path, archive: &Archive, block: usize, budget: u64) -> Result<()> {
    let mut file = BufReader::new(File::open(path)?);
    let mut decoded = 0u64;
    let mut chunk = vec![0; 64 << 10];
    let password = Password::empty();
    let decoder = BlockDecoder::new_with_memory_limit(1, MEMORY_LIMIT_KB, block, archive, &password, &mut file);
    let result = decoder.for_each_entries(&mut |entry, reader| {
        if !pass.begin(entry_name(entry.name())) {
            return Err(io::Error::other("7z pass stopped").into());
        }
        let mut writer = pass.writer();
        loop {
            let n = reader.read(&mut chunk)?;
            if n == 0 {
                return Ok(true);
            }
            decoded += n as u64;
            if decoded > budget {
                return Err(sevenz_rust2::Error::Other("over budget".into()));
            }
            writer.write_all(&chunk[..n])?;
        }
    });
    if decoded > budget {
        return Err(Error::Limit(format!("7z archive expands past {} MiB", budget >> 20)));
    }
    result.map(|_| ()).map_err(sevenz_error)
}

fn sevenz_error(error: sevenz_rust2::Error) -> Error {
    match error {
        sevenz_rust2::Error::MaxMemLimited { max_kb, .. } => Error::Limit(format!("7z archive needs more than {} MiB to decode", max_kb >> 10)),
        sevenz_rust2::Error::PasswordRequired | sevenz_rust2::Error::MaybeBadPassword(_) => {
            Error::unsupported("encrypted 7z archives are not supported")
        }
        sevenz_rust2::Error::UnsupportedCompressionMethod(method) => Error::unsupported(format!("7z compression method {method} is not supported")),
        error => Error::Format(format!("7z: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::{Duration, Instant};

    use super::super::tests::{assert_cancel_unblocks, fixture};
    use super::*;

    fn open(name: &str) -> (SevenZ, Vec<Entry>) {
        SevenZ::open(&fixture(name)).unwrap().unwrap()
    }

    fn read(sevenz: &SevenZ, entry: &Entry) -> Result<Vec<u8>> {
        sevenz.read(entry.index, &entry.name, &Cancel::new())
    }

    fn current_pass(sevenz: &SevenZ) -> Arc<Pass> {
        sevenz.passes.current.lock().clone().unwrap().1
    }

    /// The entries of the fixture's one solid block, in block order.
    fn solid() -> (SevenZ, Vec<Entry>) {
        let (sevenz, mut entries) = open("nested.cb7");
        assert_eq!(sevenz.archive.blocks.len(), 1, "nested.cb7 must be solid");
        entries.sort_by_key(|entry| entry.index);
        (sevenz, entries)
    }

    #[test]
    fn a_pass_continues_forward_and_starts_over_backward() {
        let (sevenz, entries) = solid();
        let want: Vec<Vec<u8>> = entries.iter().map(|entry| read(&open("nested.cb7").0, entry).unwrap()).collect();
        assert_eq!(read(&sevenz, &entries[1]).unwrap(), want[1]);
        let pass = current_pass(&sevenz);
        let cancel = Cancel::new();
        cancel.cancel();
        assert!(sevenz.read(entries[3].index, &entries[3].name, &cancel).unwrap_err().is_cancelled());
        assert_eq!(read(&sevenz, &entries[3]).unwrap(), want[3]);
        assert!(Arc::ptr_eq(&pass, &current_pass(&sevenz)), "a later page continues the pass");
        assert_eq!(read(&sevenz, &entries[0]).unwrap(), want[0]);
        assert!(!Arc::ptr_eq(&pass, &current_pass(&sevenz)), "an earlier page starts over");
    }

    #[test]
    fn a_pass_stops_at_its_budget() {
        let (mut sevenz, entries) = solid();
        // One pass decodes every file up to the page.
        let size: u64 = sevenz.archive.files[..=entries[2].index].iter().map(|file| file.size).sum();
        sevenz.budget = size;
        assert!(read(&sevenz, &entries[2]).is_ok());
        let (mut sevenz, _) = solid();
        sevenz.budget = size - 1;
        let error = read(&sevenz, &entries[2]).unwrap_err();
        assert!(error.to_string().contains("expands past"), "{error}");
    }

    #[test]
    fn close_does_not_wait_for_the_decoder() {
        let (sevenz, entries) = solid();
        read(&sevenz, &entries[1]).unwrap();
        let pass = current_pass(&sevenz);
        let sevenz = Arc::new(sevenz);
        let request = sevenz.passes.requests.lock(); // a request in the middle of a decode
        let closer = sevenz.clone();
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
        assert!(read(&sevenz, &entries[2]).unwrap_err().is_cancelled());
    }

    #[test]
    fn cancelled_requests_do_not_wait_for_another_decode() {
        let (sevenz, entries) = solid();
        let sevenz = Arc::new(sevenz);
        let decode = sevenz.passes.requests.lock(); // another page in the middle of a slow decode
        let (reader, entry) = (sevenz.clone(), entries[1].clone());
        assert_cancel_unblocks(move |cancel| reader.read(entry.index, &entry.name, cancel));
        drop(decode);
        assert!(read(&sevenz, &entries[1]).is_ok());
    }

    #[test]
    fn other_files_are_not_7z() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("short");
        fs::write(&path, &SIGNATURE[..3]).unwrap();
        assert!(SevenZ::open(&path).unwrap().is_none());
        fs::write(&path, "plain text").unwrap();
        assert!(SevenZ::open(&path).unwrap().is_none());
    }
}
