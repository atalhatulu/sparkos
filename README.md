# SparkOS

Rust ile `no_std` / `no_main` olarak geliştirilen deneysel x86_64 işletim sistemi.
Capability/IPC altyapısı, süreç başına özel kullanıcı sayfa tabloları, SPFS ve grafik masaüstü içerir.

> **Güncel durum (2026-11-27, `e779ff1`):** v2.0 Faz A–C ve güvenlik denetimi (`audit-fix-v2`) tamamlanmıştır:
> donanımsal SMAP (`stac`/`clac`, `-cpu max`), SMP (BSP+AP LAPIC, kilitsiz IPI TLB shootdown + `DEFERRED_TLB_SHOOTDOWN`, per-CPU AP çizelgeleme ve önleme),
> süreç başına `PROCESS_FD_TABLES` (`SOCKET_FD_BASE = 1024`), `task/process/` modülerleştirme ve Ring-3 IPC yankı çifti (`ServiceManager` yeniden başlatma) aktiftir.
> Compositor ve yerleşik masaüstü uygulamalarının esas mantığı hâlen kernel içinde (`legacy-desktop`) çalışır.
> Aşağıdaki Freeze bölümleri geçmiş aşamaların kayıtlarını içerir; tam userspace mikroçekirdek veya biçimsel güvenlik kanıtı olarak okunmamalıdır.
> Doğrulama kapsamı, kilit disiplini ve teknik borç: [Hardening notları](docs/HARDENING.md), [Sertleştirme durumu](docs/HARDENING_STATUS.md), [Onarım planı](docs/SPARKOS_ONARIM_PLANI.md).

---

## 1. Mimari Genel Bakış

SparkOS’un hedefi capability tabanlı bir mikroçekirdektir. Aşağıdaki diyagram hedef servis ayrımını gösterir; mevcut masaüstü ve bazı sürücüler henüz Ring 0 içindedir.

```text
+-------------------------------------------------------------------------------+
|                             KULLANICI ALANI (RING 3)                          |
|  +-------------+  +-------------+  +-------------+  +-----------------------+ |
|  |   keysvc    |  |   serdrv    |  |   netdrv    |  |        netsvc         | |
|  |  (Klavye)   |  |   (Seri)    |  |  (RTL8139)  |  |     (UDP Soket)       | |
|  +------+------+  +------+------+  +------+------+  +-----------+-----------+ |
|         |                |                |                     |             |
|  +------+----------------+----------------+---------------------+-----------+ |
|  |              Masaüstü & Grafik Katmanı: wm, displaysvc, sh               | |
|  +------------------------------------+-------------------------------------+ |
+---------------------------------------|---------------------------------------+
                                        | (Syscall: IPC, Capability, Shmem)
+---------------------------------------v---------------------------------------+
|                            ÇEKİRDEK ALANI (RING 0)                            |
|  +-------------------------------------------------------------------------+  |
|  |                       Capability & CSpace Sistemi                       |  |
|  |          - Nesne Yaşam Döngüsü, Hiyerarşik İptal (Cascading Revocation) |  |
|  +-------------------------------------------------------------------------+  |
|  +------------------------------------+ +----------------------------------+  |
|  |       SMP Per-CPU Çizelgeleyici     | |      Bellek & Sayfalama          |  |
|  | - Bağımsız Per-CPU Kuyrukları       | | - Per-Process CR3 İzolasyonu     |  |
|  | - Deadlock-Free Work-Stealing      | | - IPI TLB Shootdown (0xFD)       |  |
|  | - Düşük Güç HLT Uyku Yönetimi       | | - Virtual Memory Reclaim         |  |
|  +------------------------------------+ +----------------------------------+  |
|  +------------------------------------+ +----------------------------------+  |
|  |     Intel IOMMU (VT-d) Sürücüsü    | |    Servis & Bağımlılık Yöneticisi|  |
|  | - İkinci Seviye Sayfa Çevirimi (TE)| | - Topolojik Başlatma Sırası      |  |
|  | - DMA Bellek İzolasyonu (Domain 1) | | - Çökme İzolasyonu & Devre Kesici|  |
|  +------------------------------------+ +----------------------------------+  |
+-------------------------------------------------------------------------------+
```

