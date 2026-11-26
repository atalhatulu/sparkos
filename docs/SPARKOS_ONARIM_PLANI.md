# SparkOS Onarım ve Tamamlama Planı

**Başlangıç Commit:** `6407016` (`main`)
**Tarih:** 2026-11-19
**Durum:** Aşama 1 tamamlandı ve doğrulandı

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

## Aşama 2 — Konak Testleri (`cap_test`), CI Entegrasyonu ve IOMMU Tamamlama
- [ ] `scratch/cap_test` test paketini git-izli test paketine taşıyıp `kernel/src/*` yollarını güncellemek ve `.github/workflows/kernel-ci.yml` içine bağlamak
- [ ] `kernel/src/iommu.rs` önceden kayıtlı DMA bölgelerinin gerçek haritalanması, unmap / IOTLB invalidate ve `expect` yerine hata dönüşü
- [ ] `Cargo check` ve QEMU regresyonlarını GitHub CI ile senkronize etmek

---

## Aşama 3 — Mimari Kapsam Kararı ve Dikey Dilim Tamamlama
- [ ] **Karar:** Seçenek A (Tek-çekirdekte kararlı v1.0 + gerçek Ring-3 SDK ELF'leri / tek servis dikey dilimi `fssvc`) vs Seçenek B (Gerçek SMP B1–B4: `ProcessSlot`, `IntrusiveRunQueue`, AP zamanlayıcı katılımı, gerçek çok çekirdek TLB shootdown)
- [ ] Seçilen kapsamın uçtan uca gerçek çekirdek testleriyle doğrulanması

---

## Aşama 4 — Modülerleştirme, Ölü Kod Temizliği ve Sürüm Hazırlığı
- [ ] 3.900+ satırlık `kernel/src/task/process.rs` dosyasının mantıksal alt modüllere ayrılması ve ölü makine-kodu demo fonksiyonlarının temizlenmesi
- [ ] İşlevsiz `legacy-net` / `legacy-fs-inkernel` feature kapılarının ya gerçek ayrım haline getirilmesi ya temizlenmesi (**Faz 3 denetim notu:** `kernel/Cargo.toml` içinde `default = ["legacy-desktop", "legacy-net", "legacy-fs-inkernel"]` olarak tanımlıdırlar, ancak `kernel/src` içinde hiçbir `cfg(feature = "legacy-net")` veya `cfg(feature = "legacy-fs-inkernel")` kullanımı yoktur; hiçbir modülü veya kod yolunu kapılamamaktadırlar.)
- [ ] `FD_TABLE` (`kernel/src/fd.rs`) hâlâ süreç başına değil tekil küresel 256 yuvalı tablodur (Faz 3'te `0..=2` stdio için ayrılmıştır); süreç başına FD tablosuna geçiş Aşama 4 kapsamındadır.
- [ ] `SYS_WAITPID` ham `proc.exit_code` değerini döndürdüğü için çıkış kodu ile negatif errno (`-ENOENT`, `-EAGAIN`) arasında olası çakışma mevcuttur (Faz 3'te mevcut `regression-hello` uyumluluğu için korunmuştur).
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
