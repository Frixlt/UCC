# SPDX-License-Identifier: GPL-3.0-or-later
"""Check upgrade decisions against systemctl's real offline unit-file handling."""
from pathlib import Path
import os
import shlex
import shutil
import subprocess
import tempfile
import unittest

SOURCE = Path(__file__).resolve().parents[1]


def _require_tools(test_case: unittest.TestCase, *tools: str, reason: str) -> None:
    missing = [tool for tool in tools if not shutil.which(tool)]
    if missing:
        message = f'{reason} (missing: {", ".join(missing)})'
        if os.environ.get('CI', '').strip().lower() not in {'', '0', 'false', 'no'}:
            test_case.fail(message)
        test_case.skipTest(message)


def _sanitized_bash_env(extra: dict[str, str] | None = None) -> dict[str, str]:
    env = {k: v for k, v in os.environ.items() if k not in {'BASH_ENV', 'ENV'}}
    if extra:
        env.update(extra)
    return env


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


class SleepInstallTest(unittest.TestCase):
    def setUp(self):
        _require_tools(self, 'systemctl', 'bash', reason='systemd tools required')
        self.temporary = tempfile.TemporaryDirectory(prefix='ucc-sleep-units-')
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        vendor = self.root / 'usr/lib/systemd/system'
        vendor.mkdir(parents=True)
        shutil.copyfile(SOURCE / 'uccd/uccd-sleep.service', vendor / 'uccd-sleep.service')
        (vendor / 'uccd-pre-sleep.service').symlink_to('uccd-sleep.service')

    def unit_link(self, relative, target):
        link = self.root / relative
        link.parent.mkdir(parents=True, exist_ok=True)
        link.symlink_to(target)

    def _run_sleep_sequence(self, *, check_enabled=True, migrate=False):
        # No system manager calls: all commands use the temporary --root tree.
        lines = [
            'set -e',
            'systemctl() { '
            'local arg has_root=0; '
            'for arg in "$@"; do '
            'if [[ "$arg" == "--root=$UCC_SLEEP_TEST_ROOT" ]]; then has_root=1; break; fi; '
            'done; '
            'if [[ "$has_root" -ne 1 ]]; then '
            'printf "systemctl invoked without --root=%s: %s\\n" "$UCC_SLEEP_TEST_ROOT" "$*" '
            '>> "$UCC_SLEEP_TEST_ROOT/.systemctl-guard-violation"; '
            'printf "systemctl invoked without --root=%s: %s\\n" "$UCC_SLEEP_TEST_ROOT" "$*" >&2; '
            'return 1; '
            'fi; '
            'command systemctl "$@"; '
            '}',
            'source "$1"',
        ]
        if check_enabled:
            lines.append(
                'rc=0; ucc_sleep_hook_enabled "$UCC_SLEEP_TEST_ROOT" || rc=$?; '
                'if [[ "$rc" -ne 0 && "$rc" -ne 1 ]]; then exit "$rc"; fi; '
                'printf "ENABLED=%s\\n" "$rc"'
            )
        lines.append('state=$(ucc_sleep_hook_state "$UCC_SLEEP_TEST_ROOT"); printf "BEFORE=%s\\n" "$state"')
        if migrate:
            lines.append('ucc_migrate_sleep_hook "$UCC_SLEEP_TEST_ROOT"')
            lines.append('state=$(ucc_sleep_hook_state "$UCC_SLEEP_TEST_ROOT"); printf "AFTER=%s\\n" "$state"')
        env = _sanitized_bash_env({'UCC_SLEEP_TEST_ROOT': str(self.root)})
        result = subprocess.run(
            ['bash', '-c', '\n'.join(lines), 'test', str(SOURCE / 'ucc.install')],
            env=env,
            capture_output=True,
            text=True,
            check=True,
            timeout=30,
        )
        violation = self.root / '.systemctl-guard-violation'
        self.assertFalse(
            violation.exists(),
            f'systemctl guard violated: {violation.read_text() if violation.exists() else ""}',
        )
        out = {}
        for line in result.stdout.splitlines():
            k, sep, v = line.partition('=')
            self.assertTrue(
                sep and k in {'ENABLED', 'BEFORE', 'AFTER'} and k not in out,
                f'unexpected stdout line: {line!r}',
            )
            out[k] = v.strip()
        return out

    def test_disabled_stays_disabled_despite_compatibility_alias(self):
        res = self._run_sleep_sequence(check_enabled=True, migrate=True)
        self.assertEqual(res['ENABLED'], '1')
        self.assertEqual(res['BEFORE'], 'disabled')
        self.assertEqual(res['AFTER'], 'disabled')
        self.assertFalse(os.path.lexists(self.root / 'etc/systemd/system/sleep.target.requires/uccd-sleep.service'))

    def test_existing_canonical_hook_is_migrated(self):
        self.unit_link('etc/systemd/system/suspend.target.wants/uccd-sleep.service',
                       '/usr/lib/systemd/system/uccd-sleep.service')
        res = self._run_sleep_sequence(check_enabled=True, migrate=True)
        self.assertEqual(res['ENABLED'], '0')
        self.assertEqual(res['BEFORE'], 'enabled')
        self.assertEqual(res['AFTER'], 'enabled')
        self.assertTrue((self.root / 'etc/systemd/system/sleep.target.requires/uccd-sleep.service').is_symlink())
        self.assertFalse(os.path.lexists(self.root / 'etc/systemd/system/suspend.target.wants/uccd-sleep.service'))

    def test_legacy_pre_sleep_only_is_migrated(self):
        self.unit_link('etc/systemd/system/hibernate.target.wants/uccd-pre-sleep.service',
                       '/usr/lib/systemd/system/uccd-pre-sleep.service')
        res = self._run_sleep_sequence(check_enabled=True, migrate=True)
        self.assertEqual(res['ENABLED'], '0')
        self.assertEqual(res['BEFORE'], 'enabled')
        self.assertEqual(res['AFTER'], 'enabled')
        self.assertTrue((self.root / 'etc/systemd/system/sleep.target.requires/uccd-sleep.service').is_symlink())
        self.assertFalse(os.path.lexists(self.root / 'etc/systemd/system/hibernate.target.wants/uccd-pre-sleep.service'))

    def test_mask_is_preserved_even_with_legacy_links(self):
        self.unit_link('etc/systemd/system/uccd-sleep.service', '/dev/null')
        self.unit_link('etc/systemd/system/suspend.target.wants/uccd-pre-sleep.service',
                       '/usr/lib/systemd/system/uccd-pre-sleep.service')
        res = self._run_sleep_sequence(check_enabled=True, migrate=True)
        self.assertEqual(res['ENABLED'], '1')
        self.assertEqual(res['BEFORE'], 'masked')
        self.assertEqual(res['AFTER'], 'masked')
        self.assertFalse(os.path.lexists(self.root / 'etc/systemd/system/sleep.target.requires/uccd-sleep.service'))

    def test_runtime_enabled_hook_stays_runtime_without_persistent_enable(self):
        self.unit_link('run/systemd/system/sleep.target.requires/uccd-sleep.service',
                       '/usr/lib/systemd/system/uccd-sleep.service')
        res = self._run_sleep_sequence(check_enabled=True, migrate=True)
        self.assertEqual(res['ENABLED'], '0')
        self.assertEqual(res['BEFORE'], 'enabled-runtime')
        self.assertEqual(res['AFTER'], 'enabled-runtime')
        self.assertTrue((self.root / 'run/systemd/system/sleep.target.requires/uccd-sleep.service').is_symlink())
        self.assertFalse(os.path.lexists(self.root / 'etc/systemd/system/sleep.target.requires/uccd-sleep.service'))

    def test_runtime_legacy_pre_sleep_migrates_as_runtime_only(self):
        self.unit_link('run/systemd/system/suspend.target.wants/uccd-pre-sleep.service',
                       '/usr/lib/systemd/system/uccd-pre-sleep.service')
        res = self._run_sleep_sequence(check_enabled=True, migrate=True)
        self.assertEqual(res['ENABLED'], '0')
        self.assertEqual(res['BEFORE'], 'enabled-runtime')
        self.assertEqual(res['AFTER'], 'enabled-runtime')
        self.assertTrue((self.root / 'run/systemd/system/sleep.target.requires/uccd-sleep.service').is_symlink())
        self.assertFalse(os.path.lexists(self.root / 'etc/systemd/system/sleep.target.requires/uccd-sleep.service'))
        self.assertFalse(os.path.lexists(self.root / 'run/systemd/system/suspend.target.wants/uccd-pre-sleep.service'))

    def test_runtime_mask_is_preserved_even_with_legacy_links(self):
        self.unit_link('run/systemd/system/uccd-sleep.service', '/dev/null')
        self.unit_link('run/systemd/system/suspend.target.wants/uccd-pre-sleep.service',
                       '/usr/lib/systemd/system/uccd-pre-sleep.service')
        res = self._run_sleep_sequence(check_enabled=True, migrate=True)
        self.assertEqual(res['ENABLED'], '1')
        self.assertEqual(res['BEFORE'], 'masked')
        self.assertEqual(res['AFTER'], 'masked')
        self.assertFalse(os.path.lexists(self.root / 'etc/systemd/system/sleep.target.requires/uccd-sleep.service'))
        self.assertFalse(os.path.lexists(self.root / 'run/systemd/system/sleep.target.requires/uccd-sleep.service'))


