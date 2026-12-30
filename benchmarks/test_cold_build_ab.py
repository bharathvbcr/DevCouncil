"""The cold build A/B reports the units its record keys name."""
import sys
import unittest

import cold_build_ab


class PeakRssTests(unittest.TestCase):
    def test_peak_rss_of_a_child_is_in_kib_on_this_platform(self):
        mib = 64
        code, out, err, peak_kib = cold_build_ab.run_with_rusage(
            [sys.executable, "-c", f"held = b'x' * ({mib} << 20); print(len(held))"]
        )
        self.assertEqual((code, out.strip(), err), (0, str(mib << 20).encode(), b""))
        self.assertGreater(peak_kib, mib * 1024)
        # Bytes read as KiB would claim tens of GiB for this child.
        self.assertLess(peak_kib, 1024 * 1024)

    def test_only_macos_counts_in_bytes(self):
        self.assertEqual(cold_build_ab.maxrss_kib(3 << 20, "darwin"), 3 << 10)
        self.assertEqual(cold_build_ab.maxrss_kib(3 << 10, "linux"), 3 << 10)


if __name__ == "__main__":
    unittest.main()
