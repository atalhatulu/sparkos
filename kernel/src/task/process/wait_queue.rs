//! Intrusive zero-allocation wait queues and preemptive sleep queue helpers.

use core::sync::atomic::{AtomicU64, Ordering};

use super::scheduler::schedule;
use super::{ProcessState, Scheduler, SCHEDULER};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockReason {
    Generic,
    ChannelRecv,
    ChannelSend,
    Condvar,
    Sleep(u64),
    WaitPid(u64),
}

/// SIFIR HEAP TAHSISI (Zero Heap Allocation) Intrusive WaitQueue.
/// Düğümler doğrudan `Process` (PCB) içerisindeki `wait_next` ve `wait_prev` alanlarıdır.
///
/// INVARYANT: WaitQueue üzerindeki düğüm zinciri (head/tail/wait_next/wait_prev),
/// yalnızca SCHEDULER kilidi (&mut IrqGuard<'static, Scheduler>) elde tutulduğu
/// sürece erişilebilir ve mutasyona uğratılabilir.
#[derive(Debug)]
pub struct WaitQueue {
    pub head: core::cell::UnsafeCell<Option<u64>>,
    pub tail: core::cell::UnsafeCell<Option<u64>>,
}

unsafe impl Sync for WaitQueue {}
unsafe impl Send for WaitQueue {}

impl WaitQueue {
    pub const fn new() -> Self {
        Self {
            head: core::cell::UnsafeCell::new(None),
            tail: core::cell::UnsafeCell::new(None),
        }
    }

    pub fn head(&self, _s: &crate::sync::IrqGuard<'static, Scheduler>) -> Option<u64> {
        unsafe { *self.head.get() }
    }

    pub fn is_empty(&self, _s: &crate::sync::IrqGuard<'static, Scheduler>) -> bool {
        unsafe { (*self.head.get()).is_none() }
    }

    pub fn prepare_wait(&self, s: &mut crate::sync::IrqGuard<'static, Scheduler>, reason: BlockReason) {
        let cur = s.current().expect("prepare_wait requires current running process");
        self.enqueue_internal(cur, s);
        if let Some(proc) = s.table.get_mut(&cur) {
            proc.state = ProcessState::Blocked;
            proc.block_reason = Some(reason);
        }
    }

    pub fn finish_wait(&self, s: &mut crate::sync::IrqGuard<'static, Scheduler>) {
        if let Some(cur) = s.current() {
            self.remove_internal(cur, s);
            if let Some(proc) = s.table.get_mut(&cur) {
                if proc.state == ProcessState::Blocked {
                    proc.state = ProcessState::Running;
                    proc.block_reason = None;
                }
            }
        }
    }

    pub fn wake_one(&self, s: &mut crate::sync::IrqGuard<'static, Scheduler>) -> Option<u64> {
        while let Some(pid) = self.dequeue_internal(s) {
            if s.is_running_on_any_cpu(pid) {
                if let Some(proc) = s.table.get_mut(&pid) {
                    if proc.state == ProcessState::Blocked || proc.block_reason.is_some() {
                        proc.state = ProcessState::Running;
                        proc.block_reason = None;
                        return Some(pid);
                    }
                }
            } else if let Some(proc) = s.table.get_mut(&pid) {
                if proc.state == ProcessState::Blocked {
                    proc.state = ProcessState::Ready;
                    proc.block_reason = None;
                    s.ready.push_back(pid);
                    return Some(pid);
                }
            }
        }
        None
    }

    pub fn wake_all(&self, s: &mut crate::sync::IrqGuard<'static, Scheduler>) -> usize {
        let mut count = 0;
        while self.wake_one(s).is_some() {
            count += 1;
        }
        count
    }

    fn enqueue_internal(&self, pid: u64, s: &mut crate::sync::IrqGuard<'static, Scheduler>) {
        unsafe {
            let tail_ptr = self.tail.get();
            let head_ptr = self.head.get();
            if let Some(proc) = s.table.get_mut(&pid) {
                proc.wait_next = None;
                proc.wait_prev = *tail_ptr;
            }
            if let Some(old_tail) = *tail_ptr {
                if let Some(tail_proc) = s.table.get_mut(&old_tail) {
                    tail_proc.wait_next = Some(pid);
                }
            } else {
                *head_ptr = Some(pid);
            }
            *tail_ptr = Some(pid);
        }
    }

