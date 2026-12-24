//! The output of a command, read as COPY input (PG `OpenPipeStream` for `file_fdw`'s `program`).
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_core::session::SessionShared;

use crate::copy::CopyChannel;

pub(super) struct Program {
    command: String,
    child: Child,
    chunks: Receiver<std::io::Result<Vec<u8>>>,
    /// What tells that the statement is cancelled while the program says nothing.
    session: Option<Arc<SessionShared>>,
}

impl Program {
    pub(super) fn start(command: &str, session: Option<Arc<SessionShared>>) -> Result<Program> {
        let context = format!("could not execute command \"{command}\"");
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg(command)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| PgError::io(&context, &e))?;
        let Some(mut out) = child.stdout.take() else {
            return Err(PgError::internal("a program was started without its output"));
        };
        let (send, chunks) = sync_channel(4);
        std::thread::Builder::new()
            .name("fdw-program".into())
            .spawn(move || {
                let mut buf = vec![0u8; 65536];
                loop {
                    let read = out.read(&mut buf).map(|n| buf.get(..n).unwrap_or_default().to_vec());
                    let last = read.as_ref().map_or(true, Vec::is_empty);
                    if send.send(read).is_err() || last {
                        break;
                    }
                }
            })
            .map_err(|e| PgError::io(&context, &e))?;
        Ok(Program { command: command.to_string(), child, chunks, session })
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
            match self.chunks.recv_timeout(Duration::from_millis(20)) {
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
        // A program that is still running has nothing left to say to anyone.
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
