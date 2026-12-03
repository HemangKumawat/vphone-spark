#!/bin/bash
# Check this PC against vphone-linux's requirements (docs/SETUP.md). Changes nothing.
# --runtime skips the build tools: a host that only runs phones (vphone-fleet doctor) needs none.
ok=0; warn() { echo "  ! $*"; ok=1; }; pass() { echo "  ok $*"; }
echo "vphone-linux host check"
arch=$(uname -m)
case $arch in
  x86_64) pass "x86_64" ;;
  aarch64) pass "aarch64 (DGX Spark tested)"
    # Core types by MIDR part number (Linux cputype.h, util-linux lscpu): run-vphone.sh and
    # tools/pin-threads.sh keep QEMU on the fastest ones (highest cpu_capacity)
    cores=$(cat /sys/devices/system/cpu/cpu[0-9]*/regs/identification/midr_el1 2>/dev/null |
      awk '{p=substr($1, length($1)-3, 3); print (p=="d85" ? "Cortex-X925" : p=="d87" ? "Cortex-A725" : "part 0x" p)}' |
      sort | uniq -c | awk '{c=$1; sub(/^ *[0-9]+ /, ""); printf "%s%s x %s", (NR>1 ? ", " : ""), c, $0}')
    [ -n "$cores" ] && pass "cores: $cores" ;;
  *) warn "$arch; only x86_64 and aarch64 hosts are supported" ;;
esac
# reims-vgpu's GPU task processes map guest RAM in whole 16 KiB guest pages, finer than a
# 64 KiB-page kernel can map (Ubuntu arm64: boot linux-generic, not linux-generic-64k)
ps=$(getconf PAGESIZE)
[ "$ps" = 4096 ] && pass "4 KiB host pages" || warn "host page size $ps; a 4 KiB-page kernel is needed for GPU process isolation"
n=$(nproc); [ "$n" -ge 12 ] && pass "$n CPU threads" || warn "$n CPU threads; 12 or more recommended (the guest has 8 vCPUs, SMP= lowers it)"
mem=$(awk '/MemTotal/{print int($2/1048576)}' /proc/meminfo)
[ "$mem" -ge 15 ] && pass "${mem} GB RAM" || warn "${mem} GB RAM; 16 GB minimum"
shm=$(df -BG --output=avail /dev/shm | tail -1 | tr -dc 0-9)
[ "$shm" -ge 9 ] && pass "/dev/shm has ${shm} GB free" || warn "/dev/shm has ${shm} GB free; the guest's RAM (MEM, default 8G) lives there"
if grep -qi microsoft /proc/sys/kernel/osrelease 2>/dev/null; then
  pass "WSL2 ($(uname -r)); the GPU path uses lavapipe (CPU), see docs/WSL.md"
  ls /usr/share/vulkan/icd.d/lvp_icd*.json >/dev/null 2>&1 && pass "lavapipe ICD installed" \
    || warn "lavapipe ICD missing (package mesa-vulkan-drivers)"
  [ -n "${WAYLAND_DISPLAY:-}${DISPLAY:-}" ] && pass "WSLg display" \
    || warn "no WSLg display (WINDOW=1 needs WSLg: wsl --update, guiApplications=true)"
  usbip version >/dev/null 2>&1 && pass "usbip" || warn "usbip not runnable (./setup/setup.sh deps links it)"