    fn dequeue_internal(&self, s: &mut crate::sync::IrqGuard<'static, Scheduler>) -> Option<u64> {
        unsafe {
            let head_ptr = self.head.get();
            let tail_ptr = self.tail.get();
            while let Some(head_pid) = *head_ptr {
                if let Some(proc) = s.table.get_mut(&head_pid) {
                    let next_pid = proc.wait_next;
                    proc.wait_next = None;
                    proc.wait_prev = None;
                    *head_ptr = next_pid;
                    if let Some(next) = next_pid {
                        if let Some(next_proc) = s.table.get_mut(&next) {
                            next_proc.wait_prev = None;
                        }
                    } else {
                        *tail_ptr = None;
                    }
                    return Some(head_pid);
                } else {
                    // Head PID tabloda yoksa kuyruğu koparma:
                    if *head_ptr == *tail_ptr {
                        *head_ptr = None;
                        *tail_ptr = None;
                        return None;
                    }
                    let mut found_next = None;
                    for (&candidate_pid, candidate_proc) in s.table.iter() {
                        if candidate_proc.wait_prev == Some(head_pid) {
                            found_next = Some(candidate_pid);
                            break;
                        }
                    }
                    *head_ptr = found_next;
                    if let Some(next) = found_next {
                        if let Some(next_proc) = s.table.get_mut(&next) {
                            next_proc.wait_prev = None;
                        }
                    } else {
                        *tail_ptr = None;
                    }
                }
            }
            None
        }
    }

    pub fn remove_internal(&self, pid: u64, s: &mut crate::sync::IrqGuard<'static, Scheduler>) {
        unsafe {
            let head_ptr = self.head.get();
            let tail_ptr = self.tail.get();
            let (prev, next) = if let Some(proc) = s.table.get_mut(&pid) {
                let p = proc.wait_prev;
                let n = proc.wait_next;
                proc.wait_prev = None;
                proc.wait_next = None;
                (p, n)
            } else {
                return;
            };

            if let Some(p) = prev {
                if let Some(prev_proc) = s.table.get_mut(&p) {
                    prev_proc.wait_next = next;
                }
            } else if *head_ptr == Some(pid) {
                *head_ptr = next;
            }

            if let Some(n) = next {
                if let Some(next_proc) = s.table.get_mut(&n) {
                    next_proc.wait_prev = prev;
                }
            } else if *tail_ptr == Some(pid) {
                *tail_ptr = prev;
            }
        }
    }
}

pub static EARLIEST_SLEEP_TICK: AtomicU64 = AtomicU64::new(u64::MAX);

impl Scheduler {
    pub fn enqueue_sleep(&mut self, pid: u64, target_tick: u64) {
        unsafe {
            let tail_ptr = self.sleep_queue.tail.get();
            let head_ptr = self.sleep_queue.head.get();
            if let Some(proc) = self.table.get_mut(&pid) {
                proc.wait_next = None;
                proc.wait_prev = *tail_ptr;
                proc.state = ProcessState::Blocked;
                proc.block_reason = Some(BlockReason::Sleep(target_tick));
            }
            if let Some(old_tail) = *tail_ptr {
                if let Some(tail_proc) = self.table.get_mut(&old_tail) {
                    tail_proc.wait_next = Some(pid);
                }
            } else {
                *head_ptr = Some(pid);
            }
            *tail_ptr = Some(pid);
        }
        EARLIEST_SLEEP_TICK.fetch_min(target_tick, Ordering::Relaxed);
    }

