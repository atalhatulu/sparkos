# SparkOS Kilit Envanteri ve Kilit Disiplini

Bu doküman, çekirdekteki tüm statik eşzamanlılık kilitlerinin (`IrqMutex`, `Spinlock`, `RwLock`) envanterini, IRQ erişim durumlarını ve kilit hiyerarşisi seviyelerini belgeler.

## 1. Kilit Sırası Hiyerarşisi

Deadlock oluşumunu engellemek için kilitler yalnızca hiyerarşide yukarıdan aşağıya (düşük seviye numarasından yüksek seviye numarasına) doğru alınabilir. Ters sırada kilit edinimi KESİNLİKLE YASAKTIR.

**ÖNEMLİ KURAL (SCHEDULER YAPRAK KİLİT):**
`SCHEDULER` kilit hiyerarşisinde en dipteki **YAPRAK (LEAF)** kilittir (Seviye 7). `SCHEDULER` kilidi tutulurken başka hiçbir kilit (`IrqMutex`, `SpinMutex`, vb.) ALINAMAZ. `schedule()` çağrısı girişinde bu invaryant `debug_assert_eq!(irq_locks_held(), 0)` ile donanımsal/yazılımsal olarak denetlenir.

```
Seviye 1: Günlükleme ve Çıktı (Serial / VGA Write Lock / Logs)
   │
   ▼
Seviye 2: Masaüstü ve Pencere Yöneticisi (WM / Surfaces / Apps)
   │
   ▼
Seviye 3: Bellek, Dosya Sistemi ve Donanım (Memory / FramePool / VFS / Drivers / Mouse)
   │
   ▼
Seviye 4: İletişim Kanalları ve Girdi Dağıtımı (IPC Endpoints / Input Queues / Sockets / FD)
   │
   ▼
Seviye 5: Yetki Tabloları ve Güvenlik (Cap Core State / Lend Expiries / Security)
   │
   ▼
Seviye 6: İşlemci Durumu ve SMP İş Kuyrukları (CPU State / RunQueue)
   │
   ▼
Seviye 7: Çizelgeleyici ve İş Parçacığı Tablosu (SCHEDULER - YAPRAK KİLİT)
          [En son alınır; elde tutulurken hiçbir kilit alınamaz!]
```

## 2. Kilit Envanter Tablosu

