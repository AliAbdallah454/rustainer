//! A barebones container runtime.
//!
//! Usage (on Linux, as root):
//!     rustainer list images                        list the base images
//!     rustainer run <image> <command> [args...]    run a command in a container
//!
//! Images live in /var/lib/rustainer/images/<name>, one extracted rootfs per folder.
//!
//! What `run` does:
//!   1. Stacks a throwaway writable layer over the image with overlayfs.
//!   2. Creates a cgroup that limits memory, CPU and the number of processes.
//!   3. Starts <command> in new PID, mount, UTS (hostname) and IPC namespaces.
//!   4. Moves it into the cgroup, pivot_roots into the overlay and mounts a fresh /proc.
//!   5. On exit, deletes the cgroup and discards the writable layer, so the run leaves
//!      no trace and the image itself never changes.

use std::env;
use std::fs;
use std::io;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::thread;
use std::time::Duration;

use nix::mount::{MntFlags, MsFlags, mount, umount2};
use nix::sched::{CloneFlags, unshare};
use nix::sys::signal::{SigHandler, Signal, signal};
use nix::unistd::{Uid, chdir, pivot_root, sethostname};

// Limits for every container. Each value is written to the cgroup file named next to it.
const MEMORY_MAX: &str = "100M"; // memory.max: killed (exit 137) if it uses more
const CPU_MAX: &str = "50000 100000"; // cpu.max: 50ms of CPU time per 100ms = half a core
const PIDS_MAX: &str = "20"; // pids.max: fork() fails past 20 processes

const HOSTNAME: &str = "container";
const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

// Base images (each a folder holding an extracted rootfs) and per-run scratch space.
const IMAGES_DIR: &str = "/var/lib/rustainer/images";
const RUN_DIR: &str = "/var/lib/rustainer/run";

fn main() {
    let args: Vec<String> = env::args().collect();
    let subcommand = args.get(1).map(String::as_str);
    let object = args.get(2).map(String::as_str);

    match (subcommand, object) {
        (Some("list"), Some("images")) => exit_on_error(list_images()),

        (Some("run"), Some(image)) if args.len() >= 4 => {
            if !Uid::effective().is_root() {
                eprintln!("error: must run as root (namespaces and cgroups need it)");
                process::exit(1);
            }
            match run(image, &args[3], &args[4..]) {
                Ok(code) => process::exit(code),
                Err(e) => {
                    eprintln!("error: {e}");
                    process::exit(1);
                }
            }
        }

        _ => {
            eprintln!("usage:");
            eprintln!("  {0} list images", args[0]);
            eprintln!("  {0} run <image> <command> [args...]", args[0]);
            process::exit(2);
        }
    }
}

fn exit_on_error(result: io::Result<()>) {
    if let Err(e) = result {
        eprintln!("error: {e}");
        process::exit(1);
    }
}

/// Prints the base images available to run: the subdirectories of IMAGES_DIR.
fn list_images() -> io::Result<()> {
    let mut names: Vec<String> = match fs::read_dir(IMAGES_DIR) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(context(e, IMAGES_DIR)),
    };

    if names.is_empty() {
        eprintln!("no images yet");
        eprintln!("add one by extracting a rootfs tarball into {IMAGES_DIR}/<name>/");
        return Ok(());
    }
    names.sort();
    for name in names {
        println!("{name}");
    }
    Ok(())
}

/// The filesystem layers for one container run.
#[derive(Clone)]
struct Overlay {
    lower: PathBuf,  // the base image: read-only, shared between runs, never modified
    upper: PathBuf,  // this run's writable layer; every write lands here (copy-on-write)
    work: PathBuf,   // overlayfs's own scratch area (must be on the same fs as `upper`)
    merged: PathBuf, // the combined view the container uses as its root
}

/// Runs `cmd` in a container built from the named image, returning its exit code the way
/// a shell reports it. A fresh writable layer is stacked over the image and discarded when
/// cmd exits, so the image never changes and nothing survives the run.
fn run(image: &str, cmd: &str, args: &[String]) -> io::Result<i32> {
    let lower = Path::new(IMAGES_DIR).join(image);
    if !lower.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no such image '{image}' (try: rustainer list images)"),
        ));
    }

    // One throwaway directory per run holds the writable layer and overlay scratch.
    let run_dir = Path::new(RUN_DIR).join(process::id().to_string());
    let overlay = Overlay {
        lower: fs::canonicalize(lower).map_err(|e| context(e, "image"))?,
        upper: run_dir.join("upper"),
        work: run_dir.join("work"),
        merged: run_dir.join("merged"),
    };
    for dir in [&overlay.upper, &overlay.work, &overlay.merged] {
        fs::create_dir_all(dir).map_err(|e| context(e, "create run dir"))?;
    }

    let cgroup = create_cgroup()?;
    let result = start_container(&overlay, &cgroup, cmd, args);
    remove_cgroup(&cgroup);

    // Discard the writable layer and scratch; the overlay mount itself already vanished
    // with the container's mount namespace.
    if let Err(e) = fs::remove_dir_all(&run_dir) {
        eprintln!("warning: could not remove {}: {e}", run_dir.display());
    }

    let status = result?;
    // A process killed by a signal reports 128 + the signal number (an OOM kill is 137).
    Ok(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
}

