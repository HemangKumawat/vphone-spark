# Experimental KVM on NVIDIA DGX Spark (4 KiB host pages)

**Status: experimental, untested on DGX Spark (GB10) hardware.** This lives on the separate
`kvm-spark` branch so `main`'s proven TCG stack is never put at risk. Test only on a spare phone
copy (`-snapshot`) with your stock Ubuntu kernel kept as the default GRUB entry.

## Why KVM on GB10 is plausible

Upstream `YahiaAngelo/vphone-linux v0.6` ([docs/KVM.md](KVM.md)) proved that iOS (boot ROM, LLB,
iBoot, SPTM, TXM, XNU, sepOS, GPU, Safari JIT) boots and runs near-natively under Linux ARM64 KVM
via trap-and-emulate + binary rewriting (`target/arm/apple-virt.c` and
`hw/arm/apple-silicon/virt_patches.c`, from ChefKiss Inferno).

Auditing the upstream kernel patch
(`kvm/linux-aurora-kvm/0001-kvm-arm64-userspace-exits-for-apple-guests.patch`) and QEMU `be35519`
shows:

- **No Apple-only host instructions are executed.** The kernel patch uses standard ARM64 KVM exits
  (`KVM_CAP_ARM_HVC_TO_USER`, `KVM_CAP_ARM_IMPDEF_SYSREG_TO_USER`, `KVM_CAP_ARM_FAULT_TO_USER`,
  `KVM_CAP_ARM_TIMER_TO_USER`, `KVM_CAP_ARM_GIC_SYSREG_TO_USER`, `KVM_ARM_SET_WRITE_PROTECT`) and
  standard ARMv8.3+ PAC keys (`APIAKEY..APGAKEY`).
- **Why upstream's patch failed on 4 KiB host kernels (`PAGE_SHIFT == 12`):** Upstream tested on
  Asahi Linux (`linux-aurora` 7.2.11, `CONFIG_ARM64_16K_PAGES=y`), where host `PAGE_SHIFT` equals
  the Apple guest's 16 KiB translation granule (`GXF_PAGE_SIZE = 0x4000`). On DGX Spark,
  `reims-vgpu` requires a 4 KiB host kernel (`getconf PAGESIZE` = 4096). In
  `arch/arm64/kvm/sys_regs.c`, `kvm_arm_apple_pt_store()` used host `PAGE_SHIFT` / `PAGE_MASK` to
  hash `slot.key` (`page >> PAGE_SHIFT`), look up the shadow table's HVA (`slot.shadow[k] >> PAGE_SHIFT`),
  map the guest page (`page >> PAGE_SHIFT`), and compute `f->pt_resync`.
- **What already works on 4 KiB hosts:**
  - `kvm_arm_set_write_protect()` marks all `wp->size / PAGE_SIZE` host GFNs (4 × 4 KiB GFNs for a
    16 KiB guest page table) and unmaps them cleanly.
  - `kvm_handle_guest_abort()` passes `ipa | FAR_TO_FIPA_OFFSET(far)` (byte-accurate IPA from
    `HPFAR_EL2` + low 12 bits of `FAR_EL2`).
  - `struct kvm_arm_apple_fast` is 1968 bytes at offset 64 inside `kvm_run.s.padding` (2048 bytes),
    so it fits inside the standard 4 KiB `kvm_run` page.
  - QEMU's `target/arm/apple-virt.c` always uses `#define GXF_PAGE_SIZE 0x4000` regardless of host
    page size.

## What this branch adds

- `kvm/spark-4k/0001-kvm-arm64-userspace-exits-for-apple-guests-4k-host.patch`: upstream's full
  patch with `kvm_arm_apple_pt_store()` fixed to separate the 16 KiB Apple guest page-table granule
  (`APPLE_PT_SHIFT 14`, `APPLE_PT_MASK ~0x3fffULL`) from the host kernel's `PAGE_SHIFT` /
  `PAGE_MASK`, resolving the exact 4 KiB (or 16 KiB) host page for `(slot.shadow[k] + pt_off)` and
  `entry_ipa = pt_page | pt_off`, plus validating `HPFAR_EL2` bits `[13:12]` against `pt_off`.
- `kvm/spark-4k/4k-host-delta.patch`: minimal 33-line diff against upstream's 16 KiB patch for
  review or rebasing onto Ubuntu's `linux-nvidia-6.17` tree.

## Step 0: Check GB10 hardware prerequisites first

Before building any kernel, verify these on your DGX Spark:

