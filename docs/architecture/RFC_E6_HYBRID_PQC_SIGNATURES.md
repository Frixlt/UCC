# RFC: Гибридная постквантовая подпись `ML-DSA-87 + Ed25519` для Trusted E6 Registry

- **Статус:** Approved / Mandatory for `v1.2.0 GA` (Issue #48, реализовано в `tools/ucc-e6-registry` и `scripts/check_arch_docs.py`)
- **Связанный контракт v1.2.0 GA:** `STAND.TRUSTED-E6`, `STAND.EVIDENCE` (Issue #39, #40, #48, #62 — гибрид `ML-DSA-87 + Ed25519`, `schema_version = 3`)
- **Область действия:** `tools/ucc-e6-registry` (изолированный workspace `tools/Cargo.toml`; корневой `Cargo.lock` не затрагивается по `STAND.GRAPH` / `C07, C13`)

## 1. Мотивация и граница доверия

В релизе **`v1.2.0 GA`** (Issues #39, #40, #48, #62) `tools/ucc-e6-registry` и release-gate верификация `scripts/check_arch_docs.py` переводятся на обязательную **гибридную постквантовую подпись `ML-DSA-87 + Ed25519`** (`schema_version = 3`: NIST FIPS 204 категория безопасности 5 через `ml-dsa 0.1.2` + RFC 8032 через `ed25519-dalek 3.0.0` / `curve25519-dalek >= 5.1.0`) со строгой проверкой **обеих** подписей (`AND`) и хранением исключительно публичных композитных trust anchors.

## 2. Версионированный канонический конверт (`schema_version = 3`)

### 2.1. Идентификатор алгоритма и защита от downgrade

- `E6_REGISTRY_SCHEMA_VERSION = 3`
- Доменные разделители: `UCC-E6-RECORD-V3`, `UCC-E6-BUNDLE-V3`, `UCC-E6-UPGRADE-V2-TO-V3` и `UCC-RELEASE-EVIDENCE-V3` (используется `scripts/check_arch_docs.py` + `ucc-e6-verify`)
- Поле `signature_algorithm` фиксируется значением `"hybrid-ed25519-ml-dsa-87"` и включается в начало length-prefixed канонического байтового payload **обеих** подписей (algorithm binding). Это исключает подмену алгоритма (algorithm substitution) и отбрасывание одной из подписей (stripping attack).

### 2.2. Формат публичного ключа и подписей

- **`SigningKeyRecord`** (v3) хранит композитный публичный ключ:
  - `ed25519_public_key_hex`: 64 строчных hex-символа (32 байта)
  - `ml_dsa_87_public_key_hex`: 5184 строчных hex-символа (2592 байта по FIPS 204)
  - `key_fingerprint_sha256`: `SHA-256(lp("ed25519") || pk_ed25519 || lp("ml-dsa-87") || pk_mldsa87)`, где `lp(x) = u64_be(len(x)) || x` (8-байтный big-endian префикс длины)
  - Неизменяемые метаданные: `owner_role`, `created_at_epoch`, `expires_at_epoch`, `allowed_capability_prefixes`.
  - Монотонно изменяемое состояние жизненного цикла: `status` (`Active` → `RotatedOut` → `Revoked`), `revocation_reason`.
- **`HybridSignature`** (v3) в `SignedEvidenceRecord` и `RegistryBundle`:
  - `ed25519_signature_hex`: 128 строчных hex-символов (64 байта)
  - `ml_dsa_87_signature_hex`: 9254 строчных hex-символа (4627 байт по FIPS 204)
- **Правило верификации (строгое логическое `И`):**
  1. Проверка `schema_version == 3` и `signature_algorithm == "hybrid-ed25519-ml-dsa-87"`.
  2. Проверка жизненного цикла ключа (существует, не `Revoked`, в окне `[created_at_epoch, rotated_at_epoch]`, не истёк по `expires_at_epoch`, `capability_id` входит в `allowed_capability_prefixes`; для бандлов — `allowed_capability_prefixes.is_empty()`).
  3. Строгая проверка Ed25519 (`VerifyingKey::verify_strict`) над `canonical_payload`.
  4. Проверка ML-DSA-87 (`FIPS 204 ML-DSA.Verify` со строго фиксированным пустым контекстом `ctx = b""` — для кросс-бэкендной совместимости с `aws-lc-rs` и `ml-dsa`; доменное разделение обеспечивается префиксом `UCC-E6-*-V3` внутри `canonical_payload`).
  5. Запись/бандл считается валидным **только** если прошли **обе** криптографические проверки.

### 2.3. Миграция и защита от отката (`v2 → v3` Upgrade / Anti-Downgrade)

1. `v1` (dev HMAC-SHA256) — уже запрещён fail-closed начиная с `schema_version = 2` (Issue #39).
2. **Переходный конверт `UCC-E6-UPGRADE-V2-TO-V3`:**
   - Выпускается выделенный переходный бандл с монотонным `registry_epoch > current_epoch`, содержащий новые композитные `SigningKeyRecord` (v3) (и сохраняющий все исторические `RotatedOut`/`Revoked` `v2`-якоря через версионированный enum `VersionedKeyRecord::{V2, V3}`, чтобы исключить снятие отзывов).
   - Канонический payload переходного конверта покрывает **оба** поля `ml_dsa_87_public_key_hex` и `ed25519_public_key_hex` и подписывается: (а) текущим активным неограниченным `v2`-ключом (доказывая преемственность от доверенного корня) и (б) self-attestation гибридной `v3`-подписью нового ключа.
   - Исторические `v2`-записи либо переподписываются новым `v3`-ключом до перехода, либо отбрасываются после перехода в строгий `v3`-режим.
3. **Durable Anti-Downgrade Floor (`C05` / `C10`):**
   - После успешного применения `v3` верификатор обязан атомарно сохранять пару `(registry_epoch, min_schema_version = 3)` в durable-хранилище (fsync); при холодном старте любые `v2`-бандлы отклоняются fail-closed.

### 2.4. Канонический payload релизных доказательств (`canonical_evidence_payload`)

Для релизных evidence-записей `schema_version = 3` (доменный разделитель `UCC-RELEASE-EVIDENCE-V3`, проверяемых `scripts/check_arch_docs.py` + `ucc-e6-verify`) подписываемый байтовый буфер `canonical_evidence_payload` формируется детерминированной конкатенацией:

1. **Базовые обязательные поля (фиксированный порядок):**
   `lp("UCC-RELEASE-EVIDENCE-V3") || u32_be(schema_version) || lp(signature_algorithm) || lp(requirement_id) || lp(target_release) || lp(workflow) || lp(status) || lp(release_revision) || lp(artifact_path) || lp(artifact_sha256) || lp(signer_key_id)`,
   где `lp(x) = u64_be(len(utf8(x))) || utf8(x)`, а `u32_be(3)` — 4-байтный big-endian идентификатор `schema_version`.
2. **Опциональные length-prefixed поля расширения (candidate-manifest evidence records):**
   Для записей доказательств, привязанных к кандидатному манифесту релиза (`schema_version = 3`), в конец `canonical_evidence_payload` в строго фиксированном порядке дописываются присутствующие (не-`null`) опциональные поля в виде тегированных пар `lp(field_name) || lp(field_value)`:
   - `tested_source_tree_sha`: `lp("tested_source_tree_sha") || lp(tested_source_tree_sha)` — 40-символьный hex Git SHA протестированного дерева исходного кода (криптографически привязывает post-source-tree evidence к `source_tree_sha` манифеста).
   - `target_triple`: `lp("target_triple") || lp(target_triple)` — целевой triple сборки/платформы (криптографически привязывает evidence к `target_triple` манифеста).
   - `component_digest`: `lp("component_digest") || lp(component_digest)` — 64-символьный hex SHA-256 дайджест переиспользуемого компонента (криптографически привязывает evidence к `component_digest` записи `reused_components` манифеста).
   - `tested_subject_sha256`: `lp("tested_subject_sha256") || lp(tested_subject_sha256)` — 64-символьный hex SHA-256 дайджест протестированного субъекта/артефакта (`UCC-19` payload-coverage привязка).
   - `subject_digests`: `lp("subject_digests") || lp(type_tag) || ...` — канонически сериализованная коллекция дайджестов протестированных субъектов (`UCC-19`):
     - если `list`: `lp("list") || u64_be(len) || lp(item_0) || ...` для элементов `sorted(str(x))`;
     - если `dict`: `lp("dict") || u64_be(len) || lp(k_0) || lp(str(v_0)) || ...` для ключей `sorted(str(k))`;
     - для прочих типов: `lp("other") || lp(repr(val))`.
3. **Побайтовая обратная совместимость:**
   - Если любое из пяти опциональных полей расширения отсутствует в записи или равно `null`, соответствующая секция `lp(field_name) || ...` **не добавляется** в payload. При отсутствии всех пяти полей `canonical_evidence_payload` остаётся **побайтово идентичным** базовому формату `schema_version = 3`.
   - Тегирование именем поля (`lp(field_name)`) в сочетании с фиксированным каноническим порядком и 8-байтным big-endian length-prefix исключает неоднозначность границ, подмену одного опционального поля другим и отбрасывание полей после подписания.

## 3. Сравнение кандидатов зависимостей

Оценка выполнена по актуальным версиям `crates.io` под MSRV репозитория (`1.89`), allowlist лицензий `deny.toml` (совместимость с `GPL-3.0-or-later`) и матрицу сборок (Linux x86_64/aarch64, Windows MSVC/GNU, Nix offline).

| Критерий | `aws-lc-rs` (`1.19.0`) | `ml-dsa` (`0.1.2`, RustCrypto) | `fips204` (`0.5.0`) |
| :--- | :--- | :--- | :--- |
| **Алгоритмы** | ML-DSA-44 / 65 / 87 + Ed25519 | ML-DSA-44 / 65 / 87 (FIPS 204) | ML-DSA-44 / 65 / 87 (FIPS 204) |
| **Лицензия** | `aws-lc-rs` + `aws-lc-sys 0.47.0`: `ISC AND (Apache-2.0 OR ISC)` (совместима с `deny.toml`). **Внимание:** фича `fips` тянет `aws-lc-fips-sys 0.14.4` с `AND OpenSSL`, которая **заблокирована `deny.toml` и несовместима с `GPL-3.0-or-later`**. | `Apache-2.0 OR MIT` (совместима с `deny.toml`) | `MIT OR Apache-2.0` (совместима с `deny.toml`) |
| **MSRV** | `1.71.0` (`<= 1.89`, OK) | `1.87` (`<= 1.89`, OK) | `1.85` (`<= 1.89`, OK) |
| **Статус аудита** | Высокий (AWS-LC, C/ASM ядро; FIPS 140-3 только в `aws-lc-fips-sys`) | Независимого аудита пока нет (явно указано авторами) | Формального независимого аудита нет |
| **Нативный тулчейн** | Non-FIPS: C-компилятор (+ NASM на Windows x86_64); FIPS (`aws-lc-fips-sys`): дополнительно **`Go` + `cmake` + `bindgen`** | **Нет** (100% чистый Rust; только Cargo-зависимости `sha3`, `zeroize` и т.д.) | **Нет** (100% чистый Rust; только Cargo-зависимости) |
| **Сборка Linux / Windows / Nix** | C/ASM сборка усложняет offline-вендоринг и Windows MSVC CI | Идентична `ed25519-dalek`, нулевые нативные/системные зависимости | Нулевые нативные/системные зависимости |
| **Изоляция `Cargo.lock`** | Только `tools/Cargo.lock` (не влияет на prod `Cargo.lock`) | Только `tools/Cargo.lock` | Только `tools/Cargo.lock` |

### Размер и вычислительная стоимость (ML-DSA-87 + Ed25519)

- **Публичный ключ:** `32 B` (Ed25519) + `2592 B` (ML-DSA-87) = **`2624 B`** (`5248` hex-символов).
- **Подпись на запись/бандл:** `64 B` (Ed25519) + `4627 B` (ML-DSA-87) = **`4691 B`** (`~4.6 KiB`, `9382` hex-символа).
- **Время проверки:** ~40 µs (Ed25519) + ~250–400 µs (ML-DSA-87) ≈ **< 0.5 ms на запись** — для реестра из десятков/сотен аппаратных записей E6 и редких обновлений накладные расходы пренебрежимо малы.

## 4. Утверждённое решение о принятии (Approved Adoption Decision — Mandatory for `v1.2.0 GA`)

1. **Обязательное требование `v1.2.0 GA` (не переносится на `v1.3`/`v2.0`):** стандарт **`schema_version = 3`** (`hybrid-ed25519-ml-dsa-87`, `ctx = b""`) утверждён и внедрён как обязательное требование `v1.2.0 GA` для `tools/ucc-e6-registry` и release-gate проверки в `scripts/check_arch_docs.py` (через CLI-верификатор `ucc-e6-verify`).
2. **Выбранный стек зависимостей (изолирован в `tools/Cargo.lock`, корневой `Cargo.lock` не затронут):**
   - **`ml-dsa 0.1.2`** (RustCrypto, `Apache-2.0 OR MIT`, MSRV `1.87 <= 1.89`, 100% чистый Rust без нативных C/ASM/Go/NASM зависимостей — одинаково собирается на Linux, Windows MSVC/GNU и Nix offline) — реализация NIST FIPS 204 ML-DSA-87.
   - **`ed25519-dalek 3.0.0`** + явно закреплённый **`curve25519-dalek >= 5.1.0`** (`BSD-3-Clause`, MSRV `1.85 <= 1.89`, закрывает `RUSTSEC-2026-0620` #62) + `zeroize 1.9.2` — строгая проверка RFC 8032 (`verify_strict`, отказ от слабых и неканонических точек).
   - Использование `aws-lc-fips-sys` (`AND OpenSSL`) в `GPL-3.0-or-later` бинарниках по-прежнему запрещено политикой `deny.toml`.
3. **Fail-closed anti-downgrade:**
   - Легаси-бандлы и записи `schema_version = 1` (HMAC) и `schema_version = 2` (Ed25519-only), а также попытки algorithm substitution (`"ed25519"`) или удаления одной из подписей отклоняются fail-closed.
   - Персистентный `DurableTrustFloor { min_schema_version: 3, last_registry_epoch }` защищает от отката после холодного старта; миграция с `v2` на `v3` допускается исключительно через двойно-подписанный конверт `UCC-E6-UPGRADE-V2-TO-V3` с сохранением истории отзывов (`VersionedKeyRecord::{V2, V3}`).