---

## 2. Temel Sistem Yetenekleri

### A. Güvenlik ve Capability Modeli (CSpace)
- **Doğrudan İşaretçi Yasağı:** Kullanıcı alanı süreçleri ham fiziksel veya mantıksal adreslere doğrudan erişemez. Tüm kaynaklar (bellek, DMA alanı, G/Ç portları, IPC uç noktaları) birer `CapHandle` üzerinden korunur.
- **Hiyerarşik İptal (Cascading Revocation):** Bir ana capability iptal edildiğinde (revoke), ondan türetilmiş tüm alt izinler (lending/delegation) anında ve atomik olarak geçersiz kılınır.
- **Port ve Bellek İzolasyonu:** `sys_ioperm` ve `SYS_MAP_DMA` çağrıları capability doğrulamasından geçmeden donanıma erişim sağlayamaz.

### B. Donanımsal DMA İzolasyonu: Intel IOMMU (VT-d)
- **İkinci Seviye Sayfa Tablosu (SLPT):** RTL8139 ağ kartı gibi G/Ç aygıtlarının doğrudan ana belleğe rastgele yazmasını engellemek için 48-bit 4-seviyeli donanımsal sayfa çevirimi aktif edilmiştir (`Translation Enable = 1`).
- **Domain İzolasyonu:** Aygıtlar kendilerine atanmış izole etki alanlarına (Domain 1) kısıtlanır. Yetkisiz DMA erişim denemeleri donanım seviyesinde yakalanır ve çekirdek çökmesi olmadan savuşturulur (`Fault Reason 0x07`).

### C. SMP Çok Çekirdekli Çizelgeleme ve Work-Stealing
- **BSP + AP LAPIC ve Per-CPU Kuyrukları:** AP çekirdekler Long Mode, TSS, SMEP/SMAP ve LAPIC başlatma sonrasında bağımsız `PerCpuRunQueue` ve per-CPU zamanlayıcı döngüsüne katılır.
- **IPI Tabanlı TLB Shootdown ve Önleme (Preemption):** Sayfa eşleme iptallerinde `0xFD` (`TLB_SHOOTDOWN_VECTOR`) IPI vektörüyle kilitsiz ACK tabanlı TLB temizliği (`IF=0` bağlamları için `DEFERRED_TLB_SHOOTDOWN`) ve `0xFC` (`RESCHEDULE_IPI_VECTOR`) ile AP önlemesi (`ap_reschedule_from_ipi`) çalışır.
- **Deadlock-Free Work-Stealing:** Yerel kuyruğu boşalan işlemci, akran çekirdeklerin kuyruklarından blokajsız `try_lock()` ile kuyruğun arkasından (`pop_back()`) iş çalar. Kuyruk sahibi ise önden (`pop_front()`) çalışarak önbellek yerelliğini korur.
- **Boşta Kalma (Idle HLT):** Sistem genelinde iş kalmadığında çekirdekler meşgul bekleme (busy-spin) yapmaz; doğrudan düşük güç durumuna (`hlt`) geçer.

### D. Servis Yöneticisi ve SPFS v2 Dosya Sistemi
- **Topolojik Başlatma Sıralaması:** Bağımlılık grafı doğrulanarak servisler doğru sırayla ayağa kaldırılır. Döngüsel bağımlılıklar reddedilir.
- **Hata Kurtarma ve Devre Kesici (Flapping Circuit Breaker):** Çöken servisler `always_restart` politikasıyla yeniden başlatılır; kısa sürede art arda çöken servisler için otomatik devre kesici devreye girer.
- **SPFS v2 Dosya Sistemi:** 64-bayt hizalı Inode yapısı, doğrudan ve tek/çift dolaylı (single/double indirect) blok adresleme, POSIX izin bitleri ve atomik blok geri kazanımı.

