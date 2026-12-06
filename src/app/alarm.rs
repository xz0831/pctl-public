//! The loop's timed wake on an exact timer. macOS stretches a plain timed wait (a channel's
//! `recv_timeout`, a `select` timeout) for an app it counts as background: a 15 ms wait took
//! ~125 ms, and a pane that keeps printing was redrawn about half as often as its read gap allows.
//! A kqueue timer marked `NOTE_CRITICAL` keeps its time. The loop waits on its channel and this
//! thread sends `Wake::Tick` at the deadline; a new deadline replaces the old one.
use super::Wake;
use std::{io, sync::mpsc, time::Instant};

#[cfg(target_os = "macos")]
pub(super) use mac::Alarm;

/// Elsewhere the loop keeps its plain timed wait.
#[cfg(not(target_os = "macos"))]
pub(super) struct Alarm;
#[cfg(not(target_os = "macos"))]
impl Alarm {
    pub(super) fn start(_: mpsc::Sender<Wake>) -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }
    pub(super) fn set(&self, _: Instant) {}
}

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use std::{
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        thread,
    };

    const TIMER: usize = 1;
    const CHANGED: usize = 2;

    pub(in crate::app) struct Alarm {
        shared: Arc<Shared>,
    }
    struct Shared {
        queue: OwnedFd,
        deadline: Mutex<Option<Instant>>,
        stop: AtomicBool,
    }

    impl Alarm {
        pub(in crate::app) fn start(wake: mpsc::Sender<Wake>) -> io::Result<Self> {
            // SAFETY: kqueue returns a new descriptor that nothing else owns.
            let fd = unsafe { libc::kqueue() };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: fd is valid and owned only here.
            let queue = unsafe { OwnedFd::from_raw_fd(fd) };
            change(
                &queue,
                event(
                    CHANGED,
                    libc::EVFILT_USER,
                    libc::EV_ADD | libc::EV_CLEAR,
                    0,
                    0,
                ),
            )?;
            let shared = Arc::new(Shared {
                queue,
                deadline: Mutex::new(None),
                stop: AtomicBool::new(false),
            });
            let s = shared.clone();
            thread::Builder::new()
                .name("pctl-alarm".into())
                .spawn(move || s.run(&wake))?;
            Ok(Alarm { shared })
        }
        /// Wake the loop at `at` (replacing the deadline asked before).
        pub(in crate::app) fn set(&self, at: Instant) {
            *self
                .shared
                .deadline
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(at);
            self.shared.poke();
        }
    }
    impl Drop for Alarm {
        fn drop(&mut self) {
            self.shared.stop.store(true, Ordering::Relaxed);
            self.shared.poke();
        }
    }

    impl Shared {
        fn poke(&self) {
            let _ = change(
                &self.queue,
                event(CHANGED, libc::EVFILT_USER, 0, libc::NOTE_TRIGGER, 0),
            );
        }
        fn run(&self, wake: &mpsc::Sender<Wake>) {
            loop {
                let mut ready = std::mem::MaybeUninit::<libc::kevent>::uninit();
                // SAFETY: one writable event, a valid queue, no timeout.
                let n = unsafe {
                    libc::kevent(
                        self.queue.as_raw_fd(),
                        std::ptr::null(),
                        0,
                        ready.as_mut_ptr(),
                        1,
                        std::ptr::null(),
                    )
                };
                if self.stop.load(Ordering::Relaxed) {
                    return;
                }
                if n < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    // The loop's own timed wait takes over (late, as before).
                    return;
                }
                // Either the deadline changed or the timer fired: in both cases the deadline
                // decides. A timer of a replaced deadline that fires is re-armed, not sent.
                let mut deadline = self.deadline.lock().unwrap_or_else(|e| e.into_inner());
                let Some(at) = *deadline else { continue };
                let left = at.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    *deadline = None;
                    drop(deadline);
                    if wake.send(Wake::Tick).is_err() {
                        return;
                    }
                    continue;
                }
                let us = isize::try_from(left.as_micros().max(1)).unwrap_or(isize::MAX);
                let flags = libc::EV_ADD | libc::EV_ONESHOT;
                let fflags = libc::NOTE_USECONDS | libc::NOTE_CRITICAL;
                if change(
                    &self.queue,
                    event(TIMER, libc::EVFILT_TIMER, flags, fflags, us),
                )
                .is_err()
                {
                    return;
                }
            }
        }
    }

    fn event(ident: usize, filter: i16, flags: u16, fflags: u32, data: isize) -> libc::kevent {
        libc::kevent {
            ident,
            filter,
            flags,
            fflags,
            data,
            udata: std::ptr::null_mut(),
        }
    }
    fn change(queue: &OwnedFd, ev: libc::kevent) -> io::Result<()> {
        // SAFETY: one readable change, a valid queue, no events asked back.
        let n = unsafe {
            libc::kevent(
                queue.as_raw_fd(),
                &ev,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::time::Duration;

        #[test]
        fn the_tick_comes_at_the_deadline_and_a_new_deadline_replaces_the_old() {
            let (tx, rx) = mpsc::channel();
            let alarm = Alarm::start(tx).unwrap();
            let start = Instant::now();
            alarm.set(start + Duration::from_millis(15));
            assert!(matches!(
                rx.recv_timeout(Duration::from_secs(2)),
                Ok(Wake::Tick)
            ));
            let took = start.elapsed();
            assert!(took >= Duration::from_millis(15), "never early: {took:?}");
            assert!(took < Duration::from_millis(90), "not stretched: {took:?}");
            // Moved later before it fired: one tick, at the later time.
            let start = Instant::now();
            alarm.set(start + Duration::from_millis(10));
            alarm.set(start + Duration::from_millis(40));
            assert!(matches!(
                rx.recv_timeout(Duration::from_secs(2)),
                Ok(Wake::Tick)
            ));
            assert!(start.elapsed() >= Duration::from_millis(40));
            assert!(
                rx.recv_timeout(Duration::from_millis(80)).is_err(),
                "no second tick"
            );
            // A deadline already passed ticks at once.
            alarm.set(Instant::now());
            assert!(matches!(
                rx.recv_timeout(Duration::from_secs(2)),
                Ok(Wake::Tick)
            ));
            drop(alarm);
        }
    }
}
