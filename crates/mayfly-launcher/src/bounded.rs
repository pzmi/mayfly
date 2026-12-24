//! Reading and writing a pipe with a deadline. The host bounds its own side of an exec, but ending `tart exec`
//! need not end the process in the guest: without a deadline here, a launcher whose host gave up
//! would hold the launch lock for ever, and could start a runner long after nobody expects one.

use std::io;
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;

use crate::{Failure, exit};

/// Reads into `buffer` once some bytes, or the end of file (0), are there. Pinned by
/// `tests::should_stop_waiting_when_nothing_is_written_by_the_deadline`.
///
/// # Errors
/// [`exit::INTERNAL`] at `until`, or when the read fails.
pub fn read(source: &impl AsFd, buffer: &mut [u8], until: Instant) -> Result<usize, Failure> {
    loop {
        let left = until.saturating_duration_since(Instant::now());
        let timeout = Timespec::try_from(left).map_err(|_| failed("a deadline out of range"))?;
        let mut waited = [PollFd::new(source, PollFlags::IN)];
        match poll(&mut waited, Some(&timeout)) {
            Ok(0) => return Err(failed("the other side wrote nothing by the deadline")),
            Ok(_) => {}
            Err(Errno::INTR) => continue,
            Err(err) => return Err(failed(&err.to_string())),
        }
        match rustix::io::read(source, &mut *buffer) {
            Ok(count) => return Ok(count),
            Err(Errno::INTR | Errno::AGAIN) => {}
            Err(err) => return Err(failed(&err.to_string())),
        }
    }
}

fn failed(why: &str) -> Failure {
    Failure::new(exit::INTERNAL, format!("reading a pipe: {why}"))
}

/// The most bytes written at once: POSIX's `PIPE_BUF`, for which a pipe that polls writable always
/// has room, so the write never blocks although the pipe itself may.
const CHUNK: usize = 512;

