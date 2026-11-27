use core::alloc::{GlobalAlloc, Layout};
use linked_list_allocator::LockedHeap;

/// IRQ-safe global allocator wrapper. Disables local CPU interrupts while
/// holding the inner `LockedHeap` spinlock so a timer IRQ or reschedule IPI
/// can never preempt a CPU inside `alloc`/`dealloc`/`realloc` and deadlock.
struct IrqSafeHeap(LockedHeap);

impl IrqSafeHeap {
    const fn empty() -> Self {
        Self(LockedHeap::empty())
    }
}

unsafe impl GlobalAlloc for IrqSafeHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        x86_64::instructions::interrupts::without_interrupts(|| self.0.alloc(layout))
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        x86_64::instructions::interrupts::without_interrupts(|| self.0.dealloc(ptr, layout))
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        x86_64::instructions::interrupts::without_interrupts(|| self.0.alloc_zeroed(layout))
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        x86_64::instructions::interrupts::without_interrupts(|| {
            self.0.realloc(ptr, layout, new_size)
        })
    }
}

#[global_allocator]
static ALLOCATOR: IrqSafeHeap = IrqSafeHeap::empty();

pub static KERNEL_HEAP_RANGE: spin::Mutex<(u64, u64)> = spin::Mutex::new((0, 0));

/// Heap'i en büyük usable bölgeye kur
pub fn init_heap(phys_mem_offset: u64, memory_map: &bootloader::bootinfo::MemoryMap) {
    use bootloader::bootinfo::MemoryRegionType;

    let mut best_start = 0u64;
    let mut best_size = 0u64;

    for region in memory_map.iter() {
        if region.region_type == MemoryRegionType::Usable {
            let size = region.range.end_addr() - region.range.start_addr();
            if size > best_size {
                best_start = region.range.start_addr();
                best_size = size;
            }
        }
    }

    // 48 MB kernel heap, kalan tüm bellek kullanıcı süreçleri ve Frame Allocator için ayrılır
    let heap_size = if best_size > 48 * 1024 * 1024 { 48 * 1024 * 1024 } else { ((best_size / 2) as usize).max(4 * 1024 * 1024) };
    let phys_start = best_start;
    let virt_start = (phys_start + phys_mem_offset) as usize;

    *KERNEL_HEAP_RANGE.lock() = (phys_start, phys_start + heap_size as u64);

    x86_64::instructions::interrupts::without_interrupts(|| unsafe {
        ALLOCATOR.0.lock().init(virt_start as *mut u8, heap_size);
    });

    crate::serial_println!("[OK] Modern Memory Allocator Init: {:#x} - {:#x} ({} MB)",
        virt_start, virt_start + heap_size, heap_size / 1024 / 1024);
}

pub fn heap_used_kb() -> usize {
    x86_64::instructions::interrupts::without_interrupts(|| ALLOCATOR.0.lock().used() / 1024)
}
