# План реализации до UCC 2.0.0 GA

План рассчитан на полный объём [83 обязательных требований](REQUIREMENTS_TRACEABILITY.toml) (`47` для `1.2.0`: `40 verified`, `7 open`; `36` для `2.0.0`, включая `v1.3`-требования hardening/UI; `14` крейтов в `crates/`, `26` гейтов `G-*`). Эксперимент закрывает собственный feasibility gate. Статус технологии может смениться на No-Go, а контракт, объём и целевой GA сохраняются. Promotion блокируется при missing / inconclusive / unsupported для обязательной ячейки. Preview с честно отключённым capability допускается отдельно от GA.

## Этапы, владельцы и обратимость

| Этап | Пререквизиты и критический путь | Параллельное владение и интерфейсы | Результат и exit | Миграция и откат |
|---|---|---|---|---|
| 0 · Нормативная фиксация | Exact SHA, внешний hardware evidence inventory и владелец release matrix. Утвердить C01–C13, ADR supersession и scope registry | Интегратор — registry/CI. Kernel — UAPI capability table. Core — DTO и outcomes. Stand — immutable fixture/version identity. GUI/Windows — platform targets | CI запущен на точном SHA и поддерживает negative gate. Все обязательные acceptance rows с доказуемой применимостью | Никаких wire/config изменений. Архивировать исторические планы с маппингом ID |
| 1 · Параллельные feasibility spikes | Подготовить доверенных lab runners и локальные OEM fixtures. Первые блокеры — OEM IT5571, Driver-in-VM, Linux/Windows fan, protected rollback, графический Rust CPU | Hardware/stand — G-IT5571/G-LINUX-VM/G-PLANT. Kernel/Windows — G-LINUX-FAN/G-WIN-FAN. GUI — G-GUI/G-D3COLD. Core/tooling — G-NUM/G-FENCE/G-JOURNAL | Результаты экспериментов с criteria, альтернативой, acceptance owner. Решение hardware/no-go до выбора quality claims | Изолированные прототипы без persistent API. Unknown оставляет соответствующий gate закрытым |
| 2 · M16 contract-first extraction | C01–C06, устойчивый baseline. Шов ExecutionPorts и совместимые transport adapters → физический арбитр → Saga | Daemon core — reducers/state/lease, Hardware — route map/endpoints, platform — D-Bus/Named Pipe, QA — fault witnesses | G-PROCESS/G-FENCE/G-JOURNAL; shadow read, golden IPC, independent safety interop. Один master per domain | Сначала shadow наблюдение, затем single-authority cutover per capability. При rollback quiesce и readback до переключения; fleet старого ABI остаётся в допустимом безопасном режиме |
| 3 · Полный Simulation Stand | Stage 2 APIs; параллельно Tier 0→1→OEM Tier 2, codegen/E6, plant/oracle и real guest. Критический путь — OEM boot + actual driver-in-VM + независимый HIL | Stand team owns scheduler/replay/virtual peripherals. Firmware team owns ISA/SoC/board/inputs. Independent verification owns oracle. GUI/IPC owners maintain shared DTO only | G-SIM/G-NUM/G-ORACLE/G-IT5571/G-PLANT/G-E6/G-INPUT/G-GUI/G-LINUX-VM/G-WIN-VM/G-HIL | Версионировать snapshot/trace, latest fixture importer gated. Archives remain readable per supported schema. Fallback implementation re-runs same criteria |
| 4 · **v1.2.0 GA** | Все строки 1.2.0 закрыты с exact signed evidence; G-RELEASE/G-PERF, одновременно Modes A/B/C, M16 и RC soak | Интегратор promotion, отдельный HIL owner подписывает применимость, packaging owner проверяет clean install | Linux + Windows full-stack stand, настоящий guest driver, OEM image, Rust graphical + TUI, 8000 Hz, complete stand | Opt-in Canary ≥7 дней с согласованным cohort. При дефекте закрыть rollout, вернуть совместимый подписанный пакет или безопасное ограничение по C05 |
| 4.5 · **v1.3 · DAL-A / Po10 Hardening & Layer Freeze** | Закрыты 14 P0 из Wave 12 (`v1.2.1`), переаттестованы `STAND.DRIVER`/`STAND.TIER2`, утверждён `docs/CODING_STANDARD.md` | Tooling — `clippy.toml` и `G-CODE-STD`; Formal — `Kani`/`Loom`/`fuzz` (`G-FORMAL`); QA — branch/MC-DC и `cargo-mutants` (`G-COVERAGE`); Maintainers — послойная заморозка `Layer 1→6` (`G-LAYER-FREEZE`) | Включён fail-closed `rc-gate` (`verify_revision=True` + обязательный `ucc-e6-verify`), легаси `Qt6` (`ucc-gui/`, `libucc-dbus/`, `CMakeLists.txt`) полностью удалён (`4ebc8e10`), реализованы `crates/ucc-ui` (Slint `1.19.1`, `gpu-femtovg` default + auto CPU fallback + dGPU battery protection) и `crates/ucc-i18n` (ICU4X `2.4`) по правилам 0/0/0/0 | Ratchet-гейты блокируют только новый долг и регрессии; legacy-слои выводятся поочерёдно через `G-LAYER-FREEZE` без остановки релизной линии |
| 5 · M17 и production GUI cutover | Доказательства v1.2/v1.3 плюс C06/C07/C14. Slint parity и OS sandbox spike могут идти ранее | SDK and plugin worker — WIT/core adapters/trust; GUI — 12 criteria, CPU path (≤500 LOC/файл, typed VM); Windows — SCM/session and WinRT | G-PLUGIN/G-WASM/G-GUI/G-WIN-L6/G-CODE-STD/G-FORMAL incremental; native/Declarative/External/Wasm positive/denied fixtures | Preview SDK explicitly versioned. Switch distro default only after parity. Legacy Qt6 already removed (`4ebc8e10`) |
| 6 · M18–M19 | Typed Device Broker and policy → Input Data Plane → Binding → Automation; opt-in замкнутый RAPL `PL1` thermal PID (`V2.THERMAL.PID`: `PowerThermalController` + `CoolingController` `energy_uj` feed-forward под `C03` + `ucc-hardware --restore-rapl` + `thermald` runtime conflict guard). Все четыре runtime готовы для dogfooding | Input owner — input acquisition and per-seat release. Automation owner — state/lease and explainability. Independent QA — faults and physical feedback | G-INPUT incl PenSample, isolate hotkey, нативные пользовательские сессии, app quotas and 4 reference plugins; G-D3COLD, G-WIN-FAN, G-COVERAGE и G-LAYER-FREEZE | Повторяемый profiles import/export; no auto re-enable stale leases; retire old router before next one gains rights |
| 7 · **v2.0.0 GA** | Все v2 строки и их v1.2 dependencies имеют evidence; `0 P0 / 0 P1 / 0 P2 / 0 P3` по `C14`. Windows L6 signed MSI and actual board, DOS/no-wake/energy coverage, functional Rust UI and stable SDK | Release owner signs per-platform binaries. Integration owns migration and clean cut of legacy. External SDK dogfood and independent HIL | G-WIN-L6/G-RELEASE/G-D3COLD/G-PERF/G-HIL/G-CODE-STD/G-FORMAL/G-COVERAGE/G-LAYER-FREEZE, sealed artifacts, fail-closed `rc-gate` и no Qt6 in final delivery | Phase 1.6→2.0 preview freeze and export, two major RC waves, test downgrade/rescue via C05. Security floors persist across package rollback |

