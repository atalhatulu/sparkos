//! Process creation, ELF exec, Ring-3 transitions, waitpid, and process exit cleanup.

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use super::scheduler::{
    ap_idle_ctx_ptr, ap_idle_stack_top, arm_quantum, idle_forever, jump_to_initial,
    remove_process_from_ready, schedule, set_pending_exit_finish, set_pending_finish_switch,
    sync_iopb_for_process_for_cpu,
};
use super::wait_queue::BlockReason;
use super::{
    Process, ProcessState, RegisterContext, Scheduler, NEXT_PID, SCHEDULER, SHARED_KERNEL_CR3,
};

pub const MAX_PROCESSES: usize = 64;

pub(super) fn alloc_pid() -> u64 {
    NEXT_PID.fetch_add(1, Ordering::Relaxed)
}

fn insert_process_locked(s: &mut Scheduler, name: &str) -> Result<u64, &'static str> {
    if s.ready.capacity() < s.table.len().saturating_add(MAX_PROCESSES) {
        s.ready.reserve(MAX_PROCESSES);
    }
    if s.table.len() >= MAX_PROCESSES {
        let reaped_pids: Vec<u64> = s
            .table
            .iter()
            .filter(|(_, p)| {
                matches!(
                    p.state,
                    ProcessState::Terminated
                        | ProcessState::Exited
                        | ProcessState::Crashed
                        | ProcessState::Reaped
                ) && p.reaped
                    && p.on_cpu.is_none()
            })
            .map(|(&pid, _)| pid)
            .collect();
        for r_pid in reaped_pids {
            s.table.remove(&r_pid);
        }
    }
    if s.table.len() >= MAX_PROCESSES {
        return Err("Max processes reached");
    }
    let pid = alloc_pid();
    let mut p = Process::new(name);
    p.pid = pid;
    p.parent_pid = s.current();
    s.table.insert(pid, p);
    Ok(pid)
}

pub(super) fn insert_process(name: &str) -> u64 {
    let mut s = SCHEDULER.lock();
    insert_process_locked(&mut s, name).expect("insert_process: max processes reached")
}

/// Roll back a not-yet-published GUI process when surface/window creation fails.
pub struct PendingProcess {
    pid: Option<u64>,
}

impl PendingProcess {
    pub fn new(pid: u64) -> Self {
        remove_process_from_ready(pid);
        Self { pid: Some(pid) }
    }

    pub fn commit(mut self) {
        if let Some(pid) = self.pid.take() {
            let mut s = SCHEDULER.lock();
            if let Some(p) = s.table.get_mut(&pid) {
                p.state = ProcessState::Ready;
                s.ready.push_back(pid);
            }
        }
    }
}

impl Drop for PendingProcess {
    fn drop(&mut self) {
        let Some(pid) = self.pid else { return; };
        #[cfg(feature = "legacy-desktop")]
        crate::surface::cleanup_surfaces_for_pid(pid);
        let _ = release_process_address_space(pid);
        crate::fd::cleanup_process_fds(pid);
        let mut sched = SCHEDULER.lock();
        sched.ready.retain(|&x| x != pid);
        if let Some(p) = sched.get_process_mut(pid) {
            p.state = ProcessState::Terminated;
            crate::cap::destroy_process_cspace(&mut p.cap_table);
        }
        sched.purge_pid(pid);
        crate::task::PROCESS_LIST.lock().remove(&pid);
    }
}

/// Trampoline run when a kernel thread first gets the CPU. Runs the current
/// process's entry function, then terminates the process.
pub(super) fn kernel_thread_stub() -> ! {
    let cpu_id = crate::smp::current_cpu_id();
    super::scheduler::finish_switch_for_cpu(cpu_id);
    let entry = {
        let mut s = SCHEDULER.lock();
        match s.current_for_cpu(cpu_id).and_then(|pid| s.table.get_mut(&pid)) {
            Some(p) => p.entry.take(),
            None => None,
        }
    };
    if let Some(e) = entry {
        x86_64::instructions::interrupts::enable();
        e();
    }
    exit_current();
}