class PackageSettingsUpgradeTest(unittest.TestCase):
    def setUp(self):
        _require_tools(self, 'bash', 'install', reason='bash and install required')

    def _run_install_script(
        self,
        script: str,
        root: Path,
        *,
        env_overrides: dict[str, str] | None = None,
        capture_output: bool = False,
        text: bool = False,
    ) -> subprocess.CompletedProcess:
        return subprocess.run(
            ['bash', '-c', script, 'test', str(SOURCE / 'ucc.install'), str(root)],
            env=_sanitized_bash_env(env_overrides),
            capture_output=capture_output,
            text=text,
            check=True,
            timeout=30,
        )

    def test_upgrade_from_private_package_retains_live_configuration(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            settings = root / 'etc/ucc/settings'
            pacsave = root / 'etc/ucc/settings.pacsave'
            preserved = root / 'var/lib/ucc/package-upgrade/settings'
            pending = root / 'var/lib/ucc/package-upgrade/pending'
            settings.parent.mkdir(parents=True)
            original = '{"profiles":{"personal":{"name":"My profile"}}}\n'
            settings.write_text(original)
            self._run_install_script('set -e; source "$1"; ucc_preserve_settings "$2"', root)
            self.assertTrue(preserved.is_file())
            self.assertEqual(preserved.parent.stat().st_mode & 0o777, 0o700)
            self.assertEqual(preserved.stat().st_mode & 0o777, 0o600)
            self.assertEqual(preserved.read_text(), original)
            self.assertTrue(pending.is_file())
            # Simulate pacman's retirement of the old backup-marked package file.
            settings.rename(pacsave)
            self._run_install_script('set -e; source "$1"; ucc_restore_settings "$2"', root)
            self.assertEqual(settings.read_text(), original)
            self.assertEqual(settings.stat().st_mode & 0o777, 0o600)
            self.assertFalse(os.path.lexists(pacsave))
            self.assertFalse(os.path.lexists(pending))
            self.assertFalse(os.path.lexists(preserved))
            # A later daemon write must not be replaced with the old saved copy.
            preserved.parent.mkdir(parents=True, exist_ok=True)
            preserved.write_text(original)
            pending.write_text('')
            settings.write_text('{"profiles":{"new":{}}}')
            self._run_install_script('set -e; source "$1"; ucc_restore_settings "$2"', root)
            self.assertEqual(settings.read_text(), '{"profiles":{"new":{}}}')
            self.assertFalse(os.path.lexists(pending))
            self.assertFalse(os.path.lexists(preserved))
            # Deleting a configuration intentionally must not resurrect stale data.
            preserved.parent.mkdir(parents=True, exist_ok=True)
            preserved.write_text(original)
            pending.write_text('')
            settings.unlink()
            self._run_install_script('set -e; source "$1"; ucc_preserve_settings "$2"; ucc_restore_settings "$2"', root)
            self.assertFalse(settings.exists())
            self.assertFalse(os.path.lexists(pending))
            self.assertFalse(os.path.lexists(preserved))

    def test_restore_from_preserved_settings_without_pacsave(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            settings = root / 'etc/ucc/settings'
            preserved = root / 'var/lib/ucc/package-upgrade/settings'
            pending = root / 'var/lib/ucc/package-upgrade/pending'
            settings.parent.mkdir(parents=True)
            original = '{"profiles":{"personal":{"name":"No pacsave"}}}\n'
            settings.write_text(original)
            self._run_install_script('set -e; source "$1"; ucc_preserve_settings "$2"', root)
            self.assertTrue(preserved.is_file())
            self.assertEqual(preserved.parent.stat().st_mode & 0o777, 0o700)
            self.assertEqual(preserved.stat().st_mode & 0o777, 0o600)
            self.assertTrue(pending.is_file())
            settings.unlink()
            self._run_install_script('set -e; source "$1"; ucc_restore_settings "$2"', root)
            self.assertEqual(settings.read_text(), original)
            self.assertEqual(settings.stat().st_mode & 0o777, 0o600)
            self.assertFalse(os.path.lexists(pending))
            self.assertFalse(os.path.lexists(preserved))

    def test_restore_keeps_backup_when_install_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            settings = root / 'etc/ucc/settings'
            preserved = root / 'var/lib/ucc/package-upgrade/settings'
            pending = root / 'var/lib/ucc/package-upgrade/pending'
            settings.parent.mkdir(parents=True)
            original = '{"profiles":{"personal":{"name":"Keep backup"}}}\n'
            settings.write_text(original)
            self._run_install_script('set -e; source "$1"; ucc_preserve_settings "$2"', root)
            self.assertEqual(preserved.parent.stat().st_mode & 0o777, 0o700)
            self.assertEqual(preserved.stat().st_mode & 0o777, 0o600)
            settings.unlink()

            result = self._run_install_script(
                'set -e; source "$1"; '
                'install() { if [[ "$1" == "-d" ]]; then command install "$@"; else return 1; fi; }; '
                'ucc_restore_settings "$2"',
                root,
                capture_output=True,
                text=True,
            )
            self.assertIn('failed to restore /etc/ucc/settings', result.stderr)
            self.assertFalse(os.path.lexists(settings))
            self.assertTrue(preserved.is_file())
            self.assertEqual(preserved.read_text(), original)
            self.assertTrue(pending.is_file())

    def test_preserve_and_restore_refuse_symlinks(self):
        with self.subTest(case='preserve_symlinked_settings'):
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                external = root / 'external-settings'
                external.write_text('secret\n')
                settings = root / 'etc/ucc/settings'
                settings.parent.mkdir(parents=True)
                settings.symlink_to(external)
                preserved = root / 'var/lib/ucc/package-upgrade/settings'
                pending = root / 'var/lib/ucc/package-upgrade/pending'
                self._run_install_script('set -e; source "$1"; ucc_preserve_settings "$2"', root)
                self.assertFalse(os.path.lexists(preserved))
                self.assertFalse(os.path.lexists(pending))
                self.assertTrue(settings.is_symlink())
                self.assertEqual(external.read_text(), 'secret\n')

        with self.subTest(case='restore_symlinked_settings_target'):
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                settings = root / 'etc/ucc/settings'
                settings.parent.mkdir(parents=True)
                dangling = root / 'nonexistent-target'
                settings.symlink_to(dangling)
                preserved = root / 'var/lib/ucc/package-upgrade/settings'
                pending = root / 'var/lib/ucc/package-upgrade/pending'
                preserved.parent.mkdir(parents=True)
                preserved.write_text('backup\n')
                pending.write_text('')
                self._run_install_script('set -e; source "$1"; ucc_restore_settings "$2"', root)
                self.assertTrue(settings.is_symlink())
                self.assertEqual(os.readlink(settings), str(dangling))
                self.assertFalse(os.path.lexists(dangling))
                self.assertFalse(os.path.lexists(preserved))
                self.assertFalse(os.path.lexists(pending))

        with self.subTest(case='restore_symlinked_preserved'):
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                external = root / 'external-preserved'
                external.write_text('do-not-restore\n')
                settings = root / 'etc/ucc/settings'
                preserved = root / 'var/lib/ucc/package-upgrade/settings'
                pending = root / 'var/lib/ucc/package-upgrade/pending'
                preserved.parent.mkdir(parents=True)
                preserved.symlink_to(external)
                pending.write_text('')
                self._run_install_script('set -e; source "$1"; ucc_restore_settings "$2"', root)
                self.assertFalse(os.path.lexists(settings))
                self.assertEqual(external.read_text(), 'do-not-restore\n')
                self.assertFalse(os.path.lexists(preserved))
                self.assertFalse(os.path.lexists(pending))

        with self.subTest(case='restore_symlinked_pending'):
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                external = root / 'external-pending'
                external.write_text('marker\n')
                settings = root / 'etc/ucc/settings'
                preserved = root / 'var/lib/ucc/package-upgrade/settings'
                pending = root / 'var/lib/ucc/package-upgrade/pending'
                preserved.parent.mkdir(parents=True)
                preserved.write_text('backup\n')
                pending.symlink_to(external)
                self._run_install_script('set -e; source "$1"; ucc_restore_settings "$2"', root)
                self.assertFalse(os.path.lexists(settings))
                self.assertEqual(external.read_text(), 'marker\n')
                self.assertFalse(os.path.lexists(preserved))
                self.assertFalse(os.path.lexists(pending))

        with self.subTest(case='restore_symlinked_pacsave'):
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                external = root / 'external-pacsave'
                external.write_text('keep-me\n')
                settings = root / 'etc/ucc/settings'
                pacsave = root / 'etc/ucc/settings.pacsave'
                settings.parent.mkdir(parents=True)
                pacsave.symlink_to(external)
                preserved = root / 'var/lib/ucc/package-upgrade/settings'
                pending = root / 'var/lib/ucc/package-upgrade/pending'
                preserved.parent.mkdir(parents=True)
                preserved.write_text('restored\n')
                pending.write_text('')
                self._run_install_script('set -e; source "$1"; ucc_restore_settings "$2"', root)
                self.assertEqual(settings.read_text(), 'restored\n')
                self.assertEqual(settings.stat().st_mode & 0o777, 0o600)
                self.assertTrue(pacsave.is_symlink())
                self.assertEqual(external.read_text(), 'keep-me\n')
                self.assertFalse(os.path.lexists(preserved))
                self.assertFalse(os.path.lexists(pending))

    def test_recover_pacsave_configs_without_pending(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            etc_dir = root / 'etc/ucc'
            etc_dir.mkdir(parents=True)
            settings = etc_dir / 'settings'
            settings_pacsave = etc_dir / 'settings.pacsave'
            profiles = etc_dir / 'profiles.json'
            profiles_pacsave = etc_dir / 'profiles.json.pacsave'
            settings_pacsave.write_text('{"state":"recovered"}\n')
            settings_pacsave.chmod(0o644)
            profiles_pacsave.write_text('[{"name":"custom"}]\n')
            profiles_pacsave.chmod(0o644)

            self._run_install_script('set -e; source "$1"; ucc_recover_pacsave_configs "$2"', root)

            self.assertEqual(settings.read_text(), '{"state":"recovered"}\n')
            self.assertEqual(settings.stat().st_mode & 0o777, 0o600)
            self.assertFalse(os.path.lexists(settings_pacsave))
            self.assertEqual(profiles.read_text(), '[{"name":"custom"}]\n')
            self.assertEqual(profiles.stat().st_mode & 0o777, 0o600)
            self.assertFalse(os.path.lexists(profiles_pacsave))

    def test_recover_pacsave_configs_preserves_existing_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            etc_dir = root / 'etc/ucc'
            etc_dir.mkdir(parents=True)
            settings = etc_dir / 'settings'
            pacsave = etc_dir / 'settings.pacsave'
            settings.write_text('{"live":true}\n')
            pacsave.write_text('{"stale":true}\n')

            self._run_install_script('set -e; source "$1"; ucc_recover_pacsave_configs "$2"', root)

            self.assertEqual(settings.read_text(), '{"live":true}\n')
            self.assertTrue(pacsave.is_file())
            self.assertEqual(pacsave.read_text(), '{"stale":true}\n')

    def test_recover_pacsave_configs_ignores_symlinks(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            etc_dir = root / 'etc/ucc'
            etc_dir.mkdir(parents=True)
            external = root / 'external-secret'
            external.write_text('do-not-copy\n')

            symlink_pacsave = etc_dir / 'settings.pacsave'
            symlink_pacsave.symlink_to(external)
            symlink_target = etc_dir / 'linked'
            symlink_target.symlink_to(root / 'nonexistent-target')
            regular_pacsave = etc_dir / 'linked.pacsave'
            regular_pacsave.write_text('should-not-replace-symlink\n')

            self._run_install_script('set -e; source "$1"; ucc_recover_pacsave_configs "$2"', root)

            self.assertFalse(os.path.lexists(etc_dir / 'settings'))
            self.assertTrue(symlink_pacsave.is_symlink())
            self.assertTrue(symlink_target.is_symlink())
            self.assertEqual(os.readlink(symlink_target), str(root / 'nonexistent-target'))
            self.assertTrue(regular_pacsave.is_file())
            self.assertEqual(regular_pacsave.read_text(), 'should-not-replace-symlink\n')


    def test_debian_postrm_abort_upgrade_and_remove_preserve_settings(self):
        _require_tools(self, 'sh', reason='sh required')
        postrm_text = (SOURCE / 'debian/ucc.postrm').read_text(encoding='utf-8')
        self.assertIn('/run/systemd/system', postrm_text)
        with _exec_temp_dir(prefix='ucc-deb-postrm-') as tmp:
            root = Path(tmp)
            stub_bin = root / 'bin'
            stub_bin.mkdir()
            log_file = root / 'calls.log'
            fake_systemd_dir = root / 'run/systemd/system'

            patched_postrm = root / 'ucc.postrm'
            patched_postrm_text = (
                postrm_text
                .replace('"/run/systemd/system', '"${UCC_FAKE_SYSTEMD_DIR}')
                .replace('/run/systemd/system', '"$UCC_FAKE_SYSTEMD_DIR"')
            )
            patched_postrm.write_text(patched_postrm_text, encoding='utf-8')

            systemctl_stub = stub_bin / 'systemctl'
            systemctl_stub.write_text(
                '#!/bin/sh\nprintf "systemctl %s\n" "$*" >> "$UCC_HOOK_LOG"\nexit 0\n'
            )
            systemctl_stub.chmod(0o755)

            rm_stub = stub_bin / 'rm'
            rm_stub.write_text(
                '#!/bin/sh\nprintf "rm %s\n" "$*" >> "$UCC_HOOK_LOG"\nexit 99\n'
            )
            rm_stub.chmod(0o755)

            env = _sanitized_bash_env({
                'PATH': f'{stub_bin}:/usr/bin:/bin',
                'UCC_HOOK_LOG': str(log_file),
                'UCC_FAKE_SYSTEMD_DIR': str(fake_systemd_dir),
            })

            fake_systemd_dir.mkdir(parents=True, exist_ok=True)
            for action in ('abort-upgrade', 'upgrade', 'failed-upgrade', 'abort-install'):
                log_file.write_text('')
                subprocess.run(
                    ['sh', str(patched_postrm), action, '1.1.3-1'],
                    env=env,
                    capture_output=True,
                    text=True,
                    check=True,
                    timeout=30,
                )
                self.assertEqual(
                    log_file.read_text(),
                    '',
                    f'debian/ucc.postrm {action} must not invoke rm or systemctl',
                )

            for systemd_active in (True, False):
                if systemd_active:
                    fake_systemd_dir.mkdir(parents=True, exist_ok=True)
                elif fake_systemd_dir.exists():
                    fake_systemd_dir.rmdir()

                with self.subTest(action='remove', systemd_active=systemd_active):
                    log_file.write_text('')
                    subprocess.run(
                        ['sh', str(patched_postrm), 'remove'],
                        env=env,
                        capture_output=True,
                        text=True,
                        check=True,
                        timeout=30,
                    )
                    remove_log = log_file.read_text()
                    self.assertNotIn('rm ', remove_log, 'debian/ucc.postrm remove must not delete /etc/ucc')
                    if systemd_active:
                        self.assertIn('systemctl reload dbus.service', remove_log)
                    else:
                        self.assertNotIn('systemctl reload dbus.service', remove_log)

    def test_rpm_preun_and_postun_upgrade_vs_uninstall_branches(self):
        spec_text = (SOURCE / 'ucc.spec').read_text(encoding='utf-8')
        preun_body = spec_text.split('\n%preun\n', 1)[1].split('\n%postun\n', 1)[0]
        postun_body = spec_text.split('\n%postun\n', 1)[1].split('\n%files\n', 1)[0]

        # Both scriptlets must guard systemd calls with /run/systemd/system.
        self.assertIn('/run/systemd/system', preun_body)
        self.assertIn('/run/systemd/system', postun_body)

        def _rewrite_scriptlet(body: str, systemd_dir: Path) -> str:
            out_lines = []
            for line in body.splitlines():
                stripped = line.strip()
                if stripped.startswith('%systemd_'):
                    macro, _, rest = stripped.partition(' ')
                    out_lines.append(f'rpm_macro_{macro[1:]} {rest}'.rstrip())
                else:
                    out_lines.append(
                        line.replace('/run/systemd/system', shlex.quote(str(systemd_dir)))
                    )
            return '\n'.join(out_lines)

        macro_stubs = '\n'.join([
            'systemctl() { printf "systemctl %s\n" "$*" >> "$UCC_HOOK_LOG"; return 0; }',
            'rm() { printf "rm %s\n" "$*" >> "$UCC_HOOK_LOG"; return 99; }',
            'rpm_macro_systemd_preun() { printf "macro:systemd_preun %s\n" "$*" >> "$UCC_HOOK_LOG"; }',
            'rpm_macro_systemd_user_preun() { printf "macro:systemd_user_preun %s\n" "$*" >> "$UCC_HOOK_LOG"; }',
            'rpm_macro_systemd_postun_with_restart() { printf "macro:systemd_postun_with_restart %s\n" "$*" >> "$UCC_HOOK_LOG"; }',
            'rpm_macro_systemd_postun() { printf "macro:systemd_postun %s\n" "$*" >> "$UCC_HOOK_LOG"; }',
            'rpm_macro_systemd_user_postun() { printf "macro:systemd_user_postun %s\n" "$*" >> "$UCC_HOOK_LOG"; }',
        ])

        with tempfile.TemporaryDirectory(prefix='ucc-rpm-hooks-') as tmp:
            root = Path(tmp)
            log_file = root / 'calls.log'
            fake_systemd_dir = root / 'run/systemd/system'

            env = _sanitized_bash_env({
                'PATH': '/usr/bin:/bin',
                'UCC_HOOK_LOG': str(log_file),
            })

            preun_script = f'set -e\n{macro_stubs}\n{_rewrite_scriptlet(preun_body, fake_systemd_dir)}\n'
            postun_script = f'set -e\n{macro_stubs}\n{_rewrite_scriptlet(postun_body, fake_systemd_dir)}\n'

            for systemd_active in (True, False):
                if systemd_active:
                    fake_systemd_dir.mkdir(parents=True, exist_ok=True)
                elif fake_systemd_dir.exists():
                    fake_systemd_dir.rmdir()

                # %preun on upgrade ($1=1) and uninstall ($1=0)
                for count in ('1', '0'):
                    with self.subTest(hook='preun', systemd_active=systemd_active, count=count):
                        log_file.write_text('')
                        subprocess.run(
                            ['bash', '-c', preun_script, 'rpm-preun', count],
                            env=env,
                            capture_output=True,
                            text=True,
                            check=True,
                            timeout=30,
                        )
                        logged = log_file.read_text()
                        self.assertIn('macro:systemd_preun uccd.service uccd-pre-sleep.service uccd-sleep.service', logged)
                        self.assertIn('macro:systemd_user_preun ucc-desktop-tray.service ucc-session-agent.service', logged)
                        self.assertNotIn('rm ', logged)
                        if count == '0' and systemd_active:
                            self.assertIn('systemctl disable --runtime --no-reload uccd-pre-sleep.service uccd-sleep.service', logged)
                        else:
                            self.assertNotIn('systemctl disable --runtime --no-reload uccd-pre-sleep.service uccd-sleep.service', logged)

                # %postun on upgrade/rollback ($1=1): must NOT reload dbus as uninstall
                with self.subTest(hook='postun', systemd_active=systemd_active, count='1'):
                    log_file.write_text('')
                    subprocess.run(
                        ['bash', '-c', postun_script, 'rpm-postun', '1'],
                        env=env,
                        capture_output=True,
                        text=True,
                        check=True,
                        timeout=30,
                    )
                    upgrade_log = log_file.read_text()
                    self.assertNotIn('systemctl reload dbus.service', upgrade_log)
                    self.assertNotIn('rm ', upgrade_log)
                    self.assertIn('macro:systemd_postun_with_restart uccd.service', upgrade_log)
                    self.assertIn('macro:systemd_postun uccd-sleep.service', upgrade_log)
                    self.assertIn('macro:systemd_user_postun ucc-desktop-tray.service ucc-session-agent.service', upgrade_log)

                # %postun on uninstall ($1=0): reloads dbus iff systemd is running, never calls rm
                with self.subTest(hook='postun', systemd_active=systemd_active, count='0'):
                    log_file.write_text('')
                    subprocess.run(
                        ['bash', '-c', postun_script, 'rpm-postun', '0'],
                        env=env,
                        capture_output=True,
                        text=True,
                        check=True,
                        timeout=30,
                    )
                    uninstall_log = log_file.read_text()
                    self.assertNotIn('rm ', uninstall_log)
                    if systemd_active:
                        self.assertIn('systemctl reload dbus.service', uninstall_log)
                    else:
                        self.assertNotIn('systemctl reload dbus.service', uninstall_log)
                    self.assertIn('macro:systemd_postun_with_restart uccd.service', uninstall_log)

    def test_dkms_install_hooks_execute_safely_on_install_upgrade_remove(self):
        dkms_install = SOURCE / 'kernel/uwcc-rs/packaging/arch/uwcc-dkms.install'
        script_text = dkms_install.read_text(encoding='utf-8')
        self.assertIn('/run/systemd/system', script_text)
        self.assertIn('/sys/class/hidraw', script_text)
        self.assertIn('/sys/module/uwcc_rs', script_text)

        dkms_stubs = '\n'.join([
            'udevadm() { printf "udevadm %s\n" "$*" >> "$UCC_HOOK_LOG"; return 0; }',
            'rm() { printf "rm %s\n" "$*" >> "$UCC_HOOK_LOG"; return 99; }',
            'rmmod() { printf "rmmod %s\n" "$*" >> "$UCC_HOOK_LOG"; return 99; }',
            'modprobe() { printf "modprobe %s\n" "$*" >> "$UCC_HOOK_LOG"; return 99; }',
        ])

        with tempfile.TemporaryDirectory(prefix='ucc-dkms-hooks-') as tmp:
            root = Path(tmp)
            log_file = root / 'calls.log'
            fake_systemd_dir = root / 'run/systemd/system'
            fake_module_dir = root / 'sys/module/uwcc_rs'

            (root / 'sys/class/hidraw/hidraw0/device').mkdir(parents=True)
            (root / 'sys/class/hidraw/hidraw0/device/uevent').write_text(
                'DRIVER=hid-generic\nHID_ID=0003:0000048D:00008291\n'
            )
            (root / 'sys/class/hidraw/hidraw1/device').mkdir(parents=True)
            (root / 'sys/class/hidraw/hidraw1/device/uevent').write_text(
                'DRIVER=hid-generic\nHID_ID=0003:0000046D:0000C52B\n'
            )

            patched_script = root / 'uwcc-dkms.install'
            patched_text = (
                script_text
                .replace('/run/systemd/system', shlex.quote(str(fake_systemd_dir)))
                .replace('/sys/class/hidraw', f'{shlex.quote(str(root))}/sys/class/hidraw')
                .replace('/sys/module/uwcc_rs', shlex.quote(str(fake_module_dir)))
            )
            patched_script.write_text(patched_text, encoding='utf-8')

            env = _sanitized_bash_env({
                'PATH': '/usr/bin:/bin',
                'UCC_HOOK_LOG': str(log_file),
            })

            for systemd_active in (True, False):
                if systemd_active:
                    fake_systemd_dir.mkdir(parents=True, exist_ok=True)
                elif fake_systemd_dir.exists():
                    fake_systemd_dir.rmdir()

                for module_loaded in (True, False):
                    if module_loaded:
                        fake_module_dir.mkdir(parents=True, exist_ok=True)
                    elif fake_module_dir.exists():
                        fake_module_dir.rmdir()

                    for hook in ('post_install', 'post_upgrade', 'post_remove'):
                        with self.subTest(
                            hook=hook,
                            systemd_active=systemd_active,
                            module_loaded=module_loaded,
                        ):
                            log_file.write_text('')
                            proc = subprocess.run(
                                [
                                    'bash',
                                    '-c',
                                    f'set -e\n{dkms_stubs}\nsource "$1"\n{hook} 1.1.3-1 1.1.2-1',
                                    'dkms-test',
                                    str(patched_script),
                                ],
                                env=env,
                                capture_output=True,
                                text=True,
                                check=True,
                                timeout=30,
                            )
                            logged = log_file.read_text()
                            for forbidden in ('rm ', 'rmmod ', 'modprobe '):
                                self.assertNotIn(forbidden, logged)
                            if systemd_active:
                                self.assertIn('udevadm control --reload-rules', logged)
                                self.assertIn('udevadm trigger --subsystem-match=misc --sysname-match=uwcc', logged)
                                self.assertIn('udevadm trigger --action=change --subsystem-match=hidraw --sysname-match=hidraw0', logged)
                                self.assertNotIn('hidraw1', logged)
                            else:
                                self.assertEqual(logged, '')
                            if hook == 'post_upgrade' and module_loaded:
                                self.assertIn('uwcc_rs', proc.stdout)
                            else:
                                self.assertNotIn('uwcc_rs', proc.stdout)

    def test_dkms_reload_udev_targets_only_ite_hidraw_devices(self):
        dkms_install = SOURCE / 'kernel/uwcc-rs/packaging/arch/uwcc-dkms.install'
        udevadm_stub = 'udevadm() { printf "udevadm %s\n" "$*" >> "$UCC_HOOK_LOG"; return 0; }'
        with tempfile.TemporaryDirectory(prefix='ucc-dkms-ite-') as tmp:
            root = Path(tmp)
            log_file = root / 'calls.log'

            (root / 'run/systemd/system').mkdir(parents=True)
            (root / 'sys/class/hidraw/hidraw0/device').mkdir(parents=True)
            (root / 'sys/class/hidraw/hidraw0/device/uevent').write_text(
                'DRIVER=hid-generic\nHID_ID=0003:0000048D:00008291\n'
            )
            (root / 'sys/class/hidraw/hidraw1/device').mkdir(parents=True)
            (root / 'sys/class/hidraw/hidraw1/device/uevent').write_text(
                'DRIVER=hid-generic\nHID_ID=0003:0000046D:0000C52B\n'
            )
            (root / 'sys/module/uwcc_rs').mkdir(parents=True)

            patched_script = root / 'uwcc-dkms.install'
            script_text = dkms_install.read_text()
            script_text = script_text.replace('/run/systemd/system', shlex.quote(f'{root}/run/systemd/system'))
            script_text = script_text.replace('/sys/class/hidraw', f'{shlex.quote(str(root))}/sys/class/hidraw')
            script_text = script_text.replace('/sys/module/uwcc_rs', shlex.quote(f'{root}/sys/module/uwcc_rs'))
            patched_script.write_text(script_text)

            env = _sanitized_bash_env({
                'PATH': '/usr/bin:/bin',
                'UCC_HOOK_LOG': str(log_file),
            })
            log_file.write_text('')
            proc = subprocess.run(
                [
                    'bash',
                    '-c',
                    f'set -e\n{udevadm_stub}\nsource "$1"\npost_upgrade 1.1.3-1 1.1.2-1',
                    'dkms-ite',
                    str(patched_script),
                ],
                env=env,
                capture_output=True,
                text=True,
                check=True,
                timeout=30,
            )
            logged = log_file.read_text()
            self.assertIn('udevadm control --reload-rules', logged)
            self.assertIn('udevadm trigger --subsystem-match=misc --sysname-match=uwcc', logged)
            self.assertIn('udevadm trigger --action=change --subsystem-match=hidraw --sysname-match=hidraw0', logged)
            self.assertNotIn('hidraw1', logged)
            self.assertIn('uwcc_rs', proc.stdout)

class PkgbuildParallelismTest(unittest.TestCase):
    def setUp(self):
        _require_tools(self, 'bash', 'nproc', reason='bash and nproc required')

    def _host_nproc(self) -> str:
        clean_env = {k: v for k, v in os.environ.items() if k not in {'OMP_NUM_THREADS', 'OMP_THREAD_LIMIT'}}
        return subprocess.check_output(['nproc'], env=clean_env, text=True, timeout=30).strip()

    def _resolve_jobs_batch(self, cases: list[dict[str, str]]) -> list[tuple[str, str]]:
        env = {k: v for k, v in os.environ.items() if k not in {
            'CMAKE_BUILD_PARALLEL_LEVEL', 'MAKEFLAGS', 'CARGO_BUILD_JOBS',
            'OMP_NUM_THREADS', 'OMP_THREAD_LIMIT', 'BASH_ENV', 'ENV',
        }}
        lines = ['set -e', 'source "$1"']
        for overrides in cases:
            exports = ' '.join(
                f'{k}={shlex.quote(v)}' for k, v in sorted(overrides.items())
            )
            prefix = f'export {exports}; ' if exports else ''
            lines.append(
                f'( unset CMAKE_BUILD_PARALLEL_LEVEL MAKEFLAGS CARGO_BUILD_JOBS OMP_NUM_THREADS OMP_THREAD_LIMIT; '
                f'{prefix}printf "%s %s\\n" "$(_cargo_build_jobs)" "$(_cmake_build_jobs)" )'
            )
        res = subprocess.run(
            ['bash', '-c', '\n'.join(lines), 'test', str(SOURCE / 'PKGBUILD')],
            env=env,
            capture_output=True,
            text=True,
            check=True,
            timeout=30,
        )
        out_lines = [line.strip() for line in res.stdout.splitlines() if line.strip()]
        self.assertEqual(len(out_lines), len(cases))
        return [tuple(line.split(None, 1)) for line in out_lines]

    def test_makeflags_limits_both_cargo_and_cmake_stages(self):
        host_nproc = int(self._host_nproc())
        n1 = str(host_nproc + 1)
        n2 = str(host_nproc + 2)
        flags = (
            f'-j{n1}',
            f'-j {n1}',
            f'--jobs={n1}',
            f'--jobs {n1}',
            f'-l{n2} -j{n1}',
            f'-j{n2} -j{n1}',
            f'-j -j{n1}',
            f'-j --jobs={n1}',
        )
        results = self._resolve_jobs_batch([{'MAKEFLAGS': mf} for mf in flags])
        for mf, pair in zip(flags, results):
            self.assertEqual(pair, (n1, n1), f'failed for MAKEFLAGS={mf!r}')

    def test_cargo_build_jobs_limits_cmake_stage_too(self):
        n1 = str(int(self._host_nproc()) + 1)
        self.assertEqual(self._resolve_jobs_batch([{'CARGO_BUILD_JOBS': n1}]), [(n1, n1)])

    def test_cmake_parallel_level_takes_precedence_for_cmake(self):
        host_nproc = int(self._host_nproc())
        n1 = str(host_nproc + 1)
        n2 = str(host_nproc + 2)
        n3 = str(host_nproc + 3)
        results = self._resolve_jobs_batch([
            {'CMAKE_BUILD_PARALLEL_LEVEL': n2, 'CARGO_BUILD_JOBS': n1},
            {'CMAKE_BUILD_PARALLEL_LEVEL': n1, 'MAKEFLAGS': f'-j{n3}'},
        ])
        self.assertEqual(results, [(n1, n2), (n1, n1)])

    def test_invalid_or_empty_settings_fall_back_to_nproc(self):
        expected = self._host_nproc()
        cases = [
            {},
            {'MAKEFLAGS': '-j'},
            {'MAKEFLAGS': '-j0'},
            {'CMAKE_BUILD_PARALLEL_LEVEL': 'abc'},
            {'CARGO_BUILD_JOBS': '0'},
        ]
        results = self._resolve_jobs_batch(cases)
        for overrides, pair in zip(cases, results):
            self.assertEqual(
                pair,
                (expected, expected),
                f'unexpected fallback for {overrides!r}',
            )


class UwccDkmsMultiKernelRustcMismatchTest(unittest.TestCase):
    """Regression suite for yay/DKMS builds when LTS and live kernels diverge in rustc version."""

    def test_dkms_conf_kbuild_and_pkgbuild_decouple_from_kernel_rustc(self):
        dkms_conf = (SOURCE / 'kernel/uwcc-rs/dkms.conf').read_text(encoding='utf-8')
        self.assertIn('AUTOINSTALL="yes"', dkms_conf)
        self.assertNotIn(
            'BUILD_EXCLUSIVE_CONFIG',
            dkms_conf,
            'dkms.conf must not exclude LTS or non-CONFIG_RUST kernels during yay/DKMS upgrades',
        )

        kbuild = (SOURCE / 'kernel/uwcc-rs/Kbuild').read_text(encoding='utf-8')
        self.assertIn('compile-core.sh', kbuild)
        self.assertNotIn('libcore.rmeta', kbuild.split('quiet_cmd_uwcc')[1])

        pkgbuild = (SOURCE / 'kernel/uwcc-rs/packaging/arch/PKGBUILD').read_text(encoding='utf-8')
        for dep in ('dkms', 'rust', 'rust-src', 'binutils'):
            self.assertRegex(
                pkgbuild,
                rf"depends=\([^)]*'{dep}(?:>=[^']*)?'",
                f'uwcc-dkms PKGBUILD must depend on {dep} so yay always installs matching rust-src',
            )
        for staged in ('Kbuild', 'Makefile', 'dkms.conf', 'src/compile-core.sh', 'src/uwcc_rs.rs'):
            self.assertIn(staged, pkgbuild)

    def test_compile_core_sh_builds_cleanly_for_mismatched_lts_and_live_kernels(self):
        _require_tools(self, 'sh', 'rustc', 'nm', reason='sh, rustc, and nm required')
        sysroot = subprocess.check_output(['rustc', '--print', 'sysroot'], text=True).strip()
        core_src = Path(sysroot) / 'lib/rustlib/src/rust/library/core/src/lib.rs'
        if not core_src.is_file():
            self.skipTest(f'rust-src not installed at {core_src}')

        compile_script = SOURCE / 'kernel/uwcc-rs/src/compile-core.sh'
        uwcc_src = SOURCE / 'kernel/uwcc-rs/src/uwcc_rs.rs'
        common_flags = [
            '-Cno-redzone=y',
            '-Ccode-model=kernel',
            '-Crelocation-model=static',
            '-Cpanic=abort',
            '-Cforce-unwind-tables=n',
            '-Coverflow-checks=y',
            '-Copt-level=2',
            '-Ccodegen-units=1',
            '-Cjump-tables=n',
            '-Zfunction-sections=n',
            '-Zmerge-functions=disabled',
        ]
        # Simulate both an older LTS kernel (different CONFIG_RUSTC_VERSION / CONFIG_RUST=n)
        # and a newer live kernel (CONFIG_RUST=y + retpoline/SLS mitigations).
        kernel_matrix = [
            (
                'lts-mismatched-rustc',
                {
                    'CONFIG_X86_64': 'y',
                    'CONFIG_RUST': 'n',
                    'CONFIG_RUSTC_VERSION': '108200',
                    'CONFIG_MITIGATION_RETPOLINE': 'n',
                    'CONFIG_MITIGATION_SLS': 'n',
                },
            ),
            (
                'live-current-kernel',
                {
                    'CONFIG_X86_64': 'y',
                    'CONFIG_RUST': 'y',
                    'CONFIG_RUSTC_VERSION': '109500',
                    'CONFIG_MITIGATION_RETPOLINE': 'y',
                    'CONFIG_MITIGATION_SLS': 'y',
                },
            ),
        ]
        with tempfile.TemporaryDirectory(prefix='ucc-dkms-rustc-mismatch-') as tmp:
            for label, kenv in kernel_matrix:
                with self.subTest(kernel=label):
                    out_obj = Path(tmp) / f'{label}.o'
                    env = os.environ.copy()
                    env.update(kenv)
                    env['RUSTC'] = 'rustc'
                    env['RUST_LIB_SRC'] = f'{sysroot}/lib/rustlib/src/rust/library'
                    res = subprocess.run(
                        ['sh', str(compile_script), str(uwcc_src), str(out_obj), *common_flags],
                        env=env,
                        capture_output=True,
                        text=True,
                        timeout=60,
                    )
                    self.assertEqual(
                        res.returncode,
                        0,
                        f'compile-core.sh failed for {label}:\nstdout={res.stdout}\nstderr={res.stderr}',
                    )
                    self.assertNotIn('E0514', res.stderr)
                    self.assertTrue(out_obj.is_file() and out_obj.stat().st_size > 0)


if __name__ == '__main__':
    unittest.main()
