# SparkOS Onarım ve Tamamlama Planı

**Başlangıç Commit:** `6407016` (`main`)  
**Güncel Commit:** `91e312f` (`main` — entegrasyon sonrası doğrulandı)  
**Tarih:** 2026-11-27  
**Durum:** Aşama 1–3, Faz A–C (v2.0), `auditor-v2` + `audit-fix-v2`, kapsamlı denetim onarımları (9 KRİTİK + YÜKSEK/ORTA/DÜŞÜK) ve `/bin/{hello,echo,cat,ls}` Ring-3 ELF + gerçek SPFS terminal/shell yürütmesi tamamlandı ve doğrulandı

## Tespit Edilen Canlı Kırılmalar ve Ek Kök Nedenler (Aşama 1'de Giderildi)
1. `HEAD` (`6407016`) üzerinde `qemu_smoke.py --regression` ilk Ring-3 `sys_exit(0)` (`regression-hello`, pid 16) sırasında `exit_current()` içindeki `ProcessState::Exiting` + `timer_tick()` önleme yarışı nedeniyle zaman aşımına düşüyordu.
2. `int 0x80` kesme kapısı (`IF=0`) olarak kurulu olduğu için `WM`/`VFS` `SleepMutex::lock` `IF == 1` doğrulamasını ihlal ediyordu; `syscall_entry` ayrıca caller-saved yazmaçları ve 16-bayt yığın hizalamasını tam korumuyordu.
3. `SleepMutex::lock` `prepare_wait` sonrasında `compare_exchange_weak` kullanıyor ve `SleepMutexGuard` yanlış şekilde `Send` işaretliydi; `IrqMutex` iç içe kilit bırakmada erken kesme açma riskine sahipti.
4. `MemObject::new` kısmi çerçeve hatasında çerçeve sızdırıyor ve `mem_create` hata yollarında çifte kota iadesi yapıyordu. `memory.rs` ilk 8 KiB (`USER_ADDR_BASE..+0x2000`) için W^X istisnası barındırıyordu.
5. `smp.rs` AP çekirdeklerini `0x8F00` geçici trampoline yığınıyla başlatıp ardından `0x8000` sayfasını `CR3`'ten kaldırıyor ve `ap_kernel_entry` kesmeleri açmadan sonsuz spin yapıyordu.
6. `sdk/examples/*`, `sdk/spark`, `sdk/headers/sparkos_abi.h`, `libspark::ErrorCode` çalışma alanı ayrımı sonrasında kırılmıştı; `libspark` koşulsuz `alloc` gerektirdiği için `#[global_allocator]` olmadan derlenemiyor ve `lib_userspace.rs` global `_start` sembol çakışması yaratıyordu.
7. **Doğrulama sırasında yakalanan iki derin çekirdek yarışı daha düzeltildi:**
   - `schedule_internal` içinde `drop(s)` ile `switch_context` arasında kesmeler erken açılıyor (`24b7b0: sti`) ve `switch_context`/`jump_to_initial` `popfq` komutunu `CR3`/`RSP` değişiminden önce çalıştırıyordu (2 CPU testinde `timer_handler iretq` `#GP` üretti).
   - `wm.rs::destroy_window` içinde süreç `SCHEDULER` altında `Exited` işaretlenmeden önce `release_process_address_space` çağrılıyor ve `SCHEDULER` yaprak kilidi tutulurken harici kilitler alınıyordu (2 CPU testinde Window 2 kapanışında CR3 use-after-free kilitlenmesi üretti).

---

