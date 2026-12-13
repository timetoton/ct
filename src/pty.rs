//! PTY setup and child process management.
//!
//! We open a pty with `posix_openpt` (avoids a libutil dependency), fork/exec
//! the shell with the slave as its stdio and controlling terminal, and pump
//! the master fd from a dedicated reader thread into winit's event loop.

use std::ffi::CStr;
use std::io;
use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

use winit::event_loop::EventLoopProxy;

use crate::UserEvent;

pub struct Pty {
    master: OwnedFd,
    #[allow(dead_code)]
    pid: libc::pid_t,
}

impl Pty {
    pub fn spawn(
        argv: &[String],
        cols: usize,
        rows: usize,
        proxy: EventLoopProxy<UserEvent>,
    ) -> io::Result<Self> {
        if argv.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty command"));
        }

        let master_fd =
            unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
        if master_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let master = unsafe { OwnedFd::from_raw_fd(master_fd) };

        if unsafe { libc::grantpt(master_fd) } != 0 || unsafe { libc::unlockpt(master_fd) } != 0 {
            return Err(io::Error::last_os_error());
        }

        let mut name = [0i8; 256];
        if unsafe { libc::ptsname_r(master_fd, name.as_mut_ptr(), name.len()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let slave_path = unsafe { CStr::from_ptr(name.as_ptr()) }.to_owned();
        let slave_fd = unsafe {
            libc::open(
                slave_path.as_ptr(),
                libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
            )
        };
        if slave_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let slave = unsafe { OwnedFd::from_raw_fd(slave_fd) };

        set_winsize(master_fd, cols, rows);

        let stdin = dup_fd(slave_fd)?;
        let stdout = dup_fd(slave_fd)?;
        let stderr = dup_fd(slave_fd)?;

        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..]);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TERM_PROGRAM", "ct");
        cmd.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
        cmd.stdin(Stdio::from(stdin));
        cmd.stdout(Stdio::from(stdout));
        cmd.stderr(Stdio::from(stderr));

        let master_for_child = master_fd;
        unsafe {
            cmd.pre_exec(move || {
                // Becomes session leader and acquires the pty as controlling tty.
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                libc::close(master_for_child);
                Ok(())
            });
        }

        let child = cmd.spawn()?;
        let pid = child.id() as libc::pid_t;
        // The stdio OwnedFds were moved into the Command and are closed in
        // the parent after spawn; close our copy of the slave as well.
        drop(slave);

        let reader_fd = dup_fd(master_fd)?;
        let reader_raw = reader_fd.into_raw_fd();
        let proxy = proxy.clone();
        let builder = std::thread::Builder::new().name("ct-pty".into());
        builder
            .spawn(move || {
                reader_loop(reader_raw, pid, proxy);
            })
            .map_err(|e| io::Error::other(format!("cannot start reader thread: {e}")))?;

        Ok(Self { master, pid })
    }

    pub fn write(&mut self, mut data: &[u8]) -> io::Result<()> {
        let fd = self.master.as_raw_fd();
        while !data.is_empty() {
            let n = unsafe { libc::write(fd, data.as_ptr() as *const _, data.len()) };
            if n > 0 {
                data = &data[n as usize..];
            } else if n == 0 {
                break;
            } else {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
        }
        Ok(())
    }

    pub fn resize(&self, cols: usize, rows: usize) {
        set_winsize(self.master.as_raw_fd(), cols, rows);
    }
}

use std::os::fd::AsRawFd;

fn dup_fd(fd: RawFd) -> io::Result<OwnedFd> {
    let new = unsafe { libc::dup(fd) };
    if new < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(new) })
}

fn set_winsize(fd: RawFd, cols: usize, rows: usize) {
    let ws = libc::winsize {
        ws_row: rows.clamp(1, u16::MAX as usize) as u16,
        ws_col: cols.clamp(1, u16::MAX as usize) as u16,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        libc::ioctl(fd, libc::TIOCSWINSZ, &ws);
    }
}

fn reader_loop(fd: RawFd, pid: libc::pid_t, proxy: EventLoopProxy<UserEvent>) {
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut _, buf.len()) };
        if n > 0 {
            let data = buf[..n as usize].to_vec();
            if proxy.send_event(UserEvent::Data(data)).is_err() {
                break;
            }
        } else if n == 0 {
            break;
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
    }
    unsafe {
        libc::close(fd);
        libc::waitpid(pid, std::ptr::null_mut(), 0);
    }
    let _ = proxy.send_event(UserEvent::Exit);
}
