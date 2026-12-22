#!/bin/bash
# temporary: fixed, unfixed, and unfixed with FSRM hidden from the guest
set -u
T=$RUNNER_TEMP
M=$(grep -m1 "model name" /proc/cpuinfo | sed 's/.*: //')
F=$(grep -m1 ^flags /proc/cpuinfo | grep -owE 'erms|fsrm' | xargs)
echo "CPU $M | $F"
case "$M|$F" in *[Ii][Nn][Tt][Ee][Ll]*fsrm*) ;; *) exit 0;; esac
sudo apt-get update -qq; sudo apt-get install -y -qq libasound2-dev libudev-dev >/dev/null
rustup show active-toolchain || rustup toolchain install
base=https://s3.amazonaws.com/spec.ccfc.min/firecracker-ci
curl -sSfL --retry 3 -o $T/vmlinux $base/v1.7/x86_64/vmlinux-6.1.77
curl -sSfL --retry 3 -o $T/initrd $base/v1.10/x86_64/initramfs.cpio
export PROTEUS_TEST_KERNEL=$T/vmlinux PROTEUS_TEST_INITRD=$T/initrd
cargo test -q --locked -p hv --test kvm_guest 2>&1 | grep "test result" | sed "s/^/FIXED hv /"
cargo test --locked -p vmm --test linux_boot 2>&1 | grep "test result" | sed "s/^/FIXED boot /"
run() {
  timeout 20 target/release/proteus --kernel $T/vmlinux --initrd $T/initrd --serial --headless --no-net --vcpus 2 --cmdline "$2" </dev/null >$T/c.txt 2>&1
  if grep -q 'as init process' $T/c.txt; then r=BOOT; else r=STALL; fi
  echo "AB $1 $r slow=$(grep -c 'Disabled fast string' $T/c.txt)"
}
cargo build -q --release --locked -p vmm; run fixed ""
sed -i 's/^        enable_fast_strings(&fd)?;/        let _ = enable_fast_strings;/' crates/hv/src/kvm.rs
cargo build -q --release --locked -p vmm; run unfixed ""; run unfixed-nofsrm "clearcpuid=fsrm"
true