/// Trampoline for entering a user process: goes to Ring 3; control returns to
/// the kernel through syscall/interrupt traps.
pub(super) fn user_process_stub() -> ! {
    let cpu_id = crate::smp::current_cpu_id();
    super::scheduler::finish_switch_for_cpu(cpu_id);
    x86_64::instructions::interrupts::enable();
    crate::serial_println!("[USER_STUB] trampoline entered!");
    enter_user_current();
}

#[inline]
fn resolve_target_cpu(cpu_id: usize) -> usize {
    if cpu_id < crate::gdt::MAX_CPUS && (cpu_id == 0 || crate::smp::is_cpu_online(cpu_id)) {
        cpu_id
    } else {
        0
    }
}

fn notify_pinned_cpu_if_remote(cpu_affinity: Option<usize>) {
    if let Some(target_cpu) = cpu_affinity {
        if target_cpu >= 1
            && target_cpu != crate::smp::current_cpu_id()
            && crate::smp::AP_SCHED_READY.load(Ordering::Acquire)
        {
            crate::smp::send_reschedule_ipi(target_cpu);
        }
    }
}

fn spawn_kernel_process_inner(
    name: &str,
    entry: extern "C" fn(),
    cpu_affinity: Option<usize>,
) -> u64 {
    let pid = {
        let mut s = SCHEDULER.lock();
        let pid = insert_process_locked(&mut s, name)
            .expect("spawn_kernel_process_inner: max processes reached");
        let cur = s.current();
        let p = s.table.get_mut(&pid).unwrap();
        p.parent_pid = cur;
        p.entry = Some(entry);
        p.cpu_affinity = cpu_affinity;
        p.state = ProcessState::Ready;
        let kstack_top = (p.kernel_stack.as_ptr() as u64 + p.kernel_stack.len() as u64) & !0xFu64;
        p.ctx = RegisterContext {
            rbx: 0,
            rbp: 0,
            r12: 0,
            r13: 0,
            r14: 0,
            r15: 0,
            rsp: kstack_top - 8,
            rip: kernel_thread_stub as *const () as usize as u64,
            cr3: super::shared_kernel_cr3().unwrap_or(0), // kernel threads run in the shared kernel address space
            rflags: 0x2,
        };
        s.ready.push_back(pid);
        pid
    };
    crate::task::PROCESS_LIST.lock().insert(pid, name.to_string());
    notify_pinned_cpu_if_remote(cpu_affinity);
    pid
}

/// Create a kernel thread. `entry` runs on a private kernel stack once the
/// process is scheduled; call [`exit_current`] to terminate it (or loop).
pub fn create_kernel_process(name: &str, entry: extern "C" fn()) -> u64 {
    spawn_kernel_process_inner(name, entry, None)
}

/// Atomically creates a kernel thread pinned to `cpu_id` before releasing `SCHEDULER`,
/// ensuring BSP never steals it before affinity is set, and wakes remote AP if ready.
pub fn create_kernel_process_pinned(name: &str, entry: extern "C" fn(), cpu_id: usize) -> u64 {
    let target_cpu = resolve_target_cpu(cpu_id);
    spawn_kernel_process_inner(name, entry, Some(target_cpu))
}

/// Register a Ring-3 user process with the given entry/stack/segment context
/// and (optionally) a dedicated CR3 address space. Enqueued ready; the
/// scheduler `iretq`'s it into Ring 3 on first run.
#[allow(clippy::too_many_arguments)]
pub fn create_user_process(
    name: &str,
    user_rip: u64,
    user_rsp: u64,
    user_cr3: u64,
    user_cs: u16,
    user_ss: u16,
) -> u64 {
    create_user_process_with_caps(
        name,
        user_rip,
        user_rsp,
        user_cr3,
        user_cs,
        user_ss,
        Vec::new(),
    )
}