/// Writes `bytes`, all of them by `until`. Pinned by
/// `tests::should_stop_writing_when_nobody_reads_by_the_deadline`.
///
/// # Errors
/// [`io::ErrorKind::TimedOut`] at `until`, else what the write failed with.
pub fn write(sink: &impl AsFd, bytes: &[u8], until: Instant) -> io::Result<()> {
    let mut left = bytes;
    while !left.is_empty() {
        let wait = until.saturating_duration_since(Instant::now());
        let timeout = Timespec::try_from(wait).map_err(io::Error::other)?;
        match poll(&mut [PollFd::new(sink, PollFlags::OUT)], Some(&timeout)) {
            Ok(0) => return Err(io::ErrorKind::TimedOut.into()),
            Ok(_) => {}
            Err(Errno::INTR) => continue,
            Err(e) => return Err(e.into()),
        }
        match rustix::io::write(sink, &left[..left.len().min(CHUNK)]) {
            Ok(count) => left = &left[count..],
            Err(Errno::INTR | Errno::AGAIN) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Reads one line of at most `limit` bytes, its newline left out, within `deadline`. It reads byte
/// by byte, so nothing after the line is consumed. Pinned by
/// `tests::should_leave_the_rest_unread_when_a_line_is_read`.
///
/// # Errors
/// [`exit::USAGE`] for a longer line, one that is not UTF-8 or one that ends without a newline;
/// [`exit::INTERNAL`] as [`read`] does.
pub fn line(source: &impl AsFd, limit: usize, deadline: Duration) -> Result<String, Failure> {
    let until = Instant::now() + deadline;
    let mut bytes = Vec::with_capacity(limit);
    let mut byte = [0_u8; 1];
    while read(source, &mut byte, until)? == 1 {
        if byte[0] == b'\n' {
            return String::from_utf8(bytes)
                .map_err(|_| Failure::new(exit::USAGE, "the first line of stdin is not text"));
        }
        if bytes.len() == limit {
            return Err(Failure::new(
                exit::USAGE,
                "the first line of stdin is too long",
            ));
        }
        bytes.push(byte[0]);
    }
    Err(Failure::new(exit::USAGE, "stdin holds no complete line"))
}

/// The JIT config, on its way to the runner. It has no `Debug` and its bytes are overwritten when
/// it is dropped, best effort: no test can look at freed memory without `unsafe`, so none pins it. The copy the standard library makes to
/// start the runner is only freed, and the one in the runner's own environment is there for the
/// job to read whatever this process does.
pub struct Config(Vec<u8>);

impl Config {
    /// Its bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for Config {
    fn drop(&mut self) {
        self.0.fill(0);
        std::hint::black_box(&self.0);
    }
}

/// Reads the `length` bytes of a config within `deadline`, and nothing after them: it waits for no
/// end of file, which a guest agent need not pass on. The buffer never grows, so no copy is left
/// behind. Pinned by `tests::should_take_exactly_the_announced_bytes_when_reading_a_config`.
///
/// # Errors
/// [`exit::NO_CONFIG`] when `source` ends before; [`exit::INTERNAL`] as [`read`] does.
pub fn config(source: &impl AsFd, length: usize, deadline: Duration) -> Result<Config, Failure> {
    let until = Instant::now() + deadline;
    let mut config = Config(vec![0; length]);
    let mut filled = 0;
    while filled < length {
        match read(source, &mut config.0[filled..], until)? {
            0 => {
                return Err(Failure::new(
                    exit::NO_CONFIG,
                    "stdin ended before the whole config",
                ));
            }
            count => filled += count,
        }
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    const SOON: Duration = Duration::from_millis(1);
    const LONG: Duration = Duration::from_secs(10);

    #[test]
    fn should_stop_waiting_when_nothing_is_written_by_the_deadline() {
        // given: a pipe whose writer stays open and silent
        let (reader, _writer) = std::io::pipe().expect("a pipe");

        // when
        let read = line(&reader, 8, SOON);

        // then
        assert_eq!(read.map_err(|f| f.code), Err(exit::INTERNAL));
    }

    #[test]
    fn should_leave_the_rest_unread_when_a_line_is_read() {
        // given
        let (reader, mut writer) = std::io::pipe().expect("a pipe");
        writer.write_all(b"hello\nrest").expect("written");
        drop(writer);

        // when
        let first = line(&reader, 5, LONG);
        let rest = config(&reader, 4, LONG);

        // then
        assert_eq!(first, Ok("hello".to_owned()));
        assert_eq!(rest.map(|c| c.bytes().to_vec()), Ok(b"rest".to_vec()));
    }

    #[test]
    fn should_refuse_a_line_when_it_is_long_unfinished_or_not_text() {
        // given
        let inputs: [&[u8]; 4] = [b"123456\n", b"12345", b"", b"\xff\n"];

        // when
        let codes = inputs.map(|input| {
            let (reader, mut writer) = std::io::pipe().expect("a pipe");
            writer.write_all(input).expect("written");
            drop(writer);
            line(&reader, 5, LONG).map_err(|f| f.code)
        });

        // then
        assert_eq!(codes, [const { Err(exit::USAGE) }; 4]);
    }

    #[test]
    fn should_take_exactly_the_announced_bytes_when_reading_a_config() {
        // given: a writer that stays open, then ones that end early
        let (reader, mut open) = std::io::pipe().expect("a pipe");
        open.write_all(b"12345").expect("written");
        let short = |bytes: &[u8]| {
            let (reader, mut writer) = std::io::pipe().expect("a pipe");
            writer.write_all(bytes).expect("written");
            drop(writer);
            config(&reader, 4, LONG)
                .map(|c| c.bytes().to_vec())
                .map_err(|f| f.code)
        };

        // when
        let whole = config(&reader, 4, LONG).map(|c| c.bytes().to_vec());
        let cut = [short(b"123"), short(b"")];

        // then
        assert_eq!(whole, Ok(b"1234".to_vec()));
        assert_eq!(cut, [const { Err(exit::NO_CONFIG) }; 2]);
    }

    #[test]
    fn should_stop_writing_when_nobody_reads_by_the_deadline() {
        // given: more than a pipe holds, and a reader that never reads
        let (reader, writer) = std::io::pipe().expect("a pipe");
        let bytes = vec![b'x'; 1 << 20];

        // when
        let stuck = write(&writer, &bytes, Instant::now() + SOON).map_err(|e| e.kind());
        drop(reader);
        let gone = write(&writer, b"x", Instant::now() + LONG).map_err(|e| e.kind());

        // then
        assert_eq!(stuck, Err(io::ErrorKind::TimedOut));
        assert_eq!(gone, Err(io::ErrorKind::BrokenPipe));
    }
}
