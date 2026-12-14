"""Parser unit tests; fixtures are synthetic bytes, NOT built PE artifacts."""

import importlib.util
from pathlib import Path
import struct
import unittest

MODULE_PATH = Path(__file__).resolve().parents[1] / "verify_pe_arm64.py"
spec = importlib.util.spec_from_file_location("verify_pe_arm64", MODULE_PATH)
assert spec is not None and spec.loader is not None
pe = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pe)


def synthetic_pe(machine=0xAA64):
    """Minimal synthetic PE32+ headers, only for parser unit tests."""
    data = bytearray(64 + 4 + 20 + 240)
    data[:2] = b"MZ"
    struct.pack_into("<I", data, 0x3C, 64)
    data[64:68] = b"PE\0\0"
    struct.pack_into("<H", data, 68, machine)
    struct.pack_into("<H", data, 84, 240)  # SizeOfOptionalHeader
    struct.pack_into("<H", data, 88, 0x20B)  # PE32+
    return bytes(data)


class VerifyPeArm64Tests(unittest.TestCase):
    def test_synthetic_arm64_header(self):
        self.assertEqual(pe.verify_pe_arm64(synthetic_pe()), 0xAA64)

    def test_reject_amd64(self):
        with self.assertRaisesRegex(ValueError, "0x8664"):
            pe.verify_pe_arm64(synthetic_pe(0x8664))

    def test_reject_arm32(self):
        with self.assertRaisesRegex(ValueError, "0x01c4"):
            pe.verify_pe_arm64(synthetic_pe(0x01C4))

    def test_reject_missing_mz(self):
        data = bytearray(synthetic_pe())
        data[:2] = b"NO"
        with self.assertRaisesRegex(ValueError, "MZ"):
            pe.verify_pe_arm64(data)

    def test_reject_bad_pe_signature(self):
        data = bytearray(synthetic_pe())
        data[64:68] = b"NOPE"
        with self.assertRaisesRegex(ValueError, "signature"):
            pe.verify_pe_arm64(data)

    def test_reject_truncation_at_each_header_boundary(self):
        data = synthetic_pe()
        for size in (0, 1, 2, 60, 63, 64, 67, 68, 69, 87, 88, 89, len(data) - 1):
            with self.subTest(size=size), self.assertRaises(ValueError):
                pe.verify_pe_arm64(data[:size])

    def test_reject_out_of_bounds_pe_offset(self):
        data = bytearray(synthetic_pe())
        struct.pack_into("<I", data, 0x3C, 0xFFFFFFFF)
        with self.assertRaisesRegex(ValueError, "offset|truncated"):
            pe.verify_pe_arm64(data)

    def test_reject_pe_offset_inside_dos_header(self):
        data = bytearray(synthetic_pe())
        struct.pack_into("<I", data, 0x3C, 2)
        with self.assertRaisesRegex(ValueError, "offset"):
            pe.verify_pe_arm64(data)

    def test_reject_pe32_optional_header(self):
        data = bytearray(synthetic_pe())
        struct.pack_into("<H", data, 88, 0x10B)
        with self.assertRaisesRegex(ValueError, "PE32\\+"):
            pe.verify_pe_arm64(data)

    def test_reject_missing_optional_header(self):
        data = bytearray(synthetic_pe())
        struct.pack_into("<H", data, 84, 0)
        with self.assertRaisesRegex(ValueError, "optional"):
            pe.verify_pe_arm64(data)

    def test_zero_directories_fit_minimum_optional_header(self):
        data = bytearray(synthetic_pe()[:200])
        struct.pack_into("<H", data, 84, 112)
        struct.pack_into("<I", data, 196, 0)  # NumberOfRvaAndSizes
        self.assertEqual(pe.verify_pe_arm64(data), 0xAA64)

    def test_directories_fit_exact_optional_header_bounds(self):
        for count in (1, 16):
            with self.subTest(count=count):
                optional_size = 112 + count * 8
                data = bytearray(synthetic_pe()[:88 + optional_size])
                struct.pack_into("<H", data, 84, optional_size)
                struct.pack_into("<I", data, 196, count)
                self.assertEqual(pe.verify_pe_arm64(data), 0xAA64)

    def test_reject_directories_outside_optional_header(self):
        # Original review repro, and the same header with unrelated trailing bytes.
        for file_size in (200, 328):
            with self.subTest(file_size=file_size):
                data = bytearray(synthetic_pe()[:file_size])
                struct.pack_into("<H", data, 84, 112)
                struct.pack_into("<I", data, 196, 16)
                with self.assertRaisesRegex(ValueError, "director"):
                    pe.verify_pe_arm64(data)

    def test_reject_partial_directory_at_optional_header_end(self):
        data = bytearray(synthetic_pe()[:327])
        struct.pack_into("<H", data, 84, 239)
        struct.pack_into("<I", data, 196, 16)
        with self.assertRaisesRegex(ValueError, "director"):
            pe.verify_pe_arm64(data)

    def test_reject_oversized_directory_count(self):
        data = bytearray(synthetic_pe())
        struct.pack_into("<I", data, 196, 0xFFFFFFFF)
        with self.assertRaisesRegex(ValueError, "director"):
            pe.verify_pe_arm64(data)

    def test_reject_short_directory_count_or_data_read(self):
        data = bytearray(synthetic_pe())
        struct.pack_into("<I", data, 196, 16)
        for end in (196, 197, 198, 199, 200, 327):
            with self.subTest(end=end), self.assertRaisesRegex(ValueError, "truncated"):
                pe.verify_pe_arm64(data[:end])

    def test_reject_truncated_section_table(self):
        data = bytearray(synthetic_pe())
        struct.pack_into("<H", data, 70, 1)
        with self.assertRaisesRegex(ValueError, "section"):
            pe.verify_pe_arm64(data)


if __name__ == "__main__":
    unittest.main()