#[allow(clippy::too_many_arguments)]
fn try_create_user_process_with_caps_inner(
    name: &str,
    user_rip: u64,
    user_rsp: u64,
    user_cr3: u64,
    user_cs: u16,
    user_ss: u16,
    extra_caps: Vec<(u32, crate::cap::CapHandle)>,
    cpu_affinity: Option<usize>,
) -> Result<u64, &'static str> {
    let pid = {
        let mut s = SCHEDULER.lock();
        let pid = match insert_process_locked(&mut s, name) {
            Ok(pid) => pid,
            Err(e) => {
                drop(s);
                for (_, cap) in extra_caps {
                    let _ = crate::cap::close(cap);
                }
                return Err(e);
            }
        };
        let p = s.table.get_mut(&pid).unwrap();
        p.is_user = true;
        p.cpu_affinity = cpu_affinity;
        p.state = ProcessState::Ready;
        p.user_rip = user_rip;
        p.user_rsp = user_rsp;
        p.user_cr3 = user_cr3;
        p.user_cs = user_cs;
        p.user_ss = user_ss;
        // Asama 2 (B1): user process doğduğu anda stdio (0/1/2) + process-exec seed'le.
        if crate::syscall_cap::seed_new_process(&mut p.cap_table).is_err() {
            crate::cap::destroy_process_cspace(&mut p.cap_table);
            s.purge_pid(pid);
            drop(s);
            for (_, cap) in extra_caps {
                let _ = crate::cap::close(cap);
            }
            return Err("Failed to seed process capabilities");
        }
        // Aşama 5.2: servise özel provision'lu capability'ler (seed'den sonra,
        // SERVICE_DEVICE_FD fd'sinde). Ep_id slot'ları bunlarla çakışamaz.
        p.cap_table.extend(extra_caps);
        let kstack_top = (p.kernel_stack.as_ptr() as u64 + p.kernel_stack.len() as u64) & !0xFu64;
        p.ctx = RegisterContext {
            rbx: 0,
            rbp: 0,
            r12: 0,
            r13: 0,
            r14: 0,
            r15: 0,
            rsp: kstack_top - 8,
            rip: user_process_stub as *const () as usize as u64,
            cr3: super::shared_kernel_cr3().unwrap_or(0), // kernel CR3 during trampoline; enter_user_current loads user_cr3 right before iretq
            rflags: 0x2,
        };
        s.ready.push_back(pid);
        pid
    };
    crate::task::PROCESS_LIST.lock().insert(pid, name.to_string());
    crate::ktrace::log_trace(crate::klog::LogLevel::Info, format_args!("PROC_SPAWN pid={} name={}", pid, name));
    notify_pinned_cpu_if_remote(cpu_affinity);
    Ok(pid)
}

#[allow(clippy::too_many_arguments)]
fn create_user_process_with_caps_inner(
    name: &str,
    user_rip: u64,
    user_rsp: u64,
    user_cr3: u64,
    user_cs: u16,
    user_ss: u16,
    extra_caps: Vec<(u32, crate::cap::CapHandle)>,
    cpu_affinity: Option<usize>,
) -> u64 {
    try_create_user_process_with_caps_inner(
        name,
        user_rip,
        user_rsp,
        user_cr3,
        user_cs,
        user_ss,
        extra_caps,
        cpu_affinity,
    )
    .expect("create_user_process_with_caps_inner: seed_new_process failed")
}

/// `create_user_process`'in servis-varyantı: seed'den SONRA ek capability'ler
/// (ör. Device MANAGE handle) cap_table'a eklenir. Aşama 5.2: Ring-3 servis
/// kendi cihaz yetkisini (SYS_IPC_BIND_IRQ device_fd) kendi fd'sinden görür.
#[allow(clippy::too_many_arguments)]
pub fn create_user_process_with_caps(
    name: &str,
    user_rip: u64,
    user_rsp: u64,
    user_cr3: u64,
    user_cs: u16,
    user_ss: u16,
    extra_caps: Vec<(u32, crate::cap::CapHandle)>,
) -> u64 {
    create_user_process_with_caps_inner(
        name,
        user_rip,
        user_rsp,
        user_cr3,
        user_cs,
        user_ss,
        extra_caps,
        None,
    )
}

