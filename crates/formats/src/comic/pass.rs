//! One sequential decode of a solid stream, run by its own thread: a solid
//! RAR archive or a 7z block. The decoder hands members to the pass in
//! order, and the pass pauses it inside `begin` and its writer whenever no
//! request wants what comes next. A pass keeps its place between requests;
//! a request for a member at or before its position starts a new one.

use std::io::{self, Write};
use std::panic::{self, AssertUnwindSafe};
use std::sync::Arc;
use std::thread;

use parking_lot::{Condvar, Mutex};
use yoyomi_core::{Cancel, Error, MAX_PAGE_BYTES, Result};

use crate::{CANCEL_POLL, lock_or_cancel};

/// The pass of an archive, and the queue of requests for it.
#[derive(Default)]
pub(super) struct Passes {
    /// Serializes requests for the pass.
    pub(super) requests: Mutex<()>,
    /// The current pass and the stream it decodes. Held only briefly, so
    /// `close` never waits on it.
    pub(super) current: Mutex<Option<(usize, Arc<Pass>)>>,
}

impl Passes {
    /// The bytes of member `order` of `stream`, from the current pass if it
    /// can still reach the member, or else from the pass `start` begins.
    /// `closed` is checked under the lock `close` takes, so no pass starts
    /// after it.
    pub(super) fn read(
        &self,
        (stream, order): (usize, usize),
        name: &str,
        cancel: &Cancel,
        closed: impl Fn() -> bool,
        start: impl FnOnce() -> Result<Arc<Pass>>,
    ) -> Result<Vec<u8>> {
        let _request = lock_or_cancel(&self.requests, &[cancel])?;
        let pass = {
            let mut current = self.current.lock();
            if closed() {
                return Err(Error::Cancelled);
            }
            match current.as_ref().filter(|(decoding, pass)| *decoding == stream && pass.reaches(order)) {
                Some((_, pass)) => pass.clone(),
                None => {
                    if let Some((_, old)) = current.take() {
                        old.halt();
                    }
                    let pass = start()?;
                    *current = Some((stream, pass.clone()));
                    pass
                }
            }
        };
        pass.read(order, name, cancel)
    }

    /// Stops the current pass without waiting for it. Call after `closed`
    /// turns true.
    pub(super) fn close(&self) {
        if let Some((_, pass)) = self.current.lock().take() {
            pass.halt();
        }
    }
}

/// One sequential decode on its own thread.
pub(super) struct Pass {
    pub(super) state: Mutex<PassState>,
    /// Wakes the thread and the waiting request on every change.
    wake: Condvar,
    stop: Cancel,
    /// Stops a decoder that can stop between two writes.
    on_halt: Box<dyn Fn() + Send + Sync>,
}

#[derive(Default)]
pub(super) struct PassState {
    /// The member a request waits for, by order, and that request's token.
    want: Option<(usize, Cancel)>,
    /// How many members the pass has started; it is decoding `next - 1`.
    next: usize,
    /// The name of the member being decoded.
    name: String,
    /// Its bytes so far; `None` once a request took them.
    data: Option<Vec<u8>>,
    /// It holds more than `MAX_PAGE_BYTES`.
    overflow: bool,
    /// It is complete and verified.
    finished: bool,
    pub(super) ended: bool,
    error: Option<Error>,
}

impl PassState {
    /// Whether a live request wants `member` or a later one.
    fn wants(&self, member: usize) -> bool {
        self.want.as_ref().is_some_and(|(want, cancel)| *want >= member && !cancel.is_cancelled())
    }
}

impl Pass {
    /// Runs `decode` on a thread named `name`. It calls `begin` before each
    /// member and writes the member to `writer`; its error or its panic ends
    /// the pass. `on_halt` runs when the pass is halted.
    pub(super) fn start(
        name: &str,
        on_halt: impl Fn() + Send + Sync + 'static,
        decode: impl FnOnce(&Arc<Pass>) -> Result<()> + Send + 'static,
    ) -> Result<Arc<Pass>> {
        let pass = Arc::new(Pass { state: Mutex::default(), wake: Condvar::new(), stop: Cancel::new(), on_halt: Box::new(on_halt) });
        let runner = pass.clone();
        thread::Builder::new().name(name.into()).spawn(move || {
            let result = panic::catch_unwind(AssertUnwindSafe(|| decode(&runner)));
            let result = result.unwrap_or_else(|_| Err(Error::Format("the archive decoder panicked".into())));
            let mut state = runner.state.lock();
            state.ended = true;
            match result {
                Ok(()) => state.finished = true,
                Err(error) => state.error = Some(error),
            }
            runner.wake.notify_all();
        })?;
        Ok(pass)
    }

