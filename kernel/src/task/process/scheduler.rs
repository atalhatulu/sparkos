//! Preemptive round-robin scheduler, SMP affinity, IOPB sync, and context switch assembly.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use core::arch::naked_asm;
use core::sync::atomic::{AtomicU64, Ordering};

use super::lifecycle::kernel_thread_stub;
use super::wait_queue::{poll_sleeping_processes_locked, WaitQueue, EARLIEST_SLEEP_TICK};
use super::{
    capture_shared_kernel_cr3, Process, ProcessState, RegisterContext, KERNEL_STACK_SIZE,
    QUANTUM_TICKS, SCHEDULER,
};

/// Total scheduler timer ticks (preemptive clock).
static SCHED_TICK: AtomicU64 = AtomicU64::new(0);
/// Faz 0.6: Timer IRQ'sunda SCHEDULER meşgul olduğu için atlanan tick sayısı.
pub static TICKS_SKIPPED: AtomicU64 = AtomicU64::new(0);

/// Reference to the dynamically-allocated idle kernel-stack array. Kept so the
/// idle process's `ctx.rsp` stays valid for the kernel's lifetime.
static IDLE_STACK: spin::Once<Box<[u8]>> = spin::Once::new();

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
        cr3: 0, // idle runs in the shared kernel address space
        rflags: 0x202,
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
    SCHED_TICK.fetch_add(1, Ordering::Relaxed);
    let cpu = crate::smp::this_cpu();
    if !cpu.preemption_enabled.load(Ordering::Relaxed) {
        return;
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

// ---------------------------------------------------------------------------
// Scheduling core & IOPB sync
// ---------------------------------------------------------------------------

/// Full preemptive round-robin switch. Requeues the current process, picks the
/// next ready one, saves the current kernel context and resumes the next.
pub fn schedule() {
    debug_assert_eq!(crate::sync::irq_locks_held(), 0, "Hiyerarsi ihlali: schedule() cagirilirken baska hicbir IrqMutex tutulamaz!");
    // Faz 0.6: Timer IRQ'sunda ertelenen ödünç capability iadelerini SCHEDULER kilidi öncesinde işle
    crate::cap::poll_pending_lend_expiries();
    let s = SCHEDULER.lock();
    schedule_internal(s, None);
}

/// Hızlı IPC Yolu: Kalan zaman dilimini doğrudan hedef alıcı thread'e devreder (Faz 4.6).
/// O(1) doğrudan hedef adayı (hint_next) geçirir, ready kuyruğu üzerinde O(n) tarama ve kaydırma yapmaz.
pub fn yield_to(target_pid: u64) {
    debug_assert_eq!(crate::sync::irq_locks_held(), 0, "schedule hiyerarşi ihlali: yield_to()");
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

fn schedule_internal(mut s: crate::sync::IrqGuard<'static, Scheduler>, hint_next: Option<u64>) {
    let cpu_id = crate::smp::current_cpu_id();

    // Faz 2.2: Uyanma zamanı gelmiş thread'leri uyandır
    poll_sleeping_processes_locked(&mut s, crate::interrupts::get_tick());

    // Requeue current to the back and pick the next ready process.
    let (cur_ctx, next_ctx, prev_pid) = {
        let prev_pid = s.current_for_cpu(cpu_id);
        // Raw pointer to the old current process's saved context (stable in
        // the static table); null if there was no current process yet.
        let cur_raw = match prev_pid {
            Some(p) => s.table.get(&p).map(|p| {
                (&p.ctx as *const RegisterContext) as *mut RegisterContext
            }),
            None => None,
        };
        if let Some(cur) = prev_pid {
            if let Some(p) = s.table.get_mut(&cur) {
                p.check_stack_canary();
                if (p.state == ProcessState::Running || p.state == ProcessState::Exiting) && !p.exited && !p.reaped {
                    if p.state == ProcessState::Running {
                        p.state = ProcessState::Ready;
                    }
                    s.ready.push_back(cur);
                }
            }
        }

        // O(1) Doğrudan Hedef Adayı (Hızlı IPC yield_to yolu)
        let mut picked_hint = None;
        if let Some(target) = hint_next {
            if let Some(p) = s.table.get(&target) {
                if !p.exited && !p.reaped && (p.state == ProcessState::Ready || p.state == ProcessState::Running) {
                    let on_other_cpu = p.on_cpu.map(|c| c != cpu_id).unwrap_or(false);
                    let aff_mismatch = p.cpu_affinity.map(|c| c != cpu_id).unwrap_or(false);
                    if !on_other_cpu && !aff_mismatch {
                        picked_hint = Some(target);
                    }
                }
            }
        }

        let next = if let Some(target) = picked_hint {
            Some(target)
        } else {
            let mut attempts = s.ready.len();
            loop {
                if attempts == 0 {
                    break None;
                }
                attempts -= 1;
                match s.ready.pop_front() {
                    Some(candidate) => {
                        if let Some(p) = s.table.get(&candidate) {
                            if !p.exited && !p.reaped && p.state != ProcessState::Terminated && p.state != ProcessState::Exited {
                                // SMP Güvenliği: Eğer süreç başka bir çekirdekte hâlâ çalışıyorsa alma!
                                if let Some(running_cpu) = p.on_cpu {
                                    if running_cpu != cpu_id {
                                        s.ready.push_back(candidate);
                                        continue;
                                    }
                                }
                                // Faz 34: CPU Affinity kontrolü
                                if let Some(aff_cpu) = p.cpu_affinity {
                                    if aff_cpu != cpu_id {
                                        // Başka bir CPU'ya sabitlenmiş; hazır kuyruğunun arkasına bırakıp sonrakine bak
                                        s.ready.push_back(candidate);
                                        continue;
                                    }
                                }
                                break Some(candidate);
                            }
                        }
                    }
                    None => {
                        break None;
                    }
                }
            }
        };

        match next {
            Some(pid) => {
                if prev_pid == Some(pid) {
                    if let Some(p) = s.table.get_mut(&pid) {
                        if p.state != ProcessState::Exiting {
                            p.state = ProcessState::Running;
                        }
                        p.on_cpu = Some(cpu_id);
                    }
                    arm_quantum();
                    drop(s);
                    return;
                }
                s.set_current_for_cpu(cpu_id, Some(pid));
                if let Some(p) = s.table.get_mut(&pid) {
                    if p.state != ProcessState::Exiting {
                        p.state = ProcessState::Running;
                    }
                    p.on_cpu = Some(cpu_id);
                    p.check_stack_canary();
                    crate::gdt::set_tss_rsp0_for_cpu(cpu_id, p.kernel_stack_top());
                }
                let ports = s.table.get(&pid).and_then(|p| p.allowed_ports);
                sync_iopb_for_process_for_cpu(cpu_id, ports);
                arm_quantum();
                let next_raw = s.table.get(&pid).map(|p| &p.ctx as *const RegisterContext).unwrap_or(core::ptr::null());
                (cur_raw.unwrap_or(core::ptr::null_mut()), next_raw, prev_pid)
            }
            None => {
                // Nothing runnable: CPU idles via the idle process (pid 0).
                if prev_pid == Some(0) {
                    arm_quantum();
                    drop(s);
                    return;
                }
                s.set_current_for_cpu(cpu_id, Some(0));
                let idle_ctx = if let Some(idle_proc) = s.table.get_mut(&0) {
                    idle_proc.state = ProcessState::Running;
                    idle_proc.on_cpu = Some(cpu_id);
                    idle_proc.check_stack_canary();
                    crate::gdt::set_tss_rsp0_for_cpu(cpu_id, idle_proc.kernel_stack_top());
                    &idle_proc.ctx as *const RegisterContext
                } else {
                    drop(s);
                    loop {
                        x86_64::instructions::hlt();
                    }
                };
                arm_quantum();
                (cur_raw.unwrap_or(core::ptr::null_mut()), idle_ctx, prev_pid)
            }
        }
    };

    let should_enable_irqs = crate::sync::IrqGuard::unlock_keep_irqs_disabled(s);

    if cur_ctx.is_null() {
        switch_context_null_save(next_ctx);
    } else {
        switch_context(cur_ctx, next_ctx);
    }

    // finish_switch: Bağlam değişimi tamamlandıktan sonra, bu CPU'ya geçen yeni iş parçacığı
    // önceki sürecin (prev_pid) artık eski CPU'da çalışmadığını teyit edip on_cpu'sunu temizler.
    if let Some(prev) = prev_pid {
        let mut s = SCHEDULER.lock();
        let curr = s.current_for_cpu(cpu_id);
        if let Some(p) = s.table.get_mut(&prev) {
            // Eğer önceki süreç hâlâ bu CPU üzerinde işaretliyse ve mevcut çalışan kendisi değilse serbest bırak
            if p.on_cpu == Some(cpu_id) && curr != Some(prev) {
                p.on_cpu = None;
            }
        }
    }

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
        // Load the next process's address space (CR3) if set (nonzero).
        "mov rax, [rsi + 64]",
        "test rax, rax",
        "jz 1f",
        "mov cr3, rax",
        "1:",
        "mov rsp, rdx",        // switch to next stack BEFORE restoring RFLAGS/IF
        "push r8",
        "popfq",
        "jmp rcx", // resume next process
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
        "jz 1f",
        "mov cr3, rax",
        "1:",
        "mov rsp, rdx",
        "push r8",
        "popfq",
        "jmp rcx",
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
        "jz 1f",
        "mov cr3, rax",
        "1:",
        "mov rsp, rdx",
        "push r8",
        "popfq",
        "jmp rcx",
    )
}