## Aşama 1 — Acil Çekirdek, Kilit, Bellek, SMP Parkı ve SDK/ABI Onarımı
- [x] **1.1** `kernel/src/task/process.rs`: `exit_current()` / `timer_tick()` / `schedule_internal()` önleme yarışı ve `on_cpu` erken temizleme onarımı
- [x] **1.2** `kernel/src/interrupts.rs`: `int 0x80` Trap Gate (`IF=1`), tam yazmaç koruma ve 16-bayt yığın hizalaması
- [x] **1.3** `spark-abi/src/lib.rs` & `kernel/src/syscall.rs`: negatif errno dönüş sabitleri (`ENOSYS_RET` vb.), `FIRST_EXEC_PIDS` için `IrqMutex` + 1024 üst sınırı, `SYS_POLL_EVENT` dinamik `InputEvent` boyutu
- [x] **1.4** `kernel/src/sync.rs`, `kernel/src/smp.rs`, `kernel/src/irq_mutex.rs`: `SleepMutex` `waiters` sayacı, strong `compare_exchange`, `!Send` guard, iç içe `IrqMutex` `irq_restore_if` güvenliği
- [x] **1.5** `kernel/src/mem_object.rs`, `kernel/src/memory.rs` (+18 çağrı yeri), `kernel/src/smp.rs`: `MemObject` sızıntı/çifte iade onarımı, tam W^X (ilk 8 KiB istisnasının kaldırılması), AP kalıcı yığın (`mov rsp, [0x8188]`) ve güvenli `hlt` parkı
- [x] **1.6** `Cargo.toml`, `sdk/examples/*`, `sdk/spark`, `libspark/*`, `sdk/headers/sparkos_abi.h`: workspace `exclude` listesi, örnek bağımlılık yolları, `libspark` `alloc` ve `standalone-entry` feature kapıları (`_start` çakışma çözümü), POSIX errno uyumu ve C ABI eşitlemesi
- [x] **1.7** `kernel/src/irq_mutex.rs`, `kernel/src/task/process.rs`, `kernel/src/wm.rs`: `GenericIrqGuard::unlock_keep_irqs_disabled`, `switch_context`/`jump_to_initial` `CR3`+`RSP` sonrası `popfq`, `exit_current` son seçim öncesi `cli`, `wm::destroy_window` önce `Exiting`/`exited` işaretleme ve yaprak kilit dışına kaynak temizliği
- [x] **1.8** `docs/LOCKS.md`, `docs/HARDENING_STATUS.md`, `docs/testing/negative_control_scheduler_spin_mutex.md` güncellemeleri ve tam doğrulama matrisi

---

## Aşama 2 — Konak Testleri (`host-tests`), CI Entegrasyonu ve IOMMU Tamamlama
- [x] **`7acbf65` (`5da045a`):** `scratch/cap_test` test paketi git-izli `host-tests/` paketine taşındı (917 birim ve değişmez testi), `kernel/src/*` yolları güncellendi ve `.github/workflows/kernel-ci.yml` içine bağlandı.
- [x] **`e8a0372` (`fe8f261`):** `kernel/src/iommu.rs` ve `kernel/src/dma_region.rs` içinde Domain 1 SLPT haritalama/unmap/IOTLB invalidation, OOM geri alma (rollback), dinamik BDF keşfi ve `expect` yerine hata dönüşü tamamlandı (`regression.rs` içinde IOMMU SLPT testi eklendi).
- [x] **`7acbf65`, `fe968e7`:** `check_deps.sh`, 917 konak testi, `cargo check` matrisi, 8 SDK örneği + `tools/build_sdk_apps.sh` ve QEMU 2-CPU / 1-CPU regresyonları `.github/workflows/kernel-ci.yml` ile senkronize edildi.

---

