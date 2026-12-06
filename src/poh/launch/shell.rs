//! The pane supervisor. Suspension is refused until the harness exits; the person's shell then
//! owns its own job table. No shell parses the resolved argv.
use anyhow::{Context, Result, ensure};
use std::{
    io::Read,
    os::unix::process::CommandExt,
    path::Path,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicI32, Ordering},
    time::{Duration, Instant},
};

static SIGNAL: AtomicI32 = AtomicI32::new(0);
extern "C" fn received(signal: i32) {
    SIGNAL.store(signal, Ordering::Relaxed);
}

#[derive(Clone, Copy)]
enum Disposition {
    Supervisor,
    BeforeExec,
    Shell,
}

// A caught stop cannot strand Command::spawn on its exec pipe. Exec resets it to default.
extern "C" fn before_exec_suspend(_signal: i32) {}

fn signals(disposition: Disposition) {
    let supervisor = matches!(disposition, Disposition::Supervisor);
    // SAFETY: dispositions use valid signal numbers and either libc constants or our C handler.
    unsafe {
        for signal in [libc::SIGINT, libc::SIGQUIT, libc::SIGHUP, libc::SIGTERM] {
            libc::signal(
                signal,
                if supervisor {
                    received as *const () as usize
                } else {
                    libc::SIG_DFL
                },
            );
        }
        for signal in [libc::SIGTTOU, libc::SIGTTIN] {
            libc::signal(
                signal,
                if supervisor {
                    libc::SIG_IGN
                } else {
                    libc::SIG_DFL
                },
            );
        }
        libc::signal(
            libc::SIGTSTP,
            match disposition {
                Disposition::Supervisor => libc::SIG_IGN,
                Disposition::BeforeExec => before_exec_suspend as *const () as usize,
                Disposition::Shell => libc::SIG_DFL,
            },
        );
    }
}

fn prepare(command: &mut Command, foreground: bool) {
    command.env_remove(super::VARIABLE).process_group(0);
    // SAFETY: the child only resets signal dispositions and sets its own terminal foreground
    // group before exec. No allocator or inherited lock is used in this callback.
    unsafe {
        command.pre_exec(move || {
            if foreground && libc::isatty(0) == 1 && libc::tcsetpgrp(0, libc::getpgrp()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            signals(Disposition::BeforeExec);
            Ok(())
        });
    }
}

fn kill_group(child: &mut Child) {
    // SAFETY: a spawned child leads its own positive process group; the negative PID names it.
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.wait();
}

fn hangup_group(child: &mut Child) -> Result<()> {
    // SAFETY: the child leads its own positive process group. HUP lets the harness flush its
    // transcript; CONT lets a stopped member handle it. Repeated supervisor signals do not
    // shorten this grace period or send a second HUP into the flush handler.
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGHUP);
        libc::kill(-(child.id() as i32), libc::SIGCONT);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait()?.is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    kill_group(child);
    Ok(())
}