// ---------------------------------------------------------------------------
// User-mode transitions (Ring 3)
// ---------------------------------------------------------------------------

/// Restore a user process's saved Ring-3 context and `iretq` into it.
/// Points TSS RSP0 at this process's private kernel stack and records the
/// kernel continuation so the int-0x80 / sys_exit path can return here.
/// Does not return on its own stack (control goes to Ring 3).
fn enter_user_current() -> ! {
    let cpu_id = crate::smp::current_cpu_id();
    let (pid, user_rip, user_rsp, user_cr3, user_cs, user_ss, allowed_ports, kstack_top) = {
        let mut s = SCHEDULER.lock();
        let pid = match s.current_for_cpu(cpu_id) {
            Some(p) => p,
            None => idle_forever(),
        };
        let p = match s.table.get_mut(&pid) {
            Some(p) => p,
            None => idle_forever(),
        };
        let krsp = p.kernel_stack.as_ptr() as u64 + p.kernel_stack.len() as u64;
        // Kernel continuation: if the user process traps/exits, the kernel
        // returns to user_resume_trap (parked path for now).
        p.kernel_rsp = krsp;
        p.kernel_rip = user_resume_trap as *const () as usize as u64;
        (
            pid,
            p.user_rip,
            p.user_rsp,
            p.user_cr3,
            p.user_cs,
            p.user_ss,
            p.allowed_ports,
            krsp,
        )
    };

    crate::serial_println!(
        "[USER-ENTER] pid={} cr3=0x{:x} rip=0x{:x} rsp=0x{:x} cs=0x{:x} ss=0x{:x}",
        pid, user_cr3, user_rip, user_rsp, user_cs, user_ss
    );

    // TSS IOPB izinlerini senkronize et
    sync_iopb_for_process_for_cpu(cpu_id, allowed_ports);

    // Point RSP0 at this process's private kernel stack.
    crate::gdt::set_tss_rsp0_for_cpu(cpu_id, kstack_top);

    // Optional per-process address space switch.
    if user_cr3 != 0 {
        unsafe {
            x86_64::registers::control::Cr3::write(
                x86_64::structures::paging::PhysFrame::containing_address(
                    x86_64::PhysAddr::new(user_cr3),
                ),
                x86_64::registers::control::Cr3Flags::empty(),
            );
        }
    }

    // Build a synthetic Ring-3 frame and iretq.
    unsafe {
        core::arch::asm!(
            "mov rsp, {kstack}",
            "push {ss}",
            "push {rspu}",
            "push 0x202", // Reserved bit 1 and IF; no inherited kernel status flags.
            "push {cs}",
            "push {ripu}",
            "iretq",
            kstack = in(reg) kstack_top,
            ss = in(reg) user_ss as u64,
            rspu = in(reg) user_rsp,
            cs = in(reg) user_cs as u64,
            ripu = in(reg) user_rip,
            options(noreturn)
        );
    }
}

/// Fallback kernel continuation for a user process that trapped/exited.
/// Parked at idle because, in the single-address-space model, the process is
/// preempted/has exited.
fn user_resume_trap() -> ! {
    idle_forever()
}

// ---------------------------------------------------------------------------
// Process teardown, exit & waitpid
// ---------------------------------------------------------------------------

