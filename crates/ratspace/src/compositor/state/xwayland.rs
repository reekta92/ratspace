//! On-demand X11 compatibility via socket-activated `xwayland-satellite`.
use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::{self, ErrorKind, Write},
    os::{
        fd::{AsRawFd, BorrowedFd, RawFd},
        linux::net::SocketAddrExt,
        unix::{
            fs::{DirBuilderExt, OpenOptionsExt},
            net::{SocketAddr, UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    rc::Rc,
    time::{Duration, Instant},
};

use rustix::{
    io::{Errno, FdFlags, fcntl_setfd},
    process::{Pid, Signal, kill_process, test_kill_process},
};
use smithay::reexports::calloop::{
    EventLoop, Interest, LoopHandle, Mode, PostAction, RegistrationToken, channel,
    generic::Generic,
    timer::{TimeoutAction, Timer},
};

use super::State;

const X11_SOCKET_DIR: &str = "/tmp/.X11-unix";
const MAX_DISPLAY: u32 = 127;
const RESPAWN_BACKOFF: Duration = Duration::from_secs(2);

pub(super) struct XWayland {
    display_name: String,
    lock_path: PathBuf,
    unix_path: PathBuf,
    marker_path: Option<PathBuf>,
    unix_listener: Rc<UnixListener>,
    abstract_listener: Rc<UnixListener>,
    tokens: [Option<RegistrationToken>; 2],
    child_pid: Option<u32>,
    last_spawn: Option<Instant>,
    exited: channel::Sender<()>,
    loop_handle: LoopHandle<'static, State>,
}

impl XWayland {
    fn probe_satellite() -> bool {
        Command::new("xwayland-satellite")
            .arg("--test-listenfd-support")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn bind_sockets() -> io::Result<(u32, PathBuf, PathBuf, UnixListener, UnixListener)> {
        if let Err(error) = DirBuilder::new().mode(0o1777).create(X11_SOCKET_DIR)
            && error.kind() != ErrorKind::AlreadyExists
        {
            return Err(error);
        }

        for display in 0..=MAX_DISPLAY {
            let lock_path = PathBuf::from(format!("/tmp/.X{display}-lock"));
            let unix_path = PathBuf::from(format!("{X11_SOCKET_DIR}/X{display}"));
            if !claim_lock(&lock_path)? {
                continue;
            }
            if fs::symlink_metadata(&unix_path).is_ok() {
                // Keep live servers that didn't leave a lockfile untouched.
                if UnixStream::connect(&unix_path).is_ok() || fs::remove_file(&unix_path).is_err() {
                    let _ = fs::remove_file(&lock_path);
                    continue;
                }
            }
            let unix_listener = match UnixListener::bind(&unix_path) {
                Ok(listener) => listener,
                Err(_) => {
                    let _ = fs::remove_file(&lock_path);
                    continue;
                }
            };
            let abstract_addr =
                SocketAddr::from_abstract_name(format!("{X11_SOCKET_DIR}/X{display}"))?;
            let abstract_listener = match UnixListener::bind_addr(&abstract_addr) {
                Ok(listener) => listener,
                Err(_) => {
                    drop(unix_listener);
                    let _ = fs::remove_file(&unix_path);
                    let _ = fs::remove_file(&lock_path);
                    continue;
                }
            };
            if unix_listener.set_nonblocking(true).is_err()
                || abstract_listener.set_nonblocking(true).is_err()
            {
                drop(abstract_listener);
                drop(unix_listener);
                let _ = fs::remove_file(&unix_path);
                let _ = fs::remove_file(&lock_path);
                continue;
            }
            return Ok((
                display,
                lock_path,
                unix_path,
                unix_listener,
                abstract_listener,
            ));
        }

        Err(io::Error::new(
            ErrorKind::AddrInUse,
            "no free X11 display number available",
        ))
    }

    fn arm(&mut self) {
        if self.child_pid.is_some() {
            return;
        }
        let listeners = [self.unix_listener.clone(), self.abstract_listener.clone()];
        for (index, listener) in listeners.into_iter().enumerate() {
            if self.tokens[index].is_some() {
                continue;
            }
            match self.loop_handle.insert_source(
                Generic::new(listener, Interest::READ, Mode::Level),
                move |_, _, state| {
                    state.activate_xwayland(index);
                    Ok(PostAction::Remove)
                },
            ) {
                Ok(token) => self.tokens[index] = Some(token),
                Err(error) => eprintln!("ratspace: watch X11 socket: {error:?}"),
            }
        }
    }

    fn disarm(&mut self, firing: usize) {
        self.tokens[firing] = None;
        let other = 1 - firing;
        if let Some(token) = self.tokens[other].take() {
            self.loop_handle.remove(token);
        }
    }
}

impl Drop for XWayland {
    fn drop(&mut self) {
        if let Some(pid) = self.child_pid.take().and_then(|p| Pid::from_raw(p as i32)) {
            let _ = kill_process(pid, Signal::TERM);
        }
        for token in self.tokens.iter_mut().filter_map(Option::take) {
            self.loop_handle.remove(token);
        }
        let _ = fs::remove_file(&self.unix_path);
        let _ = fs::remove_file(&self.lock_path);
        if let Some(marker) = &self.marker_path {
            let _ = fs::remove_file(marker);
        }
    }
}

impl State {
    pub(in crate::compositor) fn start_xwayland(&mut self, event_loop: &EventLoop<'static, Self>) {
        if self.host.environment.contains_key("DISPLAY") || self.xwayland.is_some() {
            return;
        }
        if !XWayland::probe_satellite() {
            return;
        }
        let (display, lock_path, unix_path, unix_listener, abstract_listener) =
            match XWayland::bind_sockets() {
                Ok(bound) => bound,
                Err(error) => {
                    eprintln!("ratspace: bind XWayland sockets: {error}");
                    return;
                }
            };
        let display_name = format!(":{display}");
        let marker_path = x11_marker_path(Path::new(&self.host.display)).and_then(|path| {
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&path)
                .ok()?;
            writeln!(file, "{display_name}").ok()?;
            Some(path)
        });
        let (exited, exit_rx) = channel::channel();
        if let Err(error) = event_loop
            .handle()
            .insert_source(exit_rx, |event, _, state| {
                if matches!(event, channel::Event::Msg(())) {
                    state.handle_xwayland_exit();
                }
            })
        {
            eprintln!("ratspace: register XWayland watcher: {error:?}");
            let _ = fs::remove_file(&unix_path);
            let _ = fs::remove_file(&lock_path);
            if let Some(marker) = &marker_path {
                let _ = fs::remove_file(marker);
            }
            return;
        }

        self.host.x11_display = Some(display_name.clone());
        let mut xw = XWayland {
            display_name,
            lock_path,
            unix_path,
            marker_path,
            unix_listener: Rc::new(unix_listener),
            abstract_listener: Rc::new(abstract_listener),
            tokens: [None, None],
            child_pid: None,
            last_spawn: None,
            exited,
            loop_handle: event_loop.handle(),
        };
        xw.arm();
        self.xwayland = Some(xw);
    }

    pub(super) fn is_xwayland_pid(&self, pid: u32) -> bool {
        self.xwayland.as_ref().and_then(|xw| xw.child_pid) == Some(pid)
    }

    fn activate_xwayland(&mut self, firing: usize) {
        let Some(xw) = self.xwayland.as_mut() else {
            return;
        };
        xw.disarm(firing);
        if xw.child_pid.is_some() || self.stopped {
            return;
        }
        let unix_fd = xw.unix_listener.as_raw_fd();
        let abstract_fd = xw.abstract_listener.as_raw_fd();
        let mut command = Command::new("xwayland-satellite");
        command
            .arg(&xw.display_name)
            .args(["-listenfd", &unix_fd.to_string()])
            .args(["-listenfd", &abstract_fd.to_string()])
            .env("WAYLAND_DISPLAY", &self.host.display)
            .env_remove("WAYLAND_SOCKET")
            .env_remove("DISPLAY")
            .env_remove("NOTIFY_SOCKET")
            .env_remove("RATSPACE_PANE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        // SAFETY: only async-signal-safe fcntl syscalls run between fork and exec,
        // and both FDs belong to UnixListeners kept open by the parent.
        unsafe {
            command.pre_exec(move || {
                clear_cloexec(unix_fd)?;
                clear_cloexec(abstract_fd)?;
                Ok(())
            });
        }
        xw.last_spawn = Some(Instant::now());
        match command.spawn() {
            Ok(mut child) => {
                xw.child_pid = Some(child.id());
                let exited = xw.exited.clone();
                if let Err(error) = std::thread::Builder::new()
                    .name("ratspace-xwayland".into())
                    .spawn(move || {
                        match child.wait() {
                            Ok(status) if status.success() => {}
                            Ok(status) => {
                                eprintln!("ratspace: xwayland-satellite exited with {status}")
                            }
                            Err(error) => {
                                eprintln!("ratspace: wait xwayland-satellite: {error}")
                            }
                        }
                        let _ = exited.send(());
                    })
                {
                    eprintln!("ratspace: watch xwayland-satellite: {error}");
                }
            }
            Err(error) => {
                eprintln!("ratspace: start xwayland-satellite: {error}");
                self.rearm_xwayland(RESPAWN_BACKOFF);
            }
        }
    }

    fn handle_xwayland_exit(&mut self) {
        let Some(xw) = self.xwayland.as_mut() else {
            return;
        };
        xw.child_pid = None;
        if self.stopped {
            return;
        }
        let delay = xw
            .last_spawn
            .and_then(|t| RESPAWN_BACKOFF.checked_sub(t.elapsed()));
        match delay {
            Some(wait) => self.rearm_xwayland(wait),
            None => xw.arm(),
        }
    }

    fn rearm_xwayland(&mut self, delay: Duration) {
        let Some(xw) = self.xwayland.as_ref() else {
            return;
        };
        let _ = xw
            .loop_handle
            .insert_source(Timer::from_duration(delay), |_, _, state| {
                if !state.stopped
                    && let Some(xw) = state.xwayland.as_mut()
                {
                    xw.arm();
                }
                TimeoutAction::Drop
            });
    }
}

fn claim_lock(path: &Path) -> io::Result<bool> {
    for attempt in 0..2 {
        match OpenOptions::new().write(true).create_new(true).open(path) {
            Ok(mut file) => {
                if let Err(error) = writeln!(file, "{:>10}", std::process::id()) {
                    let _ = fs::remove_file(path);
                    return Err(error);
                }
                return Ok(true);
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                if attempt == 0 && is_stale_lock(path) && fs::remove_file(path).is_ok() {
                    continue;
                }
                return Ok(false);
            }
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

fn is_stale_lock(path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(pid) = raw.trim().parse::<i32>() else {
        return false;
    };
    let Some(pid) = Pid::from_raw(pid) else {
        return false;
    };
    matches!(test_kill_process(pid), Err(Errno::SRCH))
}

fn clear_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: caller ensures fd is valid and stays open across fork/exec.
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    fcntl_setfd(borrowed, FdFlags::empty())
        .map_err(|e| io::Error::from_raw_os_error(e.raw_os_error()))
}

fn x11_marker_path(wl_path: &Path) -> Option<PathBuf> {
    let nonce = wl_path.file_name()?.to_str()?.strip_prefix("wl-")?;
    Some(wl_path.with_file_name(format!("x11-{nonce}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_path_matches_wayland_socket_nonce() {
        assert_eq!(
            x11_marker_path(Path::new("/run/user/1000/ratspace/.io-1/wl-abc")),
            Some(PathBuf::from("/run/user/1000/ratspace/.io-1/x11-abc"))
        );
        assert_eq!(x11_marker_path(Path::new("/run/wayland-0")), None);
    }

    #[test]
    fn stale_lock_reclaims_dead_pid_and_preserves_live_pid() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("live-lock");
        fs::write(&live, format!("{:>10}\n", std::process::id())).unwrap();
        assert!(!is_stale_lock(&live));

        let dead = dir.path().join("dead-lock");
        // PID 4_000_000 is above typical pid_max and absent; skip only if somehow live.
        let probe = 4_000_000;
        if matches!(
            test_kill_process(Pid::from_raw(probe).unwrap()),
            Err(Errno::SRCH)
        ) {
            fs::write(&dead, format!("{probe:>10}\n")).unwrap();
            assert!(is_stale_lock(&dead));
            assert!(claim_lock(&dead).unwrap());
            assert_eq!(
                fs::read_to_string(&dead).unwrap(),
                format!("{:>10}\n", std::process::id())
            );
        }
    }

    #[test]
    fn bound_sockets_create_x11_lockfile_and_clean_up() {
        let (display, lock_path, unix_path, unix_listener, abstract_listener) =
            XWayland::bind_sockets().unwrap();
        assert!(lock_path.exists());
        assert!(unix_path.exists());
        assert_eq!(
            fs::read_to_string(&lock_path).unwrap(),
            format!("{:>10}\n", std::process::id())
        );
        assert!(display <= MAX_DISPLAY);
        drop(abstract_listener);
        drop(unix_listener);
        fs::remove_file(&unix_path).unwrap();
        fs::remove_file(&lock_path).unwrap();
    }
}
