# Possible security issues

## Bind-mounting the VM's `/etc/resolv.conf`

`setup_dns` bind-mounts the VM's real `resolv.conf` into the container. The bind
points at the host's actual file, so container-root could rewrite the VM's DNS
config. We currently remount it read-only to block that.

**Better solution:** copy the file into the rootfs and bind-mount (or just use)
the copy instead. The container then has its own file — editing it can't touch
the VM, and no read-only dance is needed. This is what Docker does.
