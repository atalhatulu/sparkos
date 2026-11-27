# SparkOS — Technical Debt & Architectural Ledger
**Frozen Foundation:** Architecture Freeze #5  
**Status:** Experimental; host tests and opt-in QEMU regressions (not a formal proof)

---

## 1. Resolved Invariants & Defenses

### `TD-MED-3`: Physical Frame Allocator Reclamation (SEC-06)
- **Module:** `src/memory.rs` (`UserFrameAllocator`, `user_alloc_frame`, `user_free_frame`)
- **Status:** **RESOLVED in Faz 25**
- **Implementation:** LIFO Recycled Frame Cache (`free_list: Vec<PhysFrame>`) with strict allocated frame verification (`allocated_frames: BTreeSet<u64>`), guaranteeing immediate physical frame reuse and complete double-free defense.

### `TD-MED-1`: Multi-Surface VMA Offset Allocation
- **Module:** `src/surface.rs` (`SurfaceInfo.vma_addr`)
- **Status:** **RESOLVED in Freeze #4 / Hardened in Freeze #5**
- **Implementation:** 16-bit bitmap slot allocator (`used_mask`), `0x70000000 + slot * 16MB`, upper-bound user address verification (`< 0x80000000`).

### `TD-HIGH-1`: IPC Buffer Unbounded Allocation (SEC-12)
- **Module:** `src/ipc.rs` & `src/syscall.rs` (`sys_ipc_create_endpoint`)
- **Status:** **RESOLVED in Freeze #5**
- **Implementation:** `MAX_ENDPOINT_CAPACITY = 256` clamp, returns `-EINVAL` on out-of-bounds requests, eliminating kernel heap OOM DoS.

---

### `TD-MED-2`: `libspark::event::next()` Blocking Event Loop
- **Module:** `libspark/src/lib.rs` (`pub mod event`, `pub mod ipc`)
- **Status:** **RESOLVED in Faz 31**
- **Implementation:** Integrated `raw_syscall5` with `SYS_IPC_RECV` for true blocking IPC event reception, eliminating busy-loop CPU spin and enabling kernel idle HLT power saving.

---

## 2. Resolved v2.0 Items & Remaining Experimental Scope (`e779ff1`)

### Resolved in v2.0 (Faz A–C & `audit-fix-v2`, `e779ff1`)
- **Per-process FD table (`PROCESS_FD_TABLES` + `SOCKET_FD_BASE`):** **RESOLVED.** Replaced global `FD_TABLE` with per-process `PROCESS_FD_TABLES` (`kernel/src/fd.rs:208`, `IrqMutex<BTreeMap<u64, FdTable>>`) cleaned up on `exit_current`, and separated socket descriptors via `SOCKET_FD_BASE = 1024` (`kernel/src/net_socket.rs:46`).
- **`task/process.rs` modularization & dead code cleanup:** **RESOLVED.** Split into `kernel/src/task/process/{mod,scheduler,lifecycle,signals,wait_queue,stress}.rs` and removed dead machine-code demo helpers.
- **Unused Cargo features (`legacy-net`, `legacy-fs-inkernel`):** **RESOLVED.** Removed from `kernel/Cargo.toml` (only active `legacy-desktop` remains).
- **`SYS_WAITPID`, `SYS_GETAFFINITY`, and `CapError::to_errno_ret()`:** **RESOLVED.** `SYS_WAITPID` masks exit codes with `0x7FFF_FFFF` to avoid negative errno collisions; `SYS_GETAFFINITY` uses `AFFINITY_ANY = u32::MAX as u64` (`spark-abi/src/lib.rs:34`); `CapError::to_errno_ret()` provides signed `-errno as u64` returns (`spark-abi/src/lib.rs:116`).
- **Hardware SMAP (`stac`/`clac`):** **RESOLVED.** `init_cpu_security` enables `CR4.SMAP` (`kernel/src/memory.rs:938-951`); user accesses go through `SmapGuard` and `copy_from_user` / `copy_from_user_vec` / `copy_to_user` (`kernel/src/sec_mem.rs`), and `user::map_user_image` writes via `PHYS_OFFSET`.
- **Full SMP B1–B4:** **RESOLVED.** AP LAPIC/IPI initialization, lockless IPI handlers (`0xFD` TLB shootdown + `DEFERRED_TLB_SHOOTDOWN`, `0xFC` reschedule), and per-CPU AP scheduling & preemption are active (`kernel/src/smp.rs`, `kernel/src/task/process/scheduler.rs`).
- **Real `/bin/{hello,echo,cat,ls}` Ring-3 ELFs & Terminal/Shell SPFS/Exec (`91e312f`):** **RESOLVED.** `SEEDED_BINARIES` (`kernel/src/fs.rs`) now embeds distinct Ring-3 SDK ELFs (`fixtures/sdk_{hello,echo,cat,ls}.elf`) instead of aliases; `kernel/src/terminal_app.rs` uses real `crate::fs::*` operations and `exec <path>` (with `/bin/<name>` shorthand + `waitpid` cleanup); `kernel/src/shell.rs` resolves bare `/bin/<name>` binaries; verified by 928/928 host tests and 48/48 QEMU regression checks (`real_bin_elfs_regression`).

