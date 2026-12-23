//! Book formats: comic archives (ZIP, RAR, 7z and tar), and PDF and DJVU
//! pages that poppler and djvulibre draw. `open` tells formats apart by their
//! signature, not the file extension, and names text books (EPUB, FB2, DOCX,
//! DOC) for the text crate to read.

mod comic;
mod rendered;

use std::fmt;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Mutex, MutexGuard};
use yoyomi_core::{Book, Cancel, Error, Result};
use zip::ZipArchive;

pub use rendered::tool::run as run_tool;

/// A text book format, which the text crate reads.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TextFormat {
    Epub,
    Docx,
    /// An FB2 document as plain XML.
    Fb2,
    /// An FB2 document inside a ZIP archive, at `entry`.
    Fb2Zip {
        entry: String,
    },
    /// A Word 97-2003 document, which antiword reads.
    Doc,
}

/// What a file turned out to hold.
#[non_exhaustive]
pub enum Opened {
    /// A book this crate reads.
    Book(Arc<dyn Book>),
    /// A text book for the text crate, at the same path.
    Text(TextFormat),
}

impl fmt::Debug for Opened {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Opened::Book(book) => f.debug_tuple("Book").field(&book.title()).field(&book.len()).finish(),
            Opened::Text(format) => f.debug_tuple("Text").field(format).finish(),
        }
    }
}

/// The OLE2 compound file signature of Word 97-2003 documents.
const OLE2: &[u8] = b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1";

/// Opens the book at `path`. PDF, DJVU and DOC go by their signatures, then
/// ZIP, RAR, 7z and tar archives, then FB2 as XML, then a PDF signature behind
/// leading junk.
pub fn open(path: &Path) -> Result<Opened> {
    let path = std::path::absolute(path)?;
    let name = file_name(&path);
    let head = read_head(&path).map_err(|e| Error::Io(io::Error::new(e.kind(), format!("open {name}: {e}"))))?;
    if head.starts_with(b"%PDF-") {
        return rendered::open(&path, rendered::Tool::Pdf).map(Opened::Book);
    }
    if head.starts_with(b"AT&TFORM") {
        return rendered::open(&path, rendered::Tool::Djvu).map(Opened::Book);
    }
    if head.starts_with(OLE2) {
        return Ok(Opened::Text(TextFormat::Doc));
    }
    if let Some(opened) = comic::open(&path)? {
        return Ok(opened);
    }
    if head.starts_with(b"PK\x03\x04") {
        return Err(Error::Format(format!("{name}: broken ZIP archive")));
    }
    // The FB2 reader goes first; a PDF behind XML-looking junk opens through
    // `open_pdf` once it fails.
    if looks_like_xml(&head) {
        return Ok(Opened::Text(TextFormat::Fb2));
    }
    if head.windows(5).any(|w| w == b"%PDF-") {
        return rendered::open(&path, rendered::Tool::Pdf).map(Opened::Book);
    }
    Err(Error::Format(format!("{name}: unsupported format")))
}

/// Opens the file at `path` as a PDF whatever its first bytes: a PDF
/// behind junk that looks like XML, once the FB2 reader refused the file.
/// As `open`, the tools get an absolute path, so a name with a leading dash
/// is no option to them.
pub fn open_pdf(path: &Path) -> Result<Arc<dyn Book>> {
    rendered::open(&std::path::absolute(path)?, rendered::Tool::Pdf)
}

/// The file name of `path`, which errors name the book by.
pub fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned())
}

/// Junk entries of an archive: AppleDouble forks, hidden files and
/// `__MACOSX` folders.
pub fn is_hidden(name: &str) -> bool {
    name.contains("__MACOSX/") || name.rsplit('/').next().is_some_and(|base| base.starts_with('.'))
}

/// The read buffer under a ZIP archive. On a share without a page cache
/// every read that reaches the file is a network round trip, and the zip
/// crate reads the central directory one field at a time. Through 1 MiB the
/// directory of a large archive arrives in one or two round trips, and a
/// page or picture in about one per MiB.
const ZIP_BUFFER_BYTES: usize = 1 << 20;

/// Reads the directory of the ZIP archive in `reader` through the buffer.
pub fn zip_archive<R: Read + Seek>(reader: R) -> zip::result::ZipResult<ZipArchive<BufReader<R>>> {
    ZipArchive::new(BufReader::with_capacity(ZIP_BUFFER_BYTES, reader))
}

/// How often a waiting request looks at its stop tokens, which have no way
/// to wake it.
pub(crate) const CANCEL_POLL: Duration = Duration::from_millis(10);

/// Locks `mutex`, which another request may hold for a while, unless one of
/// `stops` fires first, so a cancelled request never waits out another
/// request's decode or tool run.
pub fn lock_or_cancel<'a, T>(mutex: &'a Mutex<T>, stops: &[&Cancel]) -> Result<MutexGuard<'a, T>> {
    loop {
        stops.iter().try_for_each(|stop| stop.check())?;
        if let Some(guard) = mutex.try_lock_for(CANCEL_POLL) {
            return Ok(guard);
        }
    }
}

/// The first KiB of a file, which is how far a PDF header may sit behind
/// leading junk.
fn read_head(path: &Path) -> io::Result<Vec<u8>> {
    let mut head = Vec::with_capacity(1024);
    File::open(path)?.take(1024).read_to_end(&mut head)?;
    Ok(head)
}

/// Whether `head` starts a UTF-8 or UTF-16 document that opens with a tag.
fn looks_like_xml(head: &[u8]) -> bool {
    if head.starts_with(b"\xff\xfe") || head.starts_with(b"\xfe\xff") {
        return true;
    }
    let text = head.strip_prefix(b"\xef\xbb\xbf").unwrap_or(head);
    text.iter().copied().find(|b| !b" \t\r\n".contains(b)) == Some(b'<')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_needs_a_leading_tag() {
        assert!(looks_like_xml(b"<?xml version=\"1.0\"?><FictionBook/>"));
        assert!(looks_like_xml(b"\xef\xbb\xbf \n<FictionBook/>"));
        assert!(looks_like_xml(b"\xff\xfe<\x00"));
        assert!(!looks_like_xml(b"plain text <b>"));
        assert!(!looks_like_xml(b""));
    }

    #[test]
    fn a_missing_file_names_itself() {
        let error = open(Path::new("/nonexistent/book.cbz")).unwrap_err();
        assert!(error.to_string().contains("book.cbz"), "{error}");
    }

    #[test]
    fn a_cancelled_request_stops_waiting_for_a_lock() {
        let mutex = Mutex::new(());
        let held = mutex.lock();
        let cancel = Cancel::new();
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| lock_or_cancel(&mutex, &[&cancel]).map(|_| ()));
            std::thread::sleep(CANCEL_POLL * 4);
            cancel.cancel();
            assert!(waiter.join().unwrap().unwrap_err().is_cancelled());
        });
        drop(held);
        assert!(lock_or_cancel(&mutex, &[&Cancel::new()]).is_ok());
    }

    #[test]
    fn doc_files_go_to_the_text_crate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.doc");
        let mut bytes = OLE2.to_vec();
        bytes.extend_from_slice(&[0; 64]);
        std::fs::write(&path, bytes).unwrap();
        assert!(matches!(open(&path), Ok(Opened::Text(TextFormat::Doc))));
    }
}