| Kilit Adı | Dosya | Tür | IRQ Erişimi (Doğrudan/Dolaylı) | Alındığı Bağlamlar | Sıra Seviyesi | IrqMutex Durumu |
|---|---|---|---|---|:---:|:---:|
| `FIRST_EXEC_PIDS` | `src/syscall.rs` | `IrqMutex<Vec<u64>>` | Hayır | İlk kullanıcı entrypoint izleme | 1 | Standart (`IrqMutex`) |
| `WRITE_LOCK` | `src/vga_buffer.rs` | `IrqMutex<VgaWriter>` | Evet (Panic, Clock task, VGA log) | Ekrana yazı yazma | 1 | **ZORUNLU (IrqMutex)** |
| `SERIAL` | `src/serial.rs` | `IrqMutex<Option<SerialPort>>`| Evet (Panic dump, debug logları) | COM1 seri port çıktısı | 1 | **ZORUNLU (IrqMutex)** |
| `TRACE_RING` | `src/ktrace.rs` | `IrqMutex<RingBuffer>` | Evet (User-fault loglama) | Çekirdek izleme halkası | 1 | **ZORUNLU (IrqMutex)** |
| `CRASH_REPORTER` | `src/crash_reporter.rs` | `IrqMutex<CrashReporter>` | Evet (Panic crash dump) | Çökme kaydı | 1 | **ZORUNLU (IrqMutex)** |
| `WM` | `src/wm.rs` | `SleepMutex<WindowManager>` | Hayır (compositor thread / syscall) | Pencere yönetimi, kompozisyon | 2 | **SleepMutex (IF=1)** |
| `SURFACE_REGISTRY`| `src/surface.rs` | `RwLock<Vec<SurfaceInfo>>` | Hayır | Yüzey tahsisi, serbest bırakma | 2 | Standart |
| `GPU_MANAGER` | `src/gpu.rs` | `IrqMutex<GpuManager>` | Hayır | GPU arayüzü | 2 | Standart |
| `VIRTIO_GPU` | `src/gpu_virtio.rs` | `IrqMutex<VirtioGpuDevice>` | Hayır | Virtio GPU MMIO/PCI | 2 | Standart |
| `APP_MANAGER` | `src/app_manager.rs` | `IrqMutex<ApplicationManager>`| Hayır | Uygulama yaşam döngüsü | 2 | Standart |
| `USER_FRAME_ALLOC`| `src/memory.rs` | `IrqMutex<Option<FramePool>>`| Evet (Page fault CoW işleme) | User frame alloc, free, stats | 3 | **ZORUNLU (IrqMutex)** |
| `COW_PAGES` | `src/memory.rs` | `IrqMutex<BTreeMap<..>>` | Evet (Page fault handler CoW yolu) | CoW fault, register_cow_page | 3 | **ZORUNLU (IrqMutex)** |
| `MEM_OBJECT_STORE`| `src/mem_object.rs` | `IrqMutex<BTreeMap<..>>` | Hayır | MemObject yaşam döngüsü, haritalama | 3 | Standart (`IrqMutex`) |
| `VFS` | `src/fs.rs` | `SleepMutex<FsNode>` | Hayır | Dosya sistemi işlemleri | 3 | **SleepMutex (IF=1)** |
| `BLOCK_CACHE` | `src/fs.rs` | `IrqMutex<BlockCache>` | Hayır | Disk blok önbelleği | 3 | Standart |
| `DATA_DRIVE` | `src/ata.rs` | `IrqMutex<AtaDrive>` | Hayır | ATA PIO disk okuma/yazma | 3 | Standart |
| `IOMMU_STATE` | `src/iommu.rs` | `IrqMutex<IommuState>` | Hayır (`DMA_REGIONS` veya `SERIAL` ile iç içe alınmaz) | Intel VT-d Domain 1 SLPT, IOTLB, hata günlüğü | 3 | **ZORUNLU (IrqMutex)** |
| `DMA_REGIONS` | `src/dma_region.rs` | `spin::Mutex<BTreeMap<u32, (u64, u64)>>` | Hayır | DMA bölge kaydı ve arama (kısa süreli, syscall/init) | 3 | Standart (`spin::Mutex`) |
| `RTL8139_DEV` | `src/rtl8139.rs` | `IrqMutex<Option<Rtl8139>>` | Hayır | NIC TX/RX/MAC erişimi (kısa süreli, callback dışı) | 3 | Standart (`IrqMutex`) |
| `MOUSE` | `src/mouse.rs` | `IrqMutex<MouseState>` | Evet (Mouse IRQ 12) | Mouse interrupt işleme | 3 | **ZORUNLU (IrqMutex)** |
| `CURSOR` | `src/cursor.rs` | `IrqMutex<CursorState>` | Evet (Mouse IRQ 12) | Mouse imleç koordinat güncellemesi | 3 | **ZORUNLU (IrqMutex)** |
| `ENDPOINTS` | `src/ipc.rs` | `IrqMutex<BTreeMap<..>>` | Evet (Syscall / IRQ notify) | IPC send, recv, endpoint create | 4 | **ZORUNLU (IrqMutex)** |
| `ENDPOINT_OWNERS` | `src/ipc.rs` | `IrqMutex<BTreeMap<..>>` | Hayır | Endpoint transfer, mülkiyet sorgusu | 4 | **ZORUNLU (IrqMutex)** |
| `IRQ_BINDINGS` | `src/ipc.rs` | `IrqMutex<BTreeMap<..>>` | Hayır (IRQ tetiklemesi `IRQ_EVENTS` atomik kuyruğunda) | `bind_irq`, `unbind_irq` | 4 | **ZORUNLU (IrqMutex)** |
| `INPUT_QUEUES` | `src/input.rs` | `IrqMutex<BTreeMap<..>>` | Evet (Mouse/Keyboard yönlendirme) | Girdi olay dağıtımı | 4 | **ZORUNLU (IrqMutex)** |
| `KERNEL_INPUT_OWNERS`| `src/input.rs` | `IrqMutex<BTreeSet<..>>` | Evet (Input dispatch) | Giriş odağı | 4 | **ZORUNLU (IrqMutex)** |
| `PROCESS_FD_TABLES` | `src/fd.rs` | `IrqMutex<BTreeMap<u64, FdTable>>` | Evet (Yaprak kilit; VFS G/Ç dışı) | Süreç başına FD open/close/read/write/lseek ve `exit_current` temizliği (`0..=2` stdio) | 4 | **ZORUNLU (`IrqMutex` yaprak)** |
| `SERVICE_MANAGER` | `src/service.rs` | `IrqMutex<ServiceManager>`| Hayır | Ring-3 servis kaydı, keşfi, yeniden başlatma | 4 | Standart (`IrqMutex`) |
| `SOCKET_TABLE` | `src/net_socket.rs` | `spin::Mutex<SocketTable>` | Hayır | Ağ soket syscall'ları (`SOCKET_FD_BASE = 1024`) | 4 | Standart (`spin::Mutex`) |
| `STATE` (Cap Core)| `src/cap.rs` | `IrqMutex<Option<CoreState>>`| Evet (Timer `expire_lent_capabilities` -> `revoke`) | Cap create, transfer, lend, grant, revoke, syscall | 5 | **ZORUNLU (IrqMutex)** |
| `LEND_EXPIRIES` | `src/cap.rs` | `IrqMutex<BTreeMap<..>>` | Evet (Timer IRQ) | `lend`, `expire_lent_capabilities` | 5 | **ZORUNLU (IrqMutex)** |
| `PERMISSION_MANAGER`| `src/permission.rs` | `spin::Mutex<PermissionManager>` | Hayır | Süreç izin kaydı/denetimi (syscall/service bağlamı) | 5 | Standart (`spin::Mutex`) |
| `TLB_SHOOTDOWN_LOCK`| `src/smp.rs` | `spin::Mutex<()>` | Hayır (`IF=1` zorunlu; `IF=0` `DEFERRED_TLB_SHOOTDOWN` kullanır) | SMP IPI TLB shootdown serileştirme | 6 | Standart (`spin::Mutex`, `IF=1`) |
| `RUN_QUEUES` | `src/smp.rs` | `[IrqMutex<PerCpuRunQueue>; 8]` | Evet (Reschedule IPI/Timer) | SMP work stealing, enqueue/dequeue | 6 | **ZORUNLU (IrqMutex)** |
| `CPU_STATES` | `src/smp.rs` | `IrqMutex<[PerCpuState; 8]>` | Evet (Timer/Watchdog) | Heartbeat, APIC keşfi, AP çevrimiçi durumu | 6 | **ZORUNLU (IrqMutex)** |
| `PROCESS_LIST` | `src/task/mod.rs` | `spin::Lazy<spin::Mutex<BTreeMap<u64, String>>>` | Hayır | Süreç adı listesi (spawn/teardown/shell) | 6 | Standart (`spin::Mutex`) |
| `KILLED_PROCESSES` | `src/task/mod.rs` | `spin::Lazy<IrqMutex<Vec<u64>>>` | Evet (`exit_current` / `recover_user_fault`) | Sonlandırılan PID kuyruğu (`crash_reporter`) | 6 | **ZORUNLU (IrqMutex)** |
| `SCHEDULER` | `src/task/process/mod.rs` | `IrqMutex<Scheduler>` | Evet (Timer IRQ `timer_tick`) | Thread switch, process spawn/exit, sleep queue | 7 | **ZORUNLU (IrqMutex - YAPRAK)** |

