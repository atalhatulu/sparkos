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

## 2. Active Technical Debt & Remaining v2.0 Items (Monitored as of `1f98366`)

- **Userspace migration:** compositor and built-in app logic still run in Ring 0. Ring-3 process records do not establish app isolation by themselves.
- **Scheduling:** `SYS_YIELD` triggers cooperative/preemptive rescheduling via `schedule()`; `WM` and `VFS` use `SleepMutex` with `IF=1` assertions.
- **Fork:** `SYS_FORK` returns `ENOSYS` (-38) by architectural decision; SparkOS explicitly follows spawn/capability-oriented process model (`kernel/src/task/process.rs`). Legacy fork semantics will not be added to kernel core.
- **Global FD table (`FD_TABLE`):** `FD_TABLE` in `kernel/src/fd.rs:126` is still a single global 256-slot `spin::Mutex<FdTable>` (fds `0..=2` are reserved for stdio, and `sys_open` closes the fd on capability registration failure, but per-process FD tables are deferred to v2.0).
- **`SYS_WAITPID` return encoding:** `SYS_WAITPID` (`kernel/src/syscall.rs:111`) returns raw `proc.exit_code` alongside negative errnos (`-EAGAIN`, `-ENOENT`), creating a known ambiguity if a child exits with those values (deferred to v2.0 to preserve `regression-hello` ABI compatibility).
- **`SYS_GETAFFINITY` return encoding:** `SYS_GETAFFINITY` (`kernel/src/syscall.rs:260-266`) returns `u64::MAX` for "Any CPU" (`Some(None)`) rather than a distinct negative errno (`EPERM_RET` / sentinel). Documented in Audit-Fix (`1f98366`) as a known v2.0 ABI cleanup item.
- **`CapError::to_errno()` positive errno convention:** `CapError::to_errno()` in `spark-abi/src/lib.rs:101-110` returns positive `u64` errno constants (`EINVAL`, `EACCES`, `ENOENT`, `ENOMEM`, `EAGAIN`, `EQUOTA`), whereas syscall handlers return negated `i64 as u64` (`EINVAL_RET`, etc.). Callers must negate or map explicitly; unify in v2.0.
- **Unused Cargo features (`legacy-net`, `legacy-fs-inkernel`):** Both are listed in `kernel/Cargo.toml:7-10` (`default = ["legacy-desktop", "legacy-net", "legacy-fs-inkernel"]`), but `kernel/src` contains zero `cfg(feature = "legacy-net")` or `cfg(feature = "legacy-fs-inkernel")` gates; they currently gate nothing.
- **`task/process.rs` modularization:** `kernel/src/task/process.rs` (3,933 lines) should be split into logical submodules (scheduler, process lifecycle, signals, ELF/exec) and dead machine-code demo helpers removed in v2.0.
- **Full SMP B1–B4:** v1.0 targets single-core execution (Option A: APs park in `hlt` after Long Mode/TSS/SMEP verification). Full multi-core SMP scheduling (`ProcessSlot`, `IntrusiveRunQueue`, AP scheduler participation, multi-core TLB shootdown) is deferred to v2.0.
- **ABI:** SDK exec/waitpid numbering reconciled with kernel (`spark-abi/src/lib.rs`: `SYS_FORK=14`, `SYS_EXEC=15`, `SYS_WAITPID=16`).
- **Scope:** heap exhaustion, all driver/DMA ownership paths (`kernel/src/dma_region.rs`), SMAP (`stac`/`clac`), and physical hardware have not been comprehensively verified. See [hardening notes](docs/HARDENING.md) and [hardening status](docs/HARDENING_STATUS.md).
- **Architectural Freeze:** "Freeze #5" refers to the baseline capability and memory architecture frozen prior to Faz 4 SMP multi-core development.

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