fn start_container(
    overlay: &Overlay,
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

    let overlay = overlay.clone();
    let cgroup_procs = cgroup.join("cgroup.procs");
    // SAFETY: the closure runs in the child between fork() and exec(). That is only
    // risky in a multi-threaded program, and this one has a single thread.
    unsafe {
        command.pre_exec(move || setup_container(&overlay, &cgroup_procs));
    }

    // Ctrl-C reaches both this process and the container. Let the container decide
    // what to do with it, and keep this process alive to clean up the cgroup.
    ignore_terminal_signals(true)?;
    let status = command.status();
    ignore_terminal_signals(false)?;
    status.map_err(|e| context(e, cmd))
}

/// Runs inside the new child process, just before it exec()s the user's command.
fn setup_container(overlay: &Overlay, cgroup_procs: &Path) -> io::Result<()> {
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

    // Stack the writable layer over the image. The container's root is `merged`, the
    // combined view; this also makes `merged` a mount point, which pivot_root requires.
    mount_overlay(overlay)?;
    let root = overlay.merged.as_path();

    // These add mounts underneath the new root, so they must happen before pivot_root
    // (and while the host's own paths are still reachable).
    setup_dev(root)?;
    setup_dns(root)?;

    pivot_into(root)?;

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

/// Mounts an overlay filesystem at `overlay.merged`: the image as the read-only lower
/// layer with this run's writable layer on top. Reads fall through to the image; the
/// first write to any file copies it up into `upper`, leaving the image untouched.
fn mount_overlay(overlay: &Overlay) -> io::Result<()> {
    // overlayfs takes its layers as a comma-separated options string. Our paths contain
    // no commas or colons (the characters overlayfs treats specially), so no escaping.
    let options = format!(
        "lowerdir={},upperdir={},workdir={}",
        overlay.lower.display(),
        overlay.upper.display(),
        overlay.work.display(),
    );
    mount(
        Some("overlay"),
        &overlay.merged,
        Some("overlay"),
        MsFlags::empty(),
        Some(options.as_str()),
    )
    .map_err(|e| context(e.into(), "mount overlay"))
}

/// Replaces the process's root filesystem with `rootfs`, then unmounts the old root
/// completely. Unlike chroot, which only repoints "/", this leaves no mount path from
/// the container back to the host, so a process can't climb out with `chdir("..")`.
fn pivot_into(rootfs: &Path) -> io::Result<()> {
    // pivot_root needs a place inside the new root to park the old root.
    let old_root = rootfs.join(".oldroot");
    fs::create_dir_all(&old_root).map_err(|e| context(e, "create .oldroot"))?;

    // After this, "/" is the new root and the old root is reachable at /.oldroot.
    pivot_root(rootfs, &old_root).map_err(|e| context(e.into(), "pivot_root"))?;
    chdir("/").map_err(|e| context(e.into(), "chdir"))?;

    // Detach the old root so nothing in the container can reach the host filesystem.
    // MNT_DETACH unmounts it lazily, once it is no longer in use.
    umount2("/.oldroot", MntFlags::MNT_DETACH).map_err(|e| context(e.into(), "umount old root"))?;
    fs::remove_dir("/.oldroot").map_err(|e| context(e, "remove .oldroot"))?;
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

/// Gives the container the host's DNS servers by bind-mounting the host's resolv.conf
/// over the rootfs's /etc/resolv.conf, like Docker does. Without it, programs in the
/// container have no DNS server to ask.
fn setup_dns(rootfs: &Path) -> io::Result<()> {
    // On hosts running systemd-resolved, /etc/resolv.conf only points at a local stub
    // (127.0.0.53); this file lists the real upstream servers. A container with its own
    // network namespace couldn't reach the stub, so prefer the real servers.
    let host_file = ["/run/systemd/resolve/resolv.conf", "/etc/resolv.conf"]
        .into_iter()
        .map(Path::new)
        .find(|path| path.exists());
    let Some(host_file) = host_file else {
        return Ok(()); // the host has no DNS config either
    };

    // A bind mount needs an existing file to cover. Create an empty one if the rootfs has
    // none (Alpine's minirootfs doesn't), without touching one that's already there.
    let target = rootfs.join("etc/resolv.conf");
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&target)
        .map_err(|e| context(e, "create /etc/resolv.conf"))?;

    // the first mount inherits the read/write of the original file
    mount(
        Some(host_file),
        &target,
        None::<&str>,
        MsFlags::MS_BIND,
        None::<&str>,
    )
    .map_err(|e| context(e.into(), "bind /etc/resolv.conf"))?;

    // The bind mount shares the host's file itself, so make it read-only: otherwise root
    // in the container could rewrite the host's DNS config. A bind mount can only be made
    // read-only by remounting it after it's created.
    mount(
        None::<&str>,
        &target,
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY,
        None::<&str>,
    )
    .map_err(|e| context(e.into(), "make /etc/resolv.conf read-only"))
}

/// Creates /sys/fs/cgroup/rustainer-<pid> and writes the limits into it.
fn create_cgroup() -> io::Result<PathBuf> {
    let cgroup = PathBuf::from(format!(
        "/sys/fs/cgroup/rustainer-{}",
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
