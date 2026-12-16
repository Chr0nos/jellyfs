//! Background mode (`mount --detach`).
//!
//! The process forks *before* any thread, runtime or HTTP client exists. The
//! parent waits on a socket until the child reports that the mount is live
//! (or why it failed), prints that, and exits; so errors such as a wrong
//! password or an unreachable server still reach the terminal. The child
//! starts a new session and sends stdin/stdout to `/dev/null` and stderr
//! (where logs go) to the log file.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;

/// The child's end of the channel to the waiting parent.
pub struct Reporter {
    stream: UnixStream,
}

impl Reporter {
    /// The mount is live: the parent prints `msg` and exits 0.
    pub fn ok(mut self, msg: &str) {
        let _ = writeln!(self.stream, "OK {}", one_line(msg));
    }

    /// Mounting failed: the parent prints `msg` and exits 1.
    pub fn err(mut self, msg: &str) {
        let _ = writeln!(self.stream, "ERR {}", one_line(msg));
    }
}

fn one_line(s: &str) -> String {
    s.replace('\n', " ")
}

/// Fork into the background. Returns in the child only; the parent waits for
/// the child's report and exits the process.
pub fn detach(log_path: &Path) -> io::Result<Reporter> {
    if let Some(dir) = log_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(log_path)?;
    let devnull = File::options().read(true).write(true).open("/dev/null")?;
    let (parent_end, child_end) = UnixStream::pair()?;

    // SAFETY: called while the process is single-threaded (no runtime, no
    // client yet); the child only makes async-signal-safe calls before
    // returning to normal Rust code, as no other thread existed to hold locks.
    match unsafe { libc::fork() } {
        -1 => Err(io::Error::last_os_error()),
        0 => {
            drop(parent_end);
            // SAFETY: plain syscalls on file descriptors we own.
            unsafe {
                libc::setsid();
                libc::dup2(devnull.as_raw_fd(), 0);
                libc::dup2(devnull.as_raw_fd(), 1);
                libc::dup2(log.as_raw_fd(), 2);
            }
            let _ = std::env::set_current_dir("/");
            Ok(Reporter { stream: child_end })
        }
        child_pid => {
            drop(child_end);
            std::process::exit(wait_for_child(parent_end, child_pid, log_path));
        }
    }
}

/// Parent side: print the child's report; return the exit code.
fn wait_for_child(stream: UnixStream, pid: libc::pid_t, log_path: &Path) -> i32 {
    let mut line = String::new();
    let read = BufReader::new(stream).read_line(&mut line);
    let line = line.trim_end();
    match (read, line.split_once(' ')) {
        (Ok(_), Some(("OK", msg))) => {
            println!("{msg} (pid {pid}, log: {})", log_path.display());
            0
        }
        (Ok(_), Some(("ERR", msg))) => {
            eprintln!("jellyfs: error: {msg}");
            1
        }
        _ => {
            eprintln!(
                "jellyfs: error: the background process exited before mounting; see {}",
                log_path.display()
            );
            1
        }
    }
}