fn resolve(resolver: &Path, ticket: &str) -> Result<Vec<String>> {
    ensure!(resolver.is_absolute(), "resolver path is not absolute");
    let mut command = mdv::process::command(resolver);
    command
        .args(["herdr", "launch-argv", ticket])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    prepare(&mut command, false);
    let mut child = command.spawn().context("launch resolver")?;
    let result = (|| {
        use std::os::fd::AsRawFd;
        let mut stdout = child.stdout.take().context("resolver stdout")?;
        // SAFETY: stdout is a live pipe descriptor. Nonblocking reads bound even an inherited
        // writer after the resolver exits.
        unsafe {
            let fd = stdout.as_raw_fd();
            ensure!(
                libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) != -1,
                "resolver pipe"
            );
        }
        let end = Instant::now() + Duration::from_secs(5);
        let mut bytes = Vec::new();
        loop {
            ensure!(
                SIGNAL.load(Ordering::Relaxed) == 0,
                "resolution interrupted"
            );
            ensure!(Instant::now() < end, "resolution timed out");
            let mut chunk = [0; 8192];
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        bytes.extend_from_slice(&chunk[..n]);
                        ensure!(bytes.len() <= 1024 * 1024, "resolver output too large");
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            if let Some(status) = child.try_wait()? {
                ensure!(status.success(), "resolver failed");
                // Drain once more: the final write may have raced the preceding read.
                match stdout
                    .take((1024 * 1024 + 1 - bytes.len()) as u64)
                    .read_to_end(&mut bytes)
                {
                    Ok(_) => (),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => (),
                    Err(e) => return Err(e.into()),
                }
                ensure!(bytes.len() <= 1024 * 1024, "resolver output too large");
                let argv: Vec<String> = serde_json::from_slice(&bytes)?;
                ensure!(
                    !argv.is_empty() && Path::new(&argv[0]).is_absolute(),
                    "invalid harness argv"
                );
                return Ok(argv);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    })();
    kill_group(&mut child);
    result
}

fn harness(argv: &[String]) -> Result<()> {
    let mut command = mdv::process::command(&argv[0]);
    command.args(&argv[1..]);
    prepare(&mut command, true);
    let mut child = command.spawn().context("launch harness")?;
    loop {
        let signal = SIGNAL.load(Ordering::Relaxed);
        if signal != 0 {
            hangup_group(&mut child)?;
            break;
        }
        let mut status = 0;
        // SAFETY: wait only for our child; status points to initialized writable storage.
        let got = unsafe {
            libc::waitpid(
                child.id() as i32,
                &mut status,
                libc::WUNTRACED | libc::WNOHANG,
            )
        };
        if got < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            kill_group(&mut child);
            return Err(e.into());
        }
        if got > 0 {
            if libc::WIFSTOPPED(status) {
                eprintln!(
                    "pctl: harness suspension refused; quit the harness to return to your shell"
                );
                // SAFETY: the child leads this process group. Resume all its stopped members.
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGCONT);
                }
            } else {
                kill_group(&mut child);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

pub fn run(resolver: &Path, shell: &Path, args: &[String]) -> i32 {
    signals(Disposition::Supervisor);
    let ticket = std::env::var(super::VARIABLE).ok();
    // SAFETY: this entry runs before threads or the rest of PCTL is initialized.
    unsafe {
        std::env::remove_var(super::VARIABLE);
    }
    // SAFETY: termios is plain storage; tcgetattr initializes it on success.
    let terminal = unsafe {
        let mut term = std::mem::zeroed::<libc::termios>();
        (libc::tcgetattr(0, &mut term) == 0).then_some(term)
    };
    if let Some(ticket) = ticket.filter(|t| !t.is_empty()) {
        match resolve(resolver, &ticket) {
            Ok(argv) if SIGNAL.load(Ordering::Relaxed) == 0 => {
                if let Err(e) = harness(&argv) {
                    eprintln!("pctl: {e:#}");
                }
            }
            Ok(_) => (),
            Err(e) => eprintln!("pctl: {e:#}; returning to your shell"),
        }
    }
    // SAFETY: supervisor ignores SIGTTOU while taking the terminal back from the departed group.
    unsafe {
        if libc::isatty(0) == 1 {
            libc::tcsetpgrp(0, libc::getpgrp());
        }
        if let Some(term) = terminal {
            libc::tcsetattr(0, libc::TCSANOW, &term);
        }
    }
    let signal = SIGNAL.load(Ordering::Relaxed);
    if signal == libc::SIGHUP || signal == libc::SIGTERM {
        return 128 + signal;
    }
    signals(Disposition::Shell);
    let shell = if shell.is_absolute() && shell.is_file() {
        shell
    } else {
        Path::new("/bin/sh")
    };
    let error = mdv::process::command(shell)
        .args(args)
        .env_remove(super::VARIABLE)
        .exec();
    eprintln!("pctl: cannot run {}: {error}", shell.display());
    if shell != Path::new("/bin/sh") {
        let error = mdv::process::command("/bin/sh")
            .args(args)
            .env_remove(super::VARIABLE)
            .exec();
        eprintln!("pctl: cannot run /bin/sh: {error}");
    }
    1
}
