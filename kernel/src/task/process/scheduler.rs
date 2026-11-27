//! Preemptive round-robin scheduler, SMP affinity, IOPB sync, and context switch assembly.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use core::arch::naked_asm;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU64, Ordering};

use super::lifecycle::kernel_thread_stub;
use super::wait_queue::{poll_sleeping_processes_locked, BlockReason, WaitQueue, EARLIEST_SLEEP_TICK};
use super::{
    capture_shared_kernel_cr3, Process, ProcessState, RegisterContext, KERNEL_STACK_SIZE,
    QUANTUM_TICKS, SCHEDULER, STACK_CANARY,
};

/// Total scheduler timer ticks (preemptive clock).
static SCHED_TICK: AtomicU64 = AtomicU64::new(0);
/// Faz 0.6: Timer IRQ'sunda SCHEDULER meşgul olduğu için atlanan tick sayısı.
pub static TICKS_SKIPPED: AtomicU64 = AtomicU64::new(0);

/// Reference to the dynamically-allocated idle kernel-stack array. Kept so the
/// idle process's `ctx.rsp` stays valid for the kernel's lifetime.
static IDLE_STACK: spin::Once<Box<[u8]>> = spin::Once::new();

#[repr(transparent)]
struct SyncCtxCell(UnsafeCell<RegisterContext>);
unsafe impl Sync for SyncCtxCell {}

impl SyncCtxCell {
    const fn new() -> Self {
        Self(UnsafeCell::new(RegisterContext::zeroed()))
    }
}

/// Per-CPU AP idle stacks (for CPU >= 1). Never shared with BSP pid 0.
static AP_IDLE_STACKS: spin::Once<[Option<Box<[u8]>>; crate::gdt::MAX_CPUS]> = spin::Once::new();

/// Per-CPU AP idle saved kernel contexts (for CPU >= 1).
static AP_IDLE_CTXS: [SyncCtxCell; crate::gdt::MAX_CPUS] = [
    SyncCtxCell::new(), SyncCtxCell::new(), SyncCtxCell::new(), SyncCtxCell::new(),
    SyncCtxCell::new(), SyncCtxCell::new(), SyncCtxCell::new(), SyncCtxCell::new(),
];

/// Per-CPU scratch context buffer for switch_context() so saving the outgoing
/// process context never writes into a BTreeMap node after releasing SCHEDULER.
static SAVED_SWITCH_CTXS: [SyncCtxCell; crate::gdt::MAX_CPUS] = [
    SyncCtxCell::new(), SyncCtxCell::new(), SyncCtxCell::new(), SyncCtxCell::new(),
    SyncCtxCell::new(), SyncCtxCell::new(), SyncCtxCell::new(), SyncCtxCell::new(),
];

const NO_PENDING_PID: u64 = u64::MAX;

static PENDING_FINISH_SWITCH: [AtomicU64; crate::gdt::MAX_CPUS] = [
    AtomicU64::new(NO_PENDING_PID), AtomicU64::new(NO_PENDING_PID),
    AtomicU64::new(NO_PENDING_PID), AtomicU64::new(NO_PENDING_PID),
    AtomicU64::new(NO_PENDING_PID), AtomicU64::new(NO_PENDING_PID),
    AtomicU64::new(NO_PENDING_PID), AtomicU64::new(NO_PENDING_PID),
];

/// Exited PIDs whose `on_cpu` clear + parent wakeup must happen on the NEW
/// stack after `jump_to_initial` leaves the exiting process's kernel stack.
static PENDING_EXIT_FINISH: [AtomicU64; crate::gdt::MAX_CPUS] = [
    AtomicU64::new(NO_PENDING_PID), AtomicU64::new(NO_PENDING_PID),
    AtomicU64::new(NO_PENDING_PID), AtomicU64::new(NO_PENDING_PID),
    AtomicU64::new(NO_PENDING_PID), AtomicU64::new(NO_PENDING_PID),
    AtomicU64::new(NO_PENDING_PID), AtomicU64::new(NO_PENDING_PID),
];

#[inline]
pub fn ap_idle_stack_top(cpu_id: usize) -> Option<u64> {
    if cpu_id == 0 || cpu_id >= crate::gdt::MAX_CPUS {
        return None;
    }
    AP_IDLE_STACKS.get().and_then(|stacks| {
        stacks[cpu_id]
            .as_ref()
            .map(|s| (s.as_ptr() as u64 + s.len() as u64) & !0xFu64)
    })
}

pub fn check_ap_idle_stack_canary(cpu_id: usize) -> bool {
    if cpu_id == 0 || cpu_id >= crate::gdt::MAX_CPUS {
        return true;
    }
    if let Some(Some(stack)) = AP_IDLE_STACKS.get().map(|stacks| stacks[cpu_id].as_ref()) {
        if stack.len() >= 8 {
            let canary = u64::from_ne_bytes(stack[0..8].try_into().unwrap());
            return canary == STACK_CANARY;
        }
    }
    true
}

#[inline]
pub(super) fn ap_idle_ctx_ptr(cpu_id: usize) -> *const RegisterContext {
    AP_IDLE_CTXS[cpu_id].0.get() as *const RegisterContext
}

#[inline]
pub(super) fn ap_idle_ctx_mut_ptr(cpu_id: usize) -> *mut RegisterContext {
    AP_IDLE_CTXS[cpu_id].0.get()
}