### E. Geliştirici SDK'sı (`libspark`)
- Kullanıcı alanı uygulamaları için `no_std` uyumlu standart kütüphane (`libspark`).
- ABI başlık dosyaları (`sparkos_abi.h`), bağımsız ELF bağlayıcı scriptleri (`app.ld`) ve `spark` CLI geliştirici aracı.

---

## 3. Mimari Dondurma (Freeze) Geçmişi

| Freeze | Kapsam ve Başlıca Bileşenler | Invariant Sayısı | Durum |
| :--- | :--- | :---: | :---: |
| **Freeze #1** | Çekirdek Güçlendirme, Preemption, CR3/CSpace Teardown, ELF Loader | 50 | Tamamlandı |
| **Freeze #2** | Per-Client IPC, RTL8139 Ring 3 DMA, Terminal STDIO, `waitpid` | 100 | Tamamlandı |
| **Freeze #3** | Display Server, Shmem Surface, Pencere Yöneticisi (Z-Order, Focus) | 145 | Tamamlandı |
| **Freeze #4** | SPFS v2 Storage Engine, Inode v2, Indirect Block Allocation | 175 | Tamamlandı |
| **Freeze #5** | Servis Yöneticisi, Bağımlılık Grafı, Paket Yöneticisi (`pkg`) | 230 | Tamamlandı |
| **Freeze #6** | Intel IOMMU (VT-d) DMA İzolasyonu, Donanımsal Fault Recovery | 258 | Tamamlandı |
| **Freeze #7** | SMP TLB Shootdown, Per-CPU Queues, Work-Stealing, Idle HLT | **265** | **Aktif (Donduruldu)** |

---

## 4. Derleme ve Çalıştırma

### Gereksinimler
- Rust `nightly` derleyicisi (`rust-src`, `llvm-tools-preview` bileşenleri ile)
- `cargo-bootimage` (`cargo install bootimage`)
- `qemu-system-x86_64`

### Derleme
```bash
# Çekirdek imajını derle
cargo bootimage --manifest-path kernel/Cargo.toml

# Çekirdek içi regresyon testleriyle derle
cargo bootimage --manifest-path kernel/Cargo.toml --features kernel-regression

# Ring-3 SDK ELF fixture'larını üret ve doğrula (sdk_hello, sdk_ipc_fs_slice, sdk_ipc_server, sdk_ipc_client)
./tools/build_sdk_apps.sh
```

### QEMU ile Çalıştırma ve Regresyon Testi (SMP + IOMMU + SMAP Desteğiyle)
```bash
# Doğrudan QEMU başlatma (-cpu max ile SMEP/SMAP etkin)
qemu-system-x86_64 \
  -M q35,kernel-irqchip=split \
  -cpu max \
  -device intel-iommu \
  -drive format=raw,file=target/x86_64-unknown-none/debug/bootimage-sparkos.bin,index=0,media=disk \
  -drive format=raw,file=disk.img,index=1,media=disk \
  -serial stdio \
  -display none \
  -m 256M \
  -netdev user,id=net0 \
  -device rtl8139,netdev=net0 \
  -smp 2

# Headless QEMU regresyon paketi (39 [REGRESSION] PASS + [REGRESSION] ALL PASS kontrolü)
python3 tools/qemu_smoke.py \
  --image target/x86_64-unknown-none/debug/bootimage-sparkos.bin \
  --disk disk.img \
  --output /tmp/qemu_regression \
  --regression \
  --cpus 2 \
  --memory 256M
```

### Konak Birim ve Değişmez (Invariant) Testlerini Koşma
```bash
# 919 konak testi
cd host-tests
cargo test -- --test-threads=1
```

