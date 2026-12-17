//! A barebones container runtime.
//!
//! Usage (on Linux, as root):
//!     docker-from-scratch run <rootfs> <command> [args...]
//!
//! What it does:
//!   1. Creates a cgroup that limits memory, CPU and the number of processes.
//!   2. Starts <command> in new PID, mount, UTS (hostname) and IPC namespaces.
//!   3. Moves it into the cgroup, chroots into <rootfs> and mounts a fresh /proc.
//!   4. Waits for it to exit, then deletes the cgroup.

use std::env;
use std::fs;
use std::io;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::thread;
use std::time::Duration;

use nix::mount::{MsFlags, mount};
use nix::sched::{CloneFlags, unshare};
use nix::sys::signal::{SigHandler, Signal, signal};
use nix::unistd::{Uid, chdir, chroot, sethostname};

// Limits for every container. Each value is written to the cgroup file named next to it.
const MEMORY_MAX: &str = "100M"; // memory.max: killed (exit 137) if it uses more
const CPU_MAX: &str = "50000 100000"; // cpu.max: 50ms of CPU time per 100ms = half a core
const PIDS_MAX: &str = "20"; // pids.max: fork() fails past 20 processes

const HOSTNAME: &str = "container";
const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 4 || args[1] != "run" {
        eprintln!("usage: {} run <rootfs> <command> [args...]", args[0]);
        process::exit(2);
    }
    if !Uid::effective().is_root() {
        eprintln!("error: must run as root (namespaces and cgroups need it)");
        process::exit(1);
    }

    match run(Path::new(&args[2]), &args[3], &args[4..]) {
        Ok(code) => process::exit(code),
        Err(e) => {
            eprintln!("error: {e}");
            process::exit(1);
        }
    }
}

