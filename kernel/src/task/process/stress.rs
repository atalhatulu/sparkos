//! Desktop application launcher and scheduler deadlock stress test.

use core::sync::atomic::{AtomicU64, Ordering};

use super::lifecycle::{create_kernel_process, insert_process, waitpid};
use super::{
    current_pid, get_system_metrics_snapshot, init_preemptive, set_preemption_enabled, SCHEDULER,
    TICKS_SKIPPED,
};

#[cfg(feature = "legacy-desktop")]
/// Spawns the live desktop applications (terminal, files) for interactive GUI usage.
pub fn spawn_desktop_v1_apps() -> Result<(u64, u64, u64), &'static str> {
    let pid_term = crate::terminal_app::spawn_terminal_app("terminal.app")?;
    let pid_files = crate::files_app::spawn_files_app("files.app")?;

    Ok((pid_term, pid_files, 0))
}

// ---------------------------------------------------------------------------
// Faz 0: Deadlock Stres Testi (60 sn)
// ---------------------------------------------------------------------------

static STRESS_DURATION: AtomicU64 = AtomicU64::new(60);

extern "C" fn deadlock_stress_runner() {
    let duration_secs = STRESS_DURATION.load(Ordering::Relaxed);
    let start_tick = crate::interrupts::get_tick();
    crate::serial_println!("[DEADLOCK-STRESS] runner entered tick={}", start_tick);
    let target_ticks = duration_secs * 1000;
    let mut last_report_sec = 0u64;
    let mut metrics_calls = 0u64;
    let mut spawn_cycles = 0u64;

    let pre_heap = crate::allocator::heap_used_kb();
    let pre_frames = crate::memory::frames_free();
    crate::serial_println!("[DEADLOCK-STRESS] PRE-STRESS heap_used_kb={} frames_free={}", pre_heap, pre_frames);

    set_preemption_enabled(true);

    while crate::interrupts::get_tick().saturating_sub(start_tick) < target_ticks {
        // Is parcacigi A: snapshot ve current_pid
        let _ = get_system_metrics_snapshot();
        let _ = current_pid();
        metrics_calls += 1;

        // Is parcacigi B: spawn ve purge
        let pid = insert_process("stress-proc");
        {
            let mut sched = SCHEDULER.lock();
            if let Some(proc) = sched.get_process_mut(pid) {
                crate::cap::destroy_process_cspace(&mut proc.cap_table);
            }
            sched.purge_pid(pid);
        }
        spawn_cycles += 1;

        // Watchdog & Heartbeat izleme
        let elapsed_ticks = crate::interrupts::get_tick().saturating_sub(start_tick);
        let current_sec = elapsed_ticks / 1000;
        if current_sec > last_report_sec {
            last_report_sec = current_sec;
            let skipped = TICKS_SKIPPED.load(Ordering::Relaxed);
            crate::serial_println!(
                "[DEADLOCK-STRESS] sec={}/{} tick={} metrics_calls={} spawns={} ticks_skipped={}",
                current_sec, duration_secs, elapsed_ticks, metrics_calls, spawn_cycles, skipped
            );
        }
    }

    set_preemption_enabled(false);
    let post_heap = crate::allocator::heap_used_kb();
    let post_frames = crate::memory::frames_free();
    crate::serial_println!("[DEADLOCK-STRESS] POST-STRESS heap_used_kb={} frames_free={}", post_heap, post_frames);
    let final_skipped = TICKS_SKIPPED.load(Ordering::Relaxed);
    crate::serial_println!(
        "[DEADLOCK-STRESS] ALL PASS: {}s completed without deadlock. Total metrics_calls={}, spawns={}, ticks_skipped={}",
        duration_secs, metrics_calls, spawn_cycles, final_skipped
    );
}

pub fn run_deadlock_stress_test(duration_secs: u64) {
    crate::serial_println!("[DEADLOCK-STRESS] START duration={}s", duration_secs);
    STRESS_DURATION.store(duration_secs, Ordering::Relaxed);
    init_preemptive();
    let pid = create_kernel_process("stress-runner", deadlock_stress_runner);
    let _ = waitpid(pid);
}