/// Release private page tables only after switching out of the process.
/// The PCB stays present while surface quotas are returned.
pub fn release_process_address_space(pid: u64) -> bool {
    #[cfg(feature = "legacy-desktop")]
    if crate::surface::SURFACE_REGISTRY.read().iter().any(|s| s.owner_pid == pid) {
        return false; // A failed surface unmap must retain its owner page tables.
    }
    let cr3 = SCHEDULER.lock().get_process(pid).map(|p| p.user_cr3).unwrap_or(0);
    if cr3 == 0 { return true; }
    let (cur_cr3_frame, _) = x86_64::registers::control::Cr3::read();
    if cur_cr3_frame.start_address().as_u64() == cr3 {
        if let Some(kcr3) = SHARED_KERNEL_CR3.get().copied() {
            unsafe {
                x86_64::registers::control::Cr3::write(
                    x86_64::structures::paging::PhysFrame::containing_address(
                        x86_64::PhysAddr::new(kcr3),
                    ),
                    x86_64::registers::control::Cr3Flags::empty(),
                );
            }
        }
    }
    if let Err(e) = crate::memory::destroy_user_address_space(cr3) {
        crate::serial_println!("[MEMORY] PID {} address-space cleanup deferred: {}", pid, e);
        return false;
    }
    if let Some(p) = SCHEDULER.lock().get_process_mut(pid) {
        p.user_cr3 = 0;
        p.ctx.cr3 = 0;
    }
    true
}

/// Release all per-process kernel/user resources (`surface`, `wm`, `input`,
/// `user_cr3`, `ipc`, `fd`, `cap_table`) outside the `SCHEDULER` lock.
pub(super) fn cleanup_process_resources(pid: u64) {
    #[cfg(feature = "legacy-desktop")]
    {
        // TODO(Faz5): Desktop kaynakları Ring 3 IPC ile temizlenecek.
        crate::surface::cleanup_surfaces_for_pid(pid);
        crate::wm::cleanup_windows_for_pid(pid);
        crate::input::cleanup_input_for_pid(pid);
    }
    crate::mem_object::cleanup_for_pid(pid);
    release_process_address_space(pid);
    crate::ipc::hangup_channel_for_pid(pid as u32);
    crate::fd::cleanup_process_fds(pid);
    let mut caps = {
        let mut s = SCHEDULER.lock();
        s.table
            .get_mut(&pid)
            .map(|p| core::mem::take(&mut p.cap_table))
            .unwrap_or_default()
    };
    crate::cap::destroy_process_cspace(&mut caps);
}

