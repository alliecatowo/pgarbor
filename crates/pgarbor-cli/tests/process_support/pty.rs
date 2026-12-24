//! Runs `pgarbor` on a pseudo-terminal, the way a person at a keyboard does: the child gets the
//! terminal as its standard streams and as its controlling terminal, so Ctrl-C sent here reaches
//! it as SIGINT, and the window size is the one given. Only libc and the standard library are used.

use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

pub struct Pty {
    master: File,
    child: Child,
    output: Receiver<Vec<u8>>,
    /// Everything the child wrote so far (stdout and stderr share the terminal).
    pub transcript: String,
    /// Where the next [`Pty::expect`] starts looking: just after the last text it matched.
    cursor: usize,
}

impl Pty {
    /// Starts `command` on a new terminal of `columns` by `rows` characters.
    pub fn spawn(mut command: Command, columns: u16, rows: u16) -> std::io::Result<Pty> {
        let size = libc::winsize { ws_row: rows, ws_col: columns, ws_xpixel: 0, ws_ypixel: 0 };
        let mut master: libc::c_int = -1;
        let mut slave: libc::c_int = -1;
        // SAFETY: openpty writes one descriptor into each out-pointer; the size is a valid winsize.
        let opened = unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), &size as *const libc::winsize as *mut libc::winsize) };
        if opened != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: both descriptors were just created by openpty and nothing else owns them.
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        let standard = |file: &File| -> std::io::Result<Stdio> {
            // SAFETY: dup returns a new descriptor for the slave, owned by the Stdio it is wrapped in.
            let fd = unsafe { libc::dup(file.as_raw_fd()) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: `fd` is a fresh descriptor from dup, so this File is its only owner.
            Ok(Stdio::from(unsafe { File::from_raw_fd(fd) }))
        };
        command.stdin(standard(&slave)?).stdout(standard(&slave)?).stderr(standard(&slave)?);
        // SAFETY: between fork and exec only async-signal-safe calls run: setsid, then making the
        // terminal (descriptor 0, the slave) the controlling terminal of the new session.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn()?;
        drop(slave);
        let mut reader = master.try_clone()?;
        let (sender, output) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buffer = [0u8; 4096];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => {
                        if sender.send(buffer[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    // On macOS and Linux the master reports EIO once every holder of the slave is gone.
                    Err(_) => break,
                }
            }
        });
        Ok(Pty { master, child, output, transcript: String::new(), cursor: 0 })
    }

    /// Types `text` (a carriage return presses Enter, as on a real terminal).
    pub fn send(&mut self, text: &str) -> std::io::Result<()> {
        self.master.write_all(text.as_bytes())?;
        self.master.flush()
    }

    /// Presses Ctrl-C.
    pub fn interrupt(&mut self) -> std::io::Result<()> {
        self.send("\u{3}")
    }

    /// Waits until `needle` appears after the text the previous call matched (or from the start),
    /// or `timeout` passes. Returns the text from the old cursor through the match.
    pub fn expect(&mut self, needle: &str, timeout: Duration) -> Result<String, String> {
        let start = self.cursor;
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(found) = self.transcript[start..].find(needle) {
                let end = start + found + needle.len();
                self.cursor = end;
                return Ok(self.transcript[start..end].to_owned());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(format!("no {needle:?} within {timeout:?}; got {:?}", &self.transcript[start..]));
            }
            self.pump(deadline - now);
        }
    }

    /// Waits up to `timeout` for the child to exit and returns its status, or None.
    pub fn wait_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                // Collect what the child printed before it exited.
                self.pump(Duration::from_millis(20));
                return Some(status);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            self.pump((deadline - now).min(Duration::from_millis(20)));
        }
    }

    /// Kills the child if it is still running (used on drop and after a failed expectation).
    pub fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Moves what the reader thread has received into the transcript, waiting at most `wait`
    /// for the first chunk.
    fn pump(&mut self, wait: Duration) {
        match self.output.recv_timeout(wait) {
            Ok(chunk) => self.transcript.push_str(&String::from_utf8_lossy(&chunk)),
            Err(_) => {}
        }
        loop {
            match self.output.try_recv() {
                Ok(chunk) => self.transcript.push_str(&String::from_utf8_lossy(&chunk)),
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        self.kill();
    }
}
