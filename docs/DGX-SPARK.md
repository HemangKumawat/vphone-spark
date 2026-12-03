# Running on an NVIDIA DGX Spark

How to set up a DGX Spark (GB10: 10 Cortex-X925 and 10 Cortex-A725 cores, 128 GB unified memory,
Linux aarch64) to run many virtual iPhones, each with its own data.

**Status: TCG bring-up proven on DGX Spark (PR #2, `@frank10008`); v0.6 merge + fleet/memory
optimizations verified in CI and ready to re-measure on Spark.** On a GB10 Spark running DGX OS
(Ubuntu 24.04.4, kernel `6.17.0-1014-nvidia`, Secure Boot on), PR #2 built the stack, restored and
booted iOS 26.6.2 (~3 min to unlock), created 14 btrfs reflink phones (~40–50 MB exclusive each),
and parked/woke phones under `vphone-fleet serve` (~14 s wake). That run was on the v0.1 base; this
branch now merges upstream `vphone-linux v0.6` (TCG + GPU idle-spin fixes + `--trim`), raises
`wake_secs` to 60, adds tiered zswap→NVMe deep-park, host-side PPM→PNG screendumps, and per-phone
`gfx-res` input scaling. [SPARK-BOOT-CHECKLIST.md](SPARK-BOOT-CHECKLIST.md) and
[AGENT-BRINGUP.md](AGENT-BRINGUP.md) track what is proven and what to re-measure next.

## First: no App Store, no Apple ID

These are research VMs (Apple's `vresearch101` platform, the one Private Cloud Compute research VMs
use). App Store and Apple ID sign-in fail (vphone-cli
[#393](https://github.com/Lakr233/vphone-cli/issues/393),
[#326](https://github.com/Lakr233/vphone-cli/issues/326),
[#282](https://github.com/Lakr233/vphone-cli/issues/282)), and store apps such as Instagram and
TikTok crash at launch ([#212](https://github.com/Lakr233/vphone-cli/issues/212)). WhatsApp,
Instagram and other App Store apps cannot be installed. Only apps you build yourself (for example
with [xtool](https://github.com/xtool-org/xtool)) and sideload with `tools/install-ipa.py` run. This
does not depend on the host CPU: a Spark changes nothing here.

## Credits

This is a port of [YahiaAngelo/vphone-linux](https://github.com/YahiaAngelo/vphone-linux) (MIT,
merged through release `v0.6`, commit `5c4e0ec`), which runs
[Lakr233/vphone-cli](https://github.com/Lakr233/vphone-cli)'s virtual iPhone (MIT, pinned at `2.17.1`)
on Linux. The emulator is [YahiaAngelo/qemu-vphone](https://github.com/YahiaAngelo/qemu-vphone)
(`be35519`), built on [ChefKissInc/Inferno](https://github.com/ChefKissInc/Inferno) (formerly
QEMUAppleSilicon). The GPU path is steelbrain's
[reims-vgpu](https://github.com/steelbrain/reims-vgpu) (`3b74486`) and
[metal2vulkan](https://github.com/steelbrain/metal2vulkan) (`6adfad1`, GPL-2.0-or-later or
LGPL-3.0-or-later). The VM platform is the one of Apple's
[Private Cloud Compute research environment](https://github.com/apple/security-pcc). DGX Spark
Ubuntu 24.04 bring-up fixes (private libimobiledevice 1.4 stack, meson/nettle fallbacks, boot-window
parking fix) were proven on hardware by `@frank10008` in PR #2. Full list:
[README.md](../README.md#credits); licences: [LICENSING.md](LICENSING.md).

## What changes on a Spark, and what does not

- **Emulation (TCG) on `main`; experimental KVM on `kvm-spark`.** On `main`, iOS runs under QEMU's
  TCG (`apple-gxf` CPU, emulating GXF/SPRR/Apple sysregs in software). Upstream `v0.6` added a KVM
  trap-and-emulate backend for Apple Silicon Linux hosts (16 KiB host pages, `docs/KVM.md`); an
  untested 4 KiB-host-page adaptation for GB10 lives on the separate `kvm-spark` branch so TCG on
  `main` stays undisturbed.
- **Measured Spark speed (v0.1 baseline, PR #2):** iOS 26.6.2 booted to unlock in ~3 minutes, park→wake
  took ~14 s, and idle phones drew ~3.4–3.5 host cores before v0.6's TCG/GPU fixes (`MercuryPosterExt`
  XR10 tile shader, `VPHONE_RAS`, `VPHONE_IBC`, `VPHONE_INLINE_ZVA`, `QEMU_TLB_UNSYNCED=2`,
  `tools/service-profile.py --trim`). Re-measuring idle cores and boot time on v0.6 is the top
  next benchmark.
- **A bigger code cache.** QEMU's x86-64 code generator caps `TB_SIZE` at 2 GiB; the aarch64 one
  does not, so `run-vphone.sh` defaults to 4096 MiB on aarch64.
- **Core tiers.** `run-vphone.sh` and `tools/pin-threads.sh` find the fast cores from
  `cpu_capacity` at run time; `tools/check-host.sh` names X925 and A725 cores by their MIDR part
  numbers (`0xd85`, `0xd87`).
- **Safety fallback for TCG speed tricks.** Upstream v0.6's new TCG switches were measured on x86-64.
  If a guest crashes, hangs or draws garbage on aarch64, start it with `VPHONE_SAFE_TCG=1` first to
  turn off all 12 custom TCG speed switches ([PERFORMANCE.md](PERFORMANCE.md#launcher-switches)).

## Host setup

DGX OS is based on Ubuntu 24.04 ([NVIDIA release notes](https://docs.nvidia.com/dgx/dgx-spark/release-notes.html)).
As root, once:

1. **A 4 KiB-page kernel.** `getconf PAGESIZE` must print `4096`. reims-vgpu's GPU task processes
   map guest RAM in whole 16 KiB guest pages, which a 64 KiB-page kernel cannot do. Do not boot the
   64 KiB "memory saver" kernel NVIDIA offers for CUDA workloads
   ([NVIDIA forum](https://forums.developer.nvidia.com/t/introducing-dgx-spark-memory-saver-more-memory-headroom-for-cuda-workloads/384884)).
   As a diagnostic only, `GFX_ISOLATION=off` runs the GPU work inside QEMU.
2. **Vulkan on the GB10 GPU.** Community reports need NVIDIA driver 580.105.08 or newer and the
   `libnvidia-gl-580` package for Vulkan
   ([gist](https://gist.github.com/solatticus/14313d9629c4896abfdf57aaf421a07a)). Check with
   `vulkaninfo --summary`: the device must be the NVIDIA GPU, not `llvmpipe`. `run-vphone.sh` looks
   for the ICD at `/usr/share/vulkan/icd.d/nvidia_icd.aarch64.json`, then `nvidia_icd.json`, then
   `/etc/vulkan/icd.d/nvidia_icd.json`; set `VK_DRIVER_FILES` if yours is elsewhere.
3. **vsock, Apple USB access and memory maps** ([SETUP.md](SETUP.md#2-install-the-dependencies)):
   ```sh
   echo vhost_vsock | sudo tee /etc/modules-load.d/vhost-vsock.conf
   echo 'KERNEL=="vhost-vsock", MODE="0666"' | sudo tee /etc/udev/rules.d/90-vhost-vsock.rules
   echo 'SUBSYSTEM=="usb", ATTR{idVendor}=="05ac", MODE="0666"' | sudo tee /etc/udev/rules.d/90-vphone-apple-usb.rules
   sudo udevadm control --reload-rules
   sudo modprobe vhost_vsock && sudo chmod 666 /dev/vhost-vsock
   echo 'vm.max_map_count = 1048576' | sudo tee /etc/sysctl.d/90-vphone.conf && sudo sysctl --system
   ```
4. **`/dev/shm` big enough** for every running phone's guest RAM (`MEM` each, with `GFX=1`):
   `sudo mount -o remount,size=100G /dev/shm` ([DENSITY.md](DENSITY.md#host-facts-that-change-with-the-phone-count)).
5. **A reflink filesystem for the phones.** `vms/` must be on btrfs or XFS with reflink. On ext4
   (inferred to be the DGX OS default; check with `df -T .`), `sudo tools/phones-volume.sh /data/vphones.img 1T vms` makes an XFS volume
   in a file ([DENSITY.md](DENSITY.md#tools)).
6. **Only for creating the VM on the Spark** (skip it when you copy a VM made on another Linux PC or
   a Mac: the bundle does not depend on the host CPU):
   - `vhci-hcd` and `usbip` for the restore over USB/IP (`sudo modprobe vhci-hcd`, package
     `linux-tools-generic` or `usbip`; [CREATE-ON-LINUX.md](CREATE-ON-LINUX.md#3-restore-over-usbip)).
   - The APFS driver built by `setup/setup.sh` from linux-apfs-rw plus
     `patches/linux-apfs-rw-ios27.patch`. With Secure Boot on (`mokutil --sb-state`), loading an
     unsigned module fails with `Key was rejected by service`. Sign it with the machine owner key
     (MOK) that Ubuntu's DKMS uses, and enrol that key once (Ubuntu's Secure Boot procedure, untested
     on Spark):
     ```sh
     ls /var/lib/shim-signed/mok/MOK.der || sudo update-secureboot-policy --new-key
     sudo mokutil --import /var/lib/shim-signed/mok/MOK.der   # set a one-time password, reboot,
                                                             # choose "Enroll MOK" in the blue screen
     sudo /usr/src/linux-headers-$(uname -r)/scripts/sign-file sha256 \
       /var/lib/shim-signed/mok/MOK.priv /var/lib/shim-signed/mok/MOK.der .build/linux-apfs-rw/apfs.ko
     ```
     Sign again after every kernel update (`setup/setup.sh` rebuilds the module for the new kernel).

`tools/check-host.sh` checks items 1-4 and the cgroup and zswap setup for parking. Run it after
every change.

## Building

```sh
./setup/setup.sh                       # dependencies, sources, QEMU with reims-vgpu, vphone-cli tooling
cd fleet && rustup target add aarch64-unknown-linux-musl && cargo spark   # vphone-fleet, vphone-api-proxy
```

The vphone-cli tooling lands in
`linux-create/.build/out/out/Products/Release-linux-aarch64/vphone-cli` (called via
`linux-create/vphone-cli`). `cargo spark` makes static binaries in
`fleet/target/aarch64-unknown-linux-musl/release/` (or `$CARGO_TARGET_DIR` when set).

## Many phones, each with its own data

[DENSITY.md](DENSITY.md) is the full design. In short:

- **Each phone's data lives only in `vms/phones/<id>/`.** Its `Disk.img` (app data, keychain,
  accounts, caches), `nvram.bin` and `SEPStorage` (the keys that protect the keychain) are reflink
  copies of the golden's, so every write stays in that phone's files and no phone sees another's.
- **Only `reset`, `restore` and `delete` destroy a phone's data,** and each names the phone; `reset`
  and `delete` need `--confirm <id>` as well. Nothing else writes a phone's state files but that
  phone's own QEMU.
- **Capture the golden before any app install or sign-in.** Every clone inherits what the golden
  holds, accounts and keychain items included.

| Identity | Per phone? | Status |
|---|---|---|
| Serial, MAC, vsock CID, API port | Yes, always (`vphone-fleet create`) | `tools/phone-up.sh` refuses a duplicate serial, MAC or CID; `create` never reuses an API port |
| Keychain, accounts, app data | Yes: the phone's own reflinks | checked on disk; untested booted on Spark |
| ECID and UDID | No: clones keep the golden's (`rotate_ecid = false`) | **Untested.** Whether a clone with a new ECID still boots is checklist step 8 |

The restore personalised the golden's firmware for its ECID, so a clone with a new ECID may not
boot. Until the checklist shows that it does, all clones share the golden's ECID and UDID.

## How many phones per Spark

An estimate from x86-64 measurements, not measured on a Spark
([DENSITY.md](DENSITY.md#how-many-phones-per-dgx-spark)): CPU is the limit. About 8 phones idling
with one light app each, or 4-6 in active use; RAM alone would allow about 20. Parking idle phones
(`vphone-fleet serve`) and zswap might raise that to 20-30
([DENSITY.md](DENSITY.md#how-many-phones-parking-buys)). `tools/density-bench.sh` measures the real
cost per phone; the checklist's last step runs it.
