# NVIDIA Findings — исторические материалы upstream

Материалы унаследованы от UCC Revorked. Они описывают исследовательскую среду
RTX 5090 Laptop / NVIDIA 590.48.01 / Fedora 45 автора upstream и не являются
отчётом проверки нашего RTX 5080 Laptop или обещанием поддерживаемого API.
Экспериментальные probes не запускаются приложением и не входят в тесты релиза.
Текущие результаты: [docs/TESTING.md](../../TESTING.md).

## Main Findings Document
- **nvidia_undocumented_api_findings.md** - Comprehensive findings document with all discovered APIs, struct layouts, and arch limitations

## Probe Programs & Source Code (Historical External Stand Artifacts — Not Stored in Repo)

> **Примечание:** В каталоге `docs/research/nvidia/` хранятся только `README.md` и `nvidia_undocumented_api_findings.md`. Все перечисленные ниже `.c`-файлы, скомпилированные бинарники, списки символов и `.txt`-дампы являются историческими/архивными внешними артефактами исследовательского стенда автора upstream и **не хранятся в этом репозитории** (в `extra-fixtures/` и `stand-fixtures/` находятся только тестовые фикстуры репозитория: `nvml.c`, `open-ancestor.c`, `open-swap.c`).

### NVML Probes (архивные внешние артефакты стенда, не в репозитории)
- **deep_nvml_probe.c** / **deep_nvml_probe** *(внешний артефакт стенда, отсутствует в репозитории)* - Initial comprehensive NVML function scanner
- **nvml_fine_scan.c** / **nvml_fine_scan** *(внешний артефакт стенда, отсутствует в репозитории)* - Fine-grained NVML version/size scanner
- **nvml_scan2.c** / **nvml_scan2** *(внешний артефакт стенда, отсутствует в репозитории)* - Secondary NVML safe version scanner
- **nvml_detail.c** / **nvml_detail** *(внешний артефакт стенда, отсутствует в репозитории)* - NVML struct field dumper
- **nvml-symbols.txt** *(внешний артефакт стенда, отсутствует в репозитории)* - Extracted NVML library symbols

### NvAPI Probes (архивные внешние артефакты стенда, не в репозитории)
- **probe_nvapi.c** / **probe_nvapi** *(внешний артефакт стенда, отсутствует в репозитории)* - Initial NvAPI symbol enumeration
- **probe_nvapi_data.c** / **probe_nvapi_data** *(внешний артефакт стенда, отсутствует в репозитории)* - NvAPI raw data retriever
- **deep_nvapi.c** / **deep_nvapi** *(внешний артефакт стенда, отсутствует в репозитории)* - Comprehensive NvAPI function discovery with struct layout detection
- **nvapi-symbols.txt** *(внешний артефакт стенда, отсутствует в репозитории)* - Extracted NvAPI library symbols

### Exhaustive Scanners (архивные внешние артефакты стенда, не в репозитории)
- **clockboost_scan.c** / **clockboost_scan** *(внешний артефакт стенда, отсутствует в репозитории)* - Comprehensive ClockBoost API family brute-force scanner (10,000+ combinations)
- **deep_fields.c** / **deep_fields** *(внешний артефакт стенда, отсутствует в репозитории)* - Mystery function field layout dumper

### Utility (архивные внешние артефакты стенда, не в репозитории)
- **final_detail.c** / **final_detail** *(внешний артефакт стенда, отсутствует в репозитории)* - Final detailed field dump for remaining unknowns

## Output Files (Historical External Stand Artifacts — Not Stored in Repo)

### NVML Outputs (архивные внешние артефакты стенда, не в репозитории)
- **deep_nvml_output.txt** *(внешний артефакт стенда, отсутствует в репозитории)* - Initial NVML discovery output (153KB)
- **nvml_fine_scan_output.txt** *(внешний артефакт стенда, отсутствует в репозитории)* - Fine-scan results

### NvAPI & Combined Outputs (архивные внешние артефакты стенда, не в репозитории)
- **deep_nvapi_output.txt** *(внешний артефакт стенда, отсутствует в репозитории)* - Comprehensive NvAPI function discovery with parameters (68KB)
- **deep_fields_output.txt** *(внешний артефакт стенда, отсутствует в репозитории)* - Mystery function field dumps
- **nvml_scan2_output.txt** *(внешний артефакт стенда, отсутствует в репозитории)* - Secondary NVML scan results
- **nvml_detail_output.txt** *(внешний артефакт стенда, отсутствует в репозитории)* - NVML struct field details

## Organization (Original Upstream Stand Layout — External Archive)

**Source Files (.c)**: Probe programs written in C with NVML/NvAPI FFI bindings *(historical stand artifacts, not stored in repo)*
**Compiled Binaries**: Ready-to-run executables (compiled with GCC -O2) *(historical stand artifacts, not stored in repo)*
**Output Files (.txt)**: Raw output from probe execution *(historical stand artifacts, not stored in repo)*
**Symbol Lists**: Extracted function symbols from libraries *(historical stand artifacts, not stored in repo)*

## Key Discoveries

### Working NVML Functions (Undocumented)
- PerformanceModes (2052B, v1)
- MarginTemperature (8B, v1) 
- DynamicPstatesInfo (68B, v1)
- PowerMizerMode_v1 (12B, v1)

### Working NvAPI Functions (Undocumented)
- AllClockFrequencies (0xDCB616C3) - 264B, v1-3, supports ClockType parameter
- Voltage (0x465F9BCF) - 76B, v1 - **struct validated against LACT production code**
- ClientPowerTopology (0x60DED2ED) - 72B, v1
- PerfPoliciesGetStatus (0x3D358A0C) - 1360B, v1
- Thermals (0x65FE3AAD) - 168B, v2 - **used by LACT**
- Unknown 0x0D258BB5 - Reference clock data (88B v1, 104B v2 with extension)

### Confirmed Unavailable (Blackwell Architecture)
- ClockBoost family (GetClockBoostLock, GetClockBoostTable, GetVFPCurve, etc.)
- GetPstates20 (legacy Maxwell/Kepler API)
- CoolerInfo (laptop EC-controlled fans)

## Hardware / Environment

- **Target**: RTX 5090 Laptop
- **Architecture**: Blackwell (arch=10)
- **Driver**: NVIDIA 590.48.01
- **NVML Library**: libnvidia-ml.so.590.48.01 (2.2MB, 405 symbols)
- **NvAPI Library**: libnvidia-api.so.1 (724KB, nvapi_QueryInterface export)
- **OS**: Fedora 45
- **Compiler**: GCC 16.0.1

## Version Encoding

**NVML**: `(struct_size & 0x00FFFFFF) | (version_number << 24)`
**NvAPI**: `(struct_size & 0xFFFF) | (version_number << 16)`

## Related Project

**LACT**: Open-source GPU control daemon (Rust)
- Uses standard NVML via nvml_wrapper crate
- Uses only 2 undocumented NvAPI: thermals (0x65FE3AAD) and voltage (0x465F9BCF)
- Uses kernel RM ioctls for hardware info via /dev/nvidiactl
- nvapi.rs struct definitions validate our reverse-engineered layouts exactly
