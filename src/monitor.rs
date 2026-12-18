//! Wait on process exits and session changes rather than polling every project.
use crate::*;
use std::os::fd::{AsRawFd, FromRawFd};

pub struct Wait {
    queue: Option<File>,
    sources: Vec<File>,
    seconds: u64,
}

impl Wait {
    pub fn new(home: &Path) -> Result<Self> {
        let fd = unsafe { libc::kqueue() };
        ensure!(fd >= 0, "Cannot create supervisor event queue");
        let mut wait = Self {
            queue: Some(unsafe { File::from_raw_fd(fd) }),
            sources: Vec::new(),
            seconds: 120,
        };
        // A graceful gateway shutdown can finish after the sweep has
        // dropped its active PID. Reap it immediately even while parked.
        wait.register(libc::SIGCHLD as usize, libc::EVFILT_SIGNAL, 0);
        for path in ["sessions", "pools", "locks/watcher"] {
            let file = File::open(home.join(path))?;
            wait.register(
                file.as_raw_fd() as usize,
                libc::EVFILT_VNODE,
                libc::NOTE_WRITE | libc::NOTE_ATTRIB | libc::NOTE_DELETE,
            );
            wait.sources.push(file);
        }
        Ok(wait)
    }

    pub fn immediate() -> Self {
        Self {
            queue: None,
            sources: Vec::new(),
            seconds: 0,
        }
    }

    pub fn within(&mut self, seconds: u64) {
        self.seconds = self.seconds.min(seconds);
    }

    fn register(&mut self, ident: usize, filter: i16, fflags: u32) {
        let Some(queue) = &self.queue else {
            return;
        };
        let event = libc::kevent {
            ident,
            filter,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags,
            data: if filter == libc::EVFILT_TIMER {
                self.seconds as _
            } else {
                0
            },
            udata: std::ptr::null_mut(),
        };
        if unsafe {
            libc::kevent(
                queue.as_raw_fd(),
                &event,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        } < 0
        {
            self.within(1);
        }
    }

    pub fn readable(&mut self, fd: i32) {
        self.register(fd as usize, libc::EVFILT_READ, 0);
    }

    pub fn processes(&mut self, processes: Vec<Identity>) {
        for p in processes {
            self.register(p.pid as usize, libc::EVFILT_PROC, libc::NOTE_EXIT);
        }
    }

    pub fn sleep(mut self) {
        // Count time spent asleep without waking the machine. Keep a relative
        // timeout as a fallback if timer registration fails.
        if self.seconds > 0 {
            self.register(
                1,
                libc::EVFILT_TIMER,
                libc::NOTE_SECONDS | libc::NOTE_MACH_CONTINUOUS_TIME,
            );
        }
        if let Some(q) = self.queue {
            let deadline = libc::timespec {
                tv_sec: self.seconds as _,
                tv_nsec: 0,
            };
            let mut out = std::mem::MaybeUninit::uninit();
            if unsafe {
                libc::kevent(
                    q.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    out.as_mut_ptr(),
                    1,
                    &deadline,
                )
            } < 0
            {
                pause(250);
            }
        }
    }
}

pub fn notify(home: &Path) {
    if let Ok(f) = open_lock(home, "watcher") {
        let _ = f.set_modified(SystemTime::now());
    }
}