/// Terminate the running process and switch to the next ready one (or idle). Never returns.
pub fn exit_current() -> ! {
    x86_64::instructions::interrupts::enable();
    // 1. Immediately reload the pristine shared kernel address space so all
    // subsequent teardown (surface cleanup, window cleanup, memory unmapping)
    // and context switches execute in kernel CR3.
    if let Some(kcr3) = SHARED_KERNEL_CR3.get().copied() {
        unsafe {
            x86_64::registers::control::Cr3::write(
                x86_64::structures::paging::PhysFrame::containing_address(
                    x86_64::PhysAddr::new(kcr3),
                ),
                x86_64::registers::control::Cr3Flags::empty(),
            );
        }
    }

    // Resource teardown takes its own scheduler/registry locks. Keep the PCB
    // alive until it finishes, but never hold SCHEDULER across those calls.
    let cpu_id = crate::smp::current_cpu_id();
    let exiting_pid = {
        let mut s = SCHEDULER.lock();
        if let Some(pid) = s.current_for_cpu(cpu_id) {
            if let Some(p) = s.table.get_mut(&pid) {
                p.state = ProcessState::Exiting;
            }
            s.remove_sleep(pid);
        }
        s.current_for_cpu(cpu_id)
    };
    if let Some(pid) = exiting_pid {
        cleanup_process_resources(pid);
    }

    x86_64::instructions::interrupts::disable();
    let mut killed_pid = None;
    let mut exited_pid = None;
    let mut next_log: Option<(bool, u64, u64, u64)> = None;
    let next_ctx_val: RegisterContext = {
        let mut s = SCHEDULER.lock();
        if let Some(pid) = s.current_for_cpu(cpu_id) {
            s.ready.retain(|&x| x != pid);
            let is_user = if let Some(p) = s.table.get_mut(&pid) {
                p.state = ProcessState::Terminated;
                p.exited = true;
                // Keep p.on_cpu = Some(cpu_id) across jump_to_initial!
                // finish_switch_for_cpu() on the NEW stack clears p.on_cpu = None
                // and wakes the waiting parent so peer CPUs cannot reap/free our stack early.
                exited_pid = Some(pid);
                p.allowed_ports = None;
                p.is_user
            } else {
                false
            };
            if !is_user {
                killed_pid = Some(pid);
            }
        }
        match s.pop_next_ready(cpu_id) {
            Some(pid) => {
                s.set_current_for_cpu(cpu_id, Some(pid));
                let (ctx_val, ports) = {
                    let p = s.table.get_mut(&pid).unwrap();
                    if p.state != ProcessState::Exiting {
                        p.state = ProcessState::Running;
                    }
                    p.on_cpu = Some(cpu_id);
                    p.check_stack_canary();
                    crate::gdt::set_tss_rsp0_for_cpu(cpu_id, p.kernel_stack_top());
                    next_log = Some((false, pid, p.ctx.rip, p.ctx.rsp));
                    (p.ctx, p.allowed_ports)
                };
                sync_iopb_for_process_for_cpu(cpu_id, ports);
                arm_quantum();
                ctx_val
            }
            None => {
                sync_iopb_for_process_for_cpu(cpu_id, None);
                if cpu_id >= 1 {
                    s.set_current_for_cpu(cpu_id, None);
                    if let Some(top) = ap_idle_stack_top(cpu_id) {
                        crate::gdt::set_tss_rsp0_for_cpu(cpu_id, top);
                    }
                    let idle_ctx = unsafe { *ap_idle_ctx_ptr(cpu_id) };
                    next_log = Some((true, 0, idle_ctx.rip, idle_ctx.rsp));
                    idle_ctx
                } else {
                    s.set_current_for_cpu(0, Some(0));
                    if let Some(p) = s.table.get_mut(&0) {
                        p.state = ProcessState::Running;
                        p.on_cpu = Some(0);
                        p.check_stack_canary();
                        crate::gdt::set_tss_rsp0_for_cpu(0, p.kernel_stack_top());
                        next_log = Some((true, 0, p.ctx.rip, p.ctx.rsp));
                        p.ctx
                    } else {
                        RegisterContext::zeroed()
                    }
                }
            }
        }
    };
    if let Some(epid) = exited_pid {
        crate::ktrace::log_trace(crate::klog::LogLevel::Info, format_args!("PROC_EXIT pid={}", epid));
    }
    if let Some((is_idle, npid, nrip, nrsp)) = next_log {
        if is_idle {
            crate::serial_println!("[EXIT_CURRENT] cpu={} next idle rip={:#x} rsp={:#x}", cpu_id, nrip, nrsp);
        } else {
            crate::serial_println!("[EXIT_CURRENT] cpu={} next pid={} rip={:#x} rsp={:#x}", cpu_id, npid, nrip, nrsp);
        }
    }
    if let Some(kpid) = killed_pid {
        crate::task::KILLED_PROCESSES.lock().push(kpid);
    }
    set_pending_finish_switch(cpu_id, None);
    set_pending_exit_finish(cpu_id, exited_pid);
    jump_to_initial(&next_ctx_val);
}

