"""Run with python3 -m unittest discover -s benchmarks."""
import pathlib
import subprocess
import sys
import unittest


class DriverTest(unittest.TestCase):
    def test_seeded_run_checks_every_measured_recovery(self):
        driver = pathlib.Path(__file__).with_name('sqlite_driver.py')
        result = subprocess.run(
            [sys.executable, str(driver), '--rows', '100', '--warmup', '1',
             '--samples', '5', '--batch', '5', '--seed', '20261222'],
            capture_output=True, text=True, check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        records = [dict(item.split('=', 1) for item in line.split('\t')[1:])
                   for line in result.stdout.splitlines() if line.startswith('@workload\t')]
        self.assertEqual(len(records), 16)
        recovery, = [r for r in records if r['name'] == 'recovery']
        self.assertEqual(len(recovery['samples'].split(',')), 5)
        # Event counts 110, 115, 120, 125 and 130. Discard the 105-row warmup.
        self.assertEqual(int(recovery["checksum"]), 1434496201016292374)
