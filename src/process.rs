use std::io::Read;
use std::ops::{Deref, DerefMut};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Finds `<stem>.exe` or `<stem>.cmd` on the absolute PATH entries, falling
/// back to a bare `stem` lookup.
pub fn windows_command(stem: &str) -> Command {
    if let Some(path) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&path) {
            if !directory.is_absolute() {
                continue;
            }
            for extension in ["exe", "cmd"] {
                let candidate = directory.join(format!("{stem}.{extension}"));
                if candidate.is_file() {
                    return Command::new(candidate);
                }
            }
        }
    }
    Command::new(stem)
}

#[derive(Debug, PartialEq)]
pub enum OutputError {
    Spawn,
    TimedOut,
    Read,
}

/// Runs `command` hidden and returns its exit status and up to 64 KiB of
/// stdout, killing it and its descendants once `timeout` passes.
pub fn output_timeout(
    mut command: Command,
    timeout: Duration,
) -> Result<(ExitStatus, Vec<u8>), OutputError> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    let mut child = ManagedChild::spawn(&mut command).map_err(|_| OutputError::Spawn)?;
    let stdout = child.stdout.take().unwrap();
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = stdout
            .take(64 * 1024)
            .read_to_end(&mut bytes)
            .map(|_| bytes);
        let _ = sender.send(result);
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            _ => return Err(OutputError::TimedOut),
        }
    };
    let output = receiver
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| OutputError::TimedOut)?
        .map_err(|_| OutputError::Read)?;
    Ok((status, output))
}

pub struct ManagedChild {
    child: Child,
    job: HANDLE,
}

// SAFETY: `job` is an owned kernel handle that is only closed in Drop. Kernel
// handles are valid from any thread, so a child can be opened on one thread
// and used or dropped on another.
unsafe impl Send for ManagedChild {}

impl ManagedChild {
    // The job owns helper descendants too, including those started by a CLI shim.
    pub fn spawn(command: &mut Command) -> Result<Self, String> {
        let job = unsafe { CreateJobObjectW(None, None) }
            .map_err(|_| "Could not create a helper process job.".to_string())?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limits) as u32,
            )
        }
        .is_err()
        {
            unsafe { CloseHandle(job) }.ok();
            return Err("Could not configure helper process cleanup.".into());
        }
        let child = match command.spawn() {
            Ok(child) => child,
            Err(_) => {
                unsafe { CloseHandle(job) }.ok();
                return Err(
                    "CLI was not found or could not start. Check installation and PATH.".into(),
                );
            }
        };
        let managed = Self { child, job };
        unsafe { AssignProcessToJobObject(job, HANDLE(managed.child.as_raw_handle())) }
            .map_err(|_| "Could not manage helper process cleanup.".to_string())?;
        Ok(managed)
    }
}

impl Deref for ManagedChild {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.child
    }
}

impl DerefMut for ManagedChild {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.child
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.job) }.ok();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