## Aşama 3 — Mimari Kapsam Kararı, Çekirdek Sertleştirme ve Dikey Dilim Tamamlama
- [x] **Karar (Seçenek A):** Tek-çekirdekte kararlı v1.0 + gerçek Ring-3 SDK ELF'leri / dikey dilim (`ipc_fs_slice`) seçildi ve tamamlandı (`5e08d35`, `fe968e7`, `1f98366`). Seçenek B (tam çok çekirdekli SMP B1–B4: `ProcessSlot`, `IntrusiveRunQueue`, AP zamanlayıcı katılımı, çok çekirdekli TLB shootdown) v2.0 kapsamına bırakıldı.
- [x] **3.1 Çekirdek Sertleştirme (`5e08d35`):** `kernel/src/sec_mem.rs` sayfa-sayfa `read_user_cstr` doğrulaması, `sys_open` `DESTROY` hakkı ve `0..=2` stdio fd rezervasyonu, negatif errno dönüşleri, IPC/WM/FS/Net/Input dispatcher'larında arayan kimliği (`caller_pid`) ve hata yayılımı, istisna bağlamında `StackBuf<96>`, ve `kernel/src/regression_harden.rs` (4 sertleştirme regresyonu) eklendi.
- [x] **3.2 Ring-3 SDK Dikey Dilimi (`fe968e7`):** `libspark` syscall ABI'si düzeltildi; `sdk/examples/ipc_fs_slice` (8. SDK örneği) ve `tools/build_sdk_apps.sh` eklendi; `fixtures/sdk_hello.elf` ve `fixtures/sdk_ipc_fs_slice.elf` gerçek çekirdek QEMU regresyonuna bağlandı.
- [x] **3.3 Güvenlik Denetimi & Audit-Fix (`1f98366` / `9add028`):**
  - **0 KRİTİK** bulgu.
  - **2 YÜKSEK** bulgu (2/2 düzeltildi): `handle_cow_fault` üzerinde `PageTableFlags::NO_EXECUTE` zorunluluğu (+ `regression_harden.rs` doğrulaması) ve `exit_current()` içindeki `SCHEDULER` yaprak kilit sırası ihlalinin giderilmesi.
  - **5 ORTA** bulgu (**4/5 düzeltildi**: `RTL8139_DEV` `IrqMutex` sarmalaması, `map_user_phys_range_in_cr3` alt sınır & çakışma kontrolü, `COMP_OP_CREATE_SURFACE` gerçek slot VMA adresi, `recover_user_fault`/`current_process_info_noalloc` ile istisna bağlamında heap tahsisatının kaldırılması; kalan **1/5**: `SYS_GETAFFINITY` `Some(None)` durumunda `u64::MAX` dönüşü bilinen v2.0 ABI maddesi olarak `TECHNICAL_DEBT.md` içine işlendi).

---

## Aşama 4 — Faz A–C (v2.0) ve `auditor-v2` / `audit-fix-v2` (`e779ff1`)

### Faz A — Modülerleştirme, Ölü Kod Temizliği, Süreç Başına FD ve ABI (`4a90813`, `a94a0c0`)
- [x] **A.1 Süreç Modülerleştirme (`cabae68`):** `kernel/src/task/process.rs` mantıksal alt modüllere bölündü (`kernel/src/task/process/{mod,scheduler,lifecycle,signals,wait_queue,stress}.rs`) ve ölü makine-kodu demo yardımcıları temizlendi.
- [x] **A.2 Ölü Feature Temizliği:** `kernel/Cargo.toml` içindeki işlevsiz `legacy-net` ve `legacy-fs-inkernel` feature kapıları kaldırıldı (yalnızca aktif `legacy-desktop` korundu).
- [x] **A.3 Süreç Başına `FD_TABLE` (`de3aebf`, `902d7ea`):** Tekil küresel tablo yerine süreç başına `PROCESS_FD_TABLES` (`kernel/src/fd.rs`) izolasyonu kuruldu; `exit_current` içinde süreç FD temizliği ve `lseek` izolasyonu `regression_harden.rs` ile doğrulandı.
- [x] **A.4 ABI Temizliği (`de3aebf`):** `SYS_WAITPID` dönüşü `0x7FFF_FFFF` ile 31-bit maskelendi, `SYS_GETAFFINITY` "Any CPU" için `AFFINITY_ANY = u32::MAX as u64` sabitini kullanır hale getirildi ve `CapError::to_errno_ret()` eklendi.

### Faz B — Donanımsal SMAP ve Ring-3 Servis Çifti (`6673c59`, `162ea35`)
- [x] **B.1 Donanımsal SMAP (`b63c125`):** `init_cpu_security` (`CR4.SMAP`), `SmapGuard` (`stac`/`clac`) ve `copy_from_user` / `copy_from_user_vec` / `copy_to_user` (`kernel/src/sec_mem.rs`) etkinleştirildi; tüm `validate_user_ptr` çağrı yerleri güvenli kopya yardımcılarına taşındı ve `-cpu max` altında `EFLAGS.AC == 0` doğrulandı.
- [x] **B.2 Ring-3 IPC Yankı Çifti & Supervisor (`971ac7d`):** `sdk/examples/ipc_echo_server` (`fixtures/sdk_ipc_server.elf`) ve `sdk/examples/ipc_echo_client` (`fixtures/sdk_ipc_client.elf`) eklendi; iki süreçli Ring-3 IPC, capability zayıflatma ve `ServiceManager` çökme/yeniden başlatma döngüsü doğrulandı.