#[inline]
pub(super) fn saved_switch_ctx_mut_ptr(cpu_id: usize) -> *mut RegisterContext {
    SAVED_SWITCH_CTXS[cpu_id].0.get()
}

#[inline]
pub(super) fn set_pending_finish_switch(cpu_id: usize, prev_pid: Option<u64>) {
    if cpu_id < crate::gdt::MAX_CPUS {
        PENDING_FINISH_SWITCH[cpu_id].store(prev_pid.unwrap_or(NO_PENDING_PID), Ordering::Release);
    }
}

#[inline]
pub(super) fn set_pending_exit_finish(cpu_id: usize, exited_pid: Option<u64>) {
    if cpu_id < crate::gdt::MAX_CPUS {
        PENDING_EXIT_FINISH[cpu_id].store(exited_pid.unwrap_or(NO_PENDING_PID), Ordering::Release);
    }
}

/// Completes post-switch cleanup for `cpu_id` while `IF=0` on the target stack:
/// persists the saved context from `SAVED_SWITCH_CTXS[cpu_id]` into `prev.ctx`
/// and clears `prev.on_cpu` so another CPU can safely schedule `prev`.
/// Also finalizes any exited process from `exit_current()` after `jump_to_initial`
/// has left its kernel stack.
pub(super) fn finish_switch_for_cpu(cpu_id: usize) {
    if cpu_id >= crate::gdt::MAX_CPUS {
        return;
    }
    let prev = PENDING_FINISH_SWITCH[cpu_id].swap(NO_PENDING_PID, Ordering::AcqRel);
    if prev != NO_PENDING_PID {
        let saved_ctx = unsafe { *SAVED_SWITCH_CTXS[cpu_id].0.get() };
        let mut s = SCHEDULER.lock();
        let curr = s.current_for_cpu(cpu_id);
        if let Some(p) = s.table.get_mut(&prev) {
            if p.on_cpu == Some(cpu_id) && curr != Some(prev) {
                p.ctx = saved_ctx;
                p.on_cpu = None;
            }
        }
    }

    let exited = PENDING_EXIT_FINISH[cpu_id].swap(NO_PENDING_PID, Ordering::AcqRel);
    if exited != NO_PENDING_PID {
        let mut wake_parent_cpu: Option<usize> = None;
        {
            let mut s = SCHEDULER.lock();
            let curr = s.current_for_cpu(cpu_id);
            let parent_pid = if let Some(p) = s.table.get_mut(&exited) {
                if p.on_cpu == Some(cpu_id) && curr != Some(exited) {
                    p.on_cpu = None;
                }
                p.parent_pid
            } else {
                None
            };
            if let Some(parent_pid) = parent_pid {
                if let Some(parent) = s.table.get_mut(&parent_pid) {
                    let should_wake = match parent.block_reason {
                        Some(BlockReason::WaitPid(waited_child)) => waited_child == exited,
                        _ => parent.state == ProcessState::Blocked,
                    };
                    if should_wake {
                        parent.state = ProcessState::Ready;
                        parent.block_reason = None;
                        if let Some(aff) = parent.cpu_affinity {
                            if aff >= 1 && aff != cpu_id {
                                wake_parent_cpu = Some(aff);
                            }
                        }
                        s.ready.push_back(parent_pid);
                    }
                }
            }
        }
        if let Some(target_cpu) = wake_parent_cpu {
            crate::smp::send_reschedule_ipi(target_cpu);
        }
    }
}

// ---------------------------------------------------------------------------
// Scheduler data & SMP Foundation (Task 5A)
// ---------------------------------------------------------------------------

pub struct PerCpuScheduler {
    pub cpu_id: usize,
    pub current_pid: Option<u64>,
    pub run_queue: VecDeque<u64>,
}

pub fn get_cpu_current_pid(cpu_id: usize) -> Option<u64> {
    if cpu_id < crate::gdt::MAX_CPUS {
        let pid = crate::smp::PER_CPU_BLOCKS[cpu_id].current_pid.load(Ordering::Relaxed);
        if pid == 0 { None } else { Some(pid) }
    } else {
        None
    }
}

pub fn set_cpu_current_pid(cpu_id: usize, pid: Option<u64>) {
    if cpu_id < crate::gdt::MAX_CPUS {
        crate::smp::PER_CPU_BLOCKS[cpu_id].current_pid.store(pid.unwrap_or(0), Ordering::Relaxed);
    }
}

/// Sets CPU affinity for a specific process (Faz 34: SMP Affinity & Pinning)
pub fn set_process_cpu_affinity(pid: u64, cpu_id: Option<usize>) -> Result<(), &'static str> {
    if let Some(target_cpu) = cpu_id {
        if target_cpu >= crate::gdt::MAX_CPUS {
            return Err("Invalid CPU ID for affinity");
        }
    }
    let mut s = SCHEDULER.lock();
    if let Some(p) = s.table.get_mut(&pid) {
        p.cpu_affinity = cpu_id;
        Ok(())
    } else {
        Err("Process not found")
    }
}

/// Gets the CPU affinity for a process
pub fn get_process_cpu_affinity(pid: u64) -> Option<Option<usize>> {
    let s = SCHEDULER.lock();
    s.table.get(&pid).map(|p| p.cpu_affinity)
}