Имена владельцев в таблице обозначают роли. Одному мейнтейнеру можно совмещать роли исполнения. Для существенного safety evidence независимость обеспечивается отдельными измерительным путём, corpus и проверяемой подписью источника. Ограничения lab, OEM licenses и Windows signed deployment входят в критический путь. Даты GA определяются измерениями.

## G-PROCESS

Те же production reducers проходят настольный сценарий, контроль причинности и реальную многопроцессную проверку. Golden проверяет payload, sentinel, `158` `#[zbus(name)]` D-Bus методов (`165` `pub async fn` реализаций, `177` `pub fn` всего) / `7` сигналов на двух именах и права каждого mutator. Receipt пройден хотя бы одним успешным действием и каждым классом отказа.

## G-FENCE

Искать две активные операции на физически общем домене. Модель и trace conformance покрывают terminal states, barrier tests — start/revoke/close/rearm. Reclaim до retire запрещается при late эффектах. [Доказательства](FEASIBILITY_AND_PROOF_MATRIX.md#f01).

## G-JOURNAL

Атомарные durable outcomes, ENOSPC и torn tail, no reissue неизвестных операций, отличимая компенсация. Проверять старый бинарник с новым UAPI и недоступным durable journal. [Доказательства](FEASIBILITY_AND_PROOF_MATRIX.md#f02).

## G-LINUX-FAN

Protected UAPI проходит no_std, ABI, guest и HIL. Независимый safety authority проходит dead-man, cold/hot suspend, late blocked transport и legacy compatibility. [Доказательства](FEASIBILITY_AND_PROOF_MATRIX.md#f03).

## G-WIN-VM

Матрица native MSVC/Linux seam отдельно. Нативный Service/Named Pipe/authorize/Session 0 PC, guest user switching/IPC/virtual HID/CLI/GUI. Сценарий выполняет известное observable действие. [Доказательства](FEASIBILITY_AND_PROOF_MATRIX.md#f08).

## G-HIL

Подписанный HIL с физическими источниками и positive control. На подходящих SKU — 72 ч soak Linux/Win11 на v2, 100 suspend/resume, 100 AC/BAT, 1000 profile transitions, driver restart и confirmed combined faults. Границы каждого теста определяет lab contract. Повтор на независимом measurement path. [Доказательства](FEASIBILITY_AND_PROOF_MATRIX.md#f16).

## G-NUM

Bit-exact vectors на x86_64/aarch64, stable clocks and fallible numerics, branch snapshot vs direct run. [Доказательства](FEASIBILITY_AND_PROOF_MATRIX.md#f06).

## G-SIM

Точные scopes Mode A/B/C, Tier 0/1 complete states and counters, injected failures, scripted E2E и migration snapshots. Проверить способность run выдать missing evidence, а также успешное действие E2E.

## G-IT5571

OEM Tier 2 подтверждён хотя бы для заявленной точной ревизии со всеми необходимыми peripherals и boot milestones. [Доказательства](FEASIBILITY_AND_PROOF_MATRIX.md#f04).

## G-E6

Offline parsers, signed artifact linking, независимый proof per capability, up/down/revocation. [Доказательства](FEASIBILITY_AND_PROOF_MATRIX.md#f07).

## G-PLANT

Independent train/holdout and OOD, declared uncertainty, energy/convergence and sample causality. [Доказательства](FEASIBILITY_AND_PROOF_MATRIX.md#f05).

## G-ORACLE

Пять verdict, non-vacuity, independent provenance, differential by violations/witness coverage. Исторический corpus каждый критический defect обнаруживает в изолированных моделях или регрессионных тестах. [Доказательства](FEASIBILITY_AND_PROOF_MATRIX.md#f09).

## G-LINUX-VM

Гость реально запускает release driver и production userland, контролирует ACPI AML, P0/PM, event source, ioctl compatibility/negative, authorization/virtual hardware. Обратный HIL comparison. [Доказательства](FEASIBILITY_AND_PROOF_MATRIX.md#f10).

## G-INPUT

Throughput и tail latency при 8000 Hz, overflow/lock/reconnect release, physical automation cycle, virtual and physical providers. [Доказательства](FEASIBILITY_AND_PROOF_MATRIX.md#f13).

## G-GUI

v1.2 Stand Rust interactive UI и TUI проходят Replay/Seek/Inspector on Linux and Windows. v2 production GUI проходит весь 12-пунктовый parity gate Wayland/X11/Win11. [Доказательства](FEASIBILITY_AND_PROOF_MATRIX.md#f11).

## G-PLUGIN

Native, External, Declarative и Wasm при изоляции и полном доверенном capability path. Device Broker, remediated direct handle scope, SDK evolution плюс четыре fixtures. [Доказательства](FEASIBILITY_AND_PROOF_MATRIX.md#f14).

## G-WASM

Native Windows и Linux worker с pinned compatible Component runtime, cancellation, JIT/AOT policy и sandbox signed package. [Доказательства](FEASIBILITY_AND_PROOF_MATRIX.md#f15).

## G-WIN-FAN

HIL подтверждает независимый bounded auto fallback из допустимого manual при hang/kill/standby. [Доказательства](FEASIBILITY_AND_PROOF_MATRIX.md#f12).

## G-WIN-L6

Все 10 критериев Windows L6 на Windows 11 и зафиксированной model matrix, WMI/HID/WinRT, service/session, S0ix, DCH NVML, MSI/Authenticode и безопасные обновления. G-WIN-FAN и G-D3COLD обязательны.

## G-D3COLD

Проверенный протокол атрибуции dGPU, launch/idle/poll/hotplug/monitor/MUX. [Доказательства](FEASIBILITY_AND_PROOF_MATRIX.md#f17).

## G-PERF

Воспроизвести согласованный v1 baseline CPU/RSS/PSS/wakeups/energy/IPC p50/p95/p99, workload saturation и suspend. Бюджет P0 зависит от board fail-safe. Сохранить исходные samples и образ окружения. [Доказательства](FEASIBILITY_AND_PROOF_MATRIX.md#f18).

## G-RELEASE

Exact-SHA gates, manifests, per-platform SBOM, provenance, SHA256, native packaging and upgrade/downgrade, signed attestations. Режим `rc-gate` обязан работать fail-closed (`verify_revision=True` и обязательный `ucc-e6-verify` без молчаливого пропуска подписи). В `CONSISTENCY_AUDIT_REGISTRY.md` — `0 P0 / 0 P1 / 0 P2 / 0 P3`. Ни один обязательный skip не эквивалентен Pass. Промоутить уже испытанные digest. [Доказательства](FEASIBILITY_AND_PROOF_MATRIX.md#f19).

## G-CODE-STD

Ratchet-проверка `docs/CODING_STANDARD.md` (DO-178C DAL-A / NASA Power-of-Ten подмножество), корневой `clippy.toml` (сейчас запрещены `Path::is_file` и `Path::exists`; расширение на `Path::is_dir`, сырые `std::fs`/`Instant::now` и `[workspace.lints.clippy]` выполняется по ratchet-плану), `#![forbid(unsafe_code)]` вне allowlist FFI/ядра, лимиты сложности (`файл ≤ 500 LOC`, `функция ≤ 60 LOC`, `CC ≤ 10`), строгий `CLOCK_HYGIENE`, `O_NOFOLLOW` во всех каталогах (`crates/`, `kernel/`, `tools/`), запрет `UseTree::Glob` в оракуле и zero-`sleep` тесты (`xtask test-hygiene`). [Доказательства](FEASIBILITY_AND_PROOF_MATRIX.md#f21).

## G-FORMAL

Текущий минимум: **`8` inline `#[kani::proof]` харнесов** (`5` в `crates/ucc-core/src/kani_proofs.rs`, `3` в `crates/ucc-daemon-core/src/kani_proofs.rs` под `#[cfg(kani)]`) и **`2` статических fuzz-corpus теста** (`crates/ucc-config/tests/config_and_import_fuzz_corpus.rs`, `crates/ucc-hardware/tests/metrics_and_ble_fuzz_corpus.rs`). Целевой `v2.0` включает изолированный `verification/` workspace (без загрязнения корневого `Cargo.lock`): `cargo-kani`, `loom`, `TLA+/TLC`, `cargo-fuzz`/LibFuzzer, `Miri` и `TSan`/`ASan`/`UBSan`. [Доказательства](FEASIBILITY_AND_PROOF_MATRIX.md#f22).

## G-COVERAGE

Блокирующий `cargo-llvm-cov --branch` (`v1.3`: ≥90% line / ≥80% branch на критическом контуре; `v2.0.0 GA`: ≥95% line / ≥90% branch / **100% MC-DC** на D1–D22), `cargo-mutants` kill-rate gate (`v1.3`: ≥85%; `v2.0.0 GA`: ≥92% по `ucc-core`/`ucc-contracts`/`ucc-daemon-core` и 0 выживших неэквивалентных мутантов в safety-critical модулях) и `dm-flakey`/`strace` доказательство для `M16` (`fsync` + parent-dir `fsync`). [Доказательства](FEASIBILITY_AND_PROOF_MATRIX.md#f23).

## G-LAYER-FREEZE

Последовательная заморозка `0 P0 / 0 P1 / 0 P2 / 0 P3` по слоям `Layer 1 (Kernel/Contracts) → Layer 2 (Daemon Core/Hardware) → Layer 3 (DBus/Lighting/Config) → Layer 4 (CLI/Desktop/Session/GNOME) → Layer 5 (Rust/Slint UI; Qt6 удалён `4ebc8e10`) → Layer 6 (xtask/Scripts/Packaging/Evidence)`. Слой считается замороженным только при `0/0/0/0` на независимом аудите, зелёных `G-CODE-STD`/`G-FORMAL`/`G-COVERAGE` и отсутствии незакрытых waivers.