### Faz C — Tam Çok Çekirdekli SMP B1–B4 (`f993a42`)
- [x] **C.1–C.4 AP LAPIC/IPI, Kilitsiz TLB Shootdown & AP Önleme (`8c55417`):** AP LAPIC başlatma, `TLB_SHOOTDOWN_VECTOR` (`0xFD`) + `RESCHEDULE_IPI_VECTOR` (`0xFC`), kilitsiz IPI işleyicileri, `TLB_SHOOTDOWN_LOCK` + `IF=0` bağlamları için `DEFERRED_TLB_SHOOTDOWN`, `create_kernel_process_pinned` ve `ap_reschedule_from_ipi` ile AP CPU 1 zamanlama & önleme tamamlandı.

### `auditor-v2` + `audit-fix-v2` (`8c99a0a`, `dcae4a3`, `e779ff1`)
- [x] **v2.0 Denetim Bulguları (#1–#10, #12):** `SOCKET_FD_BASE = 1024` + cap close + errnos, `libspark` `sysapi`/`ErrorCode`, `iommu` temizliği ve IOTLB sıralaması, `check_deps.sh` `mem_object` kuralı, `user::map_user_image` `PHYS_OFFSET` yazımı, `handle_cow_fault` `NO_EXECUTE` + çerçeve temizliği ve `exit_current` `PENDING_EXIT_FINISH` tamamlandı; `tools/check_deps.sh` 20 kuralla 0 ihlal verdi.

---

## Doğrulama Kayıtları (Aşama 1)
- `./tools/check_deps.sh`: BASARILI (21 kural, 31 Grup A dosyası, 56 geçerli referans, 0 izinsiz ters bağımlılık).
- `cargo check -p sparkos --no-default-features`, `cargo check -p sparkos`, `cargo check -p sparkos --features kernel-regression`: 0 hata, 0 uyarı.
- `cargo check -p spark-abi`, `cargo check -p libspark`, `cargo check -p libspark --features alloc`: 0 hata.
- `sdk/examples/{cat,echo,gui-demo,gui-showcase,hello,ls,terminal}` (`cargo check --offline --target-dir /tmp/sparkos_sdk_verify`): 7/7 geçti.
- `sdk/examples/hello` (`cargo rustc --release --target x86_64-unknown-none` + `sdk/linker/app.ld`): ELF64 `Entry point address: 0x40000000`, `.text` (`R E`), `.rodata` (`R`) ile temiz bağlandı.
- `cargo bootimage --manifest-path kernel/Cargo.toml --features kernel-regression`: 0 hata, 0 uyarı (`target/x86_64-unknown-none/debug/bootimage-sparkos.bin`).
- QEMU 2 vCPU / 256 MiB (`tools/qemu_smoke.py --regression`) 3/3 ardışık koşum:
  - `run1`, `run2`, `run3` her birinde 24/24 `[REGRESSION] PASS`, `[REGRESSION] ALL PASS`, `[AP] CPU 1: online, TSS loaded (STR=0x28), SMEP active (CR4=0x20)`, `[SMP] AP CPU 1 Long Mode startup confirmation: true (Marker: 0x11112222)`, `[DESKTOP] First frame presented.`, 0 `PANIC`/`FATAL`/`GPF`/`ASSERT`/`ihlali` (`max_irq_off_cycles`: 56720484, 9272952, 19132056).
- QEMU 1 vCPU / 128 MiB (`tools/qemu_smoke.py --regression --cpus 1 --memory 128M`):
  - 24/24 `[REGRESSION] PASS`, `[REGRESSION] ALL PASS`, `[DESKTOP] First frame presented.`, 0 `PANIC`/`FATAL`/`GPF`/`ASSERT`/`ihlali` (`max_irq_off_cycles`: 13828392).

---

## Doğrulama Kayıtları (Faz A–C & `audit-fix-v2`, `e779ff1` itibarıyla)

| Doğrulama Alanı | Komut / Araç | Kapsam ve Sonuç |
|---|---|---|
| **Mimari Bağımlılık Sınırı** | `./tools/check_deps.sh` | BAŞARILI (20 kural, 37 Grup A dosyası, 53 geçerli referans, 0 ihlal) |
| **Konak Test Paketi** | `cd host-tests && cargo test -- --test-threads=1` | **919/919** test geçti |
| **SDK Örnekleri (10/10)** | `cargo check` + `./tools/build_sdk_apps.sh` | `cat`, `echo`, `gui-demo`, `gui-showcase`, `hello`, `ipc_echo_client`, `ipc_echo_server`, `ipc_fs_slice`, `ls`, `terminal` (10/10) + `fixtures/{sdk_hello,sdk_ipc_fs_slice,sdk_ipc_server,sdk_ipc_client}.elf` |
| **QEMU Regresyon (2-CPU & 1-CPU)** | `tools/qemu_smoke.py --regression` | **39/39** `[REGRESSION] PASS` (31 `regression.rs` + 8 `regression_harden.rs`) + `[REGRESSION] ALL PASS` |
| **Donanımsal SMAP (`-cpu max`)** | `qemu-system-x86_64 -cpu max` + `regression_harden.rs` | `CR4.SMAP` etkin, `SmapGuard` (`stac`/`clac`), `copy_from_user_vec` ve çıkışta `EFLAGS.AC == 0` doğrulandı |
| **Q35 + Intel VT-d (IOMMU)** | `qemu-system-x86_64 -M q35,kernel-irqchip=split -device intel-iommu` | Domain 1 SLPT map/lookup/unmap, OOM rollback ve yetkisiz DMA reddi doğrulandı |
| **Deadlock-Stress & Masaüstü Denemesi** | `tools/qemu_desktop_trial.py` / deadlock-stress | Kilit sıralaması ihlali ve kilitlenme olmadan masaüstü kare sunumu doğrulandı |

---

## Doğrulama Kayıtları (Denetim Onarımları & Gerçek Ring-3 `/bin` ELF'leri, `91e312f` itibarıyla)

- **Gerçek `/bin/{hello,echo,cat,ls}` ve Terminal/Shell Entegrasyonu:**
  - `sdk/examples/{hello,echo,cat,ls,terminal}` + `tools/build_sdk_apps.sh` ile 8 ayrı Ring-3 ELF (`fixtures/sdk_{hello,echo,cat,ls,terminal,ipc_fs_slice,ipc_server,ipc_client}.elf`, giriş `0x40000000`, sıfır `RWE`) üretildi ve `kernel/src/fs.rs` (`SEEDED_BINARIES`) içine bağlandı.
  - `kernel/src/terminal_app.rs` (`cwd = "/"`, `ls`/`cd`/`mkdir`/`touch`/`cat`/`rm` gerçek `crate::fs::*` çağrıları, `exec <path>` + `/bin/<name>` kısayolu ve `waitpid` temizliği) ve `kernel/src/shell.rs` (`exec`/`run` bare `/bin/<name>` çözümü) güncellendi.
  - `kernel/src/regression.rs` içine `real_bin_elfs_regression()` eklendi (`/bin/{hello,echo,cat,ls}` Ring-3 ELF yürütmesi, `status == 0` ve 0-frame sızıntı doğrulaması).

| Doğrulama Alanı | Komut / Araç | Kapsam ve Sonuç |
|---|---|---|
| **Mimari Bağımlılık Sınırı** | `./tools/check_deps.sh` | BAŞARILI (20 kural, 37 Grup A dosyası, 53 geçerli referans, 0 ihlal) |
| **Konak Test Paketi** | `cd host-tests && cargo test -- --test-threads=1` | **928/928** test geçti (0 failed, 0 ignored) |
| **SDK Örnekleri & Derleme** | `cargo check` (10/10) + `./tools/build_sdk_apps.sh` | 10/10 `sdk/examples/*` geçti; 8/8 ELF üretildi (giriş `0x40000000`, sıfır `RWE`) |
| **QEMU Regresyon (2-CPU/256M)** | `tools/qemu_smoke.py --regression --cpus 2 --memory 256M` | **48/48** `[REGRESSION] PASS` + `[REGRESSION] ALL PASS` |
| **QEMU Regresyon (1-CPU/128M)** | `tools/qemu_smoke.py --regression --cpus 1 --memory 128M` | **48/48** `[REGRESSION] PASS` + `[REGRESSION] ALL PASS` |
| **Donanımsal SMAP (`-cpu max`)** | `qemu-system-x86_64 -cpu max -smp 2 -m 256M` | `CR4.SMAP` etkin, **48/48** `[REGRESSION] PASS` + `[REGRESSION] ALL PASS` |
| **Masaüstü Denemesi (TCG)** | `tools/qemu_desktop_trial.py --accel tcg` | Kilitlenme/hata olmadan masaüstü kare sunumu doğrulandı |
