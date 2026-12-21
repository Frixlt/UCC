# SPDX-License-Identifier: GPL-3.0-or-later
"""Standalone unittest/pytest packaging, CI, and GUI ldd invariant tests (N22, N32, R18, R19, M-EXT-10, M-PKG-06, M12.7, M13)."""
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import tempfile
import unittest
import yaml


def resolve_repo_root() -> Path:
    env_dir = os.environ.get('UCC_REPO_DIR')
    if env_dir and (Path(env_dir) / 'Cargo.toml').is_file():
        return Path(env_dir).resolve()
    drop_in = Path(__file__).resolve().parents[1]
    if (drop_in / 'Cargo.toml').is_file():
        return drop_in
    raise RuntimeError('Could not locate UCC repository root (set UCC_REPO_DIR or drop into tests/)')


SOURCE = resolve_repo_root()


def _tempdir_supports_exec() -> bool:
    with tempfile.TemporaryDirectory(prefix='ucc-exec-probe-') as probe_dir:
        probe = Path(probe_dir) / 'probe.sh'
        probe.write_text('#!/bin/sh\nexit 0\n', encoding='utf-8')
        probe.chmod(0o755)
        try:
            res = subprocess.run([str(probe)], capture_output=True, timeout=10)
            return res.returncode == 0
        except OSError:
            return False


def _exec_temp_dir(prefix: str = 'ucc-exec-') -> tempfile.TemporaryDirectory:
    if _tempdir_supports_exec():
        return tempfile.TemporaryDirectory(prefix=prefix)
    fallback_prefix = prefix if prefix.startswith('.') else f'.tmp_exec_test_{prefix}'
    return tempfile.TemporaryDirectory(dir=SOURCE, prefix=fallback_prefix)


