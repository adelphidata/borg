//! Stdout and stderr for one-shot runs, where a lost byte is a lost answer.
//!
//! A pipe or terminal inherited from another program can be in non-blocking
//! mode: the mode belongs to the open file, not to one process. A write to it
//! while it is full fails with `WouldBlock` instead of waiting. The standard
//! handles pass that error on after part of the text is out, and `eprintln!`
//! panics on it. These writers wait for room and go on at the next byte, and
//! leave the mode alone, because the other program depends on it.

use std::io::{self, Write};

/// The process's stdout.
pub(crate) fn stdout() -> io::Result<impl Write> {
    #[cfg(unix)]
    return imp::WaitForRoom::to(&io::stdout());
    // Windows has no such mode on its standard handles, and its console needs
    // the text conversion that the standard handle does.
    #[cfg(not(unix))]
    return Ok(io::stdout());
}

/// The process's stderr.
pub(crate) fn stderr() -> io::Result<impl Write> {
    #[cfg(unix)]
    return imp::WaitForRoom::to(&io::stderr());
    #[cfg(not(unix))]
    return Ok(io::stderr());
}

#[cfg(unix)]
mod imp {
    use std::fs::File;
    use std::io::{self, ErrorKind, Write};
    use std::os::fd::{AsFd, AsRawFd};
    use std::time::Duration;

    /// Pause between writes to a full device that `poll` does not support.
    const RETRY: Duration = Duration::from_millis(10);

    /// An unbuffered writer that waits while the other end is full.
    pub(super) struct WaitForRoom(File);

    impl WaitForRoom {
        pub(super) fn to(target: &impl AsFd) -> io::Result<Self> {
            Ok(Self(File::from(target.as_fd().try_clone_to_owned()?)))
        }

        fn wait(&self) -> io::Result<()> {
            let mut poll = libc::pollfd {
                fd: self.0.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: FFI call on one `pollfd` that we own; the descriptor
            // stays open for as long as `self` is borrowed.
            if unsafe { libc::poll(&mut poll, 1, -1) } == -1 {
                let err = io::Error::last_os_error();
                // After a signal the caller writes again, and waits again if
                // there is still no room.
                if err.kind() != ErrorKind::Interrupted {
                    return Err(err);
                }
            } else if poll.revents & libc::POLLNVAL != 0 {
                // macOS cannot poll some devices (`/dev/tty`) and answers at
                // once. Look again after a pause, not in a busy loop.
                std::thread::sleep(RETRY);
            }
            Ok(())
        }
    }

    impl Write for WaitForRoom {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            loop {
                match self.0.write(buf) {
                    Err(e) if e.kind() == ErrorKind::WouldBlock => self.wait()?,
                    other => return other,
                }
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            self.0.flush()
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::io::Read;

        /// A reader that is slower than the writer, on a non-blocking pipe:
        /// all of the text arrives, once and in order, and the mode that the
        /// other program set is still there.
        #[test]
        fn a_full_non_blocking_pipe_loses_nothing() {
            let (mut reader, writer) = io::pipe().expect("pipe");
            let flags = |set: Option<libc::c_int>| {
                let (cmd, arg) = set.map_or((libc::F_GETFL, 0), |f| (libc::F_SETFL, f));
                // SAFETY: FFI call on a descriptor this test owns.
                unsafe { libc::fcntl(writer.as_raw_fd(), cmd, arg) }
            };
            assert_ne!(flags(Some(flags(None) | libc::O_NONBLOCK)), -1);

            // Many times what a pipe holds.
            let sent: String = (0..100_000).map(|i| format!("line {i}\n")).collect();
            let mut out = WaitForRoom::to(&writer).expect("duplicate the pipe");
            let text = sent.clone();
            let write = std::thread::spawn(move || out.write_all(text.as_bytes()));
            // Let the pipe fill before the first read.
            std::thread::sleep(Duration::from_millis(50));
            assert_ne!(flags(None) & libc::O_NONBLOCK, 0, "the mode is kept");
            drop(writer);

            let mut got = String::new();
            reader.read_to_string(&mut got).expect("read the pipe");
            write.join().expect("writer thread").expect("write all");
            assert!(got == sent, "{} of {} bytes arrived", got.len(), sent.len());
        }
    }
}