### Remaining Experimental Scope
- **Userspace migration:** compositor (`wm.rs`, `surface.rs`) and built-in desktop app logic still run in Ring 0 (`legacy-desktop` feature, tracked via 20 allowed reverse dependencies in `docs/ALLOWED_VIOLATIONS.md`).
- **Scheduling:** `SYS_YIELD` triggers cooperative/preemptive rescheduling via `schedule()`; `WM` and `VFS` use `SleepMutex` with `IF=1` assertions.
- **Fork:** `SYS_FORK` returns `ENOSYS` (-38) by architectural decision; SparkOS explicitly follows a spawn/capability-oriented process model (`kernel/src/task/process/lifecycle.rs`). Legacy fork semantics will not be added to kernel core.
- **ABI:** SDK exec/waitpid numbering reconciled with kernel (`spark-abi/src/lib.rs`: `SYS_FORK=14`, `SYS_EXEC=15`, `SYS_WAITPID=16`).
- **Scope:** heap exhaustion across all kernel paths, all driver/DMA ownership paths (`kernel/src/dma_region.rs`), KASLR/ASLR, and bare-metal physical hardware have not been comprehensively verified. See [hardening notes](docs/HARDENING.md) and [hardening status](docs/HARDENING_STATUS.md).

---

## 3. Package & Storage Specifications

### `SPFS v2 Block Engine (Faz 24)`:
- **Capacity:** InodeV2 64-byte layout, 6 Direct Blocks (3 KiB) + 1 Single Indirect Block (64 KiB) + 1 Double Indirect Block (8 MiB+).
- **Safety Guarantee:** Transactional block allocation with automatic rollback on error / ENOSPC, guaranteeing zero orphan blocks.

### `SPKG v1 Specification`:
- **Integrity Mechanism:** FNV-1a 32-bit checksum (`calculate_checksum`).
- **Future SPKG v2:** Ed25519 asymmetric cryptographic signatures.

## 2026-10-13: Memory / GUI hardening

- Fixed SIGCHLD scheduler borrow conflict that prevented the kernel build.
- Private userspace page-table subtree; owner-only surface mappings; no one-frame fallback.
- Central surface unmap/free/accounting; window close and process exit use the same path.
- Contiguous recycled-frame allocation and transactional process construction.
- Bounded/fallible ELF allocation; low kernel memory, surface/stack ranges, and page-overlapping segments rejected.
- Actual-kernel QEMU regression feature and reproducible snapshot runner added.

Historical “resolved”, “zero leak” and “formally audited” labels above are not a claim that every kernel path has been proved correct.