    /// Finishes the member being decoded and starts the next one once a
    /// request wants it. Returns false once the pass is halted.
    pub(super) fn begin(&self, name: String) -> bool {
        let mut state = self.state.lock();
        state.finished = true;
        self.wake.notify_all();
        while !state.wants(state.next) {
            if self.stop.is_cancelled() {
                return false;
            }
            self.wake.wait(&mut state);
        }
        state.next += 1;
        state.name = name;
        state.data = Some(Vec::new());
        state.overflow = false;
        state.finished = false;
        true
    }

    /// The writer for the member `begin` started.
    pub(super) fn writer(self: &Arc<Self>) -> PassWriter {
        PassWriter(self.clone())
    }

    /// Whether the pass can still hand over member `order`.
    fn reaches(&self, order: usize) -> bool {
        let state = self.state.lock();
        state.error.is_none() && if order + 1 == state.next { state.data.is_some() } else { order >= state.next && !state.ended }
    }

    fn read(&self, order: usize, name: &str, cancel: &Cancel) -> Result<Vec<u8>> {
        let mut state = self.state.lock();
        state.want = Some((order, cancel.clone()));
        self.wake.notify_all();
        let result = loop {
            if state.finished
                && state.next == order + 1
                && let Some(data) = state.data.take()
            {
                break if state.name != name {
                    Err(Error::Format(format!("archive entry {order} is {:?}, want {name:?}", state.name)))
                } else if state.overflow {
                    Err(Error::Limit(format!("{name} exceeds {MAX_PAGE_BYTES} bytes")))
                } else {
                    Ok(data)
                };
            }
            if let Some(error) = &state.error {
                break Err(error.clone());
            }
            if state.ended {
                break Err(Error::Format(format!("archive entry {name} is missing")));
            }
            if cancel.is_cancelled() || self.stop.is_cancelled() {
                break Err(Error::Cancelled);
            }
            self.wake.wait_for(&mut state, CANCEL_POLL);
        };
        state.want = None;
        result
    }

    /// Stops the thread at its next write without waiting for it.
    fn halt(&self) {
        self.stop.cancel();
        (self.on_halt)();
        let _state = self.state.lock();
        self.wake.notify_all();
    }
}

/// Collects the member being decoded, and pauses the pass while no request
/// wants it.
pub(super) struct PassWriter(Arc<Pass>);

impl Write for PassWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let pass = &self.0;
        let mut guard = pass.state.lock();
        while !guard.wants(guard.next - 1) {
            if pass.stop.is_cancelled() {
                // Not `Interrupted`, which `write_all` would retry forever.
                return Err(io::Error::other("archive pass stopped"));
            }
            pass.wake.wait(&mut guard);
        }
        let state = &mut *guard;
        match &mut state.data {
            Some(data) if !state.overflow && data.len() + buf.len() <= MAX_PAGE_BYTES => data.extend_from_slice(buf),
            _ => state.overflow = true,
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_decoder_that_panics_fails_the_request() {
        let passes = Passes::default();
        let start = || {
            Pass::start(
                "test-pass",
                || {},
                |pass| {
                    pass.begin("a".into());
                    panic!("a broken block");
                },
            )
        };
        let error = passes.read((0, 0), "a", &Cancel::new(), || false, start).unwrap_err();
        assert!(error.to_string().contains("panicked"), "{error}");
    }

    #[test]
    fn halting_a_pass_stops_its_decoder() {
        let stopped = Cancel::new();
        let on_halt = stopped.clone();
        let passes = Passes::default();
        let start = || Pass::start("test-pass", move || on_halt.cancel(), |pass| pass.begin("a".into()).then_some(()).ok_or(Error::Cancelled));
        assert_eq!(passes.read((0, 0), "a", &Cancel::new(), || false, start).unwrap(), b"");
        passes.close();
        assert!(stopped.is_cancelled());
    }
}