pub struct Scheduler {
    pub(super) table: BTreeMap<u64, Process>,
    pub(super) ready: VecDeque<u64>,
    pub(super) current: [Option<u64>; crate::gdt::MAX_CPUS],
    pub sleep_queue: WaitQueue,
}

impl Scheduler {
    pub(super) const fn uninit() -> Self {
        Scheduler {
            table: BTreeMap::new(),
            ready: VecDeque::new(),
            current: [None; crate::gdt::MAX_CPUS],
            sleep_queue: WaitQueue::new(),
        }
    }

    pub fn current(&self) -> Option<u64> {
        let cpu_id = crate::smp::current_cpu_id();
        self.current_for_cpu(cpu_id)
    }

    pub fn current_for_cpu(&self, cpu_id: usize) -> Option<u64> {
        if cpu_id < crate::gdt::MAX_CPUS {
            self.current[cpu_id]
        } else {
            None
        }
    }

    pub fn set_current_for_cpu(&mut self, cpu_id: usize, pid: Option<u64>) {
        if cpu_id < crate::gdt::MAX_CPUS {
            self.current[cpu_id] = pid;
            set_cpu_current_pid(cpu_id, pid);
        }
    }

    pub fn is_running_on_any_cpu(&self, pid: u64) -> bool {
        self.current.iter().any(|&c| c == Some(pid))
    }

    pub fn clear_current_if_matches(&mut self, pid: u64) {
        for (cpu_id, cur) in self.current.iter_mut().enumerate() {
            if *cur == Some(pid) {
                *cur = None;
                set_cpu_current_pid(cpu_id, None);
            }
        }
    }

    pub fn get_process(&self, pid: u64) -> Option<&Process> {
        self.table.get(&pid)
    }

    pub fn get_process_mut(&mut self, pid: u64) -> Option<&mut Process> {
        self.table.get_mut(&pid)
    }

    pub fn exit_process(&mut self, pid: u64, exit_code: u64) {
        if let Some(proc) = self.table.get_mut(&pid) {
            if proc.reaped { return; }
            proc.state = ProcessState::Exited;
            proc.exit_code = exit_code;
            proc.exited = true;
            proc.reaped = true;
        }
    }

    pub fn crash_process(&mut self, pid: u64, _reason: &str) {
        if let Some(proc) = self.table.get_mut(&pid) {
            if proc.reaped { return; }
            proc.state = ProcessState::Crashed;
            proc.is_crashed = true;
            proc.exited = true;
            proc.reaped = true;
        }
    }

    pub fn purge_pid(&mut self, pid: u64) {
        self.ready.retain(|&p| p != pid);
        self.clear_current_if_matches(pid);
        self.table.remove(&pid);
    }

    pub fn remove_from_ready(&mut self, pid: u64) {
        self.ready.retain(|&p| p != pid);
    }

    /// Shared ready-queue popper: when `pinned_only` is true (used by AP cores),
    /// only processes explicitly pinned to `cpu_id` are selected, keeping general
    /// `cpu_affinity == None` tasks on BSP (`cpu_id == 0`).
    fn pop_next_ready_filtered(&mut self, cpu_id: usize, pinned_only: bool) -> Option<u64> {
        let mut attempts = self.ready.len();
        while attempts > 0 {
            attempts -= 1;
            let candidate = self.ready.pop_front()?;
            if candidate == 0 {
                continue;
            }
            let Some(p) = self.table.get(&candidate) else {
                continue;
            };
            if p.exited
                || p.reaped
                || (p.state != ProcessState::Ready && p.state != ProcessState::Exiting)
            {
                continue;
            }
            if let Some(running_cpu) = p.on_cpu {
                if running_cpu != cpu_id {
                    self.ready.push_back(candidate);
                    continue;
                }
            }
            let aff_ok = if pinned_only {
                p.cpu_affinity == Some(cpu_id)
            } else {
                p.cpu_affinity.map(|c| c == cpu_id).unwrap_or(true)
            };
            if !aff_ok {
                self.ready.push_back(candidate);
                continue;
            }
            self.ready.retain(|&x| x != candidate);
            return Some(candidate);
        }
        None
    }

    /// Pop the next runnable process explicitly pinned to `cpu_id`.
    pub(super) fn pop_next_pinned_ready(&mut self, cpu_id: usize) -> Option<u64> {
        self.pop_next_ready_filtered(cpu_id, true)
    }

    /// Returns true if `ready` contains at least one runnable process pinned to `cpu_id`.
    pub(super) fn has_ready_pinned(&self, cpu_id: usize) -> bool {
        self.ready.iter().any(|&pid| {
            self.table.get(&pid).map_or(false, |p| {
                !p.exited
                    && !p.reaped
                    && (p.state == ProcessState::Ready || p.state == ProcessState::Exiting)
                    && p.on_cpu.map(|c| c == cpu_id).unwrap_or(true)
                    && p.cpu_affinity == Some(cpu_id)
            })
        })
    }

    /// Pop the next process eligible to run on `cpu_id`, dropping stale
    /// non-runnable entries and stripping duplicate `pid` entries from `ready`.
    pub(super) fn pop_next_ready(&mut self, cpu_id: usize) -> Option<u64> {
        self.pop_next_ready_filtered(cpu_id, cpu_id >= 1)
    }

