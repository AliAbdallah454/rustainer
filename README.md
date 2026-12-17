# rustainer

A tiny container runtime in Rust: runs a command in new namespaces with cgroup limits
(100 MB memory, half a CPU core, 20 processes).

It needs Linux, so on a Mac it runs inside a [Lima](https://lima-vm.io) VM.

## 1. Create the Linux VM (on the Mac)

```bash
brew install lima
limactl start --name=ubuntu-lts template:ubuntu-lts
limactl shell ubuntu-lts        # open a shell inside the VM
```

Everything below runs **inside the VM**, except step 4.

## 2. Install Rust

```bash
sudo apt update
```

> **If `apt update` fails** with `SRV records for archive.ubuntu.com indicate that http service is
> not available at this domain`, your network is returning a broken DNS answer. Run this once to
> make `apt` skip that DNS lookup, then run `sudo apt update` again:
>
> ```bash
> echo 'Acquire::EnableSrvRecords "false";' | sudo tee /etc/apt/apt.conf.d/99-disable-srv
> sudo apt update
> ```

```bash
sudo apt install -y build-essential curl
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
```

## 3. Download an Alpine rootfs (the container's userspace)

```bash
ARCH=$(uname -m)   # aarch64 on Apple Silicon, x86_64 on Intel
BASE=https://dl-cdn.alpinelinux.org/alpine/latest-stable/releases/$ARCH
FILE=$(curl -fsSL $BASE/latest-releases.yaml | grep -o "alpine-minirootfs-[0-9.]*-$ARCH.tar.gz" | head -1)
curl -fsSLO $BASE/$FILE
sudo mkdir -p ~/alpine-rootfs && sudo tar -xzf $FILE -C ~/alpine-rootfs
```

## 4. Set up the editor (on the Mac)

You edit the code on the Mac, but it only compiles for Linux. Without this step, rust-analyzer
checks it as macOS code and shows false errors such as `unresolved import nix::sched::CloneFlags`
and `this function takes 4 arguments but 5 arguments were supplied`.

In a **Mac** terminal (not the VM):

```bash
rustup target add aarch64-unknown-linux-gnu    # on an Intel Mac: x86_64-unknown-linux-gnu
```

`.vscode/settings.json` in this repo already tells rust-analyzer to use the Apple Silicon target.
On an Intel Mac, change the value there to `x86_64-unknown-linux-gnu`.

Then in VS Code, open the command palette (Cmd+Shift+P) and run **rust-analyzer: Restart server**.

## 5. Build and run (in the VM)

The Mac folder is read-only inside the VM, so build output goes to `~/target`.

```bash
cd /Users/<your-mac-username>/path/to/docker-from-scratch
CARGO_TARGET_DIR=~/target cargo build
sudo ~/target/debug/rustainer run ~/alpine-rootfs /bin/sh
```

Usage: `rustainer run <rootfs> <command> [args...]`