class Repro1d07126ContribTest(unittest.TestCase):
    def test_r19_run_rust_interop_preserves_orig_home_and_toolchain(self):
        script = SOURCE / 'tests/run_rust_interop_test.sh'
        with _exec_temp_dir(prefix='ucc-r19-') as tmp:
            base = Path(tmp)
            orig_home = base / 'orig_home'
            cargo_bin_dir = orig_home / '.cargo/bin'
            cargo_bin_dir.mkdir(parents=True)
            fake_source = base / 'fake_repo'
            fake_source.mkdir()
            (fake_source / 'Cargo.toml').write_text('[workspace]\n')
            toolchain_log = base / 'toolchain.log'
            daemon_out = fake_source / 'target/debug/examples/interop_daemon'

            # Fake cargo in $ORIG_HOME/.cargo/bin that records RUSTUP_TOOLCHAIN and creates interop_daemon.
            fake_cargo = cargo_bin_dir / 'cargo'
            fake_cargo.write_text(
                f'#!/usr/bin/env bash\n'
                f'printf "%s" "${{RUSTUP_TOOLCHAIN:-<unset>}}" > "{toolchain_log}"\n'
                f'mkdir -p "{daemon_out.parent}"\n'
                f'printf "#!/usr/bin/env bash\\nexit 0\\n" > "{daemon_out}"\n'
                f'chmod +x "{daemon_out}"\n'
            )
            fake_cargo.chmod(fake_cargo.stat().st_mode | stat.S_IXUSR)

            fake_test_bin = base / 'fake_test_bin'
            fake_test_bin.write_text('#!/usr/bin/env bash\nexit 0\n')
            fake_test_bin.chmod(fake_test_bin.stat().st_mode | stat.S_IXUSR)

            env = {
                'HOME': str(orig_home),
                'PATH': '/usr/bin:/bin',
                'DBUS_SESSION_BUS_ADDRESS': 'unix:path=/tmp/fake-ucc-bus',
            }
            proc = subprocess.run(
                ['bash', str(script), str(fake_test_bin), str(fake_source)],
                env=env,
                capture_output=True,
                text=True,
                check=False,
                timeout=30,
            )
            self.assertEqual(
                proc.returncode,
                0,
                f'R19: run_rust_interop_test.sh failed to find cargo from original HOME/.cargo/bin:\n'
                f'stdout={proc.stdout}\nstderr={proc.stderr}',
            )
            self.assertTrue(toolchain_log.is_file(), 'R19: fake cargo in original HOME was never invoked')
            recorded_toolchain = toolchain_log.read_text(encoding='utf-8').strip()
            self.assertNotEqual(
                recorded_toolchain,
                'stable',
                'R19: run_rust_interop_test.sh forced RUSTUP_TOOLCHAIN=stable instead of respecting rust-toolchain.toml',
            )

    @staticmethod
    def _mask_rust_comments_and_literals(source: str) -> str:
        out = []
        n = len(source)
        i = 0
        while i < n:
            ch = source[i]
            nxt = source[i + 1] if i + 1 < n else ''
            # Line comment
            if ch == '/' and nxt == '/':
                while i < n and source[i] != '\n':
                    out.append(' ')
                    i += 1
                continue
            # Nested block comment
            if ch == '/' and nxt == '*':
                depth = 1
                out.extend((' ', ' '))
                i += 2
                while i < n and depth > 0:
                    if source[i] == '/' and i + 1 < n and source[i + 1] == '*':
                        depth += 1
                        out.extend((' ', ' '))
                        i += 2
                    elif source[i] == '*' and i + 1 < n and source[i + 1] == '/':
                        depth -= 1
                        out.extend((' ', ' '))
                        i += 2
                    else:
                        out.append('\n' if source[i] == '\n' else ' ')
                        i += 1
                continue
            # Raw string literal: r"...", r#"..."#, br#"..."#, cr#"..."#
            prev = source[i - 1] if i > 0 else ''
            is_ident_boundary = not (prev.isalnum() or prev == '_')
            if is_ident_boundary and (
                ch == 'r' or (ch in ('b', 'c') and nxt == 'r')
            ):
                j = i + (2 if ch in ('b', 'c') else 1)
                hashes = 0
                while j < n and source[j] == '#':
                    hashes += 1
                    j += 1
                if j < n and source[j] == '"':
                    j += 1
                    closing = '"' + ('#' * hashes)
                    end = source.find(closing, j)
                    end_idx = n if end == -1 else end + len(closing)
                    for k in range(i, end_idx):
                        out.append('\n' if source[k] == '\n' else ' ')
                    i = end_idx
                    continue
            # Regular or byte/c string literal
            if ch == '"' or (is_ident_boundary and ch in ('b', 'c') and nxt == '"'):
                start = i
                if ch != '"':
                    i += 1
                i += 1
                while i < n:
                    if source[i] == '\\' and i + 1 < n:
                        i += 2
                        continue
                    if source[i] == '"':
                        i += 1
                        break
                    i += 1
                for k in range(start, i):
                    out.append('\n' if source[k] == '\n' else ' ')
                continue
            # Char or byte char literal (avoid confusing lifetimes like 'a or 'static)
            if ch == "'" or (is_ident_boundary and ch == 'b' and nxt == "'"):
                q = i + 1 if ch == 'b' else i
                if q + 1 < n and source[q + 1] == '\\':
                    j = q + 2
                    while j < n:
                        if source[j] == '\\' and j + 1 < n:
                            j += 2
                            continue
                        if source[j] == "'":
                            j += 1
                            break
                        j += 1
                    for k in range(i, j):
                        out.append('\n' if source[k] == '\n' else ' ')
                    i = j
                    continue
                if q + 2 < n and source[q + 1] != '\n' and source[q + 2] == "'":
                    for k in range(i, q + 3):
                        out.append(' ')
                    i = q + 3
                    continue
            out.append(ch)
            i += 1
        return ''.join(out)

    @classmethod
    def _extract_balanced_rust_block(cls, source: str, header_pattern: str) -> tuple[str, str]:
        masked = cls._mask_rust_comments_and_literals(source)
        match = re.search(header_pattern, masked)
        if match is None:
            raise AssertionError(f'Pattern not found in Rust source: {header_pattern}')
        open_brace = match.end() - 1
        if masked[open_brace] != '{':
            raise AssertionError(f'Expected opening brace for pattern: {header_pattern}')
        depth = 0
        close_brace = None
        for idx in range(open_brace, len(masked)):
            if masked[idx] == '{':
                depth += 1
            elif masked[idx] == '}':
                depth -= 1
                if depth == 0:
                    close_brace = idx
                    break
        if close_brace is None:
            raise AssertionError(f'Unbalanced braces for pattern: {header_pattern}')
        return (
            source[open_brace + 1 : close_brace],
            masked[open_brace + 1 : close_brace],
        )

    def test_r18_sysfs_path_containment_does_not_silently_skip(self):
        rs_path = SOURCE / 'crates/ucc-hardware/tests/sysfs_path_containment.rs'
        content = rs_path.read_text(encoding='utf-8')
        raw_block, code_block = self._extract_balanced_rust_block(
            content,
            r'\bif\s+!shim_active\s*\{',
        )
        ld_preload = re.search(r'"LD_PRELOAD"', raw_block)
        self.assertIsNotNone(
            ld_preload,
            'R18: if !shim_active block must re-exec with LD_PRELOAD instead of silently skipping',
        )
        status_assert = re.search(
            r'\bassert!\s*\(\s*[A-Za-z_][A-Za-z0-9_]*\.status\.success\s*\(\s*\)',
            code_block[ld_preload.end() :],
        )
        self.assertIsNotNone(
            status_assert,
            'R18: if !shim_active block must assert re-exec child status.success()',
        )
        reexec_assert_end = ld_preload.end() + status_assert.end()
        early_return = re.search(r'\breturn\b', code_block[:reexec_assert_end])
        self.assertIsNone(
            early_return,
            'R18: sysfs_path_containment.rs returns early before completing LD_PRELOAD re-exec and status assertion',
        )


    def test_n22_plasma_tray_removed_per_adr03_m13_7(self):
        self.assertFalse(
            (SOURCE / 'ucc-tray').exists(),
            'N22/M13.7: legacy Plasma QML ucc-tray/ must remain removed in favor of Rust ucc-desktop-tray',
        )

    def test_legacy_qt6_cmake_stack_removed_per_v1_3_cutover(self):
        self.assertFalse(
            (SOURCE / 'CMakeLists.txt').exists(),
            'root CMakeLists.txt must remain removed after v1.3 pure Rust/Slint cutover',
        )
        self.assertFalse(
            (SOURCE / 'ucc-gui').exists(),
            'legacy Qt6 ucc-gui/ must remain removed after v1.3 pure Rust/Slint cutover',
        )
        self.assertTrue(
            (SOURCE / 'crates/ucc-ui/Cargo.toml').is_file(),
            'pure Rust/Slint crates/ucc-ui/Cargo.toml must exist',
        )
        self.assertTrue(
            (SOURCE / 'crates/ucc-i18n/Cargo.toml').is_file(),
            'pure Rust crates/ucc-i18n/Cargo.toml must exist',
        )

    def test_m_pkg_06_ci_workflows_have_permissions_and_pinned_actions(self):
        workflows_dir = SOURCE / '.github/workflows'
        workflow_files = sorted(
            list(workflows_dir.glob('*.yml')) + list(workflows_dir.glob('*.yaml'))
        )
        self.assertTrue(workflow_files, 'M-PKG-06: expected workflow files under .github/workflows/')

        def is_pinned_uses(ref: str) -> bool:
            if ref.startswith('./'):
                return True
            if ref.startswith('docker://'):
                return bool(re.search(r'@sha256:[0-9a-f]{64}\Z', ref))
            if '@' not in ref:
                return False
            pin = ref.rsplit('@', 1)[1]
            return bool(re.fullmatch(r'[0-9a-f]{40}', pin))

        missing_permissions = []
        unpinned_actions = []
        for wf in workflow_files:
            parsed = yaml.safe_load(wf.read_text(encoding='utf-8'))
            self.assertIsInstance(parsed, dict, f'M-PKG-06: {wf.name} must parse to a YAML mapping')
            jobs = parsed.get('jobs')
            self.assertIsInstance(jobs, dict, f'M-PKG-06: {wf.name} must define a jobs mapping')
            self.assertTrue(jobs, f'M-PKG-06: {wf.name} must define at least one job')

            has_top_permissions = 'permissions' in parsed and parsed['permissions'] is not None
            all_jobs_have_permissions = all(
                isinstance(job_cfg, dict) and 'permissions' in job_cfg and job_cfg['permissions'] is not None
                for job_cfg in jobs.values()
            )
            if not (has_top_permissions or all_jobs_have_permissions):
                missing_permissions.append(wf.name)

            for job_id, job_cfg in jobs.items():
                if not isinstance(job_cfg, dict):
                    continue
                job_uses = job_cfg.get('uses')
                if isinstance(job_uses, str) and not is_pinned_uses(job_uses.strip()):
                    unpinned_actions.append(f'{wf.name} ({job_id}): {job_uses}')
                for idx, step in enumerate(job_cfg.get('steps') or []):
                    if not isinstance(step, dict):
                        continue
                    step_uses = step.get('uses')
                    if isinstance(step_uses, str) and not is_pinned_uses(step_uses.strip()):
                        unpinned_actions.append(f'{wf.name} ({job_id} step {idx}): {step_uses}')

        self.assertFalse(
            missing_permissions,
            f'M-PKG-06: CI workflows missing explicit top-level or per-job permissions block: {missing_permissions}',
        )
        self.assertFalse(
            unpinned_actions,
            f'M-PKG-06: CI workflows use unpinned actions (must be 40-hex SHA or @sha256:<64-hex> for docker://): {unpinned_actions}',
        )