    pub fn is_exited(&self, pid: u64) -> bool {
        self.table.get(&pid).map(|p| p.exited || p.reaped || p.state == ProcessState::Exited || p.state == ProcessState::Terminated).unwrap_or(true)
    }
}

pub fn remove_process_from_ready(pid: u64) {
    let mut s = SCHEDULER.lock();
    s.remove_from_ready(pid);
    if let Some(p) = s.get_process_mut(pid) {
        p.state = ProcessState::Blocked;
    }
}

// ---------------------------------------------------------------------------
// Idle & quantum helpers
// ---------------------------------------------------------------------------

/// Idle process entry: park the CPU when nothing else can run.
extern "C" fn idle_process() {
    x86_64::instructions::interrupts::enable();
    loop {
        x86_64::instructions::hlt();
    }
}

/// Set up the idle process at fixed pid 0. Called once by `init_preemptive`.
/// The idle process owns a private stack and parks the CPU via `hlt` when
/// nothing else is runnable.
pub(super) fn alloc_idle() {
    // Arming the preemptive scheduler happens from the kernel's own address
    // space; remember it for `exit_current`.
    capture_shared_kernel_cr3();
    IDLE_STACK.call_once(|| alloc::vec![0u8; KERNEL_STACK_SIZE].into_boxed_slice());
    AP_IDLE_STACKS.call_once(|| {
        core::array::from_fn(|cpu_id| {
            if cpu_id >= 1 && crate::smp::is_cpu_online(cpu_id) {
                let mut stack = alloc::vec![0u8; KERNEL_STACK_SIZE].into_boxed_slice();
                if stack.len() >= 8 {
                    stack[0..8].copy_from_slice(&STACK_CANARY.to_ne_bytes());
                }
                Some(stack)
            } else {
                None
            }
        })
    });
    let kernel_cr3 = super::shared_kernel_cr3().unwrap_or(0);
    for cpu_id in 1..crate::gdt::MAX_CPUS {
        unsafe {
            (*ap_idle_ctx_mut_ptr(cpu_id)).cr3 = kernel_cr3;
        }
    }
    let stack_top =
        IDLE_STACK.get().unwrap().as_ptr() as u64 + KERNEL_STACK_SIZE as u64;
    let mut p = Process::new("idle");
    p.pid = 0;
    p.state = ProcessState::Ready;
    p.entry = Some(idle_process);
    p.ctx = RegisterContext {
        rbx: 0,
        rbp: 0,
        r12: 0,
        r13: 0,
        r14: 0,
        r15: 0,
        rsp: stack_top,
        rip: kernel_thread_stub as *const () as usize as u64,
        cr3: kernel_cr3, // idle runs in the shared kernel address space
        rflags: 0x2,
    };
    let mut s = SCHEDULER.lock();
    if !s.table.contains_key(&0) {
        s.table.insert(0, p);
    }
}

pub(super) fn idle_forever() -> ! {
    loop {
        x86_64::instructions::hlt();
    }
}

pub(super) fn arm_quantum() {
    crate::smp::this_cpu().ticks_left.store(QUANTUM_TICKS as u32, Ordering::Relaxed);
}

/// Total scheduler ticks (independent of the PIT's own TICK counter).
pub fn get_tick() -> u64 {
    SCHED_TICK.load(Ordering::Relaxed)
}

pub fn dump_process_stacks() {
    let s = SCHEDULER.lock();
    for (pid, p) in s.table.iter() {
        let top = p.kernel_stack.as_ptr() as u64 + p.kernel_stack.len() as u64;
        crate::serial_println!("[STACK-MAP] pid={} name='{}' base={:#x} top={:#x}", pid, p.name, p.kernel_stack.as_ptr() as u64, top);
    }
}

// ---------------------------------------------------------------------------
// Timer hook (preemption)
// ---------------------------------------------------------------------------

