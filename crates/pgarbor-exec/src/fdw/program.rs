//! The output of a command, read as COPY input (PG `OpenPipeStream` for `file_fdw`'s `program`).
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_core::session::SessionShared;

use crate::copy::CopyChannel;

/// Kill the child (and its Unix process group, so pipeline grandchildren cannot keep stdout open)
/// and reap it so no zombie remains.
fn kill_and_reap(child: &mut Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    #[cfg(unix)]
    {
        let pgid = child.id();
        if pgid > 0 {
            let _ = Command::new("/bin/sh")
                .args(["-c", "kill -9 -\"$1\" 2>/dev/null || true", "sh", &pgid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub(super) struct Program {
    command: String,
    child: Child,
    chunks: Option<Receiver<std::io::Result<Vec<u8>>>>,
    reader: Option<JoinHandle<()>>,
    /// What tells that the statement is cancelled while the program says nothing.
    session: Option<Arc<SessionShared>>,
}

impl Program {
    pub(super) fn start(command: &str, session: Option<Arc<SessionShared>>) -> Result<Program> {
        let context = format!("could not execute command \"{command}\"");
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(command).stdin(Stdio::null()).stdout(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().map_err(|e| PgError::io(&context, &e))?;
        let Some(mut out) = child.stdout.take() else {
            kill_and_reap(&mut child);
            return Err(PgError::internal("a program was started without its output"));
        };
        let (send, chunks) = sync_channel(4);
        let reader = match std::thread::Builder::new().name("fdw-program".into()).spawn(move || {
            let mut buf = vec![0u8; 65536];
            loop {
                let read = out.read(&mut buf).map(|n| buf.get(..n).unwrap_or_default().to_vec());
                let last = read.as_ref().map_or(true, Vec::is_empty);
                if send.send(read).is_err() || last {
                    break;
                }
            }
        }) {
            Ok(handle) => handle,
            Err(e) => {
                kill_and_reap(&mut child);
                return Err(PgError::io(&context, &e));
            }
        };
        Ok(Program {
            command: command.to_string(),
            child,
            chunks: Some(chunks),
            reader: Some(reader),
            session,
        })
    }

    /// Cancel, statement_timeout and shutdown.
    fn check(&self) -> Result<()> {
        self.session.as_ref().map_or(Ok(()), |s| s.interrupts.check())
    }

    fn finish(&mut self) -> Result<()> {
        let status = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Err(e) => return Err(PgError::io("could not close pipe to external command", &e)),
            }
            self.check()?;
        };
        if status.success() {
            return Ok(());
        }
        let how = match status.code() {
            Some(127) => "command not found".to_string(),
            Some(126) => "command not executable".to_string(),
            Some(code) => format!("child process exited with exit code {code}"),
            None => "child process was terminated by a signal".to_string(),
        };
        Err(PgError::new(SqlState(*b"38000"), format!("program \"{}\" failed", self.command)).with_detail(how))
    }
}

impl CopyChannel for Program {
    fn read_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        loop {
            let Some(chunks) = &self.chunks else {
                return self.finish().map(|()| None);
            };
            match chunks.recv_timeout(Duration::from_millis(20)) {
                Ok(Ok(chunk)) if !chunk.is_empty() => return Ok(Some(chunk)),
                Ok(Err(e)) => return Err(PgError::io("could not read from COPY file", &e)),
                Err(RecvTimeoutError::Timeout) => self.check()?,
                Ok(Ok(_)) | Err(RecvTimeoutError::Disconnected) => return self.finish().map(|()| None),
            }
        }
    }

    fn write_chunk(&mut self, _data: &[u8]) -> Result<()> {
        Err(PgError::internal("a program's output was written to"))
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        // Kill the process group first so stdout sees EOF, then drop the channel and join the reader.
        kill_and_reap(&mut self.child);
        self.chunks.take();
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn drop_kills_and_reaps_long_running_child_and_grandchild() {
        let prog = Program::start("sleep 60 | sleep 60", None).expect("start program");
        let pid = prog.child.id();
        assert!(pid > 0);
        // Wait briefly so `/bin/sh` spawns pipeline grandchildren before drop.
        std::thread::sleep(Duration::from_millis(50));
        drop(prog);
        let mut gone = false;
        for _ in 0..100 {
            let status = Command::new("/bin/sh")
                .args(["-c", "kill -0 -\"$1\" 2>/dev/null", "sh", &pid.to_string()])
                .status()
                .expect("check pgid");
            if !status.success() {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(gone, "process group {pid} should be gone after drop");
    }

    #[cfg(unix)]
    #[test]
    fn reads_output_and_reaps_on_eof() {
        let mut prog = Program::start("printf 'hello\\n'", None).expect("start program");
        let mut out = Vec::new();
        while let Some(chunk) = prog.read_chunk().expect("read chunk") {
            out.extend_from_slice(&chunk);
        }
        assert_eq!(out, b"hello\n");
    }
}