/// Wait for a child process to terminate and reap its exit status.
pub fn waitpid(child_pid: u64) -> Result<u64, &'static str> {
    loop {
        let mut s = SCHEDULER.lock();
        let curr = s.current();
        let (is_reaped, is_term, on_cpu, exit_code) = {
            let p = s.table.get(&child_pid).ok_or("Process not found")?;
            (
                p.state == ProcessState::Reaped || p.reaped,
                p.state == ProcessState::Terminated || p.exited,
                p.on_cpu.is_some(),
                p.exit_code,
            )
        };

        if is_reaped {
            return Err("Already reaped");
        }

        if is_term && !on_cpu {
            if let Some(p) = s.table.get_mut(&child_pid) {
                p.state = ProcessState::Reaped;
                p.reaped = true;
            }
            return Ok(exit_code);
        }

        // Çocuk henüz sonlanmadı: parent'ı Blocked yap ve schedule et
        if let Some(parent_pid) = curr {
            crate::serial_println!("[WAITPID] child={} not term, blocking parent={} and scheduling", child_pid, parent_pid);
            if let Some(parent) = s.table.get_mut(&parent_pid) {
                parent.state = ProcessState::Blocked;
                parent.block_reason = Some(BlockReason::WaitPid(child_pid));
            }
            if let Some(child) = s.table.get_mut(&child_pid) {
                if child.parent_pid.is_none() {
                    child.parent_pid = Some(parent_pid);
                }
            }
            drop(s);
            schedule();
            crate::serial_println!("[WAITPID] parent={} resumed after schedule", parent_pid);
        } else {
            crate::serial_println!("[WAITPID] child={} curr is None, calling schedule", child_pid);
            drop(s);
            schedule();
        }
    }
}

// ---------------------------------------------------------------------------
// Exec + current process introspection
// ---------------------------------------------------------------------------

/// True when the current context is a Ring-3 user process running under the
/// preemptive scheduler (as opposed to the legacy single-app shell path).
pub fn current_is_user_process() -> bool {
    let s = SCHEDULER.lock();
    match s.current() {
        Some(p) => s.table.get(&p).map(|p| p.is_user).unwrap_or(false),
        None => false,
    }
}

/// Snapshot of the current running process name + pid (for diagnostics).
pub fn current_process_info() -> Option<(u64, String)> {
    let s = SCHEDULER.lock();
    s.current().and_then(|pid| s.table.get(&pid)).map(|p| (p.pid, p.name.clone()))
}

/// Heap-allocation-free snapshot of the current running process pid + name
/// in a stack `[u8; 32]` buffer (safe in exception handlers under `SCHEDULER`).
pub fn current_process_info_noalloc() -> Option<(u64, [u8; 32], usize)> {
    let s = SCHEDULER.lock();
    s.current().and_then(|pid| s.table.get(&pid)).map(|p| {
        let mut buf = [0u8; 32];
        let bytes = p.name.as_bytes();
        let len = bytes.len().min(buf.len());
        buf[..len].copy_from_slice(&bytes[..len]);
        (p.pid, buf, len)
    })
}

fn load_elf_address_space(
    elf_bytes: &[u8],
) -> Result<(u64, crate::memory::AddressSpaceBuilder), &'static str> {
    let elf = crate::elf::parse_elf(elf_bytes).map_err(|e| match e {
        crate::elf::ElfError::FileTooSmall => "File too small to be ELF",
        crate::elf::ElfError::InvalidMagic => "Invalid ELF magic",
        crate::elf::ElfError::Not64Bit => "Not a 64-bit ELF",
        crate::elf::ElfError::NotLittleEndian => "Not Little Endian ELF",
        crate::elf::ElfError::NotExecutable => "Not an executable ELF",
        crate::elf::ElfError::InvalidMachine => "Not an x86-64 ELF",
        crate::elf::ElfError::HeadersOutOfBounds => "Program headers out of bounds",
        crate::elf::ElfError::SegmentOutOfBounds => "Segment data out of bounds",
        crate::elf::ElfError::InvalidSegmentBounds => "Invalid segment memory bounds",
        crate::elf::ElfError::KernelAddressViolation => "Segment touches kernel address space",
        crate::elf::ElfError::OverlappingSegments => "Overlapping ELF segments",
        crate::elf::ElfError::InvalidEntryPoint => "Invalid ELF entry point",
        crate::elf::ElfError::NoLoadableSegments => "No loadable segments found",
        crate::elf::ElfError::ImageTooLarge => "ELF image exceeds load budget",
        crate::elf::ElfError::OutOfMemory => "Insufficient memory for ELF image",
    })?;

    let address_space = crate::memory::AddressSpaceBuilder::new()?;
    let cr3 = address_space.cr3();

    // Multi-Segment Loading: Her PT_LOAD segmentini izole CR3 sayfa tablosuna haritala
    for seg in &elf.segments {
        let is_writable = (seg.flags & crate::elf::PF_W) != 0;
        let seg_len = seg.memsz.max(1);
        crate::memory::map_user_region_in_cr3(cr3, seg.vaddr, seg_len, is_writable)?;
        crate::memory::write_user_region_in_cr3(cr3, seg.vaddr, &seg.data, seg_len);
    }

    let stack_base = crate::memory::USER_STACK_TOP - 4096;
    crate::memory::map_user_region_in_cr3(cr3, stack_base, 4096, true)?;

    Ok((elf.entry_point, address_space))
}