/// Runs `cmd` in a container and returns its exit code, the way a shell reports it.
fn run(rootfs: &Path, cmd: &str, args: &[String]) -> io::Result<i32> {
    let rootfs = fs::canonicalize(rootfs).map_err(|e| context(e, "rootfs"))?;
    let cgroup = create_cgroup()?;

    let result = start_container(&rootfs, &cgroup, cmd, args);
    remove_cgroup(&cgroup);

    let status = result?;
    // A process killed by a signal reports 128 + the signal number (an OOM kill is 137).
    Ok(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
}

fn start_container(
    rootfs: &Path,
    cgroup: &Path,
    cmd: &str,
    args: &[String],
) -> io::Result<process::ExitStatus> {
    // A new PID namespace applies to the *children* of the process that creates it,
    // so the command spawned below becomes PID 1 inside it.
    unshare(CloneFlags::CLONE_NEWPID).map_err(|e| context(e.into(), "unshare pid"))?;

    let mut command = Command::new(cmd);
    command
        .args(args)
        .env_clear()
        .env("PATH", PATH)
        .env("TERM", env::var("TERM").unwrap_or_else(|_| "xterm".into()));

    let rootfs = rootfs.to_path_buf();
    let cgroup_procs = cgroup.join("cgroup.procs");
    // SAFETY: the closure runs in the child between fork() and exec(). That is only
    // risky in a multi-threaded program, and this one has a single thread.
    unsafe {
        command.pre_exec(move || setup_container(&rootfs, &cgroup_procs));
    }

    // Ctrl-C reaches both this process and the container. Let the container decide
    // what to do with it, and keep this process alive to clean up the cgroup.
    ignore_terminal_signals(true)?;
    let status = command.status();
    ignore_terminal_signals(false)?;
    status.map_err(|e| context(e, cmd))
}

/// Runs inside the new child process, just before it exec()s the user's command.
fn setup_container(rootfs: &Path, cgroup_procs: &Path) -> io::Result<()> {
    // Undo ignore_terminal_signals: ignored signals would stay ignored after exec().
    ignore_terminal_signals(false)?;

    // Join the cgroup first so every limit applies from here on. "0" means "this process".
    fs::write(cgroup_procs, "0").map_err(|e| context(e, "join cgroup"))?;

    unshare(CloneFlags::CLONE_NEWNS | CloneFlags::CLONE_NEWUTS | CloneFlags::CLONE_NEWIPC)
        .map_err(|e| context(e.into(), "unshare"))?;

    sethostname(HOSTNAME).map_err(|e| context(e.into(), "sethostname"))?;

    // Make every mount private, so the mounts below don't show up on the host.
    mount(
        None::<&str>,
        "/",
        None::<&str>,
        MsFlags::MS_REC | MsFlags::MS_PRIVATE,
        None::<&str>,
    )
    .map_err(|e| context(e.into(), "make mounts private"))?;

    setup_dev(rootfs)?;

    // chroot is the simplest way to change "/". It can be escaped by a root process;
    // real runtimes use pivot_root instead.
    chroot(rootfs).map_err(|e| context(e.into(), "chroot"))?;
    chdir("/").map_err(|e| context(e.into(), "chdir"))?;

    // A fresh /proc that only lists processes in the new PID namespace, so `ps` works.
    mount(
        Some("proc"),
        "/proc",
        Some("proc"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
        None::<&str>,
    )
    .map_err(|e| context(e.into(), "mount /proc"))?;

    Ok(())
}

/// Gives the container a /dev with only the basic devices, never the host's disks.
/// It's a tmpfs, so it lives in memory and disappears with the mount namespace.
fn setup_dev(rootfs: &Path) -> io::Result<()> {
    let dev = rootfs.join("dev");
    mount(
        Some("tmpfs"),
        &dev,
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
        Some("mode=755"),
    )
    .map_err(|e| context(e.into(), "mount /dev"))?;

    // Bind-mount each device from the host. A bind mount needs an existing file to cover.
    for name in ["null", "zero", "full", "random", "urandom", "tty"] {
        let target = dev.join(name);
        fs::File::create(&target)?;
        mount(
            Some(&Path::new("/dev").join(name)),
            &target,
            None::<&str>,
            MsFlags::MS_BIND,
            None::<&str>,
        )
        .map_err(|e| context(e.into(), &format!("bind /dev/{name}")))?;
    }

    // Shells use these for redirects such as `cat /dev/stdin`.
    for (link, target) in [
        ("fd", "/proc/self/fd"),
        ("stdin", "/proc/self/fd/0"),
        ("stdout", "/proc/self/fd/1"),
        ("stderr", "/proc/self/fd/2"),
    ] {
        std::os::unix::fs::symlink(target, dev.join(link))?;
    }
    Ok(())
}

/// Creates /sys/fs/cgroup/docker-from-scratch-<pid> and writes the limits into it.
fn create_cgroup() -> io::Result<PathBuf> {
    let cgroup = PathBuf::from(format!(
        "/sys/fs/cgroup/docker-from-scratch-{}",
        process::id()
    ));
    fs::create_dir(&cgroup).map_err(|e| context(e, "create cgroup"))?;

    let mut limits = vec![
        ("memory.max", MEMORY_MAX),
        ("cpu.max", CPU_MAX),
        ("pids.max", PIDS_MAX),
    ];
    // Without this, a container over its memory limit swaps instead of being killed.
    if cgroup.join("memory.swap.max").exists() {
        limits.push(("memory.swap.max", "0"));
    }

    for (file, value) in limits {
        if let Err(e) = fs::write(cgroup.join(file), value) {
            remove_cgroup(&cgroup);
            return Err(context(e, file));
        }
    }
    Ok(cgroup)
}

/// Deletes the cgroup. When PID 1 of a PID namespace exits, the kernel kills every
/// other process in it, but they can take a moment to go, so retry briefly.
fn remove_cgroup(cgroup: &Path) {
    for _ in 0..50 {
        match fs::remove_dir(cgroup) {
            Ok(()) => return,
            Err(e) if e.raw_os_error() == Some(nix::libc::EBUSY) => {
                thread::sleep(Duration::from_millis(10))
            }
            Err(e) => {
                eprintln!("warning: could not remove {}: {e}", cgroup.display());
                return;
            }
        }
    }
    eprintln!("warning: {} is still in use", cgroup.display());
}

fn ignore_terminal_signals(ignore: bool) -> io::Result<()> {
    let handler = if ignore {
        SigHandler::SigIgn
    } else {
        SigHandler::SigDfl
    };
    for sig in [Signal::SIGINT, Signal::SIGQUIT] {
        // SAFETY: only switches between the built-in "ignore" and "default" handlers.
        unsafe { signal(sig, handler) }.map_err(|e| context(e.into(), "signal"))?;
    }
    Ok(())
}

/// Prefixes an error with the step that failed, e.g. "chroot: No such file or directory".
fn context(e: io::Error, step: &str) -> io::Error {
    io::Error::new(e.kind(), format!("{step}: {e}"))
}
