#!/bin/bash
# Extend the DB lab's private initramfs with Debian 13 host tools.
# No Podman service, host configuration or registry is used.
set -euo pipefail
test -f image/init
cp "$1" image/bin/podly
cp /usr/bin/{bash,podman,crun,conmon,newuidmap,newgidmap,catatonit,pasta} image/bin/
mkdir -p image/usr/{lib/podman,libexec/podman,share/containers} image/etc/containers
cp /usr/lib/podman/netavark image/usr/lib/podman/
cp -L /usr/libexec/podman/catatonit image/usr/libexec/podman/
cp /usr/share/containers/seccomp.json image/usr/share/containers/
ldd image/bin/{bash,podman,crun,conmon,newuidmap,newgidmap,pasta} image/usr/lib/podman/netavark |
    awk '/=> \//{print $3}' | sort -u | xargs cp -L -t image/lib
ln -s /tmp image/var/tmp
echo 'probe:100000:65536' | tee image/etc/subuid >image/etc/subgid
echo '{"default":[{"type":"insecureAcceptAnything"}]}' >image/etc/containers/policy.json
cat >image/etc/containers/containers.conf <<'CONFIG'
[containers]
cgroups="disabled"
[engine]
cgroup_manager="cgroupfs"
events_logger="file"
runtime="crun"
CONFIG
cat >image/etc/containers/storage.conf <<'CONFIG'
[storage]
driver="vfs"
graphroot="/tmp/rootstorage"
runroot="/run/rootstorage"
CONFIG

if [[ -n ${PODLY_VM_ROOTFS_TAR:-} ]]; then
    cp "$PODLY_VM_ROOTFS_TAR" image/test.tar
    cp "$(command -v runc)" image/bin/
    ldd image/bin/runc | awk '/=> \//{print $3}' | xargs -r cp -L -t image/lib
    sed -i '/^cgroups=/d;s/runtime="crun"/runtime="runc"/' image/etc/containers/containers.conf
else
    # A minimal imported image keeps each guest under one GiB.
    mkdir -p rootfs/{bin,dev,sys,proc,tmp,home/dev,run,lib,lib64,etc,usr/local/bin,usr/bin}
    chmod 1777 rootfs/tmp
    cp image/bin/{bash,busybox} rootfs/bin/
    cp -L image/lib/{libc.so.6,libtinfo.so.6} rootfs/lib/
    cp -L image/lib64/* rootfs/lib64/
    cp image/etc/{passwd,group} rootfs/etc/
    sed -i 's|probe:|dev:|;s|:/tmp:|:/home/dev:|' rootfs/etc/passwd
    for name in sh ls cp mkdir env cat grep sleep touch head rm pwd id test; do
        ln -s busybox "rootfs/bin/$name"
    done
    ln -s /bin/env rootfs/usr/bin/env
    tar --owner=0 --group=0 -C rootfs -cf image/test.tar .
fi

# crun needs pivot_root, which is unavailable on the initial rootfs.
cd image
mv init start
cat >init <<'INIT'
#!/bin/sh
set -e
/bin/busybox mkdir /new
/bin/busybox mount -t tmpfs tmpfs /new
for file in /*; do
    if [ "$file" != /new ]; then /bin/busybox cp -a "$file" /new; fi
done
exec /bin/busybox switch_root /new /start
INIT
chmod +x init
find . -print0 | cpio --null -o -H newc --owner=0:0 >../image.cpio