elif command -v vulkaninfo >/dev/null; then
  g=$(vulkaninfo --summary 2>/dev/null | awk -F= '/deviceName/{print $2; exit}')
  if [ -z "$g" ]; then warn "vulkaninfo found no Vulkan GPU"
  elif ! vulkaninfo --summary 2>/dev/null | grep -q 'PHYSICAL_DEVICE_TYPE_\(DISCRETE\|INTEGRATED\|VIRTUAL\)_GPU'; then
    warn "the only Vulkan device is a CPU renderer ($g): install your GPU's Vulkan driver (DGX Spark: libnvidia-gl-580, driver 580.105.08+; Arch: nvidia-utils, vulkan-radeon or vulkan-intel); in a VM, the host must pass Vulkan through (virtio-gpu Venus)"
  elif ! ( for icd in /usr/share/vulkan/icd.d/*.json /etc/vulkan/icd.d/*.json; do
             [ -f "$icd" ] || continue
             case $icd in *lvp_icd*) continue ;; esac
             VK_DRIVER_FILES=$icd vulkaninfo 2>/dev/null | grep -q VK_EXT_external_memory_host && exit 0
           done; exit 1 ); then
    warn "Vulkan GPU:$g lacks VK_EXT_external_memory_host, which reims-vgpu needs to map the guest's memory (a VM's virtio-gpu Venus has none: reims-vgpu stops at newBufferWithBytesNoCopy)"
  else pass "Vulkan GPU:$g"; fi
else warn "vulkaninfo not installed (package vulkan-tools); can't check the GPU"; fi
[ -r /dev/vhost-vsock ] && [ -w /dev/vhost-vsock ] && pass "/dev/vhost-vsock usable" \
  || warn "/dev/vhost-vsock missing or not read/write for you (sudo modprobe vhost_vsock; see docs/SETUP.md)"
m=$(cat /proc/sys/vm/max_map_count)
[ "$m" -ge 1048576 ] && pass "vm.max_map_count = $m" || warn "vm.max_map_count = $m; set 1048576 or more (docs/SETUP.md)"
d=${VSOCK_DIR:-/tmp/vphone-vsock}
if [ -d "$d" ]; then
  [ "$(stat -c %u "$d")" = "$(id -u)" ] && [ $((0$(stat -c %a "$d") & 022)) = 0 ] && pass "$d is yours, mode $(stat -c %a "$d")" ||
    warn "$d is owned by uid $(stat -c %u "$d") with mode $(stat -c %a "$d"): vphone-api-proxy ignores sockets there (fix: chmod 700 $d, or remove it if it is not yours)"
fi
# Many phones (docs/DENSITY.md "Parking and memory"): optional, so notes rather than failures.
note() { echo "  - $*"; }
cg=/sys/fs/cgroup; [ "$(id -u)" = 0 ] || cg=$cg/user.slice/user-$(id -u).slice/user@$(id -u).service
ctl=" $(cat "$cg/cgroup.controllers" 2>/dev/null) "
[[ $ctl == *" cpu "* && $ctl == *" memory "* ]] && command -v systemd-run >/dev/null &&
  pass "cgroup cpu and memory controllers available to $(id -un) (vphone-fleet cpu_priority, memory_reclaim)" ||
  note "no systemd-run or no cpu/memory cgroup controllers for $(id -un): vphone-fleet cannot weight phones' CPU or reclaim their memory"
z=$(cat /sys/module/zswap/parameters/enabled 2>/dev/null)
[ "$z" = Y ] && [ -n "$(swapon --noheadings 2>/dev/null)" ] && pass "zswap on, swap present (vphone-fleet memory_reclaim can be turned on)" ||
  note "zswap ${z:-absent}, swap: $(swapon --noheadings --show=NAME 2>/dev/null | tr '\n' ' ')- keep vphone-fleet's memory_reclaim off until both are set up (docs/DENSITY.md)"
if [ "${1:-}" != --runtime ]; then
  command -v cargo >/dev/null && pass "Rust (cargo)" || warn "Rust not installed (https://rustup.rs)"
  command -v ninja >/dev/null && command -v meson >/dev/null && pass "meson and ninja" || warn "meson or ninja missing"
  [ -e /usr/include/lzfse.h ] || [ -e /usr/local/include/lzfse.h ] && pass "lzfse" \
    || warn "lzfse missing (Fedora: lzfse-devel, Debian: liblzfse-dev, Arch: AUR lzfse)"
  if [ -e /usr/lib/liblzfse.a ] && objdump -h /usr/lib/liblzfse.a 2>/dev/null | grep '\.gnu\.lto_' >/dev/null; then
    warn "liblzfse.a was built with LTO; Swift cannot link it (re-run ./setup/setup.sh deps to rebuild it)"
  fi
  ldconfig -p | grep 'libxml2\.so\.2 ' >/dev/null && pass "libxml2.so.2 (for the Swift toolchain)" \
    || warn "libxml2.so.2 missing; the Swift toolchain needs it (Arch: libxml2-legacy)"
  [ -d "/usr/lib/modules/$(uname -r)/build" ] && pass "kernel headers for $(uname -r)" \
    || warn "no headers for the running kernel $(uname -r) (linux-apfs-rw builds against them; Arch: $(cat "/usr/lib/modules/$(uname -r)/pkgbase" 2>/dev/null || echo linux)-headers; reboot after a kernel update)"
  if [ -f "${XDG_CONFIG_HOME:-$HOME/.config}/hypr/hyprland.lua" ] && [ ! -f "${XDG_CONFIG_HOME:-$HOME/.config}/hypr/vphone-linux.lua" ]; then
    echo "  - Hyprland/Omarchy: run tools/omarchy-window.sh so the iPhone window floats phone-shaped"
  fi
fi
[ $ok = 0 ] && echo "All checks passed." || echo "Fix the items marked ! before building or booting."
exit $ok
