# SPDX-License-Identifier: GPL-3.0-or-later
"""Check upgrade decisions against systemctl's real offline unit-file handling."""
from pathlib import Path
import os
import shutil
import subprocess
import tempfile
import unittest

SOURCE = Path(__file__).resolve().parents[1]


@unittest.skipUnless(shutil.which('systemctl') and shutil.which('bash'), 'systemd tools required')
class SleepInstallTest(unittest.TestCase):
    def setUp(self):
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
            'source "$1"',
            'systemctl() { command systemctl --root "$UCC_SLEEP_TEST_ROOT" "$@"; }',
        ]
        if check_enabled:
            lines.append(
                'rc=0; ucc_sleep_hook_enabled "$UCC_SLEEP_TEST_ROOT" || rc=$?; '
                'if [[ "$rc" -ne 0 && "$rc" -ne 1 ]]; then exit "$rc"; fi; '
                'printf "ENABLED=%s\n" "$rc"'
            )
        lines.append('state=$(ucc_sleep_hook_state "$UCC_SLEEP_TEST_ROOT"); printf "BEFORE=%s\n" "$state"')
        if migrate:
            lines.append('ucc_migrate_sleep_hook "$UCC_SLEEP_TEST_ROOT"')
            lines.append('state=$(ucc_sleep_hook_state "$UCC_SLEEP_TEST_ROOT"); printf "AFTER=%s\n" "$state"')
        result = subprocess.run(
            ['bash', '-c', '\n'.join(lines), 'test', str(SOURCE / 'ucc.install')],
            env={**os.environ, 'UCC_SLEEP_TEST_ROOT': str(self.root)},
            capture_output=True,
            text=True,
            check=True,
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
        res = self._run_sleep_sequence(check_enabled=True, migrate=False)
        self.assertEqual(res['ENABLED'], '1')
        self.assertEqual(res['BEFORE'], 'disabled')

    def test_existing_canonical_hook_is_migrated(self):
        self.unit_link('etc/systemd/system/suspend.target.wants/uccd-sleep.service',
                       '/usr/lib/systemd/system/uccd-sleep.service')
        res = self._run_sleep_sequence(check_enabled=True, migrate=True)
        self.assertEqual(res['ENABLED'], '0')
        self.assertEqual(res['BEFORE'], 'enabled')
        self.assertEqual(res['AFTER'], 'enabled')
        self.assertTrue((self.root / 'etc/systemd/system/sleep.target.requires/uccd-sleep.service').is_symlink())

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
        res = self._run_sleep_sequence(check_enabled=True, migrate=False)
        self.assertEqual(res['ENABLED'], '1')
        self.assertEqual(res['BEFORE'], 'masked')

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
        res = self._run_sleep_sequence(check_enabled=False, migrate=True)
        self.assertEqual(res['BEFORE'], 'enabled-runtime')
        self.assertEqual(res['AFTER'], 'enabled-runtime')
        self.assertTrue((self.root / 'run/systemd/system/sleep.target.requires/uccd-sleep.service').is_symlink())
        self.assertFalse(os.path.lexists(self.root / 'etc/systemd/system/sleep.target.requires/uccd-sleep.service'))


class PackageSettingsUpgradeTest(unittest.TestCase):
    def test_upgrade_from_private_package_retains_live_configuration(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            settings = root / 'etc/ucc/settings'
            settings.parent.mkdir(parents=True)
            original = '{"profiles":{"personal":{"name":"My profile"}}}\n'
            settings.write_text(original)
            script = r'''source "$1"
ucc_preserve_settings "$2"
# Simulate pacman's retirement of the old backup-marked package file.
mv "$2/etc/ucc/settings" "$2/etc/ucc/settings.pacsave"
ucc_restore_settings "$2"
'''
            subprocess.run(['bash', '-c', script, 'test', str(SOURCE / 'ucc.install'), str(root)], check=True)
            self.assertEqual(settings.read_text(), original)
            self.assertEqual(settings.stat().st_mode & 0o777, 0o600)
            # A later daemon write must not be replaced with the old saved copy.
            settings.write_text('{"profiles":{"new":{}}}')
            subprocess.run(['bash', '-c', 'source "$1"; ucc_restore_settings "$2"',
                            'test', str(SOURCE / 'ucc.install'), str(root)], check=True)
            self.assertEqual(settings.read_text(), '{"profiles":{"new":{}}}')
            # Deleting a configuration intentionally must not resurrect stale data.
            settings.unlink()
            subprocess.run(['bash', '-c', 'source "$1"; ucc_preserve_settings "$2"; ucc_restore_settings "$2"',
                            'test', str(SOURCE / 'ucc.install'), str(root)], check=True)
            self.assertFalse(settings.exists())


if __name__ == '__main__':
    unittest.main()
