//! Preemptive single-CPU/SMP-foundation process model + round-robin timer scheduler.
//!
//! Provides a genuine Process Control Block (PCB), kernel-thread and
//! user-process context switching, and a timer-driven PREEMPTIVE round-robin
//! scheduler. It is intentionally self-contained across focused submodules:
//!
//! * [`wait_queue`] — intrusive zero-allocation [`WaitQueue`] and sleep queue.
//! * [`scheduler`] — [`Scheduler`], [`timer_tick`], [`schedule`], context switch asm.
//! * [`lifecycle`] — process creation, Ring-3 entry, [`exit_current`], [`waitpid`], [`exec_elf_proc`], [`exec_elf_proc_with_caps`].
//! * [`signals`] — POSIX signal constants, delivery, handlers, and masks.
//! * [`stress`] — deadlock stress test and desktop app launcher.
//!
//! # Public API
//! * [`init_preemptive`] — create the idle process and arm the scheduler.
//! * [`create_kernel_process`] — spawn a kernel thread on a private stack.
//! * [`create_user_process`] — register a Ring-3 user process.
//! * [`timer_tick`] — timer hook; performs the preemptive quantum switch.
//! * [`schedule`] — explicit round-robin switch.
//! * [`exit_current`] — terminate the running process (never returns).
//! * [`set_preemption_enabled`] / [`preemption_enabled`] / [`get_tick`].

use alloc::collections::BTreeMap;
use alloc::string::String;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::sync::IrqMutex;

pub mod lifecycle;
pub mod scheduler;
pub mod signals;
pub mod stress;
pub mod wait_queue;

pub use lifecycle::*;
pub use scheduler::*;
pub use signals::*;
pub use stress::*;
pub use wait_queue::*;

// ---------------------------------------------------------------------------
// Constants / defaults
// ---------------------------------------------------------------------------

/// Default scheduling quantum in PIT ticks (PIT runs at 1000 Hz => 1ms/tick).
pub const QUANTUM_TICKS: u64 = 5;
/// Size of a per-process private kernel stack.
pub const KERNEL_STACK_SIZE: usize = 64 * 1024;
/// fd at which a spawned service's provisioned capability handle is inserted
/// (Aşama 5.2). `u32::MAX` is taken by the process-exec sentinel in
/// `seed_new_process`, so services live one below it.
pub const SERVICE_DEVICE_FD: u32 = u32::MAX - 1;

// ---------------------------------------------------------------------------
// Global scheduler state
// ---------------------------------------------------------------------------

/// pid 0 is reserved for the idle process.
pub(super) static NEXT_PID: AtomicU64 = AtomicU64::new(1);

/// The scheduler core state.
pub static SCHEDULER: IrqMutex<Scheduler> = IrqMutex::new(Scheduler::uninit());

/// Physical address of the shared kernel page table (CR3), captured the first
/// time the kernel switches away from its own address space in [`alloc_idle`].
/// Used to keep kernel execution in a safe shared address space.
pub(super) static SHARED_KERNEL_CR3: spin::Once<u64> = spin::Once::new();
/// Lockless atomic mirror of [`SHARED_KERNEL_CR3`] for naked context-switch assembly.
pub(super) static SHARED_KERNEL_CR3_RAW: AtomicU64 = AtomicU64::new(0);

/// Record the current CR3 as the shared kernel address space. Both capture
/// points run in the kernel's own table, and `spin::Once` keeps the first
/// (pristine) capture, so a later call made inside a process's cloned table is
/// a no-op.
pub fn capture_shared_kernel_cr3() {
    let val = *SHARED_KERNEL_CR3.call_once(|| {
        let (frame, _) = x86_64::registers::control::Cr3::read();
        frame.start_address().as_u64()
    });
    SHARED_KERNEL_CR3_RAW.store(val, Ordering::Release);
}

pub fn shared_kernel_cr3() -> Option<u64> {
    SHARED_KERNEL_CR3.get().copied()
}