    pub fn recalculate_earliest_sleep(&self) {
        let mut min_tick = u64::MAX;
        unsafe {
            let mut curr = *self.sleep_queue.head.get();
            while let Some(pid) = curr {
                if let Some(proc) = self.table.get(&pid) {
                    if let Some(BlockReason::Sleep(target_tick)) = proc.block_reason {
                        if target_tick < min_tick {
                            min_tick = target_tick;
                        }
                    }
                    curr = proc.wait_next;
                } else {
                    break;
                }
            }
        }
        EARLIEST_SLEEP_TICK.store(min_tick, Ordering::Relaxed);
    }

    pub fn remove_sleep(&mut self, pid: u64) {
        unsafe {
            let head_ptr = self.sleep_queue.head.get();
            let tail_ptr = self.sleep_queue.tail.get();
            let (prev, next) = if let Some(proc) = self.table.get_mut(&pid) {
                let p = proc.wait_prev;
                let n = proc.wait_next;
                proc.wait_prev = None;
                proc.wait_next = None;
                (p, n)
            } else {
                return;
            };

            if let Some(p) = prev {
                if let Some(prev_proc) = self.table.get_mut(&p) {
                    prev_proc.wait_next = next;
                }
            } else if *head_ptr == Some(pid) {
                *head_ptr = next;
            }

            if let Some(n) = next {
                if let Some(next_proc) = self.table.get_mut(&n) {
                    next_proc.wait_prev = prev;
                }
            } else if *tail_ptr == Some(pid) {
                *tail_ptr = prev;
            }
        }
        self.recalculate_earliest_sleep();
    }

    pub fn has_expired_sleep(&self, current_tick: u64) -> bool {
        unsafe {
            let mut curr = *self.sleep_queue.head.get();
            while let Some(pid) = curr {
                if let Some(proc) = self.table.get(&pid) {
                    if let Some(BlockReason::Sleep(target_tick)) = proc.block_reason {
                        if current_tick >= target_tick {
                            return true;
                        }
                    }
                    curr = proc.wait_next;
                } else {
                    break;
                }
            }
        }
        false
    }
}

/// Mevcut thread'i bir WaitQueue uzerinde bloklayip baska bir thread'e baglam degistirir.
pub fn block_current_on(wait_queue: &WaitQueue, reason: BlockReason) {
    {
        let mut s = SCHEDULER.lock();
        wait_queue.prepare_wait(&mut s, reason);
    }
    schedule();
    let mut s = SCHEDULER.lock();
    wait_queue.finish_wait(&mut s);
}

pub fn wake_one(wait_queue: &WaitQueue) -> Option<u64> {
    let mut s = SCHEDULER.lock();
    wait_queue.wake_one(&mut s)
}

pub fn wake_all(wait_queue: &WaitQueue) -> usize {
    let mut s = SCHEDULER.lock();
    wait_queue.wake_all(&mut s)
}

/// Preemptive thread uyutma: belirtilen milisaniye kadar thread'i bloke eder.
pub fn sleep_ms(ms: u64) {
    let target_tick = crate::interrupts::get_tick().saturating_add(ms);
    {
        let mut s = SCHEDULER.lock();
        if let Some(cur) = s.current() {
            s.enqueue_sleep(cur, target_tick);
        }
    }
    schedule();
    let mut s = SCHEDULER.lock();
    if let Some(cur) = s.current() {
        s.remove_sleep(cur);
    }
}

pub(super) fn poll_sleeping_processes_locked(
    s: &mut crate::sync::IrqGuard<'static, Scheduler>,
    current_tick: u64,
) {
    let mut curr = unsafe { *s.sleep_queue.head.get() };
    while let Some(pid) = curr {
        let (next, should_wake) = if let Some(p) = s.table.get(&pid) {
            let wake = match p.block_reason {
                Some(BlockReason::Sleep(target)) => current_tick >= target,
                _ => false,
            };
            (p.wait_next, wake)
        } else {
            (None, false)
        };
        if should_wake {
            s.remove_sleep(pid);
            if let Some(proc) = s.table.get_mut(&pid) {
                proc.state = ProcessState::Ready;
                proc.block_reason = None;
                s.ready.push_back(pid);
            }
        }
        curr = next;
    }
}
