//! Plain tar archives. Files sit uncompressed after their headers, so the
//! listing keeps each file's offset and a page is one seek and one read.

use std::fs::File;
use std::io::{BufReader, ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;

use parking_lot::Mutex;
use yoyomi_core::{Cancel, Error, Result};

use super::{Entry, read_bounded};
use crate::lock_or_cancel;

/// The longest file name a GNU or PAX header may carry.
const MAX_NAME_BYTES: u64 = 64 << 10;

pub(super) struct Tar {
    /// `None` once the book closes.
    file: Mutex<Option<File>>,
    /// The offset and size of each entry's data, by entry index.
    spans: Vec<(u64, u64)>,
}

impl Tar {
    /// Lists the regular files of a tar archive, or returns `None` when
    /// `path` does not start with a tar header.
    pub(super) fn open(path: &Path) -> Result<Option<(Tar, Vec<Entry>)>> {
        let mut file = File::open(path)?;
        let mut header = [0; 512];
        match file.read_exact(&mut header) {
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => return Ok(None),
            result => result?,
        }
        if !is_tar(&header) {
            return Ok(None);
        }
        file.rewind()?;
        let mut archive = ::tar::Archive::new(BufReader::new(file));
        let (mut spans, mut entries) = (Vec::new(), Vec::new());
        // Raw entries hand over GNU long names and PAX paths unread, so their
        // size is checked before they are read.
        let mut long_name = None;
        for entry in archive.entries_with_seek()?.raw(true) {
            let mut entry = entry?;
            let kind = entry.header().entry_type();
            if kind.is_gnu_longname() || kind.is_pax_local_extensions() {
                if entry.size() > MAX_NAME_BYTES {
                    return Err(Error::Limit(format!("a tar file name exceeds {MAX_NAME_BYTES} bytes")));
                }
                long_name = if kind.is_gnu_longname() {
                    let mut name = Vec::new();
                    entry.read_to_end(&mut name)?;
                    Some(name.split(|&byte| byte == 0).next().unwrap_or_default().to_vec())
                } else {
                    let mut extensions = entry.pax_extensions()?.into_iter().flatten().flatten();
                    extensions.find(|extension| extension.key_bytes() == b"path").map(|path| path.value_bytes().to_vec())
                };
                continue;
            }
            let name = long_name.take().unwrap_or_else(|| entry.path_bytes().into_owned());
            if !kind.is_file() {
                continue;
            }
            // `tar -cf book.cbt .` names every file `./…`.
            let name = String::from_utf8_lossy(&name).trim_start_matches("./").to_owned();
            entries.push(Entry { name, index: spans.len() });
            spans.push((entry.raw_file_position(), entry.size()));
        }
        let file = archive.into_inner().into_inner();
        Ok(Some((Tar { file: Mutex::new(Some(file)), spans }, entries)))
    }

    /// The bytes of entry `index`, failing past `limit` bytes.
    pub(super) fn read(&self, index: usize, limit: usize, cancel: &Cancel, closed: &Cancel) -> Result<Vec<u8>> {
        let (offset, size) = self.spans[index];
        if size > limit as u64 {
            return Err(Error::Limit(format!("data exceeds {limit} bytes")));
        }
        let mut file = lock_or_cancel(&self.file, &[cancel, closed])?;
        let file = file.as_mut().ok_or(Error::Cancelled)?;
        file.seek(SeekFrom::Start(offset))?;
        let data = read_bounded(file.take(size), limit, cancel, closed)?;
        if data.len() as u64 != size {
            return Err(Error::Format("tar archive ends inside a file".into()));
        }
        Ok(data)
    }

    pub(super) fn close(&self) {
        *self.file.lock() = None;
    }
}

/// Whether `header` is a tar header. Its checksum decides, which POSIX, GNU
/// and older headers all carry; the `ustar` mark alone can be text of another
/// file.
fn is_tar(header: &[u8; 512]) -> bool {
    // The checksum field counts as spaces in its own sum. Some old writers
    // summed signed bytes.
    let sum = |value: fn(u8) -> i64| header.iter().enumerate().map(|(i, &byte)| if (148..156).contains(&i) { 32 } else { value(byte) }).sum::<i64>();
    let field = std::str::from_utf8(&header[148..156]).unwrap_or("");
    let field = field.trim_matches(|c: char| c == '\0' || c == ' ');
    !field.is_empty() && i64::from_str_radix(field, 8).is_ok_and(|stored| stored == sum(i64::from) || stored == sum(|byte| (byte as i8).into()))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::super::tests::fixture;
    use super::*;

    fn read(tar: &Tar, entry: &Entry) -> Result<Vec<u8>> {
        tar.read(entry.index, 1 << 20, &Cancel::new(), &Cancel::new())
    }

    #[test]
    fn names_lose_their_leading_dot_folder() {
        let (tar, entries) = Tar::open(&fixture("nested.cbt")).unwrap().unwrap();
        assert!(entries.iter().any(|entry| entry.name == "ch1/p10.png"), "{entries:?}");
        assert!(entries.iter().all(|entry| !entry.name.starts_with("./")));
        let notes = entries.iter().find(|entry| entry.name == "notes.txt").unwrap();
        assert_eq!(read(&tar, notes).unwrap(), b"not a page\n");
        assert!(matches!(tar.read(notes.index, 4, &Cancel::new(), &Cancel::new()), Err(Error::Limit(_))));
    }

    #[test]
    fn old_headers_open_by_their_checksum() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.cbt");
        let mut builder = ::tar::Builder::new(Vec::new());
        append(&mut builder, ::tar::Header::new_old(), "page.png", b"abc");
        let mut bytes = builder.into_inner().unwrap();
        assert_ne!(&bytes[257..262], b"ustar");
        fs::write(&path, &bytes).unwrap();
        let (tar, entries) = Tar::open(&path).unwrap().unwrap();
        assert_eq!(read(&tar, &entries[0]).unwrap(), b"abc");
        // A broken checksum makes the same bytes no tar archive.
        bytes[0] ^= 1;
        fs::write(&path, &bytes).unwrap();
        assert!(Tar::open(&path).unwrap().is_none());
    }

    fn append(builder: &mut ::tar::Builder<Vec<u8>>, mut header: ::tar::Header, name: &str, data: &[u8]) {
        header.set_size(data.len() as u64);
        builder.append_data(&mut header, name, data).unwrap();
    }

    #[test]
    fn long_names_come_from_gnu_and_pax_headers_within_a_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.cbt");
        let long = format!("{}/page.png", "folder".repeat(30));
        let mut builder = ::tar::Builder::new(Vec::new());
        append(&mut builder, ::tar::Header::new_gnu(), &long, b"gnu");
        builder.append_pax_extensions([("path", &b"pax/page.png"[..])]).unwrap();
        append(&mut builder, ::tar::Header::new_ustar(), "short.png", b"pax");
        append(&mut builder, ::tar::Header::new_ustar(), "plain.png", b"plain");
        fs::write(&path, builder.into_inner().unwrap()).unwrap();
        let (tar, entries) = Tar::open(&path).unwrap().unwrap();
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, [long.as_str(), "pax/page.png", "plain.png"]);
        assert_eq!(read(&tar, &entries[1]).unwrap(), b"pax");

        let mut builder = ::tar::Builder::new(Vec::new());
        let mut header = ::tar::Header::new_gnu();
        header.set_entry_type(::tar::EntryType::GNULongName);
        append(&mut builder, header, "././@LongLink", &vec![b'a'; MAX_NAME_BYTES as usize + 1]);
        append(&mut builder, ::tar::Header::new_gnu(), "page.png", b"page");
        fs::write(&path, builder.into_inner().unwrap()).unwrap();
        assert!(matches!(Tar::open(&path), Err(Error::Limit(_))));
    }

    #[test]
    fn a_cut_archive_fails_its_last_read() {
        let bytes = fs::read(fixture("nested.cbt")).unwrap();
        let (tar, entries) = Tar::open(&fixture("nested.cbt")).unwrap().unwrap();
        let last = entries.iter().max_by_key(|entry| tar.spans[entry.index].0).unwrap();
        let end = tar.spans[last.index].0 as usize + 1;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cut.cbt");
        fs::write(&path, &bytes[..end]).unwrap();
        let (tar, entries) = Tar::open(&path).unwrap().unwrap();
        assert!(matches!(read(&tar, entries.last().unwrap()), Err(Error::Format(_))));
    }

    #[test]
    fn a_closed_archive_reads_nothing() {
        let (tar, entries) = Tar::open(&fixture("nested.cbt")).unwrap().unwrap();
        tar.close();
        assert!(read(&tar, &entries[0]).unwrap_err().is_cancelled());
    }

    #[test]
    fn checksums_of_signed_bytes_hold_too() {
        let mut header = [0; 512];
        header[..6].copy_from_slice("é.png".as_bytes());
        let sum = |header: &[u8; 512], value: fn(u8) -> i64| header.iter().map(|&byte| value(byte)).sum::<i64>() + 8 * 32;
        for (value, holds) in
            [(sum(&header, i64::from), true), (sum(&header, |byte| (byte as i8).into()), true), (sum(&header, i64::from) + 1, false)]
        {
            let mut header = header;
            header[148..156].copy_from_slice(format!("{value:06o}\0 ").as_bytes());
            assert_eq!(is_tar(&header), holds, "{value}");
        }
    }

    #[test]
    fn other_files_are_not_tar() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        fs::write(&path, "plain text").unwrap();
        assert!(Tar::open(&path).unwrap().is_none());
        fs::write(&path, [0; 1024]).unwrap();
        assert!(Tar::open(&path).unwrap().is_none());
        let mut book = format!("{:<256}gustar", "<FictionBook>").into_bytes();
        book.resize(1024, b' ');
        fs::write(&path, book).unwrap();
        assert!(Tar::open(&path).unwrap().is_none(), "the mark in the text of a book");
    }
}