/// `exec` — load an ELF into a fresh user process with its own address space.
///
/// Mirrors the (single-segment) load strategy of `user::exec_elf`: maps the
/// first loadable segment at `USER_ADDR_BASE` and a stack below
/// `USER_STACK_TOP`, all inside a freshly cloned page table so the new process
/// gets genuine CR3 isolation. Returns the new pid.
pub fn exec_elf_proc(name: &str, elf_bytes: &[u8]) -> Result<u64, &'static str> {
    exec_elf_proc_with_caps_on_cpu(name, elf_bytes, Vec::new(), None)
}

/// Variant of [`exec_elf_proc`] that pins the spawned Ring-3 process to `cpu_id`.
pub fn exec_elf_proc_on_cpu(
    name: &str,
    elf_bytes: &[u8],
    cpu_id: usize,
) -> Result<u64, &'static str> {
    let target_cpu = resolve_target_cpu(cpu_id);
    exec_elf_proc_with_caps_on_cpu(name, elf_bytes, Vec::new(), Some(target_cpu))
}

/// Variant of [`exec_elf_proc`] that provisions attenuated capabilities into
/// the spawned Ring-3 process's `cap_table` alongside stdio and exec caps.
pub fn exec_elf_proc_with_caps(
    name: &str,
    elf_bytes: &[u8],
    extra_caps: Vec<(u32, crate::cap::CapHandle)>,
) -> Result<u64, &'static str> {
    exec_elf_proc_with_caps_on_cpu(name, elf_bytes, extra_caps, None)
}

fn exec_elf_proc_with_caps_on_cpu(
    name: &str,
    elf_bytes: &[u8],
    extra_caps: Vec<(u32, crate::cap::CapHandle)>,
    cpu_affinity: Option<usize>,
) -> Result<u64, &'static str> {
    let (actual_entry, address_space) = match load_elf_address_space(elf_bytes) {
        Ok(loaded) => loaded,
        Err(e) => {
            for (_, cap) in extra_caps {
                let _ = crate::cap::close(cap);
            }
            return Err(e);
        }
    };

    let stack_top = crate::memory::USER_STACK_TOP;
    let user_cr3 = address_space.commit();
    let pid = match try_create_user_process_with_caps_inner(
        name,
        actual_entry,
        stack_top,
        user_cr3,
        crate::gdt::GDT.1.user_code_selector.0,
        crate::gdt::GDT.1.user_data_selector.0,
        extra_caps,
        cpu_affinity,
    ) {
        Ok(pid) => pid,
        Err(e) => {
            let _ = crate::memory::destroy_user_address_space(user_cr3);
            return Err(e);
        }
    };
    serial_spawn("[EXEC]", pid, name);
    Ok(pid)
}

fn serial_spawn(kind: &str, pid: u64, name: &str) {
    crate::serial_println!(
        "[{}] process '{}' pid={} enqueued (CR3 isolated)",
        kind,
        name,
        pid
    );
}