## 3. Bulgular ve Güvenlik İlkeleri

1. **SCHEDULER Yaprak Kilit İlkesi ve `PENDING_EXIT_FINISH`:**
   `SCHEDULER` kilidi tutulduğu anda başka hiçbir alt sistem kilidi alınamaz. Bu nedenle `exit_current()` içindeki kaynak temizleme işlemleri (`destroy_process_cspace`, `cleanup_process_fds`, `hangup_channel_for_pid`, adres alanı imhası) `SCHEDULER` kilidi bırakıldıktan sonra çağrılır. Ayrıca çıkan sürecin `on_cpu` temizliği ve ebeveyn uyandırması `PENDING_EXIT_FINISH` (`src/task/process/scheduler.rs:62`, `[AtomicU64; MAX_CPUS]`) üzerinden `jump_to_initial` sonrasında yeni yığında tamamlanır.
2. **Kilitsiz IPI İşleyicileri ve `DEFERRED_TLB_SHOOTDOWN`:**
   `handle_tlb_shootdown_ipi` (`0xFD`) ve `handle_reschedule_ipi` (`0xFC`) (`src/smp.rs:300-330`, `src/interrupts.rs:115-130`) hiçbir spin/IRQ kilidi almaz. `IF=0` bağlamından (`#PF` CoW veya `IrqMutex` içi) `tlb_shootdown()` çağrıldığında `TLB_SHOOTDOWN_LOCK` (`src/smp.rs:276`) alınmaz; yalnızca yerel TLB temizlenir ve `DEFERRED_TLB_SHOOTDOWN` (`src/smp.rs:334`, `AtomicBool`) işaretlenerek sonraki `IF=1` noktasında tam yayın (`flush_deferred_tlb_shootdown`) yapılır.