// ---------------------------------------------------------------------------
// State machine & PCB
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessKind {
    UIBound,
    BackgroundCapable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessState {
    New,
    Ready,
    Running,
    Blocked,
    Stopped,
    Exiting,
    Crashed,
    Terminated,
    Exited,
    Reaped,
}

/// Fixed-layout register set saved on a kernel-level context switch; must
pub const STACK_CANARY: u64 = 0xDEAD_BEEF_CAFE_BABE;

/// match the naked asm in [`scheduler::switch_context`].
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct RegisterContext {
    pub rbx: u64,
    pub rbp: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    /// Kernel stack pointer to resume with.
    pub rsp: u64,
    /// Resume instruction pointer (return address of the `switch` call).
    pub rip: u64,
    /// Physical CR3 to load when resuming (0 == keep current, used by kernel
    /// threads / idle whose address space is the shared kernel table).
    pub cr3: u64,
    /// Saved RFLAGS register (offset 72).
    pub rflags: u64,
}

impl RegisterContext {
    pub const fn zeroed() -> Self {
        Self {
            rbx: 0,
            rbp: 0,
            r12: 0,
            r13: 0,
            r14: 0,
            r15: 0,
            rsp: 0,
            rip: 0,
            cr3: 0,
            rflags: 0x202,
        }
    }
}

impl Default for RegisterContext {
    fn default() -> Self {
        Self::zeroed()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessResourceUsage {
    pub current_memory_bytes: u64,
    pub peak_memory_bytes: u64,
    pub cpu_ticks: u64,
    pub cpu_time_ms: u64,
    pub window_count: u32,
    pub surface_count: u32,
    pub ipc_channel_count: u32,
    pub cap_count: u32,
    pub endpoint_count: u32,
}

impl ProcessResourceUsage {
    pub const fn new() -> Self {
        Self {
            current_memory_bytes: 0,
            peak_memory_bytes: 0,
            cpu_ticks: 0,
            cpu_time_ms: 0,
            window_count: 0,
            surface_count: 0,
            ipc_channel_count: 0,
            cap_count: 0,
            endpoint_count: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessResourceLimits {
    pub max_memory_bytes: u64,
    pub max_windows: u32,
    pub max_surfaces: u32,
    pub max_ipc_channels: u32,
    pub max_caps: u32,
    pub max_endpoints: u32,
}

impl ProcessResourceLimits {
    pub const fn default_ui() -> Self {
        Self {
            max_memory_bytes: 32 * 1024 * 1024, // 32 MB for UI Apps
            max_windows: 8,
            max_surfaces: 16,
            max_ipc_channels: 32,
            max_caps: 128,
            max_endpoints: 32,
        }
    }

    pub const fn default_background() -> Self {
        Self {
            max_memory_bytes: 16 * 1024 * 1024, // 16 MB for Background Processes
            max_windows: 2,
            max_surfaces: 4,
            max_ipc_channels: 16,
            max_caps: 64,
            max_endpoints: 16,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProcessMetricsSnapshot {
    pub pid: u64,
    pub name: String,
    pub state: ProcessState,
    pub kind: ProcessKind,
    pub current_memory_bytes: u64,
    pub peak_memory_bytes: u64,
    pub memory_limit_bytes: u64,
    pub cpu_ticks: u64,
    pub cpu_time_ms: u64,
    pub window_count: u32,
    pub surface_count: u32,
    pub ipc_channel_count: u32,
}

/// A Process Control Block (PCB). One per process.
pub struct Process {
    pub pid: u64,
    pub name: String,
    pub state: ProcessState,
    pub kind: ProcessKind,
    pub is_user: bool,
    pub is_crashed: bool,
    pub owned_windows: alloc::vec::Vec<u64>,
    pub resource_usage: ProcessResourceUsage,
    pub resource_limits: ProcessResourceLimits,
    /// Callee-saved kernel context.
    pub ctx: RegisterContext,
    /// Private kernel stack.
    pub kernel_stack: alloc::boxed::Box<[u8]>,
    /// Kernel-thread entry function (run on first resume).
    pub entry: Option<extern "C" fn()>,
    /// User address-space id (0 == shared kernel table). fork/exec-ready.
    pub user_cr3: u64,
    /// Ring-3 resume context.
    pub user_rsp: u64,
    pub user_rip: u64,
    pub user_ss: u16,
    pub user_cs: u16,
    /// Kernel continuation used by the int-0x80 / sys_exit path.
    pub kernel_rsp: u64,
    pub kernel_rip: u64,
    /// Result of a user process that exited.
    pub exit_code: u64,
    pub exited: bool,
    pub parent_pid: Option<u64>,
    pub reaped: bool,
    /// Caller'ın capability handle'larının tutuldugu per-process tablo (fd -> CapHandle).
    /// Asama 2.0 (fcc ön koşulu — caller kimliği): her syscall caller'ın kendi tablosuna
    /// bakar; kendi tablosunda olmayan handle kullanilamaz. Process exit'te tum handle'lar
    pub cap_table: alloc::vec::Vec<(u32, crate::cap::CapHandle)>,
    /// TSS IOPB yetkili port aralığı (None == hiçbir porta erişemez).
    pub allowed_ports: Option<(u16, u16)>,
    /// SMP CPU Affinitesi (None == her çekirdekte çalışabilir, Some(cpu_id) == sabitlenmiş çekirdek)
    pub cpu_affinity: Option<usize>,
    /// Bekleyen sinyaller (bitmask)
    pub pending_signals: u32,
    /// Engellenmiş / maskelenmiş sinyaller (bitmask)
    pub blocked_signals: u32,
    /// Sinyal işleyicileri (sig_num -> Ring 3 handler RIP)
    pub signal_handlers: BTreeMap<u32, u64>,
    /// Bloklanma nedeni (None == çalışıyor veya hazır)
    pub block_reason: Option<BlockReason>,
    /// WaitQueue intrusive çift yönlü bağlı liste işaretçileri
    pub wait_next: Option<u64>,
    pub wait_prev: Option<u64>,
    /// Hangi çekirdekte çalıştığı (None == hiçbir çekirdekte aktif çalışmıyor)
    pub on_cpu: Option<usize>,
    /// SIGKILL ile sonlandırılmak üzere işaretlendi (aktif CPU çıkışında işlenir)
    pub kill_pending: bool,
}

impl Process {
    pub(super) fn new(name: &str) -> Self {
        let mut kstack = alloc::vec![0u8; KERNEL_STACK_SIZE].into_boxed_slice();
        if kstack.len() >= 8 {
            kstack[0..8].copy_from_slice(&STACK_CANARY.to_ne_bytes());
        }
        Process {
            pid: 0,
            name: String::from(name),
            state: ProcessState::New,
            kind: ProcessKind::UIBound,
            is_user: false,
            is_crashed: false,
            owned_windows: alloc::vec::Vec::new(),
            resource_usage: ProcessResourceUsage::new(),
            resource_limits: ProcessResourceLimits::default_ui(),
            ctx: RegisterContext::default(),
            kernel_stack: kstack,
            entry: None,
            user_cr3: 0,
            user_rsp: 0,
            user_rip: 0,
            user_ss: 0,
            user_cs: 0,
            kernel_rsp: 0,
            kernel_rip: 0,
            exit_code: 0,
            exited: false,
            parent_pid: None,
            reaped: false,
            cap_table: alloc::vec::Vec::new(),
            allowed_ports: None,
            cpu_affinity: None,
            on_cpu: None,
            kill_pending: false,
            pending_signals: 0,
            blocked_signals: 0,
            signal_handlers: BTreeMap::new(),
            block_reason: None,
            wait_next: None,
            wait_prev: None,
        }
    }

    #[inline]
    pub fn kernel_stack_top(&self) -> u64 {
        (self.kernel_stack.as_ptr() as u64 + self.kernel_stack.len() as u64) & !0xFu64
    }

    #[inline]
    pub fn check_stack_canary(&self) {
        if self.kernel_stack.len() >= 8 {
            let canary = u64::from_ne_bytes(self.kernel_stack[0..8].try_into().unwrap());
            assert_eq!(canary, STACK_CANARY, "KERNEL STACK CORRUPTION DETECTED! Canary corrupted for PID {}", self.pid);
        }
    }

    pub fn try_charge_memory(&mut self, bytes: u64) -> Result<(), &'static str> {
        let new_total = self.resource_usage.current_memory_bytes.saturating_add(bytes);
        if new_total > self.resource_limits.max_memory_bytes {
            return Err("Memory quota exceeded");
        }
        self.resource_usage.current_memory_bytes = new_total;
        if new_total > self.resource_usage.peak_memory_bytes {
            self.resource_usage.peak_memory_bytes = new_total;
        }
        Ok(())
    }

    pub fn uncharge_memory(&mut self, bytes: u64) {
        self.resource_usage.current_memory_bytes = self.resource_usage.current_memory_bytes.saturating_sub(bytes);
    }

    pub fn charge_cpu_ticks(&mut self, ticks: u64) {
        self.resource_usage.cpu_ticks = self.resource_usage.cpu_ticks.saturating_add(ticks);
        self.resource_usage.cpu_time_ms = self.resource_usage.cpu_ticks;
    }

    pub fn increment_window_count(&mut self) -> Result<(), &'static str> {
        if self.resource_usage.window_count >= self.resource_limits.max_windows {
            return Err("Window quota exceeded");
        }
        self.resource_usage.window_count += 1;
        Ok(())
    }

    pub fn decrement_window_count(&mut self) {
        self.resource_usage.window_count = self.resource_usage.window_count.saturating_sub(1);
    }

    pub fn increment_surface_count(&mut self) -> Result<(), &'static str> {
        if self.resource_usage.surface_count >= self.resource_limits.max_surfaces {
            return Err("Surface quota exceeded");
        }
        self.resource_usage.surface_count += 1;
        Ok(())
    }

    pub fn decrement_surface_count(&mut self) {
        self.resource_usage.surface_count = self.resource_usage.surface_count.saturating_sub(1);
    }

    pub fn increment_cap_count(&mut self) -> Result<(), &'static str> {
        if self.resource_usage.cap_count >= self.resource_limits.max_caps {
            return Err("Capability quota exceeded");
        }
        self.resource_usage.cap_count += 1;
        Ok(())
    }

    pub fn decrement_cap_count(&mut self) {
        self.resource_usage.cap_count = self.resource_usage.cap_count.saturating_sub(1);
    }

    pub fn increment_endpoint_count(&mut self) -> Result<(), &'static str> {
        if self.resource_usage.endpoint_count >= self.resource_limits.max_endpoints {
            return Err("Endpoint quota exceeded");
        }
        self.resource_usage.endpoint_count += 1;
        Ok(())
    }

    pub fn decrement_endpoint_count(&mut self) {
        self.resource_usage.endpoint_count = self.resource_usage.endpoint_count.saturating_sub(1);
    }
}

/// Canonical Process Control Block (PCB) alias for SMP foundation.
pub type ProcessControlBlock = Process;

pub fn try_charge_process_memory(pid: u64, bytes: u64) -> Result<(), &'static str> {
    let mut s = SCHEDULER.lock();
    if let Some(p) = s.table.get_mut(&pid) {
        p.try_charge_memory(bytes)
    } else {
        Ok(())
    }
}

pub fn uncharge_process_memory(pid: u64, bytes: u64) {
    let mut s = SCHEDULER.lock();
    if let Some(p) = s.table.get_mut(&pid) {
        p.uncharge_memory(bytes);
    }
}

pub fn get_system_metrics_snapshot() -> alloc::vec::Vec<ProcessMetricsSnapshot> {
    let sched = SCHEDULER.lock();
    let mut list = alloc::vec::Vec::new();
    for (pid, proc) in sched.table.iter() {
        if !proc.reaped {
            list.push(ProcessMetricsSnapshot {
                pid: *pid,
                name: proc.name.clone(),
                state: proc.state,
                kind: proc.kind,
                current_memory_bytes: proc.resource_usage.current_memory_bytes,
                peak_memory_bytes: proc.resource_usage.peak_memory_bytes,
                memory_limit_bytes: proc.resource_limits.max_memory_bytes,
                cpu_ticks: proc.resource_usage.cpu_ticks,
                cpu_time_ms: proc.resource_usage.cpu_time_ms,
                window_count: proc.resource_usage.window_count,
                surface_count: proc.resource_usage.surface_count,
                ipc_channel_count: proc.resource_usage.ipc_channel_count,
            });
        }
    }
    list
}

// ---------------------------------------------------------------------------
// Enable / init & state query helpers
// ---------------------------------------------------------------------------

fn init_bootstrap_process() {
    let mut s = SCHEDULER.lock();
    if s.ready.capacity() < lifecycle::MAX_PROCESSES * 2 {
        s.ready.reserve(lifecycle::MAX_PROCESSES * 2);
    }
    if s.current_for_cpu(0).is_some() {
        return;
    }
    let pid = 1;
    if !s.table.contains_key(&pid) {
        let mut p = Process::new("init");
        p.pid = pid;
        p.state = ProcessState::Running;
        p.on_cpu = Some(0);
        s.table.insert(pid, p);
    }
    s.set_current_for_cpu(0, Some(pid));
    if NEXT_PID.load(Ordering::Relaxed) <= 1 {
        NEXT_PID.store(2, Ordering::Relaxed);
    }
}

/// Prepare the scheduler: create the idle process, register bootstrap process, and reset the quantum.
/// Safe to call multiple times (idle is created only once).
pub fn init_preemptive() {
    alloc_idle();
    init_bootstrap_process();
    arm_quantum();
    set_preemption_enabled(true);
    crate::smp::AP_SCHED_READY.store(true, Ordering::Release);
}

/// Turn the preemptive scheduler on/off.
pub fn set_preemption_enabled(on: bool) {
    crate::smp::this_cpu().preemption_enabled.store(on, Ordering::Relaxed);
    if on {
        arm_quantum();
    }
}

/// Is the preemptive scheduler running?
pub fn preemption_enabled() -> bool {
    crate::smp::this_cpu().preemption_enabled.load(Ordering::Relaxed)
}

#[inline(always)]
pub fn current_pid() -> u64 {
    crate::smp::this_cpu().current_pid.load(Ordering::Relaxed)
}

#[inline(always)]
pub fn current_pid_opt() -> Option<u64> {
    let pid = crate::smp::this_cpu().current_pid.load(Ordering::Relaxed);
    if pid == 0 {
        None
    } else {
        Some(pid)
    }
}

/// Look up a process by pid (returns a shallow snapshot for read-only use).
#[allow(dead_code)]
pub fn get_process(pid: u64) -> Option<(u64, String, bool, ProcessState)> {
    let s = SCHEDULER.lock();
    s.table.get(&pid).map(|p| {
        (p.pid, p.name.clone(), p.is_user, p.state)
    })
}

pub fn get_process_user_cr3(pid: u64) -> Option<u64> {
    let s = SCHEDULER.lock();
    s.table.get(&pid).map(|p| p.user_cr3)
}

/// Number of live processes.
pub fn process_count() -> usize {
    let s = SCHEDULER.lock();
    s.table.values().filter(|p| !p.exited).count()
}

/// SCHEDULER lock'u icinde mutable cap_table erisimi saglar (Asama 2 glue).
/// Guard'lari (MutexGuard) fonksiyon disaris tasimak Rust'ta yasak oldugu icin,
/// capability erisimi bu closure kalibi icinde yapilir. `pid`'li process yoksa
/// None doner; varsa closure'a `&mut cap_table` verilir.
pub fn with_cap_table<F, R>(pid: u64, f: F) -> Option<R>
where
    F: FnOnce(&mut alloc::vec::Vec<(u32, crate::cap::CapHandle)>) -> R,
{
    let mut s = SCHEDULER.lock();
    s.table.get_mut(&pid).map(|p| f(&mut p.cap_table))
}

pub fn set_current_allowed_ports(ports: Option<(u16, u16)>) {
    let mut s = SCHEDULER.lock();
    if let Some(pid) = s.current() {
        if let Some(p) = s.table.get_mut(&pid) {
            p.allowed_ports = ports;
        }
    }
}

/// Marks `pid` as terminated with `exit_code`. If `pid` has a live parent process,
/// wakes the parent (delivering SIGCHLD and unblocking `waitpid`) and leaves PCB
/// reaping to `waitpid`; otherwise purges the PCB immediately.
/// Returns `true` if the PCB was purged.
pub fn finish_terminated_and_wake_parent(pid: u64, exit_code: u64) -> bool {
    let current_cpu = crate::smp::current_cpu_id();
    let mut wake_parent_cpu: Option<usize> = None;
    let purged = {
        let mut s = SCHEDULER.lock();
        let waiting_parent_pid = s
            .table
            .get(&pid)
            .and_then(|p| p.parent_pid)
            .filter(|ppid| {
                s.table
                    .get(ppid)
                    .map(|parent| {
                        !parent.exited
                            && !parent.reaped
                            && (parent.is_user
                                || matches!(parent.block_reason, Some(BlockReason::WaitPid(w)) if w == pid))
                    })
                    .unwrap_or(false)
            });

        if let Some(ppid) = waiting_parent_pid {
            if let Some(proc) = s.table.get_mut(&pid) {
                proc.exit_code = exit_code;
                proc.state = ProcessState::Terminated;
                proc.exited = true;
                proc.reaped = false;
            }
            let mut wake_parent = false;
            if let Some(parent) = s.table.get_mut(&ppid) {
                let should_wake = match parent.block_reason {
                    Some(BlockReason::WaitPid(waited_child)) => waited_child == pid,
                    _ => parent.state == ProcessState::Blocked,
                };
                if should_wake {
                    parent.state = ProcessState::Ready;
                    parent.block_reason = None;
                    wake_parent = true;
                    if let Some(aff) = parent.cpu_affinity {
                        if aff >= 1 && aff != current_cpu {
                            wake_parent_cpu = Some(aff);
                        }
                    }
                }
                parent.pending_signals |= 1 << SIGCHLD;
            }
            if wake_parent && !s.ready.contains(&ppid) {
                s.ready.push_back(ppid);
            }
            false
        } else {
            if let Some(proc) = s.table.get_mut(&pid) {
                proc.exit_code = exit_code;
                proc.state = ProcessState::Exited;
                proc.exited = true;
                proc.reaped = true;
            }
            s.purge_pid(pid);
            true
        }
    };
    if let Some(target_cpu) = wake_parent_cpu {
        crate::smp::send_reschedule_ipi(target_cpu);
    }
    purged
}
