# SparkOS Onarım ve Tamamlama Planı

**Başlangıç Commit:** `6407016` (`main`)  
**Güncel Commit:** `1f98366` (`main`)  
**Tarih:** 2026-11-26  
**Durum:** Aşama 1, Aşama 2, Aşama 3 (Seçenek A) ve Güvenlik Denetimi Düzeltmeleri (Audit-Fix) tamamlandı ve doğrulandı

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

## Aşama 4 — Modülerleştirme, Ölü Kod Temizliği ve Sürüm Hazırlığı (v2.0)
- [ ] 3.933 satırlık `kernel/src/task/process.rs` dosyasının mantıksal alt modüllere ayrılması ve ölü makine-kodu demo fonksiyonlarının temizlenmesi
- [ ] İşlevsiz `legacy-net` / `legacy-fs-inkernel` feature kapılarının ya gerçek ayrım haline getirilmesi ya temizlenmesi (`kernel/Cargo.toml` içinde `default = ["legacy-desktop", "legacy-net", "legacy-fs-inkernel"]` olarak tanımlıdırlar, ancak `kernel/src` içinde hiçbir `cfg(feature = "legacy-net")` veya `cfg(feature = "legacy-fs-inkernel")` kullanımı yoktur)
- [ ] `FD_TABLE` (`kernel/src/fd.rs`) hâlâ süreç başına değil tekil küresel 256 yuvalı tablodur (`0..=2` stdio için ayrılmıştır); süreç başına FD tablosuna geçiş v2.0 kapsamındadır
- [ ] `SYS_WAITPID` ham `proc.exit_code` değerini döndürdüğü için çıkış kodu ile negatif errno (`-ENOENT`, `-EAGAIN`) arasında olası çakışma mevcuttur; `SYS_GETAFFINITY` "Any CPU" için `u64::MAX` döndürür (`EPERM_RET` veya ayrı sentinel yerine) ve `CapError::to_errno()` pozitif errno döndürür
- [ ] Seçenek B (tam çok çekirdekli SMP B1–B4) ve SMAP (`stac`/`clac`) tam entegrasyonu
- [ ] Tüm belge ve test metriklerinin son kodla %100 eşitlenmesi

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

## Doğrulama Kayıtları (Aşama 2–3, `1f98366` itibarıyla)

| Doğrulama Alanı | Komut / Araç | Kapsam ve Sonuç |
|---|---|---|
| **Mimari Bağımlılık Sınırı** | `./tools/check_deps.sh` | BAŞARILI (21 kural, 31 Grup A dosyası, 56 geçerli referans, 0 ihlal) |
| **Konak Test Paketi** | `cd host-tests && cargo test -- --test-threads=1` | **917/917** test geçti |
| **SDK Örnekleri (8/8)** | `cargo check` + `./tools/build_sdk_apps.sh` | `cat`, `echo`, `gui-demo`, `gui-showcase`, `hello`, `ipc_fs_slice`, `ls`, `terminal` (8/8) + `fixtures/sdk_hello.elf` & `fixtures/sdk_ipc_fs_slice.elf` |
| **QEMU Regresyon (2-CPU & 1-CPU)** | `tools/qemu_smoke.py --regression` | **31/31** `[REGRESSION] PASS` (27 `regression.rs` + 4 `regression_harden.rs`) + `[REGRESSION] ALL PASS` |
| **Q35 + Intel VT-d (IOMMU)** | `qemu-system-x86_64 -M q35,kernel-irqchip=split -device intel-iommu` | Domain 1 SLPT map/lookup/unmap, OOM rollback ve yetkisiz DMA reddi doğrulandı |
| **Deadlock-Stress & Masaüstü Denemesi** | `tools/qemu_desktop_trial.py` / deadlock-stress | Kilit sıralaması ihlali ve kilitlenme olmadan masaüstü kare sunumu doğrulandı |
