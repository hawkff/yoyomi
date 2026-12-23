//! Search through a book: its text pages, PDF and DJVU text layers, and
//! tesseract OCR for the other pages, in the background and cancellable.

mod ocr;
mod search;

pub use ocr::tesseract_available;
pub use search::{Progress, Search, find_in_lines, may_have_text};
