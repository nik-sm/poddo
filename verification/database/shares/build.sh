#!/bin/bash
# Invoked by run.py inside a fresh, private directory on Debian 13 amd64.
# Download authenticated packages, without installing services or a kernel.
set -euo pipefail
export LC_ALL=C
here=$(dirname "$0")
lab=$PWD
mkdir -p lists/partial debs tools
cat >apt.conf <<CONF
Dir::State::lists "$lab/lists";
Dir::Cache::pkgcache "";
Dir::Cache::srcpkgcache "";
Dir::Etc::sourcelist "$lab/sources.list";
Dir::Etc::sourceparts "-";
Acquire::Languages "none";
#clear APT::Update::Post-Invoke;
#clear APT::Update::Post-Invoke-Success;
CONF
echo 'deb https://deb.debian.org/debian trixie main' >sources.list
packages=(busybox-static qemu-system-x86 qemu-system-data seabios nfs-kernel-server
          nfs-common libtirpc-common sshfs openssh-client openssh-server
          iproute2 fuse3 xfsprogs btrfs-progs e2fsprogs cpio kmod)
(
    cd debs
    apt-get -c "$lab/apt.conf" update
    export APT_CONFIG=$lab/apt.conf
    kernel=$(apt-cache depends linux-image-amd64 | awk '/Depends: linux-image-[0-9]/{print $2}')
    test -n "$kernel"
    apt-get -s --no-install-recommends install "${packages[@]}" |
        awk '/^Inst /{print $2}' >dependencies
    cat dependencies <(printf '%s\n' "$kernel" "${packages[@]}") | sort -u | xargs apt-get download
    for deb in *.deb; do dpkg-deb -x "$deb" ../tools; done
)
ln -s usr/lib tools/lib
export LD_LIBRARY_PATH=$lab/tools/usr/lib/x86_64-linux-gnu
export PATH=$lab/tools/usr/bin:$lab/tools/usr/sbin:$PATH
qemu-system-x86_64 --version
k=$(ls tools/lib/modules)
depmod -b "$lab/tools" "$k"

mkdir -p image/{tmp,bin,sbin,dev,sys,proc,run,lib64,lib,etc,mnt,run/rpc_pipefs,export,var/lib/nfs/v4recovery,var/log,modules}
cd image
cp "$lab/tools/usr/bin/busybox" bin
ln -s busybox bin/sh
if (( $# )); then
    cp "$1" bin/share_probe
    cp "$2" bin/testdb
fi
mkdir -p usr/lib/openssh run/sshd root
ln -s /run var/run
ln -s ../bin usr/bin
ln -s ../sbin usr/sbin
for cmd in sbin/{rpc.nfsd,rpc.mountd,exportfs,mount.nfs,sshd,tc} \
           bin/{ssh,sshfs,fusermount3} lib/openssh/{sshd-session,sshd-auth}; do
    src=$lab/tools/usr/$cmd
    cp "$src" "usr/$cmd"
    ldd "$src" >>ldd.list
done
if grep 'not found' ldd.list; then exit 1; fi
awk '/=> \//{print $3}' ldd.list | sort -u | xargs -r cp -L -t lib
rm ldd.list
cp -L /lib64/ld-linux-x86-64.so.2 lib64/
cp /etc/{services,protocols} "$lab"/tools/etc/netconfig etc
cp "$here"/sshd_config etc
cp "$here"/services scripts
for name in client server; do
    ssh-keygen -q -t ed25519 -N '' -f "etc/$name"
done
echo "10.0.1.1,10.0.2.1 $(cat etc/server.pub)" >etc/hosts.ssh
echo 'root:x:0:0:root:/:/bin/sh
sshd:x:101:101:sshd:/run/sshd:/bin/sh
probe:x:1000:1000:probe:/tmp:/bin/sh
nobody:x:65534:65534:nobody:/:/bin/sh' >etc/passwd
echo 'root:x:0:
probe:x:1000:
sshd:x:101:
nogroup:x:65534:' >etc/group
echo '127.0.0.1 localhost
10.0.1.1 server1
10.0.2.1 server2
10.0.1.2 a
10.0.2.2 b' >etc/hosts
echo '/export 10.0.1.2(rw,sync,root_squash,no_subtree_check,fsid=0) 10.0.2.2(rw,sync,root_squash,no_subtree_check,fsid=0)' >etc/exports
# Load kernel modules in dependency order, once per module.
for mod in virtio_pci virtio_net virtio_blk virtio_rng ext4 xfs btrfs nfsd nfsv4 fuse sch_netem ifb sch_ingress cls_matchall act_mirred; do
    modprobe -d "$lab/tools" -S "$k" --show-depends "$mod"
done | awk '/^insmod / && !seen[$2]++{print $2}' | while read -r path; do
    file=modules/$(basename "$path" .xz)
    busybox xzcat "$path" >"$file"
    echo "insmod /$file"
done >modules/load
cp "$here/init" init
cp "$here/writers" bin/writers
chmod +x bin/writers
chmod +x init
find . -print0 | cpio --null -o -H newc --owner=0:0 >"$lab/image.cpio"