3. **Kayıp Uyanma ve Kilit Sıralaması:**
   Koşul kilitleri (`IrqMutex`) tutulurken `SCHEDULER.lock()` alınarak süreç `WaitQueue`'ya kaydedilir (`prepare_wait`), ardından önce `SCHEDULER`, sonra koşul kilidi bırakılır ve `schedule()` çağrılır. Bu sıra hiyerarşiye (Seviye 2/3/4 -> Seviye 7) tam uyumludur.
4. **Assert Doğrulaması:**
   `schedule()` fonksiyonuna giriş yapıldığında `irq_locks_held() == 0` olduğu assert edilerek yaprak kilit kuralının çiğnenmediği her context switch'te matematiksel olarak doğrulanır.
5. **İstisna (Exception) Bağlamında Kalan Heap ve Kilit Kullanımları (v2.0 / `e779ff1`):**
   - `kernel/src/interrupts.rs` içindeki `#SS`, `#GP`, `#AC` ve `#PF` kullanıcı hatası yollarından `alloc::format!` kaldırılıp yığın tabanlı sabit boyutlu `StackBuf<96>` kullanılmıştır.
   - `recover_user_fault()` (`kernel/src/interrupts.rs:451`) `crate::task::process::current_process_info_noalloc()` (`kernel/src/task/process/lifecycle.rs:645`) çağırır; bu fonksiyon `SCHEDULER` (`IrqMutex`) kilidi altında `p.name` baytlarını `[u8; 32]` yığın tamponuna kopyalar ve `LockedHeap` üzerinde hiçbir tahsisat yapmaz (ardından `interrupts::enable()` ve `exit_current()` çalışır).
   - **Kalan küçük madde:** `page_fault_handler` içindeki CoW (`CAUSED_BY_WRITE`) dalı `memory::handle_cow_fault` (`kernel/src/memory.rs:744-749`) üzerinden `COW_PAGES` (`IrqMutex`) altında `BTreeMap::remove` çağırarak `BTreeMap` düğümünü `LockedHeap` üzerinde serbest bırakabilir.
   - `allocator::ALLOCATOR` (`LockedHeap`), `SOCKET_TABLE` (`kernel/src/net_socket.rs:71`), `DMA_REGIONS` (`kernel/src/dma_region.rs:226`), `PERMISSION_MANAGER` (`kernel/src/permission.rs:127`), `TLB_SHOOTDOWN_LOCK` (`kernel/src/smp.rs:276`) ve `PROCESS_LIST` (`kernel/src/task/mod.rs:8`) `spin::Mutex` kullanmaktadır (yalnızca IRQ-dışı `IF=1`/process/init bağlamında alınırlar). `PROCESS_FD_TABLES` (`kernel/src/fd.rs:208`) ise `IrqMutex` yaprak kilidi kullanır.
