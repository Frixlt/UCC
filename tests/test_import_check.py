# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise the offline Rust import preflight (ucc-import-check) with valid and corrupted imports."""
import copy
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

_ENV_CHECKER = os.environ.get('UCC_IMPORT_CHECK_BIN')
_IN_CI = os.environ.get('CI', '').strip().lower() not in {'', '0', 'false', 'no'}


def _resolve_default_checker():
    if _ENV_CHECKER:
        return Path(_ENV_CHECKER)
    repo_root = Path(__file__).resolve().parents[1]
    raw_target = os.environ.get('CARGO_TARGET_DIR', '').strip()
    if raw_target:
        p = Path(raw_target)
        target_dir = p if p.is_absolute() else (repo_root / p)
    else:
        target_dir = repo_root / 'target'
    triple = os.environ.get('CARGO_BUILD_TARGET', '').strip()
    base_dir = (target_dir / triple) if triple else target_dir
    profile = os.environ.get('UCC_TEST_PROFILE', '').strip().lower()
    order = ('release', 'debug') if profile == 'release' else ('debug', 'release')
    for prof in order:
        cand = base_dir / prof / 'ucc-import-check'
        if cand.is_file() and os.access(cand, os.X_OK):
            return cand
    return None


CHECKER = _resolve_default_checker()


@unittest.skipUnless(CHECKER is not None or _IN_CI, 'UCC_IMPORT_CHECK_BIN not configured')
class ImportCheckTest(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.states = [{'red': n, 'green': 20, 'blue': 30, 'brightness': 17} for n in (1, 21, 56)]
        self.profiles = {}
        for mode in ('ac', 'type_c', 'bat'):
            self.profiles['frixit-' + mode] = {
                'id': 'frixit-' + mode, 'name': mode,
                'selectedKeyboardProfile': 'frixit-keyboard',
                'cpu': {'governor': 'powersave', 'noTurbo': mode == 'bat', 'onlineCores': 8},
                'odmPowerLimits': {'tdpValues': [10, 20, 30]},
                'fan': {key: [{'temp': 0, 'speed': 20}, {'temp': 100, 'speed': 100}]
                        for key in ('tableCPU', 'tableGPU')}}
        self.settings = {
            'keyboardLayout': 'frixit-mechrevo', 'keyboardBacklightStates': self.states,
            'customKeyboardProfiles': {'frixit-keyboard': {'id': 'frixit-keyboard', 'name': 'Personal', 'json': {'states': self.states}}},
            'powerDevices': {'enabled': True, 'devices': []}, 'lightbar': {'managed': True},
            'profiles': self.profiles, 'stateMap': {'power_' + mode: 'frixit-' + mode for mode in ('ac', 'type_c', 'bat')}}
        (self.root / 'caps').write_text(json.dumps({'zones': 3, 'maxBrightness': 50, 'ledIds': [0, 21, 56]}))

    def check(self, settings):
        if CHECKER is None:
            self.fail('UCC_IMPORT_CHECK_BIN must be configured in CI')
        file = self.root / 'settings'
        file.write_text(json.dumps(settings))
        return subprocess.run(
            [CHECKER, file, self.root / 'caps'],
            capture_output=True,
            text=True,
            timeout=30,
        )

    def test_all_modes_roundtrip_through_production_parsers(self):
        result = self.check(self.settings)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout.splitlines()[-1]), {'ok': True, 'profiles': 3, 'keyboardZones': 3, 'devices': 0})

    def test_missing_mode_wrong_keyboard_and_invalid_curves_are_rejected(self):
        for corruption in ('mode', 'keyboard', 'brightness', 'curve', 'device'):
            with self.subTest(corruption=corruption):
                settings = copy.deepcopy(self.settings)
                if corruption == 'mode':
                    del settings['stateMap']['power_type_c']
                elif corruption == 'keyboard':
                    settings['profiles']['frixit-bat']['selectedKeyboardProfile'] = 'upstream'
                elif corruption == 'brightness':
                    settings['keyboardBacklightStates'][0]['brightness'] = 51
                elif corruption == 'curve':
                    settings['profiles']['frixit-ac']['fan']['tableCPU'][0]['speed'] = 101
                else:
                    settings['powerDevices']['devices'] = [{'path': '/etc/shadow'}]
                res = self.check(settings)
                self.assertEqual(res.returncode, 1, res.stderr)
                self.assertTrue(res.stderr.strip() or res.stdout.strip(), 'expected diagnostic output on exit 1')


if __name__ == '__main__':
    if len(sys.argv) > 1 and not sys.argv[1].startswith('-'):
        CHECKER = Path(sys.argv.pop(1))
        ImportCheckTest.__unittest_skip__ = False
        ImportCheckTest.__unittest_skip_why__ = ''
    unittest.main()