class M13GuiLddAndPackagingInvariantsTest(unittest.TestCase):
    CLEAN_LDD_OUTPUT = (
        '\tlinux-vdso.so.1 (0x00007fff12340000)\n'
        '\tlibfontconfig.so.1 => /usr/lib/libfontconfig.so.1 (0x00007f0000010000)\n'
        '\tlibxkbcommon.so.0 => /usr/lib/libxkbcommon.so.0 (0x00007f0000020000)\n'
        '\tlibwayland-client.so.0 => /usr/lib/libwayland-client.so.0 (0x00007f0000030000)\n'
        '\tlibGL.so.1 => /usr/lib/libGL.so.1 (0x00007f0000040000)\n'
        '\tlibxcb.so.1 => /usr/lib/libxcb.so.1 (0x00007f0000050000)\n'
        '\tlibc.so.6 => /usr/lib/libc.so.6 (0x00007f0000060000)\n'
    )

    def _run_ldd_check(self, args=(), env_extra=None):
        script = SOURCE / 'scripts/check_gui_ldd.sh'
        env = {'PATH': os.environ.get('PATH', '/usr/bin:/bin')}
        if env_extra:
            env.update(env_extra)
        return subprocess.run(
            [str(script), *args],
            env=env,
            capture_output=True,
            text=True,
            check=False,
            timeout=30,
        )

    def test_m12_7_check_gui_ldd_script_properties_and_arg_handling(self):
        script = SOURCE / 'scripts/check_gui_ldd.sh'
        self.assertTrue(script.is_file(), 'scripts/check_gui_ldd.sh must exist')
        mode = script.stat().st_mode
        self.assertTrue(mode & stat.S_IXUSR, 'scripts/check_gui_ldd.sh must be executable (+x)')
        content = script.read_text(encoding='utf-8')
        self.assertIn('set -euo pipefail', content)

        help_proc = self._run_ldd_check(['--help'])
        self.assertEqual(help_proc.returncode, 0, help_proc.stderr)
        self.assertIn('Usage:', help_proc.stdout)

        missing_arg = self._run_ldd_check()
        self.assertEqual(missing_arg.returncode, 2)

        unknown_opt = self._run_ldd_check(['--bogus'])
        self.assertEqual(unknown_opt.returncode, 2)

        missing_bin = self._run_ldd_check(['/nonexistent/path/to/ucc-gui'])
        self.assertEqual(missing_bin.returncode, 2)

        empty_out = self._run_ldd_check(env_extra={'UCC_LDD_OUTPUT': '   \n'})
        self.assertNotEqual(empty_out.returncode, 0)

    def test_m12_7_check_gui_ldd_accepts_clean_output_and_real_binary(self):
        ok_env = self._run_ldd_check(['ucc-gui'], env_extra={'UCC_LDD_OUTPUT': self.CLEAN_LDD_OUTPUT})
        self.assertEqual(ok_env.returncode, 0, ok_env.stderr)
        self.assertIn('OK:', ok_env.stdout)

        with _exec_temp_dir(prefix='ucc-ldd-') as tmp:
            mock_file = Path(tmp) / 'ldd.txt'
            mock_file.write_text(self.CLEAN_LDD_OUTPUT, encoding='utf-8')
            ok_file = self._run_ldd_check(['ucc-gui'], env_extra={'UCC_LDD_OUTPUT_FILE': str(mock_file)})
            self.assertEqual(ok_file.returncode, 0, ok_file.stderr)

            fake_bin = Path(tmp) / 'ucc-gui'
            fake_bin.write_text('dummy', encoding='utf-8')
            fake_ldd = Path(tmp) / 'fake-ldd'
            fake_ldd.write_text(
                f'#!/usr/bin/env bash\nprintf "%s" {json.dumps(self.CLEAN_LDD_OUTPUT)}\n',
                encoding='utf-8',
            )
            fake_ldd.chmod(fake_ldd.stat().st_mode | stat.S_IXUSR)
            ok_ldd_bin = self._run_ldd_check(
                [str(fake_bin)],
                env_extra={'UCC_LDD_BIN': str(fake_ldd)},
            )
            self.assertEqual(ok_ldd_bin.returncode, 0, ok_ldd_bin.stderr)

        real_bin = Path('/bin/true')
        if real_bin.is_file():
            ok_real = self._run_ldd_check([str(real_bin)])
            self.assertEqual(ok_real.returncode, 0, ok_real.stderr)

    def test_m12_7_check_gui_ldd_rejects_all_forbidden_dependencies(self):
        forbidden_cases = [
            ('not found', '\tlibmissing.so.1 => not found\n'),
            ('KF6', '\tlibKF6WindowSystem.so.6 => /usr/lib/libKF6WindowSystem.so.6 (0x1)\n'),
            ('KF6', '\tlibKF6StatusNotifierItem.so.6 => /usr/lib/libKF6StatusNotifierItem.so.6 (0x1)\n'),
            ('Qt6Qml', '\tlibQt6Qml.so.6 => /usr/lib/libQt6Qml.so.6 (0x1)\n'),
            ('Qt6Quick', '\tlibQt6Quick.so.6 => /usr/lib/libQt6Quick.so.6 (0x1)\n'),
            ('Qt6Bluetooth', '\tlibQt6Bluetooth.so.6 => /usr/lib/libQt6Bluetooth.so.6 (0x1)\n'),
            ('Qt6', '\tlibQt6Core.so.6 => /usr/lib/libQt6Core.so.6 (0x1)\n'),
            ('libucc-dbus.so', '\tlibucc-dbus.so.0 => /usr/lib/libucc-dbus.so.0 (0x1)\n'),
            ('libucc-dbus.so', '\tlibucc-dbus-preview.so => /tmp/libucc-dbus-preview.so (0x1)\n'),
        ]
        for label, bad_line in forbidden_cases:
            with self.subTest(forbidden=label, line=bad_line.strip()):
                proc = self._run_ldd_check(
                    ['ucc-gui'],
                    env_extra={'UCC_LDD_OUTPUT': self.CLEAN_LDD_OUTPUT + bad_line},
                )
                self.assertNotEqual(
                    proc.returncode,
                    0,
                    f'check_gui_ldd.sh unexpectedly passed with forbidden {label}: {bad_line}',
                )
                self.assertIn(f'FAIL [{label}]', proc.stderr)

        standalone_forbidden_cases = [
            ('statically linked', '\tstatically linked\n'),
            ('not a dynamic executable', '\tnot a dynamic executable\n'),
        ]
        for label, ldd_output in standalone_forbidden_cases:
            with self.subTest(forbidden=label, line=ldd_output.strip()):
                proc = self._run_ldd_check(
                    ['ucc-gui'],
                    env_extra={'UCC_LDD_OUTPUT': ldd_output},
                )
                self.assertNotEqual(
                    proc.returncode,
                    0,
                    f'check_gui_ldd.sh unexpectedly passed with {label}: {ldd_output!r}',
                )
                self.assertIn(f'FAIL [{label}]', proc.stderr)

        with self.subTest(forbidden='zero-resolved-libraries'):
            proc = self._run_ldd_check(
                ['ucc-gui'],
                env_extra={'UCC_LDD_OUTPUT': '\tlinux-vdso.so.1 (0x00007fff12340000)\n'},
            )
            self.assertNotEqual(
                proc.returncode,
                0,
                'check_gui_ldd.sh unexpectedly passed with zero resolved libraries',
            )
            self.assertIn('no resolved dynamic library entries', proc.stderr)

    def test_m12_7_ci_wires_gui_ldd_invariants_for_slint_ui(self):
        build_yml = (SOURCE / '.github/workflows/build.yml').read_text(encoding='utf-8')
        self.assertIn(
            'scripts/check_gui_ldd.sh crates/ucc-ui/target/release/ucc-ui',
            build_yml,
            'build.yml must invoke scripts/check_gui_ldd.sh on release ucc-ui binary',
        )
        self.assertNotIn(
            'qt6-base-dev',
            build_yml,
            'build.yml must not install retired Qt6 build dependencies',
        )

    def test_m13_packaging_manifests_free_of_kf6_qml_bluetooth_and_qt6_cmake(self):
        # PKGBUILD runtime depends must not pull KF6, QML, Qt6, or CMake.
        pkgbuild = (SOURCE / 'PKGBUILD').read_text(encoding='utf-8')
        depends_match = re.search(r'(?m)^depends=\(([^)]*)\)', pkgbuild)
        self.assertIsNotNone(depends_match, 'PKGBUILD must declare depends=(...)')
        pkgbuild_depends = depends_match.group(1)
        for forbidden in ('kf6', 'kwindowsystem', 'kstatusnotifieritem', 'plasma', 'qt6', 'cmake'):
            self.assertNotIn(
                forbidden,
                pkgbuild_depends.lower(),
                f'PKGBUILD depends must not include {forbidden}',
            )

        # debian/control must not pull KF6, QML, Qt6, or CMake.
        deb_control = (SOURCE / 'debian/control').read_text(encoding='utf-8').lower()
        for forbidden in ('libkf6', 'kf6-', 'qt6-', 'libqt6', 'libplasma', 'cmake'):
            self.assertNotIn(
                forbidden,
                deb_control,
                f'debian/control must not depend on {forbidden}',
            )

        # ucc.spec must not pull KF6, QML, Qt6, or CMake.
        spec = (SOURCE / 'ucc.spec').read_text(encoding='utf-8').lower()
        for forbidden in ('kf6-', 'qt6-', 'libplasma', 'cmake'):
            self.assertNotIn(
                forbidden,
                spec,
                f'ucc.spec must not depend on {forbidden}',
            )

        # package.nix must not pull Plasma/Breeze/KF6/QML/Qt6/CMake into closure.
        package_nix = (SOURCE / 'package.nix').read_text(encoding='utf-8').lower()
        for forbidden in ('plasma-integration', 'breeze', 'kwindowsystem', 'kstatusnotifieritem', 'qtdeclarative', 'qtconnectivity', 'qtbase', 'wrapqtapps', 'cmake'):
            self.assertNotIn(
                forbidden,
                package_nix,
                f'package.nix must not pull {forbidden} into ucc closure',
            )

        # flake.nix devShell must not pull retired extra-cmake-modules or cmake.
        flake_nix = (SOURCE / 'flake.nix').read_text(encoding='utf-8').lower()
        for forbidden in ('extra-cmake-modules', 'cmake'):
            self.assertNotIn(
                forbidden,
                flake_nix,
                f'flake.nix devShell must not require retired {forbidden}',
            )