### Mimari Bağımlılık Sınırı Denetimi
```bash
./tools/check_deps.sh
```

---

## 5. Dizin Yapısı

```text
sparkos/
├── Cargo.toml                  # Workspace tanımı (spark-abi, libspark, kernel)
├── kernel/
│   ├── Cargo.toml
│   └── src/                    # Mikroçekirdek kaynak kodları
│       ├── main.rs             # Çekirdek giriş noktası ve boot dizisi
│       ├── smp.rs              # SMP başlatma, TLB shootdown, work-stealing
│       ├── iommu.rs            # Intel VT-d IOMMU sürücüsü ve SLPT yönetimi
│       ├── cap.rs              # CSpace ve Capability güvenlik çekirdeği
│       ├── memory.rs           # Bellek yönetimi, sayfa tabloları, FramePool, CoW
│       ├── sec_mem.rs          # SmapGuard (stac/clac) ve copy_from_user / copy_to_user
│       ├── interrupts.rs       # IDT, LAPIC/IOAPIC, syscall_entry ve IPI dağıtımı (0xFC/0xFD)
│       ├── task/process/       # Modüler süreç ve çizelgeleyici alt modülleri
│       │   ├── mod.rs          # Process, SCHEDULER ve genel API
│       │   ├── scheduler.rs    # Scheduler, timer_tick, schedule, AP önleme
│       │   ├── lifecycle.rs    # Süreç oluşturma, exec_elf_proc, exit_current, waitpid
│       │   ├── signals.rs      # POSIX sinyal sabitleri, iletim ve maskeler
│       │   ├── wait_queue.rs   # Sıfır-tahsisatlı WaitQueue ve uyku kuyruğu
│       │   └── stress.rs       # Deadlock stres testi ve masaüstü başlatıcı
│       ├── ipc.rs              # Eşzamansız mesajlaşma kanalları
│       ├── service.rs          # Servis bağımlılık grafı ve süreç denetimi
│       ├── fs.rs               # SPFS v2 dosya sistemi ve VFS katmanı
│       ├── wm.rs               # Pencere yöneticisi ve olay yönlendirme
│       ├── regression.rs       # 31 çekirdek/IOMMU/SDK/SMP QEMU regresyonu
│       └── regression_harden.rs# 8 sertleştirme (SMAP/FD/ABI/CoW/Socket) QEMU regresyonu
├── spark-abi/                  # Ortak syscall numaraları, errno ve CapError ABI'si
├── libspark/                   # Ring-3 no_std kullanıcı alanı kütüphanesi
├── host-tests/                 # 919 konak birim ve değişmez testi
├── sdk/                        # Kullanıcı alanı uygulama geliştirme kiti
│   ├── headers/                # C ABI başlık dosyası (sparkos_abi.h)
│   ├── linker/                 # Bağımsız ELF linker scripti (app.ld)
│   ├── libspark_ui/            # Kullanıcı alanı UI bileşenleri
│   ├── spark                   # SDK CLI geliştirici aracı
│   └── examples/               # 10 örnek uygulama (cat, echo, gui-demo, gui-showcase, hello, ipc_echo_client, ipc_echo_server, ipc_fs_slice, ls, terminal)
├── fixtures/                   # Önceden derlenmiş Ring-3 ELF'ler (hello.elf, sdk_hello.elf, sdk_ipc_fs_slice.elf, sdk_ipc_server.elf, sdk_ipc_client.elf vb.)
├── tools/                      # build_sdk_apps.sh, check_deps.sh, qemu_smoke.py, mkfs_spfs.py, fsck_spfs.py vb.
├── docs/                       # Mimari, kilit, sertleştirme ve onarım planı belgeleri
└── TECHNICAL_DEBT.md           # Teknik borç takibi ve v2.0 maddeleri
```

---

## 6. Lisans
Bu proje eğitim, araştırma ve güvenli işletim sistemi tasarımı amacıyla geliştirilmiştir.