/// Called from the timer IRQ. When preemption is enabled and the current
/// process's quantum is exhausted, round-robins to the next ready process.
/// No-op otherwise (keeps existing behavior identical).
pub fn timer_tick() {
    let tick_num = SCHED_TICK.fetch_add(1, Ordering::Relaxed) + 1;
    let cpu = crate::smp::this_cpu();
    if !cpu.preemption_enabled.load(Ordering::Relaxed)
        || cpu.preempt_disable.load(Ordering::Acquire) > 0
    {
        return;
    }

    // Periodically prod online APs that have ready pinned peers waiting so a
    // non-yielding task on an AP is preempted at quantum boundaries.
    if (tick_num % (QUANTUM_TICKS as u64) == 0)
        && crate::smp::AP_SCHED_READY.load(Ordering::Acquire)
        && crate::smp::online_ap_count() > 0
    {
        let mut ap_resched_mask = 0u8;
        if let Some(s) = SCHEDULER.try_lock() {
            for ap_cpu in 1..crate::gdt::MAX_CPUS {
                if crate::smp::is_cpu_online(ap_cpu) && s.has_ready_pinned(ap_cpu) {
                    ap_resched_mask |= 1u8 << ap_cpu;
                }
            }
        }
        if ap_resched_mask != 0 {
            send_wake_reschedule_ipis(ap_resched_mask, crate::smp::current_cpu_id());
        }
    }

    let left = cpu.ticks_left.load(Ordering::Relaxed);
    let expired_quantum = if left > 1 {
        cpu.ticks_left.store(left - 1, Ordering::Relaxed);
        false
    } else {
        true
    };

    let current_tick = crate::interrupts::get_tick();
    let has_waking = current_tick >= EARLIEST_SLEEP_TICK.load(Ordering::Relaxed);

    if expired_quantum || has_waking {
        if let Some(s) = SCHEDULER.try_lock() {
            let cpu_id = crate::smp::current_cpu_id();
            let is_exiting = s
                .current_for_cpu(cpu_id)
                .and_then(|pid| s.table.get(&pid))
                .map(|p| p.state == ProcessState::Exiting)
                .unwrap_or(false);
            if is_exiting {
                return;
            }
            schedule_internal(s, None);
        } else {
            TICKS_SKIPPED.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Preempts the current task on an AP from `RESCHEDULE_IPI_VECTOR` when
/// `need_resched` was raised and the AP is running a non-exiting task.
pub fn ap_reschedule_from_ipi() {
    let cpu = crate::smp::this_cpu();
    if cpu.cpu_id == 0
        || !crate::smp::PER_CPU_BLOCKS[0]
            .preemption_enabled
            .load(Ordering::Relaxed)
        || cpu.preempt_disable.load(Ordering::Acquire) > 0
    {
        return;
    }
    if !cpu.need_resched.swap(false, Ordering::AcqRel) {
        return;
    }
    if let Some(s) = SCHEDULER.try_lock() {
        let Some(pid) = s.current_for_cpu(cpu.cpu_id) else {
            return;
        };
        let is_exiting = s
            .table
            .get(&pid)
            .map(|p| p.state == ProcessState::Exiting || p.exited || p.reaped)
            .unwrap_or(true);
        if is_exiting || !s.has_ready_pinned(cpu.cpu_id) {
            return;
        }
        schedule_internal(s, None);
    }
}

// ---------------------------------------------------------------------------
// Scheduling core & IOPB sync
// ---------------------------------------------------------------------------

/// Full preemptive round-robin switch. Requeues the current process, picks the
/// next ready one, saves the current kernel context and resumes the next.
pub fn schedule() {
    debug_assert_eq!(crate::sync::irq_locks_held(), 0, "Hiyerarsi ihlali: schedule() cagirilirken baska hicbir IrqMutex tutulamaz!");
    // Flush any remote TLB shootdown deferred by an IF=0 caller (e.g. #PF CoW).
    crate::smp::flush_deferred_tlb_shootdown();
    // Faz 0.6: Timer IRQ'sunda ertelenen ödünç capability iadelerini SCHEDULER kilidi öncesinde işle
    crate::cap::poll_pending_lend_expiries();
    let s = SCHEDULER.lock();
    schedule_internal(s, None);
}

/// Hızlı IPC Yolu: Kalan zaman dilimini doğrudan hedef alıcı thread'e devreder (Faz 4.6).
/// O(1) doğrudan hedef adayı (hint_next) geçirir, ready kuyruğu üzerinde O(n) tarama ve kaydırma yapmaz.
pub fn yield_to(target_pid: u64) {
    debug_assert_eq!(crate::sync::irq_locks_held(), 0, "schedule hiyerarşi ihlali: yield_to()");
    crate::smp::flush_deferred_tlb_shootdown();
    let s = SCHEDULER.lock();
    schedule_internal(s, Some(target_pid));
}

static CURRENT_IOPB_PORTS: [core::sync::atomic::AtomicU32; crate::gdt::MAX_CPUS] = [
    core::sync::atomic::AtomicU32::new(u32::MAX),
    core::sync::atomic::AtomicU32::new(u32::MAX),
    core::sync::atomic::AtomicU32::new(u32::MAX),
    core::sync::atomic::AtomicU32::new(u32::MAX),
    core::sync::atomic::AtomicU32::new(u32::MAX),
    core::sync::atomic::AtomicU32::new(u32::MAX),
    core::sync::atomic::AtomicU32::new(u32::MAX),
    core::sync::atomic::AtomicU32::new(u32::MAX),
];

pub fn sync_iopb_for_process_for_cpu(cpu_id: usize, ports: Option<(u16, u16)>) {
    if cpu_id >= crate::gdt::MAX_CPUS { return; }
    let encoded = match ports {
        Some((start, end)) => (start as u32) | ((end as u32) << 16),
        None => u32::MAX,
    };
    let prev = CURRENT_IOPB_PORTS[cpu_id].swap(encoded, Ordering::Relaxed);
    if prev != encoded {
        crate::gdt::reset_io_bitmap_for_cpu(cpu_id);
        if let Some((start, end)) = ports {
            crate::gdt::allow_port_range_for_cpu(cpu_id, start, end);
        }
    }
}

pub fn sync_iopb_for_process(ports: Option<(u16, u16)>) {
    sync_iopb_for_process_for_cpu(crate::smp::current_cpu_id(), ports);
}

#[inline]
fn send_wake_reschedule_ipis(wake_cpu_mask: u8, current_cpu_id: usize) {
    if wake_cpu_mask == 0 {
        return;
    }
    for target_cpu in 1..crate::gdt::MAX_CPUS {
        if target_cpu != current_cpu_id && (wake_cpu_mask & (1 << target_cpu)) != 0 {
            crate::smp::send_reschedule_ipi(target_cpu);
        }
    }
}

fn collect_waking_sleep_cpus(s: &Scheduler, current_tick: u64) -> u8 {
    let mut mask = 0u8;
    let mut curr = unsafe { *s.sleep_queue.head.get() };
    while let Some(pid) = curr {
        let Some(p) = s.table.get(&pid) else {
            break;
        };
        if let Some(BlockReason::Sleep(target)) = p.block_reason {
            if current_tick >= target {
                if let Some(c) = p.cpu_affinity {
                    if c >= 1 && c < crate::gdt::MAX_CPUS {
                        mask |= 1u8 << c;
                    }
                }
            }
        }
        curr = p.wait_next;
    }
    mask
}

/// Attempts to dispatch a runnable pinned process on AP `cpu_id` (>= 1).
/// Must be called with `IF=0`. Returns `false` (still `IF=0`) when no pinned
/// process is runnable; returns `true` (still `IF=0`, after switching out and
/// eventually resuming `AP_IDLE_CTXS[cpu_id]`) when a process ran.
fn ap_try_dispatch_locked_irqs_off(cpu_id: usize) -> bool {
    if cpu_id == 0 || cpu_id >= crate::gdt::MAX_CPUS {
        return false;
    }
    crate::smp::PER_CPU_BLOCKS[cpu_id]
        .need_resched
        .store(false, Ordering::Release);

    let mut s = SCHEDULER.lock();
    let Some(pid) = s.pop_next_pinned_ready(cpu_id) else {
        return false;
    };

    s.set_current_for_cpu(cpu_id, Some(pid));
    let (next_ctx_val, ports) = {
        let Some(p) = s.table.get_mut(&pid) else {
            s.set_current_for_cpu(cpu_id, None);
            return false;
        };
        if p.state != ProcessState::Exiting {
            p.state = ProcessState::Running;
        }
        p.on_cpu = Some(cpu_id);
        p.check_stack_canary();
        crate::gdt::set_tss_rsp0_for_cpu(cpu_id, p.kernel_stack_top());
        (p.ctx, p.allowed_ports)
    };

    sync_iopb_for_process_for_cpu(cpu_id, ports);
    arm_quantum();
    set_pending_finish_switch(cpu_id, None);
    let _ = crate::sync::IrqGuard::unlock_keep_irqs_disabled(s);

    switch_context(ap_idle_ctx_mut_ptr(cpu_id), &next_ctx_val);
    true
}

/// Main AP scheduler idle/dispatch loop running on `AP_IDLE_STACKS[cpu_id]`.
pub extern "C" fn ap_sched_loop(cpu_id: usize) -> ! {
    crate::smp::PER_CPU_BLOCKS[cpu_id]
        .preemption_enabled
        .store(true, Ordering::Release);
    if let Some(top) = ap_idle_stack_top(cpu_id) {
        crate::gdt::set_tss_rsp0_for_cpu(cpu_id, top);
    }
    x86_64::instructions::interrupts::enable();
    loop {
        x86_64::instructions::interrupts::disable();
        if !ap_try_dispatch_locked_irqs_off(cpu_id) {
            // Atomically re-enable interrupts and wait for next hardware IPI.
            unsafe {
                core::arch::asm!("sti", "hlt", options(nomem, nostack));
            }
        } else {
            finish_switch_for_cpu(cpu_id);
            if let Some(top) = ap_idle_stack_top(cpu_id) {
                crate::gdt::set_tss_rsp0_for_cpu(cpu_id, top);
            }
            x86_64::instructions::interrupts::enable();
        }
    }
}

/// Transitions an AP core permanently onto its dedicated `AP_IDLE_STACKS[cpu_id]`
/// and enters [`ap_sched_loop`].
pub fn enter_ap_sched_loop(cpu_id: usize, stack_top: u64) -> ! {
    let aligned_top = stack_top & !0xFu64;
    unsafe {
        core::arch::asm!(
            "cli",
            "mov rsp, {stack}",
            "sub rsp, 8",
            "mov rdi, {cpu}",
            "jmp {entry}",
            stack = in(reg) aligned_top,
            cpu = in(reg) cpu_id,
            entry = sym ap_sched_loop,
            options(noreturn)
        );
    }
}

fn schedule_internal(mut s: crate::sync::IrqGuard<'static, Scheduler>, hint_next: Option<u64>) {
    let cpu_id = crate::smp::current_cpu_id();

    // Faz 2.2: Uyanma zamanı gelmiş thread'leri uyandır
    let current_tick = crate::interrupts::get_tick();
    let wake_cpu_mask = if current_tick >= EARLIEST_SLEEP_TICK.load(Ordering::Relaxed) {
        let mask = collect_waking_sleep_cpus(&s, current_tick);
        poll_sleeping_processes_locked(&mut s, current_tick);
        mask
    } else {
        0
    };

    // Requeue current to the back and pick the next ready process.
    let (has_cur, next_ctx_val, prev_pid) = {
        let prev_pid = s.current_for_cpu(cpu_id);
        let has_cur = prev_pid.and_then(|p| s.table.get(&p)).is_some();
        if let Some(cur) = prev_pid {
            if let Some(p) = s.table.get_mut(&cur) {
                p.check_stack_canary();
                if (p.state == ProcessState::Running || p.state == ProcessState::Exiting) && !p.exited && !p.reaped {
                    if p.state == ProcessState::Running {
                        p.state = ProcessState::Ready;
                    }
                    if cur != 0 {
                        s.ready.push_back(cur);
                    }
                }
            }
        }

        // O(1) Doğrudan Hedef Adayı (Hızlı IPC yield_to yolu)
        let mut picked_hint = None;
        if let Some(target) = hint_next {
            if let Some(p) = s.table.get(&target) {
                if !p.exited && !p.reaped && (p.state == ProcessState::Ready || p.state == ProcessState::Running) {
                    let on_other_cpu = p.on_cpu.map(|c| c != cpu_id).unwrap_or(false);
                    let aff_ok = if cpu_id >= 1 {
                        p.cpu_affinity == Some(cpu_id)
                    } else {
                        p.cpu_affinity.map(|c| c == 0).unwrap_or(true)
                    };
                    if !on_other_cpu && aff_ok {
                        picked_hint = Some(target);
                    }
                }
            }
        }

        let next = if let Some(target) = picked_hint {
            s.ready.retain(|&x| x != target);
            Some(target)
        } else {
            s.pop_next_ready(cpu_id)
        };

        match next {
            Some(pid) => {
                s.ready.retain(|&x| x != pid);
                if prev_pid == Some(pid) {
                    if let Some(p) = s.table.get_mut(&pid) {
                        if p.state != ProcessState::Exiting {
                            p.state = ProcessState::Running;
                        }
                        p.on_cpu = Some(cpu_id);
                    }
                    arm_quantum();
                    drop(s);
                    send_wake_reschedule_ipis(wake_cpu_mask, cpu_id);
                    return;
                }
                s.set_current_for_cpu(cpu_id, Some(pid));
                let (next_ctx_val, ports) = {
                    let p = s.table.get_mut(&pid).unwrap();
                    if p.state != ProcessState::Exiting {
                        p.state = ProcessState::Running;
                    }
                    p.on_cpu = Some(cpu_id);
                    p.check_stack_canary();
                    crate::gdt::set_tss_rsp0_for_cpu(cpu_id, p.kernel_stack_top());
                    (p.ctx, p.allowed_ports)
                };
                sync_iopb_for_process_for_cpu(cpu_id, ports);
                arm_quantum();
                (has_cur, next_ctx_val, prev_pid)
            }
            None => {
                if cpu_id >= 1 {
                    // AP cores NEVER share BSP's pid 0 idle stack/context; return to AP_IDLE_CTXS[cpu_id].
                    s.set_current_for_cpu(cpu_id, None);
                    sync_iopb_for_process_for_cpu(cpu_id, None);
                    if let Some(top) = ap_idle_stack_top(cpu_id) {
                        crate::gdt::set_tss_rsp0_for_cpu(cpu_id, top);
                    }
                    arm_quantum();
                    let idle_ctx_val = unsafe { *ap_idle_ctx_ptr(cpu_id) };
                    (has_cur, idle_ctx_val, prev_pid)
                } else {
                    // Nothing runnable on BSP: idle via BSP's pid 0.
                    if prev_pid == Some(0) {
                        if let Some(idle_proc) = s.table.get_mut(&0) {
                            idle_proc.state = ProcessState::Running;
                            idle_proc.on_cpu = Some(0);
                        }
                        arm_quantum();
                        drop(s);
                        send_wake_reschedule_ipis(wake_cpu_mask, cpu_id);
                        return;
                    }
                    s.set_current_for_cpu(0, Some(0));
                    let idle_ctx_val = if let Some(idle_proc) = s.table.get_mut(&0) {
                        idle_proc.state = ProcessState::Running;
                        idle_proc.on_cpu = Some(0);
                        idle_proc.check_stack_canary();
                        crate::gdt::set_tss_rsp0_for_cpu(0, idle_proc.kernel_stack_top());
                        idle_proc.ctx
                    } else {
                        drop(s);
                        loop {
                            x86_64::instructions::hlt();
                        }
                    };
                    arm_quantum();
                    (has_cur, idle_ctx_val, prev_pid)
                }
            }
        }
    };

    if has_cur {
        set_pending_finish_switch(cpu_id, prev_pid);
    } else {
        set_pending_finish_switch(cpu_id, None);
    }
    let should_enable_irqs = crate::sync::IrqGuard::unlock_keep_irqs_disabled(s);
    send_wake_reschedule_ipis(wake_cpu_mask, cpu_id);

    if has_cur {
        switch_context(saved_switch_ctx_mut_ptr(cpu_id), &next_ctx_val);
    } else {
        switch_context_null_save(&next_ctx_val);
    }

    finish_switch_for_cpu(cpu_id);

    if should_enable_irqs {
        x86_64::instructions::interrupts::enable();
    }
}

// ---------------------------------------------------------------------------
// Kernel-level context switch
// ---------------------------------------------------------------------------

/// Switch between two saved kernel contexts.
///
/// Saves current callee-saved registers + kernel RSP/RIP into `*current`,
/// then loads `*next` and resumes there. Called as a normal C-ABI function
/// (SysV: arg0 `current` in RDI, arg1 `next` in RSI).
///
/// Returns `()` (NOT `!`) on purpose. The saved `rip` is the return address of
/// the `call` site; when the switched-away context is later resumed (the
/// cooperative executor via `exit_current`'s `jump_to_initial`, or a preempted
/// process via `schedule`) control returns *through that same `call`* and
/// executes the caller's continuation. If this were `-> !` the compiler would
/// treat the bytes after every `call` as unreachable and pad them with `int3`
/// filler, so resume would land on a breakpoint and fall through into the next
/// function (observed: 6 breakpoints then a page fault at the next symbol).
#[unsafe(naked)]
extern "C" fn switch_context(current: *mut RegisterContext, next: *const RegisterContext) {
    naked_asm!(
        // Save callee-saved registers into *current (rdi).
        "mov [rdi + 0],  rbx",
        "mov [rdi + 8],  rbp",
        "mov [rdi + 16], r12",
        "mov [rdi + 24], r13",
        "mov [rdi + 32], r14",
        "mov [rdi + 40], r15",
        // Save RFLAGS (offset 72) without affecting stack pointer
        "pushfq",
        "pop rax",
        "mov [rdi + 72], rax",
        // rsp points at the return address pushed by `call switch_context`.
        "mov rax, [rsp]",
        "lea rbx, [rsp + 8]",
        "mov [rdi + 48], rbx", // ctx.rsp
        "mov [rdi + 56], rax", // ctx.rip (instruction after the call)
        "mov rax, cr3",
        "mov [rdi + 64], rax", // ctx.cr3
        // Restore registers from *next (rsi).
        "mov rbx, [rsi + 0]",
        "mov rbp, [rsi + 8]",
        "mov r12, [rsi + 16]",
        "mov r13, [rsi + 24]",
        "mov r14, [rsi + 32]",
        "mov r15, [rsi + 40]",
        "mov rdx, [rsi + 48]", // pre-load next RSP
        "mov rcx, [rsi + 56]", // pre-load next RIP
        "mov r8,  [rsi + 72]", // pre-load next RFLAGS
        // Load the next process's address space (CR3), falling back to SHARED_KERNEL_CR3_RAW
        // when ctx.cr3 is 0 so kernel threads/idle never inherit an outgoing user CR3.
        "mov rax, [rsi + 64]",
        "test rax, rax",
        "jnz 1f",
        "mov rax, [rip + {kcr3}]",
        "test rax, rax",
        "jz 2f",
        "1:",
        "mov cr3, rax",
        "2:",
        "mov rsp, rdx",        // switch to next stack BEFORE restoring RFLAGS/IF
        "push r8",
        "popfq",
        "jmp rcx", // resume next process
        kcr3 = sym super::SHARED_KERNEL_CR3_RAW,
    )
}

/// Variant of the switcher used when there is no previous context to save
/// into (very first preemption). Still restores `*next`.
///
/// Same `()` return type rationale as [`switch_context`]: the saved `rip`
/// points at this function's `call` site, and on a later resume the code
/// continues through that `call` into the caller's epilogue. A `-> !` type
/// would fill the resume target with `int3` filler.
#[unsafe(naked)]
extern "C" fn switch_context_null_save(next: *const RegisterContext) {
    naked_asm!(
        "mov rbx, [rdi + 0]",
        "mov rbp, [rdi + 8]",
        "mov r12, [rdi + 16]",
        "mov r13, [rdi + 24]",
        "mov r14, [rdi + 32]",
        "mov r15, [rdi + 40]",
        "mov rdx, [rdi + 48]", // pre-load next RSP
        "mov rcx, [rdi + 56]", // pre-load next RIP
        "mov r8,  [rdi + 72]", // pre-load next RFLAGS
        "mov rax, [rdi + 64]", // pre-load next CR3
        "test rax, rax",
        "jnz 1f",
        "mov rax, [rip + {kcr3}]",
        "test rax, rax",
        "jz 2f",
        "1:",
        "mov cr3, rax",
        "2:",
        "mov rsp, rdx",
        "push r8",
        "popfq",
        "jmp rcx",
        kcr3 = sym super::SHARED_KERNEL_CR3_RAW,
    )
}

/// Jump to a brand-new process's initial context without saving the current
/// one (used when the caller's frame is being abandoned). Loads from `*next`
/// (RDI) and never returns.
#[unsafe(naked)]
pub(super) extern "C" fn jump_to_initial(next: *const RegisterContext) -> ! {
    naked_asm!(
        "mov rbx, [rdi + 0]",
        "mov rbp, [rdi + 8]",
        "mov r12, [rdi + 16]",
        "mov r13, [rdi + 24]",
        "mov r14, [rdi + 32]",
        "mov r15, [rdi + 40]",
        "mov rdx, [rdi + 48]",
        "mov rcx, [rdi + 56]",
        "mov r8,  [rdi + 72]",
        "mov rax, [rdi + 64]",
        "test rax, rax",
        "jnz 1f",
        "mov rax, [rip + {kcr3}]",
        "test rax, rax",
        "jz 2f",
        "1:",
        "mov cr3, rax",
        "2:",
        "mov rsp, rdx",
        "push r8",
        "popfq",
        "jmp rcx",
        kcr3 = sym super::SHARED_KERNEL_CR3_RAW,
    )
}