class WorkflowAssuranceAndReleaseContractsTest(unittest.TestCase):
    def _load_workflow(self, name: str) -> tuple[str, dict]:
        wf_path = SOURCE / '.github/workflows' / name
        self.assertTrue(wf_path.is_file(), f'Expected workflow file to exist: {wf_path}')
        raw = wf_path.read_text(encoding='utf-8')
        parsed = yaml.safe_load(raw)
        self.assertIsInstance(parsed, dict, f'{name} must parse to a YAML mapping')
        return raw, parsed

    def test_all_ci_workflows_parse_as_valid_yaml_including_formal_and_assurance(self):
        workflows_dir = SOURCE / '.github/workflows'
        workflow_files = sorted(
            list(workflows_dir.glob('*.yml')) + list(workflows_dir.glob('*.yaml'))
        )
        names = {wf.name for wf in workflow_files}
        for required in ('release.yml', 'build.yml', 'formal-and-assurance.yml'):
            self.assertIn(required, names, f'Missing expected workflow {required}')

        for wf in workflow_files:
            with self.subTest(workflow=wf.name):
                parsed = yaml.safe_load(wf.read_text(encoding='utf-8'))
                self.assertIsInstance(parsed, dict, f'{wf.name} must parse to a YAML mapping')
                self.assertIn('jobs', parsed, f'{wf.name} must define top-level jobs')
                self.assertIsInstance(parsed['jobs'], dict, f'{wf.name} jobs must be a mapping')
                self.assertTrue(parsed['jobs'], f'{wf.name} must define at least one job')

    def test_release_workflow_enforces_expected_revision_gates_and_manifest_contracts(self):
        raw, parsed = self._load_workflow('release.yml')
        jobs = parsed['jobs']

        for required_job in (
            'verify',
            'dist',
            'gui-and-ctest',
            'rust-msrv',
            'windows-msvc-check',
            'publish',
            'arch-packages',
            'publish-arch-repo',
        ):
            self.assertIn(required_job, jobs, f'release.yml must define job {required_job!r}')

        publish_needs = jobs['publish'].get('needs', [])
        if isinstance(publish_needs, str):
            publish_needs = [publish_needs]
        for dep in ('dist', 'gui-and-ctest', 'rust-msrv', 'windows-msvc-check'):
            self.assertIn(
                dep,
                publish_needs,
                f'release.yml publish job must depend on {dep!r}, got needs={publish_needs!r}',
            )

        self.assertNotIn(
            '--skip-makepkg-check',
            raw,
            'release.yml must not pass --skip-makepkg-check in arch-packages (F-26)',
        )

        # Verify all check_arch_docs.py invocations across parsed job steps pass --expected-revision
        # (including multi-line backslash-continued shell commands).
        arch_doc_calls: list[str] = []
        for job_cfg in jobs.values():
            if not isinstance(job_cfg, dict):
                continue
            for step in job_cfg.get('steps') or []:
                if not isinstance(step, dict):
                    continue
                run_script = step.get('run')
                if not isinstance(run_script, str) or 'scripts/check_arch_docs.py' not in run_script:
                    continue
                logical_lines: list[str] = []
                buf = ''
                for raw_line in run_script.splitlines():
                    stripped = raw_line.strip()
                    if not stripped or stripped.startswith('#'):
                        if buf:
                            logical_lines.append(buf)
                            buf = ''
                        continue
                    if stripped.endswith('\\'):
                        buf += stripped[:-1] + ' '
                    else:
                        buf += stripped
                        logical_lines.append(buf)
                        buf = ''
                if buf:
                    logical_lines.append(buf)
                for cmd in logical_lines:
                    if 'scripts/check_arch_docs.py' in cmd:
                        arch_doc_calls.append(cmd)
        self.assertGreaterEqual(
            len(arch_doc_calls),
            3,
            f'Expected at least 3 scripts/check_arch_docs.py invocations in release.yml, got {len(arch_doc_calls)}',
        )
        for call in arch_doc_calls:
            self.assertIn(
                '--expected-revision',
                call,
                f'release.yml check_arch_docs.py invocation missing --expected-revision (F-23): {call}',
            )

        verify_text = yaml.safe_dump(jobs['verify'], width=4096)
        self.assertIn(
            'semantic-check',
            verify_text,
            'release.yml verify job must invoke xtask semantic-check',
        )

        gui_text = yaml.safe_dump(jobs['gui-and-ctest'], width=4096)
        self.assertIn('scripts/check_gui_ldd.sh', gui_text, 'release.yml gui-and-ctest must invoke check_gui_ldd.sh')
        self.assertIn('crates/ucc-ui/Cargo.toml', gui_text, 'release.yml gui-and-ctest must build/test ucc-ui')
        self.assertIn('crates/ucc-i18n/Cargo.toml', gui_text, 'release.yml gui-and-ctest must test ucc-i18n')

        msrv_text = yaml.safe_dump(jobs['rust-msrv'], width=4096)
        self.assertIn('1.89.0', msrv_text, 'release.yml rust-msrv must target MSRV 1.89.0')
        self.assertIn('cargo clippy', msrv_text, 'release.yml rust-msrv must run cargo clippy')

        win_text = yaml.safe_dump(jobs['windows-msvc-check'], width=4096)
        self.assertIn('windows-2022', win_text, 'release.yml windows-msvc-check must run on windows-2022')
        self.assertIn('x86_64-pc-windows-msvc', win_text, 'release.yml windows-msvc-check must verify Windows MSVC host')

        dist_text = yaml.safe_dump(jobs['dist'], width=4096)
        self.assertIn('verify-suite-counts.json', dist_text, 'release.yml dist must produce verify-suite-counts.json (F-50)')
        self.assertIn('suite_report_path', dist_text, 'release.yml dist must set suite_report_path in candidate-manifest.json (F-50)')
        self.assertIn('tested_source_tree_sha', dist_text, 'release.yml dist must filter evidence by tested_source_tree_sha/release_revision')
        self.assertIn('ucc-binaries-', dist_text, 'release.yml dist must archive staged release binaries (F-24)')

        self.assertIn(
            'merge-base',
            dist_text,
            'release.yml dist must support ancestor evidence check via git merge-base --is-ancestor',
        )
        self.assertIn(
            'docs/architecture/REQUIREMENTS_TRACEABILITY.toml',
            dist_text,
            'release.yml dist must enforce zero-diff outside evidence/ and REQUIREMENTS_TRACEABILITY.toml',
        )

        arch_text = yaml.safe_dump(jobs['arch-packages'], width=4096)
        self.assertIn('arch-packages-manifest.sha256', arch_text, 'release.yml arch-packages must generate arch-packages-manifest.sha256')

        pub_arch_needs = jobs['publish-arch-repo'].get('needs', [])
        if isinstance(pub_arch_needs, str):
            pub_arch_needs = [pub_arch_needs]
        pub_arch_if = str(jobs['publish-arch-repo'].get('if', ''))
        for dep in ('gui-and-ctest', 'rust-msrv', 'windows-msvc-check'):
            self.assertIn(
                dep,
                pub_arch_needs,
                f'release.yml publish-arch-repo must depend on {dep!r}, got needs={pub_arch_needs!r}',
            )
            self.assertIn(
                f"needs.{dep}.result == 'success'",
                pub_arch_if,
                f'release.yml publish-arch-repo if: must require needs.{dep}.result == success',
            )

    def test_build_workflow_msrv_runs_clippy_and_rust_primary_forbids_e6_skip(self):
        _, parsed = self._load_workflow('build.yml')
        jobs = parsed['jobs']

        msrv_text = yaml.safe_dump(jobs['rust-msrv'], width=4096)
        self.assertIn(
            'cargo clippy',
            msrv_text,
            'build.yml rust-msrv job installs clippy and must invoke cargo clippy (F-53)',
        )

        primary_text = yaml.safe_dump(jobs['rust-primary'], width=4096)
        self.assertNotIn(
            'UCC_ALLOW_SKIP_E6_VERIFY',
            primary_text,
            'build.yml rust-primary job must never set UCC_ALLOW_SKIP_E6_VERIFY=1 (F-58)',
        )

    def test_formal_and_assurance_workflow_defines_required_jobs_and_triggers(self):
        raw, parsed = self._load_workflow('formal-and-assurance.yml')
        # PyYAML 1.1 loads bare `on:` key as boolean True.
        triggers = parsed.get('on') if 'on' in parsed else parsed.get(True)
        self.assertIsInstance(triggers, dict, 'formal-and-assurance.yml must define mapping under on:')
        self.assertIn('schedule', triggers, 'formal-and-assurance.yml must have nightly schedule trigger')
        self.assertIn('workflow_dispatch', triggers, 'formal-and-assurance.yml must have workflow_dispatch trigger')

        jobs = parsed['jobs']
        for required_job in (
            'tla-model-check',
            'cargo-mutants',
            'sanitizers',
            'perf-benchmarks',
            'driver-in-vm-check',
        ):
            self.assertIn(required_job, jobs, f'formal-and-assurance.yml must define job {required_job!r}')

        self.assertNotIn(
            '-deadlock',
            raw,
            'formal-and-assurance.yml must not pass -deadlock to TLC (disables deadlock checking)',
        )

        tla_text = yaml.safe_dump(jobs['tla-model-check'], width=4096)
        self.assertIn(
            'sha256sum -c',
            tla_text,
            'formal-and-assurance.yml tla-model-check must verify tla2tools.jar with sha256sum -c',
        )

        mutants_steps = jobs['cargo-mutants'].get('steps') or []
        install_mutants_tools = [
            str((step.get('with') or {}).get('tool', ''))
            for step in mutants_steps
            if isinstance(step, dict) and str(step.get('uses', '')).startswith('taiki-e/install-action@')
        ]
        self.assertTrue(
            any(re.search(r'cargo-mutants@[0-9]+\.[0-9]+\.[0-9]+', t) for t in install_mutants_tools),
            f'formal-and-assurance.yml cargo-mutants must pin version (cargo-mutants@X.Y.Z), got {install_mutants_tools!r}',
        )


    def test_r8_01_driver_in_vm_qemu_installs_all_required_dependencies(self) -> None:
        raw = (SOURCE / '.github' / 'workflows' / 'formal-and-assurance.yml').read_text(encoding='utf-8')
        parsed = yaml.safe_load(raw)
        qemu_job = parsed['jobs']['driver-in-vm-qemu']
        qemu_text = yaml.safe_dump(qemu_job, width=4096)
        for pkg in ('qemu-system-x86', 'busybox-static', 'acpica-tools', 'zstd', 'cpio', 'kmod', 'linux-headers-'):
            self.assertIn(pkg, qemu_text, f'driver-in-vm-qemu must ensure package {pkg!r} is installed')
        self.assertIn('missing_pkgs', qemu_text, 'driver-in-vm-qemu must check each dependency independently')
        self.assertIn('Acquire::Retries=5', qemu_text, 'driver-in-vm-qemu apt-get must set Acquire::Retries=5')
        # The freestanding driver builds core with the active compiler, even on C-only kernels.
        self.assertIn('components: rust-src', qemu_text)
        self.assertIn('$(rustc --print sysroot)/lib/rustlib/src/rust/library/core/src/lib.rs', qemu_text)
        self.assertIn('rust_src_unavailable', qemu_text)
        self.assertNotIn('CONFIG_RUST=y', qemu_text)
        # R8-02: generated driver-in-vm-report.json must be uploaded as a CI artifact
        upload_paths = [
            str((step.get('with') or {}).get('path', ''))
            for step in (qemu_job.get('steps') or [])
            if isinstance(step, dict) and str(step.get('uses', '')).startswith('actions/upload-artifact@')
        ]
        self.assertTrue(
            any('driver-in-vm-report.json' in p for p in upload_paths),
            f'driver-in-vm-qemu must upload driver-in-vm-report.json, got upload paths {upload_paths!r}',
        )

    def test_r6_02_makefile_and_release_tarballs_normalize_permissions(self) -> None:
        root = SOURCE
        mk = (root / 'Makefile').read_text(encoding='utf-8')
        self.assertIn('--mode=go=rX,u+rw,a-s', mk, 'Makefile dist tar must normalize file permissions')
        self.assertIn('umask 022', mk, 'Makefile dist must set umask 022 for reproducible archives')
        rel = (root / '.github' / 'workflows' / 'release.yml').read_text(encoding='utf-8')
        self.assertIn('--mode=go=rX,u+rw,a-s', rel, 'release.yml binary tar must normalize file permissions')


if __name__ == '__main__':
    unittest.main()