```sh
getconf PAGESIZE                              # must be 4096 (reims-vgpu requirement)
ls -l /dev/kvm                                # must exist and be readable/writable
grep -m1 '^Features' /proc/cpuinfo            # verify paca / pacg (FEAT_PAuth)
tools/pin-threads.sh --fast-cpus              # homogeneous Cortex-X925 core list
```

Also verify the CPU supports 16 KiB stage-1 translation granules (`ID_AA64MMFR0_EL1.TGran16 == 1`,
standard on ARMv9.2 Cortex-X925/A725).

**Pin KVM vCPUs to homogeneous cores.** GB10 is heterogeneous (10 Cortex-X925 + 10 Cortex-A725).
ARM64 KVM expects vCPUs to stay on cores with identical MIDR/feature registers. Keep `VPHONE_CPUS`
set to the fast X925 cluster (the `run-vphone.sh` default) and `SMP<=8` so every vCPU stays on X925.

## Step 1: Patch and build a side-by-side kernel

Upstream's patch targets Linux 7.2 (`linux-aurora`); DGX OS runs Ubuntu 24.04 with
`6.17.0-1014-nvidia`.

1. Fetch your running kernel's source tree (`apt source linux-image-$(uname -r)` or the Ubuntu
   `linux-nvidia-6.17` repo).
2. Apply `kvm/spark-4k/0001-kvm-arm64-userspace-exits-for-apple-guests-4k-host.patch`. Where 6.17
   context differs from 7.2 (`arch/arm64/kvm/mmu.c` or `sys_regs.c`), `kvm/apply-kernel-edits.py`
   documents each insertion point and `kvm/spark-4k/4k-host-delta.patch` shows the 4 KiB-host fix.
3. Build a side-by-side `.deb` package with a custom localversion (e.g. `-vphone-kvm`), keeping the
   stock NVIDIA kernel as the default GRUB entry.
4. If Secure Boot is enabled (`mokutil --sb-state`), sign the new `vmlinuz-*` and any out-of-tree
   modules (`apfs.ko`) with your enrolled MOK key (`sbsign` / `sign-file`).

## Step 2: Validate the KVM exits before booting iOS

Boot into the patched kernel once via GRUB, install its UAPI headers, and run upstream's bare-vCPU
exit test:

```sh
make headers_install INSTALL_HDR_PATH=/tmp/kvm-uapi
cc -O2 -Wall -I /tmp/kvm-uapi/include -o /tmp/kvm-exits-test kvm/kvm-exits-test.c
/tmp/kvm-exits-test
```

All five capabilities (`253`–`257`) and `KVM_ARM_SET_WRITE_PROTECT` must pass before running QEMU.

## Step 3: Two-stage iOS bring-up (spare copy + `-snapshot`)

Rebuild QEMU with KVM enabled (`./build.sh` enables KVM automatically on aarch64 Linux). Make sure
`VPHONE_CPUS` stays pinned to the homogeneous X925 cores.

**Stage A — isolate base KVM + 4 KiB write-protect (`VR_NO_KERNEL_PT=1`):**

```sh
ACCEL=kvm VR_NO_KERNEL_PT=1 SMP=6 MEM=6G GFX=1 VSOCK=vhost CID=3 \
  ./run-vphone.sh vms/phones/kvm-test -snapshot
```

With `VR_NO_KERNEL_PT=1`, all guest page-table stores exit to QEMU's userspace `apple-virt.c`
handler (bypassing `kvm_arm_apple_pt_store`). Confirm:
- iBoot -> SPTM -> TXM -> XNU boot messages progress past `vr_kvm_patch_images()`
- `vphoned` answers `/v1/health` and the home screen renders on GB10 Vulkan

**Stage B — enable the 4 KiB-adapted in-kernel PT fast path:**

Drop `VR_NO_KERNEL_PT=1`:

```sh
ACCEL=kvm SMP=6 MEM=6G GFX=1 VSOCK=vhost CID=3 \
  ./run-vphone.sh vms/phones/kvm-test -snapshot
```

Record and report (in an issue or PR):
- Kernel version, `getconf PAGESIZE`, `/proc/cpuinfo` features, `kvm-exits-test` output
- Stage A (`VR_NO_KERNEL_PT=1`) vs Stage B boot-to-vphoned time and idle host CPU (vs TCG v0.6)
- Whether any `pt_why[]` fallback reasons spike or any panic/stackshot occurs

## Licensing

- `kvm/spark-4k/*.patch` is GPL-2.0 (Linux kernel patch).
- QEMU's `target/arm/apple-virt.c` and `hw/arm/apple-silicon/virt_patches.c` are AGPL-3.0-or-later
  (see [LICENSING.md](LICENSING.md)).
